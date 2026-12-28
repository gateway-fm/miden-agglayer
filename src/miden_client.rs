use anyhow::{Context, anyhow};
use miden_client::ClientError;
use miden_client::RemoteTransactionProver;
use miden_client::builder::ClientBuilder;
use miden_client::keystore::FilesystemKeyStore;
use miden_client::rpc::domain::transaction::TransactionRecord;
use miden_client::rpc::{Endpoint, GrpcClient, GrpcError, NodeRpcClient, RpcError};
use miden_client::sync::SyncSummary;
use miden_client::transaction::{LocalTransactionProver, TransactionProver};
use miden_client_sqlite_store::ClientBuilderSqliteExt;
use miden_protocol::note::NoteId;
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::error::Error;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

/// Minimum backoff delay for retries.
const BACKOFF_MIN: Duration = Duration::from_secs(1);
/// Maximum backoff delay for retries.
const BACKOFF_MAX: Duration = Duration::from_secs(60);

/// Process-wide guard enforcing that at most ONE production `MidenClient` is
/// live at a time — the single owner of the miden `store.sqlite3`.
///
/// `MidenClient::new` enters this critical section, checks the flag, and
/// refuses to build a second concurrent instance; the flag is released when the
/// client's background thread exits on clean shutdown (so the init → runtime
/// handoff in `main` still works). This makes the "single sqlite-store owner"
/// invariant explicit and loud: any accidental second in-process client now
/// fails fast instead of silently opening the store a second time. Test stubs
/// (`new_test*`) deliberately bypass this guard.
static LIVE_CLIENT: std::sync::Mutex<bool> = std::sync::Mutex::new(false);

/// Releases singleton ownership on construction failure, thread exit, or panic.
struct ClientOwnership<'a>(&'a std::sync::Mutex<bool>);

impl<'a> ClientOwnership<'a> {
    fn acquire(live: &'a std::sync::Mutex<bool>) -> anyhow::Result<Self> {
        let mut owned = live.lock().unwrap_or_else(|error| error.into_inner());
        if *owned {
            anyhow::bail!(
                "a MidenClient is already live — MidenClient must be a process-wide \
                 singleton (the single owner of the sqlite store); refusing to open \
                 store.sqlite3 from a second in-process client"
            );
        }
        *owned = true;
        Ok(Self(live))
    }
}

impl Drop for ClientOwnership<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(|error| error.into_inner()) = false;
    }
}

/// Process-wide read-only switch (`--read-only` / `AGGLAYER_READ_ONLY`).
///
/// When set, EVERY chain mutation is refused at the single chokepoint all
/// submit sites funnel through — [`submit_new_transaction`] (and the CLAIM
/// hot path's explicit [`ensure_writable`] call before
/// `submit_proven_transaction`). This is a hard operational guarantee for
/// recovery drills / cold reindexes against production networks: the proxy
/// may read history but must never send a transaction.
///
/// Set once at startup via [`init_read_only`] (same pattern as
/// `bridge_address::init_bridge_address`), before any submit path can run.
static READ_ONLY: AtomicBool = AtomicBool::new(false);

/// Enable/disable read-only mode. Called once from `main` at startup,
/// before the runtime `MidenClient` (and therefore any submit path) exists.
pub fn init_read_only(enabled: bool) {
    READ_ONLY.store(enabled, Ordering::Release);
}

/// True when the proxy is running in read-only mode.
pub fn is_read_only() -> bool {
    READ_ONLY.load(Ordering::Acquire)
}

/// rc.4 fee-manager FPI pinning (rc.1 migration): creating a note with a
/// `NetworkAccountTarget` attachment makes the standards fee manager execute
/// `estimate_note_fee` as a FOREIGN PROCEDURE against the TARGET network
/// account (miden-standards `asm/standards/fees/mod.masm`). If the target is
/// not declared on the request, miden-client lazily loads it DURING execution
/// — unpinned to the transaction's reference block — so any target-state
/// change between sync and execution fails the kernel's
/// `validate_active_foreign_account` with "commitment of the foreign account
/// in the advice provider does not match the commitment in the account tree".
/// Declaring the target upfront makes the client fetch its state pinned at
/// the reference block. Every bridge-targeted note creation must pass this.
///
/// Pinning alone is NOT sufficient: for an account the proxy TRACKS (the
/// bridge lives in our store), the client serves the foreign-account inputs
/// from the LOCAL record, and a diverged record (live-observed after an
/// `admin_registerNativeFaucet` import flow: 341- and 409-consecutive
/// identical GER-insert failures on two independent stacks) is not reconciled
/// by `sync_state`. That is what [`heal_stale_foreign_account`] exists for.
pub(crate) fn network_target_foreign_account(
    target: miden_protocol::account::AccountId,
) -> anyhow::Result<miden_client::transaction::ForeignAccount> {
    miden_client::transaction::ForeignAccount::public(
        target,
        // client 0.18+: `AccountFetch` replaces `AccountStorageRequirements`
        // and defaults to skipping the vault. `VaultFetch::Always` keeps the
        // 0.17 behaviour (vault fetched with the inputs) for the network
        // target; storage stays header-only, as before.
        miden_client::rpc::domain::account::AccountFetch::new()
            .with_vault(miden_client::rpc::domain::account::VaultFetch::Always),
    )
    .map_err(|e| anyhow::anyhow!("declaring network target {target} as a foreign account: {e:?}"))
}

/// Kernel err_msg of `validate_active_foreign_account` (miden-protocol rc.4
/// `asm/kernels/transaction-core/src/account.masm`,
/// `ERR_FOREIGN_ACCOUNT_INVALID_COMMITMENT`). The generated Rust constant
/// (`errors::tx_kernel`) and the `MasmError` wrapper are both gated behind
/// miden-protocol's `testing` feature, so we derive the SAME felt error CODE
/// from the canonical message via the public `error_code_from_msg` — exactly
/// the derivation the kernel build uses — and compare the typed `err_code`.
/// No string scanning of rendered errors. (Upstream ask: export the kernel
/// error constants without the `testing` gate.)
const STALE_FOREIGN_ACCOUNT_KERNEL_MSG: &str = "commitment of the foreign account in the advice \
                                                provider does not match the commitment in the \
                                                account tree";

pub(crate) fn stale_foreign_account_err_code() -> miden_protocol::Felt {
    static CODE: std::sync::OnceLock<miden_protocol::Felt> = std::sync::OnceLock::new();
    *CODE.get_or_init(|| miden_core::mast::error_code_from_msg(STALE_FOREIGN_ACCOUNT_KERNEL_MSG))
}

/// Typed check: is this client error the kernel's foreign-account staleness
/// assertion?
///
/// `ClientError::TransactionExecutorError`'s Display is just "transaction
/// execution failed" — thiserror does not chain sources into Display — so a
/// rendered-string match can NEVER fire on it (live-observed: a `{e:#}` match
/// stayed dead across 341 wedged retries). Match the typed chain instead;
/// same semantics as `MasmError::matches_execution_error` (which is
/// testing-gated upstream): code equality, plus message equality when the
/// error carries one.
pub(crate) fn is_stale_foreign_account_error(e: &miden_client::ClientError) -> bool {
    let miden_client::ClientError::TransactionExecutorError(
        miden_tx::TransactionExecutorError::TransactionProgramExecutionFailed(
            miden_processor::ExecutionError::OperationError {
                err:
                    miden_processor::operation::OperationError::FailedAssertion { err_code, err_msg },
                ..
            },
        ),
    ) = e
    else {
        return false;
    };
    if *err_code != stale_foreign_account_err_code() {
        return false;
    }
    match err_msg {
        Some(msg) => msg.as_ref() == STALE_FOREIGN_ACCOUNT_KERNEL_MSG,
        None => true,
    }
}

/// Force-refresh the tracked BRIDGE record from the node after a
/// transaction-executor failure, BEFORE the caller's retry.
///
/// Every bridge-targeted note creation FPIs into the bridge (see
/// [`network_target_foreign_account`]), and the client serves those
/// foreign-account inputs from our tracked copy. Once that copy diverges from
/// the chain's account tree, plain `sync_state` does not reconcile it, so
/// without this the writer retries fail identically forever (live-observed
/// wedges of 341 and 409 consecutive GER-insert failures).
///
/// The refresh runs for ANY executor failure — it is idempotent and cheap, so
/// convergence does not depend on error classification; the typed
/// stale-foreign-account check only labels telemetry. The caller still
/// surfaces the original error.
pub(crate) async fn heal_bridge_after_executor_failure(
    client: &mut MidenClientLib,
    bridge_id: miden_protocol::account::AccountId,
    e: &miden_client::ClientError,
) {
    if !matches!(e, miden_client::ClientError::TransactionExecutorError(_)) {
        return;
    }
    let stale_foreign = is_stale_foreign_account_error(e);
    if stale_foreign {
        metrics::counter!("stale_foreign_account_heals_total").increment(1);
    }
    match client.import_account_by_id(bridge_id).await {
        Ok(()) => tracing::info!(
            bridge = %bridge_id.to_hex(),
            stale_foreign,
            "bridge account force-refreshed after executor failure"
        ),
        Err(refresh) => tracing::warn!(
            error = ?refresh,
            bridge = %bridge_id.to_hex(),
            stale_foreign,
            "bridge force-refresh after executor failure failed"
        ),
    }
}

/// [`heal_bridge_after_executor_failure`] for call sites whose error is
/// already anyhow-wrapped (e.g. the `submit_new_transaction` chokepoint).
/// A non-`ClientError` (or non-executor) failure is a no-op.
pub(crate) async fn heal_bridge_after_executor_failure_anyhow(
    client: &mut MidenClientLib,
    bridge_id: miden_protocol::account::AccountId,
    e: &anyhow::Error,
) {
    if let Some(client_err) = e.downcast_ref::<miden_client::ClientError>() {
        heal_bridge_after_executor_failure(client, bridge_id, client_err).await;
    }
}

/// Refuse the mutation when read-only mode is active.
///
/// Increments `readonly_submissions_refused_total` and ERROR-logs so a
/// refusal during a supposedly read-only drill is loud in both metrics and
/// logs. Returns `Ok(())` when writable.
pub fn ensure_writable(account_id: miden_protocol::account::AccountId) -> anyhow::Result<()> {
    if !is_read_only() {
        return Ok(());
    }
    metrics::counter!("readonly_submissions_refused_total").increment(1);
    tracing::error!(
        account_id = %account_id.to_hex(),
        "read-only mode: transaction submission refused"
    );
    Err(anyhow!(
        "read-only mode: transaction submission refused (account {})",
        account_id.to_hex()
    ))
}

/// Read-only-guarded wrapper around `MidenClientLib::submit_new_transaction`.
///
/// This is the single chokepoint every chain mutation in the service funnels
/// through (init deploys, faucet ops, GER injection). Call sites MUST use
/// this instead of the raw library method so `--read-only` is enforced
/// uniformly. The guard fires BEFORE any node interaction: in read-only mode
/// the transaction is neither executed, proven, nor submitted.
pub async fn submit_new_transaction(
    client: &mut MidenClientLib,
    account_id: miden_protocol::account::AccountId,
    tx_request: miden_client::transaction::TransactionRequest,
) -> anyhow::Result<miden_protocol::transaction::TransactionId> {
    ensure_writable(account_id)?;
    crate::metrics::meter_writer_stage(
        "client",
        "execute_prove_submit",
        client.submit_new_transaction(account_id, tx_request),
    )
    .await
    .map_err(anyhow::Error::from)
}

fn next_backoff(current: Duration) -> Duration {
    (current * 2).min(BACKOFF_MAX)
}

pub type MidenClientLib = miden_client::Client<crate::proxy_keystore::ProxyKeystore>;

type BoxFuture<'a> = Pin<Box<dyn Future<Output = anyhow::Result<()>> + 'a>>;
type BoxFutureFactory =
    Box<dyn for<'c> FnOnce(&'c mut MidenClientLib) -> BoxFuture<'c> + Send + 'static>;

/// Require the aggregate `GetNotesById` response to cover exactly the requested IDs.
/// A note ID can have inclusions in multiple blocks, so it can appear in multiple rows.
/// Missing or unexpected IDs still prevent the caller from advancing its durable cursor.
pub(crate) fn ensure_complete_note_response(
    requested: &[NoteId],
    returned: &[NoteId],
) -> anyhow::Result<()> {
    let expected: BTreeSet<_> = requested.iter().copied().collect();
    let actual: BTreeSet<_> = returned.iter().copied().collect();
    if actual != expected {
        anyhow::bail!(
            "get_notes_by_id returned an incomplete or unexpected response: {} missing IDs, {} unexpected IDs ({} rows)",
            expected.difference(&actual).count(),
            actual.difference(&expected).count(),
            returned.len(),
        );
    }
    Ok(())
}

struct Request {
    response_sender: oneshot::Sender<anyhow::Result<()>>,
    closure: BoxFutureFactory,
}

#[async_trait::async_trait]
pub trait SyncListener: Send + Sync {
    fn diagnostic_name(&self) -> &'static str {
        std::any::type_name::<Self>()
    }
    fn on_sync(&self, summary: &SyncSummary);
    async fn on_post_sync(&self, _client: &mut MidenClientLib) -> anyhow::Result<()> {
        Ok(())
    }
}

/// The RESOLVED node URL `MidenClient::new` will actually connect to for the given CLI
/// option — `Endpoint::localhost()` when absent. Subsystems that build their OWN node RPC
/// (the projector's reconciler, the LET cardinality gate, restore's recovery scans) MUST
/// derive their URL from this instead of the raw `Option`; an absent CLI option means the
/// localhost endpoint, not a disabled RPC.
pub fn effective_node_url(node_url: Option<String>) -> String {
    node_url.unwrap_or_else(|| Endpoint::localhost().to_string())
}

/// Shared node-URL resolver used by both the persistent `MidenClient` (background sync,
/// GER injection) and the fresh-client path in `src/claim.rs::publish_claim`. Both code
/// paths must dial the same node — funneling through this single function guarantees the
/// shortcut strings (`"devnet"`, `"testnet"`) resolve identically, not just raw URLs.
///
/// Without this shared helper the two paths drifted: `MidenClient::new` used to resolve
/// `"testnet"` to `https://rpc.testnet.miden.io` while `publish_claim` passed the literal
/// string straight to `Endpoint::try_from`, which either fails or produces a wrong URL.
/// See RD-856 for the diagnosis.
pub fn parse_node_url(node_url: &str) -> anyhow::Result<Endpoint> {
    match node_url {
        "devnet" => Ok(Endpoint::devnet()),
        "testnet" => Ok(Endpoint::testnet()),
        _ => Endpoint::try_from(node_url).map_err(|err| anyhow!(err)),
    }
}

/// Resolves the `NetworkId` for the configured `--miden-node` value, applying
/// the same `None` → localhost default as `MidenClient::new`. Use this so
/// bech32 strings written by the service (notably `bridge_accounts.toml`) use
/// the active node's HRP — e.g. `mtst` on testnet rather than the local
/// network's `mlcl`.
pub fn resolve_network_id(
    node_url: Option<&str>,
) -> anyhow::Result<miden_protocol::address::NetworkId> {
    let endpoint = match node_url {
        Some(url) => parse_node_url(url)?,
        None => Endpoint::localhost(),
    };
    Ok(endpoint.to_network_id())
}

/// Builds an RPC client for the Miden node, optionally authenticating via a bearer token.
///
/// When `api_key` is `Some`, the returned client sends `authorization: Bearer <api_key>` on
/// every outbound gRPC call — required when the node sits behind a rate-limiting gateway.
/// Otherwise this behaves identically to `ClientBuilder::grpc_client()`.
pub fn build_rpc_client(
    endpoint: &Endpoint,
    timeout_ms: u64,
    api_key: Option<&str>,
) -> Arc<dyn NodeRpcClient> {
    let mut client = GrpcClient::new(endpoint, timeout_ms);
    if let Some(key) = api_key {
        client = client.with_bearer_auth(key.to_string());
    }
    let client: Arc<dyn NodeRpcClient> = Arc::new(client);
    // Single chokepoint: every component's node handle comes from here, so
    // pacing at this point covers restore, the synthetic projector, the
    // persistent client and both CLI tools without touching a call site.
    Arc::new(crate::rpc_pacer::PacedRpcClient::new(client))
}

/// Orders one account's transactions by their on-chain execution chain, not by the RPC
/// response order. Multiple same-block updates are linked by
/// `previous.final_state_commitment == next.initial_state_commitment`; an incomplete or
/// ambiguous chain is unsafe for LET index assignment and therefore fails closed.
pub(crate) fn ordered_account_transactions(
    transactions: &[TransactionRecord],
    account_id: miden_protocol::account::AccountId,
) -> anyhow::Result<Vec<(u64, u32, &TransactionRecord)>> {
    let mut by_block: BTreeMap<u64, Vec<&TransactionRecord>> = BTreeMap::new();
    for transaction in transactions {
        if transaction.transaction_header.account_id() == account_id {
            by_block
                .entry(transaction.block_num.as_u64())
                .or_default()
                .push(transaction);
        }
    }

    let mut ordered = Vec::new();
    for (block, transactions) in by_block {
        if transactions.len() == 1 {
            ordered.push((block, 0, transactions[0]));
            continue;
        }

        let final_states: BTreeSet<_> = transactions
            .iter()
            .map(|tx| tx.transaction_header.final_state_commitment())
            .collect();
        let mut by_initial = BTreeMap::new();
        for transaction in &transactions {
            let initial = transaction.transaction_header.initial_state_commitment();
            if by_initial.insert(initial, *transaction).is_some() {
                anyhow::bail!(
                    "transaction order: duplicate initial state for account {account_id} in block {block}"
                );
            }
        }

        let heads: Vec<_> = by_initial
            .keys()
            .filter(|initial| !final_states.contains(initial))
            .copied()
            .collect();
        if heads.len() != 1 {
            anyhow::bail!(
                "transaction order: expected one execution-chain head for account {account_id} \
                 in block {block}, found {}",
                heads.len()
            );
        }

        let mut next = heads[0];
        for order in 0..transactions.len() {
            let Some(transaction) = by_initial.remove(&next) else {
                anyhow::bail!(
                    "transaction order: disconnected execution chain for account {account_id} \
                     in block {block}"
                );
            };
            next = transaction.transaction_header.final_state_commitment();
            ordered.push((block, order as u32, transaction));
        }
    }

    Ok(ordered)
}

pub struct MidenClient {
    keystore: Arc<crate::proxy_keystore::ProxyKeystore>,
    task: std::sync::Mutex<Option<thread::JoinHandle<anyhow::Result<()>>>>,
    sender: mpsc::Sender<Request>,
    done_sender: std::sync::Mutex<Option<oneshot::Sender<()>>>,
    alive: Arc<AtomicBool>,
    /// Opt-in `LocalTransactionProver` used when the remote prover fails and
    /// `--miden-prover-fallback-to-local` is set. `None` when fallback is
    /// disabled (the default — preserves the bali OOM fix) OR when the
    /// proxy is already proving locally (no remote prover configured, so
    /// the active prover IS the local one and a "fallback" is meaningless).
    local_prover_fallback: Option<Arc<dyn TransactionProver + Send + Sync>>,
    /// Cantina MA#23 — gates `on_post_sync` dispatch on the background sync
    /// thread. While `true`, the initial sync + every 5s `sync_interval`
    /// tick still runs `sync_state()` (so the local sqlite stays current),
    /// but no `SyncListener::on_post_sync` calls fire. `restore()` toggles
    /// this for the duration of its phases so the `BridgeOutScanner` /
    /// `ClaimWatcher` cannot interleave with the consumed-note replay loop
    /// (which would double-emit synthetic logs and race the deposit-count
    /// counter). Released in a `Drop` guard so an error mid-restore still
    /// re-enables listeners.
    listener_control: Arc<ListenerControl>,
    #[cfg(test)]
    call_count: Arc<AtomicUsize>,
}

/// Synchronizes pause ownership with completion of a listener pass. A pass
/// overlapping any pause cannot certify readiness after that pause is released.
#[derive(Default)]
struct ListenerControl(std::sync::Mutex<ListenerState>);

#[derive(Default)]
struct ListenerState {
    pauses: usize,
    generation: u64,
    healthy: bool,
}

#[derive(Clone, Copy)]
struct ListenerPass {
    generation: u64,
    dispatch: bool,
}

impl ListenerControl {
    fn begin(&self) -> ListenerPass {
        let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        ListenerPass {
            generation: state.generation,
            dispatch: state.pauses == 0,
        }
    }

    fn finish(&self, pass: ListenerPass, succeeded: bool) {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if state.generation == pass.generation {
            state.healthy = succeeded && pass.dispatch && state.pauses == 0;
        }
    }

    fn invalidate(&self) {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .healthy = false;
    }

    fn healthy(&self) -> bool {
        let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        state.healthy && state.pauses == 0
    }

    fn paused(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .pauses
            != 0
    }

    fn pause(self: &Arc<Self>) -> ListenerPauseGuard {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        state.pauses = state
            .pauses
            .checked_add(1)
            .expect("listener pause counter overflow");
        state.generation = state
            .generation
            .checked_add(1)
            .expect("listener generation overflow");
        state.healthy = false;
        ListenerPauseGuard {
            control: self.clone(),
        }
    }
}

/// Dispatch resumes only after every outstanding pause guard is dropped.
pub struct ListenerPauseGuard {
    control: Arc<ListenerControl>,
}

impl Drop for ListenerPauseGuard {
    fn drop(&mut self) {
        let mut state = self
            .control
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.pauses -= 1;
    }
}

struct ClientThreadHealth {
    alive: Arc<AtomicBool>,
    listeners: Arc<ListenerControl>,
}

impl Drop for ClientThreadHealth {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::Release);
        self.listeners.invalidate();
    }
}

const fn assert_sync<T: Send + Sync>() {}
const _: () = assert_sync::<MidenClient>();

impl MidenClient {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store_dir: Option<PathBuf>,
        node_url: Option<String>,
        api_key: Option<String>,
        prover_url: Option<String>,
        prover_timeout_secs: u64,
        fallback_to_local: bool,
        sync_listeners: Vec<Arc<dyn SyncListener>>,
        debug_mode: bool,
        // `custody`: whether account keys live in a remote signer (default)
        // or on this host's disk. Resolved once at startup; see
        // `crate::remote_signer::CustodyMode`.
        custody: crate::remote_signer::CustodyMode,
    ) -> anyhow::Result<Self> {
        let ownership = ClientOwnership::acquire(&LIVE_CLIENT)?;
        let store_dir = store_dir.unwrap_or(Self::default_store_dir());
        let node_endpoint = node_url
            .map(Self::parse_node_url)
            .unwrap_or(Ok(Endpoint::localhost()))?;
        let keystore = Self::create_keystore(store_dir.clone(), &custody)?;
        let keystore_for_run = keystore.clone();
        let prover_url_for_run = prover_url.clone();

        // Pre-construct the local-prover Arc once at boot so the proof-call
        // hot path can clone it without re-initialising. Only meaningful when
        // a remote prover IS configured AND the operator has opted in via
        // `--miden-prover-fallback-to-local`; otherwise the active prover
        // is already local (no remote configured) or the operator has
        // explicitly chosen "fail rather than fall back to the bali OOM
        // path" (the default).
        let local_prover_fallback: Option<Arc<dyn TransactionProver + Send + Sync>> =
            if fallback_to_local && prover_url.is_some() {
                Some(Arc::new(LocalTransactionProver::default()))
            } else {
                None
            };

        let (sender, receiver) = mpsc::channel::<Request>(1);
        let (done_sender, done_receiver) = oneshot::channel::<()>();
        let alive = Arc::new(AtomicBool::new(false));
        let alive_for_run = alive.clone();
        let listener_control = Arc::new(ListenerControl::default());
        let listener_control_for_run = listener_control.clone();

        let runtime = tokio::runtime::Runtime::new()?;
        let task = thread::spawn(move || -> anyhow::Result<()> {
            let _ownership = ownership;
            let _thread_health = ClientThreadHealth {
                alive: alive_for_run.clone(),
                listeners: listener_control_for_run.clone(),
            };
            let local_set = tokio::task::LocalSet::new();
            let mut receiver = receiver;
            let mut done_receiver = done_receiver;

            loop {
                let result = runtime.block_on(local_set.run_until(Self::run(
                    store_dir.clone(),
                    node_endpoint.clone(),
                    api_key.clone(),
                    prover_url_for_run.clone(),
                    prover_timeout_secs,
                    keystore_for_run.clone(),
                    &mut receiver,
                    &mut done_receiver,
                    &sync_listeners,
                    debug_mode,
                    &alive_for_run,
                    &listener_control_for_run,
                )));

                match result {
                    Ok(()) => {
                        // The ownership guard releases the singleton on exit.
                        alive_for_run.store(false, Ordering::Release);
                        listener_control_for_run.invalidate();
                        return Ok(());
                    }
                    Err(err) => {
                        alive_for_run.store(false, Ordering::Release);
                        listener_control_for_run.invalidate();
                        metrics::counter!("miden_client_restarts_total").increment(1);
                        tracing::error!("MidenClient::run crashed: {err:#}, restarting in 5s...");
                        std::thread::sleep(Duration::from_secs(5));
                    }
                }
            }
        });

        let task = std::sync::Mutex::new(Some(task));
        let done_sender = std::sync::Mutex::new(Some(done_sender));
        Ok(Self {
            keystore,
            task,
            sender,
            done_sender,
            alive,
            local_prover_fallback,
            listener_control,
            #[cfg(test)]
            call_count: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Returns the opt-in `LocalTransactionProver` fallback if the operator
    /// set `--miden-prover-fallback-to-local` AND a remote prover is
    /// configured. `None` when the active prover is already local (no
    /// remote configured) or fallback was not opted into.
    ///
    /// Callers (currently `claim.rs`) should attempt `prove_transaction`
    /// against the configured prover first, then retry against this
    /// `Arc` when the result is a `ClientError::TransactionProvingError`.
    /// See `src/claim.rs::publish_claim_internal` for the canonical use.
    pub fn local_prover_fallback(&self) -> Option<Arc<dyn TransactionProver + Send + Sync>> {
        self.local_prover_fallback.clone()
    }

    /// Cantina MA#23 — suppress `SyncListener::on_post_sync` dispatch for the
    /// lifetime of the returned guard. The background sync thread still
    /// pulls deltas from the Miden node (so the local sqlite stays
    /// current), but no listener side-effects fire. Used by `restore()` so
    /// the live `BridgeOutScanner` / `ClaimWatcher` cannot interleave with
    /// the consumed-note replay loop and double-emit synthetic logs.
    ///
    /// Nested and overlapping guards keep dispatch paused until all are dropped.
    pub fn pause_listeners(&self) -> ListenerPauseGuard {
        self.listener_control.pause()
    }

    /// True while post-sync dispatch is suppressed by any pause owner.
    pub fn listeners_paused(&self) -> bool {
        self.listener_control.paused()
    }

    /// All post-sync listeners completed successfully since the last pause or failure.
    pub fn listeners_healthy(&self) -> bool {
        self.listener_control.healthy()
    }

    /// Returns true if the background thread is connected and syncing.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub fn new_test() -> Self {
        Self::new_test_with_response(Ok(()))
    }

    /// Creates a test stub that returns the given response for every `.with()` call.
    /// Also tracks how many times `.with()` was called.
    #[cfg(test)]
    pub fn new_test_with_response(response: anyhow::Result<()>) -> Self {
        let store_dir = tempfile::tempdir().unwrap().keep();
        let keystore_path = store_dir.join("keystore");
        std::fs::create_dir_all(&keystore_path).unwrap();
        let keystore = crate::proxy_keystore::ProxyKeystore::local(
            FilesystemKeyStore::new(keystore_path).unwrap(),
        );
        let keystore = Arc::new(keystore);
        let (sender, mut receiver) = mpsc::channel::<Request>(1);
        let (done_sender, _done_receiver) = oneshot::channel::<()>();

        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();

        // Convert the response into a reusable error message (if error) for the background thread
        let response_err_msg = match &response {
            Ok(()) => None,
            Err(e) => Some(format!("{e:#}")),
        };

        thread::spawn(move || {
            while let Some(req) = receiver.blocking_recv() {
                call_count_clone.fetch_add(1, Ordering::SeqCst);
                let result = match &response_err_msg {
                    None => Ok(()),
                    Some(msg) => Err(anyhow!(msg.clone())),
                };
                let _ = req.response_sender.send(result);
            }
        });

        Self {
            keystore,
            task: std::sync::Mutex::new(None),
            sender,
            done_sender: std::sync::Mutex::new(Some(done_sender)),
            alive: Arc::new(AtomicBool::new(true)),
            local_prover_fallback: None,
            listener_control: Arc::new(ListenerControl(std::sync::Mutex::new(ListenerState {
                healthy: true,
                ..Default::default()
            }))),
            call_count,
        }
    }

    /// Test stub whose first serialized client request remains blocked until
    /// the returned sender is signalled. Used to prove read-only RPC polling
    /// never queues behind an in-progress Miden writer.
    #[cfg(test)]
    pub fn new_test_blocked() -> (Self, std::sync::mpsc::Sender<()>) {
        let store_dir = tempfile::tempdir().unwrap().keep();
        let keystore_path = store_dir.join("keystore");
        std::fs::create_dir_all(&keystore_path).unwrap();
        let keystore = Arc::new(crate::proxy_keystore::ProxyKeystore::local(
            FilesystemKeyStore::new(keystore_path).unwrap(),
        ));
        let (sender, mut receiver) = mpsc::channel::<Request>(1);
        let (done_sender, _done_receiver) = oneshot::channel::<()>();
        let (release_sender, release_receiver) = std::sync::mpsc::channel::<()>();
        let call_count = Arc::new(AtomicUsize::new(0));
        let call_count_clone = call_count.clone();

        thread::spawn(move || {
            if let Some(req) = receiver.blocking_recv() {
                call_count_clone.fetch_add(1, Ordering::SeqCst);
                let _ = release_receiver.recv();
                let _ = req.response_sender.send(Ok(()));
            }
        });

        (
            Self {
                keystore,
                task: std::sync::Mutex::new(None),
                sender,
                done_sender: std::sync::Mutex::new(Some(done_sender)),
                alive: Arc::new(AtomicBool::new(true)),
                local_prover_fallback: None,
                listener_control: Arc::new(ListenerControl(std::sync::Mutex::new(ListenerState {
                    healthy: true,
                    ..Default::default()
                }))),
                call_count,
            },
            release_sender,
        )
    }

    /// Returns the number of times `.with()` was called on this test stub.
    #[cfg(test)]
    pub fn test_call_count(&self) -> usize {
        self.call_count.load(Ordering::SeqCst)
    }

    /// Returns true if `.with()` was called at least once.
    #[cfg(test)]
    pub fn test_was_called(&self) -> bool {
        self.test_call_count() > 0
    }

    fn default_store_dir() -> PathBuf {
        let current_dir = env::current_dir().unwrap_or(PathBuf::from("."));
        let base_dir = env::home_dir().unwrap_or(current_dir);
        base_dir.join(".miden")
    }

    fn parse_node_url(node_url: String) -> anyhow::Result<Endpoint> {
        parse_node_url(&node_url)
    }

    fn create_keystore(
        store_dir: PathBuf,
        custody: &crate::remote_signer::CustodyMode,
    ) -> anyhow::Result<Arc<crate::proxy_keystore::ProxyKeystore>> {
        let keystore_path = store_dir.join("keystore");
        if !keystore_path.exists() {
            std::fs::create_dir_all(&keystore_path)?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(&keystore_path, perms)?;
        }
        let signer_url = match custody {
            crate::remote_signer::CustodyMode::InsecureLocalKeystore => {
                tracing::warn!(
                    target: crate::COMPONENT,
                    "--insecure-local-keystore: account private keys are stored on this host's \
                     disk. Use --signer-url (KMS/HSM custody) for anything but dev/e2e."
                );
                let local = FilesystemKeyStore::new(keystore_path)?;
                return Ok(Arc::new(crate::proxy_keystore::ProxyKeystore::local(local)));
            }
            crate::remote_signer::CustodyMode::RemoteSigner { base_url, .. } => base_url.as_str(),
        };
        // A configured signer must be reachable AND usable before we accept
        // traffic: attaching it here (blocking the caller's runtime) makes a
        // broken custody setup a startup failure, never a mid-transaction one.
        let client = crate::remote_signer::RemoteSignerClient::new(
            signer_url,
            std::time::Duration::from_secs(
                std::env::var("AGGLAYER_SIGNER_TIMEOUT_SECS")
                    .ok()
                    .and_then(|raw| raw.parse().ok())
                    .unwrap_or(30),
            ),
        )?;
        let keystore = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(
                crate::proxy_keystore::ProxyKeystore::remote(
                    client,
                    match custody {
                        crate::remote_signer::CustodyMode::RemoteSigner {
                            key_bindings, ..
                        } => key_bindings.clone(),
                        crate::remote_signer::CustodyMode::InsecureLocalKeystore => {
                            Default::default()
                        }
                    },
                ),
            )
        })?;
        Ok(Arc::new(keystore))
    }

    pub fn get_keystore(&self) -> Arc<crate::proxy_keystore::ProxyKeystore> {
        self.keystore.clone()
    }

    pub fn join(&self) -> anyhow::Result<()> {
        let mut task_guard = self
            .task
            .lock()
            .expect("MidenClient::join has failed to lock the task mutex");
        let Some(task) = task_guard.take() else {
            return Ok(());
        };
        match task.join() {
            Ok(run_result) => run_result,
            Err(err) => Err(anyhow!("MidenClient::join error: {err:?}")),
        }
    }

    pub fn close(&self) {
        let mut done_sender_guard = self
            .done_sender
            .lock()
            .expect("MidenClient::close has failed to lock the done_sender mutex");
        let Some(done_sender) = done_sender_guard.take() else {
            return;
        };
        _ = done_sender.send(());
    }

    pub fn shutdown(&self) -> anyhow::Result<()> {
        self.close();
        self.join()
    }

    pub(crate) fn unwrap_connection_error(
        client_err: ClientError,
    ) -> anyhow::Result<Box<dyn Error>> {
        match client_err {
            ClientError::RpcError(RpcError::ConnectionError(err)) => Ok(err),
            ClientError::RpcError(RpcError::RequestError {
                error_kind: GrpcError::Unavailable,
                ..
            }) => Ok(Box::new(GrpcError::Unavailable)),
            _ => Err(client_err.into()),
        }
    }

    async fn sync(client: &mut MidenClientLib) -> anyhow::Result<SyncSummary> {
        // Retry on the next background tick. Retrying here monopolizes the
        // sole client owner forever and prevents queued writes from running.
        // One exception: a remote GOAWAY (a proxy draining the connection)
        // never reached the node, so retry once on a fresh connection instead
        // of marking the node dead for a whole listener pass.
        let mut result = sync_state_bounded(client).await;
        if result.as_ref().err().is_some_and(is_remote_goaway) {
            metrics::counter!("miden_sync_goaway_retries_total").increment(1);
            tracing::info!("Miden sync connection drained by remote GOAWAY; retrying once");
            result = sync_state_bounded(client).await;
        }
        if let Err(err) = &result {
            let kind = match err.downcast_ref::<ClientError>() {
                Some(ClientError::RpcError(RpcError::ConnectionError(_)))
                | Some(ClientError::RpcError(RpcError::RequestError {
                    error_kind: GrpcError::Unavailable,
                    ..
                })) => "connection",
                _ => "other",
            };
            metrics::counter!("miden_sync_errors_total", "kind" => kind).increment(1);
            tracing::warn!(error = %format!("{err:#}"), "Miden sync failed; yielding to queued requests before the next tick");
        } else if let Ok(summary) = &result {
            tracing::debug!(target: "miden_agglayer_service::miden_client::sync::debug",
                block_num = summary.block_num.as_u64(), "Miden sync succeeded");
        }
        result
    }

    async fn on_sync(
        result: anyhow::Result<SyncSummary>,
        client: &mut MidenClientLib,
        listeners: &[Arc<dyn SyncListener>],
        paused: bool,
    ) -> anyhow::Result<()> {
        let summary = result?;
        // Cantina MA#23 — sample once per sync tick so the pause/unpause
        // transitions don't interleave with this listener loop. Cheap and
        // race-resilient: a tick that begins while paused completes paused.
        for listener in listeners {
            // `on_sync` is the cheap summary hook — keep firing it so
            // listeners can keep low-frequency tick-counter state in step
            // even while the heavier `on_post_sync` is suppressed.
            let listener_name = listener.diagnostic_name();
            tracing::debug!(target: "writer_diagnostics", listener = listener_name, paused, "sync summary hook started");
            listener.on_sync(&summary);
            tracing::debug!(target: "writer_diagnostics", listener = listener_name, paused, "sync summary hook finished");
            if paused {
                ::metrics::counter!("miden_listener_skipped_paused_total").increment(1);
                continue;
            }
            crate::metrics::meter_writer_stage(
                listener.diagnostic_name(),
                "post_sync",
                listener.on_post_sync(client),
            )
            .await?;
        }
        Ok(())
    }

    async fn on_sync_tracked(
        result: anyhow::Result<SyncSummary>,
        client: &mut MidenClientLib,
        listeners: &[Arc<dyn SyncListener>],
        control: &ListenerControl,
    ) -> anyhow::Result<()> {
        let pass = control.begin();
        let outcome = Self::on_sync(result, client, listeners, !pass.dispatch).await;
        control.finish(pass, outcome.is_ok());
        outcome
    }

    #[allow(clippy::too_many_arguments)]
    async fn run(
        store_dir: PathBuf,
        node_endpoint: Endpoint,
        api_key: Option<String>,
        prover_url: Option<String>,
        prover_timeout_secs: u64,
        keystore: Arc<crate::proxy_keystore::ProxyKeystore>,
        receiver: &mut mpsc::Receiver<Request>,
        done_receiver: &mut oneshot::Receiver<()>,
        sync_listeners: &[Arc<dyn SyncListener>],
        debug_mode: bool,
        alive: &AtomicBool,
        listener_control: &ListenerControl,
    ) -> anyhow::Result<()> {
        // node client — retry build with exponential backoff
        let node_timeout_ms: u64 = 10_000;
        // 0.16: DebugMode / ClientBuilder::in_debug_mode were removed upstream;
        // the --miden-debug flag is kept for CLI compatibility and logged only.
        if debug_mode {
            tracing::info!(
                target: crate::COMPONENT,
                "--miden-debug set (client-side DebugMode removed in 0.16)"
            );
        }

        let tx_prover: Option<Arc<dyn TransactionProver + Send + Sync>> =
            prover_url.as_deref().map(|url| {
                Arc::new(
                    RemoteTransactionProver::new(url)
                        .with_timeout(Duration::from_secs(prover_timeout_secs)),
                ) as _
            });
        if prover_url.is_some() {
            // Deliberately NOT logging the URL itself — operators can audit
            // MIDEN_PROVER_URL from the environment, ops logs must not
            // contain it (the URL may include an auth-bearing path or be
            // routed through an internal-only hostname we do not want
            // captured in long-lived log indices).
            tracing::info!(
                target: crate::COMPONENT,
                prover_url = "configured",
                prover_timeout_secs,
                "MidenClient using remote transaction prover",
            );
        } else {
            tracing::info!(target: crate::COMPONENT, "MidenClient using local transaction prover (default)");
        }

        let mut client;
        let mut backoff = BACKOFF_MIN;
        loop {
            let store_path = store_dir.join("store.sqlite3");
            let conn =
                crate::sqlite_pragmas::open_store_connection(&store_path).with_context(|| {
                    format!("failed to configure sqlite store {}", store_path.display())
                })?;
            scrub_pre_018_rpc_limits(&conn).with_context(|| {
                format!("scrubbing pre-0.18 settings in {}", store_path.display())
            })?;
            drop(conn);
            let mut builder = ClientBuilder::new()
                .rpc(build_rpc_client(
                    &node_endpoint,
                    node_timeout_ms,
                    api_key.as_deref(),
                ))
                .sqlite_store(store_path)
                .authenticator(keystore.clone());
            if let Some(p) = tx_prover.clone() {
                builder = builder.prover(p);
            }
            let build_result = builder.build().await;

            match build_result {
                Ok(c) => {
                    client = c;
                    break;
                }
                Err(err) => {
                    metrics::counter!("miden_client_build_errors_total").increment(1);
                    tracing::error!(
                        "MidenClient build failed: {err:#}, retrying in {backoff:?}..."
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(backoff) => {},
                        _ = &mut *done_receiver => {
                            tracing::debug!("MidenClient::run shutdown during build retry");
                            return Ok(());
                        }
                    }
                    backoff = next_backoff(backoff);
                }
            }
        }

        // initial sync
        tokio::select! {
            result = Self::sync(&mut client) => {
                let synced = result.is_ok();
                if let Err(err) = Self::on_sync_tracked(result, &mut client, sync_listeners, listener_control).await {
                    tracing::error!("MidenClient initial sync listener error: {err:#}");
                }
                alive.store(synced, Ordering::Release);
            },
            _ = &mut *done_receiver => {
                tracing::debug!("MidenClient::run loop done");
                return Ok(());
            }
        }

        let mut sync_interval = tokio::time::interval(Duration::from_secs(5));
        sync_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        sync_interval.tick().await; // initial sync has already run

        loop {
            tokio::select! {
                receiver_result = receiver.recv() => {
                    let Some(request) = receiver_result else { break };
                    let result = (request.closure)(&mut client).await;
                    request.response_sender.send(result).unwrap_or(());
                },
                _ = sync_interval.tick() => {
                    tokio::select! {
                        result = Self::sync(&mut client) => {
                            alive.store(result.is_ok(), Ordering::Release);
                            if let Err(err) = Self::on_sync_tracked(result, &mut client, sync_listeners, listener_control).await {
                                tracing::error!("MidenClient sync listener error: {err:#}");
                            }
                        },
                        _ = &mut *done_receiver => break,
                    }
                    // A slow sync/listener pass must not accumulate immediate
                    // follow-up ticks ahead of the queued writer.
                    sync_interval.reset();
                },
                _ = &mut *done_receiver => break,
            }
        }

        tracing::debug!("MidenClient::run loop done");
        Ok(())
    }

    // https://users.rust-lang.org/t/function-that-takes-an-async-closure/61663/2
    pub async fn with<Fn>(&self, closure: Fn) -> anyhow::Result<()>
    where
        Fn: for<'c> FnOnce(
            &'c mut MidenClientLib,
        ) -> Box<dyn Future<Output = anyhow::Result<()>> + 'c>,
        Fn: Send + 'static,
    {
        self.with_operation(std::any::type_name::<Fn>(), closure)
            .await
    }

    pub(crate) async fn with_operation<Fn>(
        &self,
        operation: &'static str,
        closure: Fn,
    ) -> anyhow::Result<()>
    where
        Fn: for<'c> FnOnce(
            &'c mut MidenClientLib,
        ) -> Box<dyn Future<Output = anyhow::Result<()>> + 'c>,
        Fn: Send + 'static,
    {
        let queued_at = std::time::Instant::now();
        let span = tracing::Span::current();
        let (response_sender, response_receiver) = oneshot::channel::<anyhow::Result<()>>();

        let request = Request {
            response_sender,
            closure: Box::new(move |client| {
                use tracing::Instrument;
                Box::pin(async move {
                    let wait = queued_at.elapsed().as_secs_f64();
                    metrics::histogram!("miden_client_queue_wait_seconds", "operation" => operation)
                        .record(wait);
                    tracing::debug!(target: "writer_diagnostics", operation, queue_wait_secs = wait, "Miden client request started");
                    crate::metrics::meter_writer_stage(operation, "client_request", Box::into_pin(closure(client))).await
                }.instrument(span))
            }),
        };
        if crate::metrics::meter_writer_stage(
            operation,
            "client_enqueue",
            self.sender.send(request),
        )
        .await
        .is_err()
        {
            anyhow::bail!("MidenClient::with: failed to queue a request - receiver is closed");
        }

        let Ok(result) =
            crate::metrics::meter_writer_stage(operation, "client_response", response_receiver)
                .await
        else {
            anyhow::bail!("MidenClient::with: failed to get a response - receiver is closed");
        };
        result
    }
}

/// True iff the error chain contains an HTTP/2 GOAWAY sent by the remote end.
fn is_remote_goaway(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<h2::Error>()
            .is_some_and(|h| h.is_go_away() && h.is_remote())
    })
}

/// Bound a sync attempt while holding the actual client, so a timeout drops
/// its future before the serialized owner serves another request. This never
/// cancels a detached writer or invents a failure after an external submit.
pub(crate) async fn sync_state_bounded(client: &mut MidenClientLib) -> anyhow::Result<SyncSummary> {
    let timeout = Duration::from_secs(
        std::env::var("MIDEN_SYNC_TIMEOUT_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|seconds| *seconds > 0)
            .unwrap_or(120),
    );
    sync_with_deadline(client.sync_state(), timeout).await
}

async fn sync_with_deadline<F>(future: F, timeout: Duration) -> anyhow::Result<SyncSummary>
where
    F: Future<Output = Result<SyncSummary, ClientError>>,
{
    match tokio::time::timeout(
        timeout,
        crate::metrics::meter_writer_stage("client", "sync", future),
    )
    .await
    {
        Ok(result) => result.map_err(Into::into),
        Err(_) => {
            metrics::counter!("miden_sync_timeouts_total").increment(1);
            anyhow::bail!(
                "Miden sync timed out after {}s (MIDEN_SYNC_TIMEOUT_SECS)",
                timeout.as_secs()
            );
        }
    }
}

/// Poll until a transaction is committed on the Miden node.
///
/// Returns `true` if observed within `max_attempts * poll_interval` elapsed time,
/// including sync RPC retries. `false` is an observation timeout, not evidence
/// that submission failed: callers must retain any durable note handoff.
pub async fn wait_for_transaction_commit(
    client: &mut MidenClientLib,
    txn_id: miden_protocol::transaction::TransactionId,
    max_attempts: usize,
    poll_interval: Duration,
) -> anyhow::Result<bool> {
    let budget = poll_interval.saturating_mul(u32::try_from(max_attempts).unwrap_or(u32::MAX));
    match tokio::time::timeout(
        budget,
        crate::metrics::meter_writer_stage(
            "client",
            "commit_wait",
            wait_for_transaction_commit_inner(client, txn_id, max_attempts, poll_interval),
        ),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => {
            metrics::counter!("miden_commit_wait_timeouts_total").increment(1);
            tracing::warn!(%txn_id, timeout_secs = budget.as_secs_f64(), "Miden commit wait timed out, including sync RPC time");
            Ok(false)
        }
    }
}

async fn wait_for_transaction_commit_inner(
    client: &mut MidenClientLib,
    txn_id: miden_protocol::transaction::TransactionId,
    max_attempts: usize,
    poll_interval: Duration,
) -> anyhow::Result<bool> {
    for attempt in 0..max_attempts {
        tracing::debug!(target: "writer_diagnostics", %txn_id, attempt = attempt + 1,
            max_attempts, "commit poll started");
        tokio::time::sleep(poll_interval).await;

        // Retry sync on connection errors (up to 3 retries per poll attempt)
        let mut sync_ok = false;
        for retry in 0..3u32 {
            // FINDING #106: this full `sync_state` is the growth term behind
            // claim latency at depth. Measured indirectly (writer-job duration
            // 57.6s -> 13.5s for the SAME job kind when a restore shrank the
            // client store 71 MB -> 29 MB), but never timed directly — so time
            // it. Operators watching a long-lived deployment need this number:
            // it is what turns a nominally-20s commit wait into 40s+ and, via
            // the serialized claim queue, caps end-to-end delivery throughput.
            let sync_started = std::time::Instant::now();
            let sync_result =
                crate::metrics::meter_writer_stage("commit_wait", "sync", client.sync_state())
                    .await;
            let sync_elapsed = sync_started.elapsed();
            ::metrics::histogram!("miden_sync_state_duration_seconds")
                .record(sync_elapsed.as_secs_f64());
            if sync_elapsed >= std::time::Duration::from_secs(2) {
                tracing::warn!(
                    sync_secs = sync_elapsed.as_secs_f64(),
                    "miden-client sync_state is slow — commit waits and claim \
                     throughput scale with this (client store growth, #106)"
                );
            }
            match sync_result {
                Ok(_) => {
                    sync_ok = true;
                    break;
                }
                Err(client_err) => match MidenClient::unwrap_connection_error(client_err) {
                    Ok(conn_err) => {
                        tracing::warn!(
                            "wait_for_transaction_commit: sync connection error (retry {}/3): {conn_err:?}",
                            retry + 1
                        );
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                    Err(other_err) => return Err(other_err),
                },
            }
        }
        if !sync_ok {
            tracing::error!(
                "wait_for_transaction_commit: sync failed after 3 retries, skipping poll"
            );
            continue;
        }

        // Cantina MA#22 — scope the store scan to the txn we're actually
        // waiting on. Previously this used `TransactionFilter::All`, which
        // forces the underlying sqlite query to return EVERY known
        // transaction (committed, uncommitted, expired, foreign) on every
        // 1s poll. On a hot path (claim publish, faucet ops, GER inject,
        // init) this scales O(transactions_in_store) per poll, per call —
        // wasted CPU, wasted memory, slower commit observation. The
        // `Ids(...)` filter pushes the equality check into the SQL query.
        let txns = client
            .get_transactions(miden_client::store::TransactionFilter::Ids(vec![txn_id]))
            .await?;
        if txns.iter().any(|t| {
            t.id == txn_id
                && matches!(
                    t.status,
                    miden_client::transaction::TransactionStatus::Committed { .. }
                )
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use miden_protocol::{Felt, Word};

    #[test]
    fn goaway_classifier_ignores_other_errors() {
        let unavailable: anyhow::Error = ClientError::RpcError(RpcError::RequestError {
            endpoint: miden_client::rpc::RpcEndpoint::SyncTransactions,
            error_kind: GrpcError::Unavailable,
            endpoint_error: None,
            source: Some(Box::new(h2::Error::from(h2::Reason::NO_ERROR))),
        })
        .into();
        assert!(!is_remote_goaway(&unavailable));
        assert!(!is_remote_goaway(&anyhow::anyhow!("Miden sync timed out")));
    }

    #[test]
    fn complete_note_response_accepts_repeated_note_ids() {
        // Testnet returned all ten requested IDs in a different order, with a
        // second inclusion of the first ID at a different block.
        let requested = (1..=10)
            .map(|id| NoteId::from_raw(Word::new([Felt::new(id).unwrap(); 4])))
            .collect::<Vec<_>>();
        let mut returned = requested.iter().rev().copied().collect::<Vec<_>>();
        returned.push(requested[0]);

        ensure_complete_note_response(&requested, &returned).unwrap();
    }

    #[test]
    fn complete_note_response_rejects_missing_and_unexpected_ids() {
        let [first, second, unexpected] =
            [1, 2, 3].map(|id| NoteId::from_raw(Word::new([Felt::new(id).unwrap(); 4])));
        let requested = [first, second];

        assert!(ensure_complete_note_response(&requested, &[first, first]).is_err());
        assert!(ensure_complete_note_response(&requested, &[first, second, unexpected]).is_err());
    }

    #[test]
    fn an_overlapping_pause_invalidates_the_entire_listener_pass() {
        let control = Arc::new(ListenerControl::default());
        control.finish(control.begin(), true);
        assert!(control.healthy());
        let running = control.begin();
        let pause = control.pause();
        drop(pause);
        control.finish(running, true);
        assert!(
            !control.healthy(),
            "a pre-pause pass cannot certify recovery"
        );

        let pause = control.pause();
        let skipped = control.begin();
        assert!(!skipped.dispatch);
        drop(pause);
        control.finish(skipped, true);
        assert!(!control.healthy(), "a skipped pass cannot certify recovery");
        control.finish(control.begin(), true);
        assert!(control.healthy());
    }

    #[test]
    fn client_thread_unwind_clears_liveness_and_listener_readiness() {
        let alive = Arc::new(AtomicBool::new(true));
        let control = Arc::new(ListenerControl::default());
        control.finish(control.begin(), true);
        let _ = std::panic::catch_unwind({
            let alive = alive.clone();
            let listeners = control.clone();
            move || {
                let _health = ClientThreadHealth { alive, listeners };
                panic!("actor panic after successful sync");
            }
        });
        assert!(!alive.load(Ordering::Acquire));
        assert!(!control.healthy());
    }

    #[test]
    fn singleton_ownership_is_released_after_failed_construction_and_unwind() {
        let live = std::sync::Mutex::new(false);
        let construct = || -> anyhow::Result<()> {
            let _ownership = ClientOwnership::acquire(&live)?;
            assert!(ClientOwnership::acquire(&live).is_err());
            anyhow::bail!("configuration failed before spawning the client");
        };
        assert!(construct().is_err());
        let ownership = ClientOwnership::acquire(&live).unwrap();
        drop(ownership);
        let _ = std::panic::catch_unwind(|| {
            let _ownership = ClientOwnership::acquire(&live).unwrap();
            panic!("background thread unwound");
        });
        assert!(ClientOwnership::acquire(&live).is_ok());
    }

    #[tokio::test]
    async fn listener_failure_and_pause_require_a_complete_successful_pass() {
        use miden_protocol::block::BlockNumber;

        struct FailingListener(AtomicBool);
        #[async_trait::async_trait]
        impl SyncListener for FailingListener {
            fn on_sync(&self, _: &SyncSummary) {}
            async fn on_post_sync(&self, _: &mut MidenClientLib) -> anyhow::Result<()> {
                anyhow::ensure!(!self.0.load(Ordering::Acquire), "listener failed");
                Ok(())
            }
        }
        let mut client = crate::test_helpers::offline_miden_client_lib().await;
        let listener = Arc::new(FailingListener(AtomicBool::new(true)));
        let listeners: Vec<Arc<dyn SyncListener>> = vec![listener.clone()];
        let control = Arc::new(ListenerControl::default());
        control.finish(control.begin(), true);
        let summary = || Ok(SyncSummary::new_empty(BlockNumber::from(1u32)));
        assert!(
            MidenClient::on_sync_tracked(summary(), &mut client, &listeners, &control)
                .await
                .is_err()
        );
        assert!(!control.healthy());
        listener.0.store(false, Ordering::Release);
        let pause = control.pause();
        MidenClient::on_sync_tracked(summary(), &mut client, &listeners, &control)
            .await
            .unwrap();
        assert!(!control.healthy(), "skipped listeners are not recovered");
        drop(pause);
        MidenClient::on_sync_tracked(summary(), &mut client, &listeners, &control)
            .await
            .unwrap();
        assert!(control.healthy());
    }

    #[tokio::test(start_paused = true)]
    async fn issue_210_sync_deadline_drops_work_before_releasing_the_client() {
        let dropped = Arc::new(AtomicBool::new(false));
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let flag = DropFlag(dropped.clone());
        let future = async move {
            let _flag = flag;
            std::future::pending::<Result<SyncSummary, ClientError>>().await
        };
        let started = tokio::time::Instant::now();
        let error = sync_with_deadline(future, Duration::from_secs(120))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("timed out after 120s"));
        assert_eq!(started.elapsed(), Duration::from_secs(120));
        assert!(
            dropped.load(Ordering::SeqCst),
            "timed-out work must not continue detached"
        );
    }

    /// A real RPC deadline used to enter an infinite retry loop while owning
    /// the serialized client. A listener that accepts no HTTP/2 traffic makes
    /// this deterministic without relying on a public node.
    #[tokio::test]
    async fn issue_210_background_sync_returns_after_rpc_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint =
            Endpoint::try_from(format!("http://{}", listener.local_addr().unwrap()).as_str())
                .unwrap();
        let mut client = crate::test_helpers::offline_miden_client_lib().await;
        *client.test_rpc_api() = build_rpc_client(&endpoint, 25, None);
        let result =
            tokio::time::timeout(Duration::from_secs(2), MidenClient::sync(&mut client)).await;
        assert!(
            result
                .expect("a failed attempt must yield, not retry forever")
                .is_err()
        );
        // The caller can immediately use the same client after the failed attempt.
        client.get_sync_height().await.unwrap();
    }

    #[tokio::test]
    async fn issue_210_commit_budget_includes_a_stalled_sync_rpc() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint =
            Endpoint::try_from(format!("http://{}", listener.local_addr().unwrap()).as_str())
                .unwrap();
        let mut client = crate::test_helpers::offline_miden_client_lib().await;
        *client.test_rpc_api() = build_rpc_client(&endpoint, 10_000, None);
        let tx_id = miden_protocol::transaction::TransactionId::new(
            Default::default(),
            Default::default(),
            Default::default(),
            Default::default(),
        );
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_transaction_commit(&mut client, tx_id, 2, Duration::from_millis(25)),
        )
        .await
        .expect("50ms commit budget must include the 10s RPC timeout")
        .unwrap();
        assert!(!result);
        client.get_sync_height().await.unwrap();
    }

    /// The default projector RPC must resolve to the same localhost endpoint as MidenClient.
    #[test]
    fn effective_node_url_defaults_to_localhost() {
        let default = effective_node_url(None);
        assert_eq!(
            default,
            Endpoint::localhost().to_string(),
            "absent --miden-node must resolve to the same localhost the client uses"
        );
        assert!(!default.is_empty(), "the resolved URL is never empty/None");
        // An explicit URL passes through unchanged.
        let explicit = "http://node.example:57291".to_string();
        assert_eq!(effective_node_url(Some(explicit.clone())), explicit);
    }

    #[tokio::test]
    async fn test_miden_client_test_tracks_calls() {
        let client = MidenClient::new_test();
        assert_eq!(client.test_call_count(), 0);
        assert!(!client.test_was_called());

        let res = client.with(|_client| Box::new(async move { Ok(()) })).await;

        assert!(res.is_ok());
        assert_eq!(client.test_call_count(), 1);
        assert!(client.test_was_called());

        // Second call increments
        client
            .with(|_client| Box::new(async move { Ok(()) }))
            .await
            .unwrap();
        assert_eq!(client.test_call_count(), 2);
    }

    #[tokio::test]
    async fn test_miden_client_test_with_error_response() {
        let client = MidenClient::new_test_with_response(Err(anyhow!("simulated failure")));

        let res = client.with(|_client| Box::new(async move { Ok(()) })).await;

        assert!(res.is_err());
        assert!(res.unwrap_err().to_string().contains("simulated failure"));
        assert_eq!(client.test_call_count(), 1);
    }

    /// `--read-only` mode — the submit chokepoint must refuse the mutation
    /// BEFORE any node interaction. Uses the offline `MidenClientLib` (no
    /// node behind it): if the guard failed to fire first, the call would
    /// surface an execution/connection error instead of the read-only
    /// refusal, so asserting on the error text proves ordering.
    #[tokio::test]
    async fn read_only_mode_refuses_submission() {
        use miden_client::transaction::TransactionRequestBuilder;

        // Valid protocol-0.15 (version-1) account id (same as the
        // accounts_config tests).
        let account_id =
            miden_protocol::account::AccountId::from_hex("0xcc0000000000dd010000ee000000ff")
                .unwrap();
        let mut client = crate::test_helpers::offline_miden_client_lib().await;
        let tx_request = TransactionRequestBuilder::new().build().unwrap();

        init_read_only(true);
        let res = submit_new_transaction(&mut client, account_id, tx_request).await;
        // Restore the process-global default before asserting so a failed
        // assert can't leave other tests in read-only mode.
        init_read_only(false);

        let err = res.expect_err("read-only mode must refuse submission");
        assert!(
            err.to_string().contains("read-only mode"),
            "expected the read-only refusal (fired before any node \
             interaction), got: {err:#}"
        );
        assert!(err.to_string().contains(&account_id.to_hex()));
    }

    /// Cantina MA#23 — the listener pause flag flips on while a guard is
    /// held and back off when it drops. Without the guard, the background
    /// sync thread fires `on_post_sync` on every listener including while
    /// `restore()` is iterating consumed notes, producing duplicate
    /// synthetic logs and a race on the deposit-count cursor.
    #[test]
    fn ma23_pause_listeners_guard_toggles_flag_on_drop() {
        let client = MidenClient::new_test();
        assert!(!client.listeners_paused(), "initially not paused");
        {
            let _guard = client.pause_listeners();
            assert!(client.listeners_paused(), "guard pauses listeners");
        }
        assert!(!client.listeners_paused(), "drop releases the pause");
    }

    /// Dropping either overlapping guard must not resume dispatch while another
    /// caller still owns a pause.
    #[test]
    fn ma23_pause_listeners_guards_nest() {
        let client = MidenClient::new_test();
        let outer = client.pause_listeners();
        assert!(client.listeners_paused());
        {
            let inner = client.pause_listeners();
            assert!(client.listeners_paused());
            drop(inner);
            assert!(
                client.listeners_paused(),
                "outer guard must keep dispatch paused"
            );
        }
        drop(outer);
        assert!(!client.listeners_paused());
        assert!(
            !client.listeners_healthy(),
            "a fresh pass is required after a pause"
        );

        let first = client.pause_listeners();
        let second = client.pause_listeners();
        drop(first);
        assert!(
            client.listeners_paused(),
            "drop order must not change ownership"
        );
        drop(second);
        assert!(!client.listeners_paused());
    }

    /// Cantina MA#23 — `pause_listeners()` is callable before the
    /// background sync loop reports `is_alive() == true`. This is the
    /// timing-critical case: the original race is "sync_listeners are
    /// constructed and the background thread is spinning up while
    /// `restore()` runs Phase 0 of its replay." Restore must be able to
    /// install the pause before is_alive flips on.
    #[test]
    fn ma23_pause_listeners_works_before_alive() {
        // `new_test()` returns a stub where alive is already true; the
        // pause flag is independent of alive, which is exactly the
        // invariant the restore call relies on. Pin both observations.
        let client = MidenClient::new_test();
        let _guard = client.pause_listeners();
        assert!(
            client.listeners_paused(),
            "pause works regardless of alive state"
        );
        assert!(client.is_alive(), "test stub is alive");
    }

    /// Cantina MA#23 — the actual dispatch gate, not just the flag. A
    /// listener registered on the sync loop must have `on_post_sync`
    /// SUPPRESSED while `listeners_paused` is set, while the cheap
    /// `on_sync` summary hook keeps firing; after unpausing, the next
    /// tick dispatches `on_post_sync` again.
    ///
    /// This drives [`MidenClient::on_sync`] — the exact function both the
    /// initial-sync and the 5s-interval arms of the run loop call — with a
    /// real (offline) `MidenClientLib` and a counting listener. Driving the
    /// full run loop itself would need a live Miden node (`Self::sync`
    /// retries forever against a dead endpoint), so this is the tightest
    /// seam that exercises the real dispatch decision at the listener loop.
    #[tokio::test]
    async fn ma23_on_post_sync_dispatch_suppressed_while_paused() {
        use miden_protocol::block::BlockNumber;

        #[derive(Default)]
        struct CountingListener {
            on_sync_calls: AtomicUsize,
            on_post_sync_calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl SyncListener for CountingListener {
            fn on_sync(&self, _summary: &SyncSummary) {
                self.on_sync_calls.fetch_add(1, Ordering::SeqCst);
            }
            async fn on_post_sync(&self, _client: &mut MidenClientLib) -> anyhow::Result<()> {
                self.on_post_sync_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let mut client = crate::test_helpers::offline_miden_client_lib().await;
        let listener = Arc::new(CountingListener::default());
        let listeners: Vec<Arc<dyn SyncListener>> = vec![listener.clone()];
        let paused = AtomicUsize::new(1);

        // Tick 1: paused — on_sync fires, on_post_sync is suppressed.
        MidenClient::on_sync(
            Ok(SyncSummary::new_empty(BlockNumber::from(1u32))),
            &mut client,
            &listeners,
            paused.load(Ordering::Acquire) != 0,
        )
        .await
        .unwrap();
        assert_eq!(
            listener.on_sync_calls.load(Ordering::SeqCst),
            1,
            "the cheap on_sync summary hook must keep firing while paused"
        );
        assert_eq!(
            listener.on_post_sync_calls.load(Ordering::SeqCst),
            0,
            "on_post_sync dispatch must be suppressed while listeners are paused"
        );

        // Tick 2: still paused — still suppressed (not a one-shot skip).
        MidenClient::on_sync(
            Ok(SyncSummary::new_empty(BlockNumber::from(2u32))),
            &mut client,
            &listeners,
            paused.load(Ordering::Acquire) != 0,
        )
        .await
        .unwrap();
        assert_eq!(listener.on_post_sync_calls.load(Ordering::SeqCst), 0);

        // Tick 3: unpaused (guard dropped in production) — dispatch resumes.
        paused.store(0, Ordering::Release);
        MidenClient::on_sync(
            Ok(SyncSummary::new_empty(BlockNumber::from(3u32))),
            &mut client,
            &listeners,
            paused.load(Ordering::Acquire) != 0,
        )
        .await
        .unwrap();
        assert_eq!(listener.on_sync_calls.load(Ordering::SeqCst), 3);
        assert_eq!(
            listener.on_post_sync_calls.load(Ordering::SeqCst),
            1,
            "on_post_sync must dispatch again once the pause is released"
        );
    }

    /// Cantina #23 regression lock (invariant b: restore pauses the live
    /// listeners). Complements
    /// [`finding_23_scanner_is_monitor_only`](crate::bridge_out) (invariant a).
    ///
    /// The pre-fix `MidenClient::new` spawned the sync loop with the
    /// `BridgeOutScanner` registered BEFORE `restore()` ran, so `on_post_sync`
    /// fired against the same `NoteFilter::Consumed` set restore was replaying.
    /// The fix gives restore a `pause_listeners()` guard (installed at
    /// `restore.rs:203`) that gates `on_post_sync` dispatch off for the whole
    /// restore window while the cheap sync keeps the local store fresh.
    ///
    /// Unlike `ma23_on_post_sync_dispatch_suppressed_while_paused` (which drives
    /// the gate through a standalone `AtomicBool`), this pins the end-to-end
    /// primitive restore actually uses: the guard returned by
    /// `client.pause_listeners()` toggles the client's own `listeners_paused`
    /// flag, and `MidenClient::on_sync` reads that same flag. While the guard is
    /// held, `on_post_sync` is suppressed; once it drops (restore complete), the
    /// next tick dispatches again. A pre-fix build with no such guard would
    /// dispatch on tick 1, failing the first assertion.
    #[tokio::test]
    async fn finding_23_restore_pauses_listeners() {
        use miden_protocol::block::BlockNumber;

        #[derive(Default)]
        struct CountingListener {
            on_post_sync_calls: AtomicUsize,
        }

        #[async_trait::async_trait]
        impl SyncListener for CountingListener {
            fn on_sync(&self, _summary: &SyncSummary) {}
            async fn on_post_sync(&self, _client: &mut MidenClientLib) -> anyhow::Result<()> {
                self.on_post_sync_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let client = MidenClient::new_test();
        let mut lib = crate::test_helpers::offline_miden_client_lib().await;
        let listener = Arc::new(CountingListener::default());
        let listeners: Vec<Arc<dyn SyncListener>> = vec![listener.clone()];

        // Install the EXACT guard restore installs (restore.rs:203). It toggles
        // the client's own `listeners_paused` flag, which `on_sync` consults.
        let guard = client.pause_listeners();
        assert!(client.listeners_paused(), "restore's guard pauses dispatch");
        MidenClient::on_sync(
            Ok(SyncSummary::new_empty(BlockNumber::from(1u32))),
            &mut lib,
            &listeners,
            client.listeners_paused(),
        )
        .await
        .unwrap();
        assert_eq!(
            listener.on_post_sync_calls.load(Ordering::SeqCst),
            0,
            "while restore holds the pause guard, on_post_sync must NOT dispatch — \
             the live scanner cannot race the restore replay"
        );

        // Restore finished → guard dropped → the next tick dispatches again.
        drop(guard);
        assert!(
            !client.listeners_paused(),
            "dropping the guard resumes dispatch"
        );
        MidenClient::on_sync(
            Ok(SyncSummary::new_empty(BlockNumber::from(2u32))),
            &mut lib,
            &listeners,
            client.listeners_paused(),
        )
        .await
        .unwrap();
        assert_eq!(
            listener.on_post_sync_calls.load(Ordering::SeqCst),
            1,
            "once restore releases the guard, on_post_sync dispatch resumes"
        );
    }

    /// Builds the EXACT error shape the live wedge produced: the kernel's
    /// `validate_active_foreign_account` assertion surfacing as
    /// `ClientError::TransactionExecutorError(TransactionProgramExecutionFailed(
    /// OperationError::FailedAssertion { err_code, err_msg }))`.
    fn kernel_stale_foreign_account_error() -> miden_client::ClientError {
        use miden_processor::operation::OperationError;
        let exec = miden_processor::ExecutionError::OperationError {
            label: miden_assembly::debuginfo::SourceSpan::default(),
            source_file: None,
            err: OperationError::FailedAssertion {
                err_code: stale_foreign_account_err_code(),
                err_msg: Some(STALE_FOREIGN_ACCOUNT_KERNEL_MSG.into()),
            },
        };
        miden_tx::TransactionExecutorError::TransactionProgramExecutionFailed(exec).into()
    }

    /// Regression for the rc.1 GER-insert wedge: the staleness heal originally
    /// detected the kernel assertion by matching the error's rendered DISPLAY,
    /// but `ClientError::TransactionExecutorError`'s Display is just
    /// "transaction execution failed" (thiserror does not chain sources into
    /// Display), so the heal NEVER fired and the writer retried the same stale
    /// bridge record forever (341/341 then 409+ consecutive live failures).
    /// The detector must inspect the TYPED chain and compare the kernel error
    /// CODE.
    #[test]
    fn stale_foreign_account_detector_is_typed_not_display() {
        // The derived kernel error code must equal the code observed on the
        // live wedge (err_code in the r1 evidence log). If the canonical
        // message string ever drifts from the kernel's, this catches it.
        assert_eq!(
            stale_foreign_account_err_code().as_canonical_u64(),
            16249416635580848901,
            "derived ERR_FOREIGN_ACCOUNT_INVALID_COMMITMENT code no longer matches the \
             live-observed kernel err_code — update STALE_FOREIGN_ACCOUNT_KERNEL_MSG to the \
             kernel's current message"
        );

        let e = kernel_stale_foreign_account_error();

        // The pre-fix Display-based match is provably dead on this error type —
        // pinned so the wedge class cannot be reintroduced via a "simpler"
        // string match.
        assert!(
            !format!("{e:#}").contains("foreign account"),
            "ClientError Display unexpectedly renders the nested kernel message"
        );
        assert!(
            is_stale_foreign_account_error(&e),
            "the typed detector must fire on the kernel staleness assertion"
        );

        // A different kernel assertion (different err_code) must NOT classify
        // as the stale-foreign-account case.
        use miden_processor::operation::OperationError;
        let other_exec = miden_processor::ExecutionError::OperationError {
            label: miden_assembly::debuginfo::SourceSpan::default(),
            source_file: None,
            err: OperationError::FailedAssertion {
                err_code: miden_core::mast::error_code_from_msg("some other kernel assertion"),
                err_msg: Some("some other kernel assertion".into()),
            },
        };
        let other: miden_client::ClientError =
            miden_tx::TransactionExecutorError::TransactionProgramExecutionFailed(other_exec)
                .into();
        assert!(!is_stale_foreign_account_error(&other));

        // Non-execution executor failures must not classify either.
        let unrelated: miden_client::ClientError =
            miden_tx::TransactionExecutorError::AccountUpdateCommitment(
                "note script with root 0xabc not found",
            )
            .into();
        assert!(!is_stale_foreign_account_error(&unrelated));
    }
}

/// Removes the client's persisted `rpc_limits` setting when it carries the
/// pre-0.18 encoding.
///
/// miden-client 0.18 added `vault_assets_limit` to `RpcLimits` (five `u32`s,
/// 20 bytes). A store written by a 0.17 client holds the four-field form (16
/// bytes); the 0.18+ client cannot deserialize it and fails its first sync,
/// so an in-place image upgrade of a live outpost would never come up
/// (upstream notes this as "a store from an earlier version does not load").
/// The setting is a cache of the node's limits: dropping the stale row makes
/// the client refetch it on the first sync, and nothing else in the schema
/// changed between 0.17.5 and 0.19.0 (same migration set, `user_version` 2).
/// A fresh store has no `settings` table yet; that is not an error.
fn scrub_pre_018_rpc_limits(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    const PRE_018_RPC_LIMITS_LEN: i64 = 16;
    match conn.execute(
        "DELETE FROM settings WHERE scope = 0 AND name = 'rpc_limits' AND length(value) = ?1",
        [PRE_018_RPC_LIMITS_LEN],
    ) {
        Ok(0) => Ok(()),
        Ok(removed) => {
            tracing::warn!(
                target: crate::COMPONENT,
                removed,
                "removed the client's pre-0.18 rpc_limits setting (16-byte encoding); \
                 the 0.19 client refetches the node's limits on its first sync"
            );
            Ok(())
        }
        Err(rusqlite::Error::SqliteFailure(_, Some(msg))) if msg.contains("no such table") => {
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod pre_018_scrub_tests {
    use super::scrub_pre_018_rpc_limits;

    fn store_with_rpc_limits(value: &[u8]) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE settings (scope INTEGER NOT NULL, name TEXT NOT NULL, value BLOB NOT NULL, \
             PRIMARY KEY (scope, name));",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO settings (scope, name, value) VALUES (0, 'rpc_limits', ?1)",
            [value],
        )
        .unwrap();
        conn
    }

    fn rpc_limits_rows(conn: &rusqlite::Connection) -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM settings WHERE scope = 0 AND name = 'rpc_limits'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn drops_the_four_field_pre_018_encoding() {
        let conn = store_with_rpc_limits(&[0u8; 16]);
        scrub_pre_018_rpc_limits(&conn).unwrap();
        assert_eq!(rpc_limits_rows(&conn), 0);
    }

    #[test]
    fn keeps_the_five_field_encoding() {
        let conn = store_with_rpc_limits(&[0u8; 20]);
        scrub_pre_018_rpc_limits(&conn).unwrap();
        assert_eq!(rpc_limits_rows(&conn), 1);
    }

    #[test]
    fn tolerates_a_store_without_settings_table() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        scrub_pre_018_rpc_limits(&conn).unwrap();
    }
}
