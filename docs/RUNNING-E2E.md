# Running the E2E stack locally

The local stack is defined by `docker-compose.e2e.yml` and driven by the
`e2e-*` Make targets. It contains:

- Anvil with replayed CDK contract-deployment transactions;
- Miden validator, sequencer (`miden-node`), network-transaction builder, and
  remote transaction prover;
- the `miden-agglayer` service under test and its Postgres store;
- bridge-service and its Postgres store;
- AggLayer, AggKit, and the standalone `bridge-autoclaim` process.

Kurtosis is used only to generate the gitignored L1 fixtures. It is not part of
the running Compose stack.

## Important: startup is destructive

`make e2e-up`, `make test-e2e`, and most standalone `make e2e-*` targets call
`e2e-clean-data`. That target deletes `.miden-agglayer-data/`,
`.b2agg-store/`, and the `miden-agglayer_node_data` Docker volume before
starting a new chain. Run scripts directly against an existing stack when its
state must be retained.

## Prerequisites

The normal host needs Docker with Compose, Foundry (`cast`), Bash, `jq`, Python
3, Node.js, and Rust 1.100.1 or newer. Fixture generation also needs Kurtosis.

On macOS, the recovery scripts and log assertions require GNU utilities and
`flock`. Use the C locale for shell parsing and UTC so Docker log queries match
the scripts' timestamps. Set these up in the shell used to run the tests:

```bash
brew install bash coreutils findutils gnu-sed flock
export PATH="$(brew --prefix)/bin:$(brew --prefix coreutils)/libexec/gnubin:$(brew --prefix findutils)/libexec/gnubin:$(brew --prefix gnu-sed)/libexec/gnubin:$PATH"
export TZ=UTC LC_ALL=C
```

Compose expects five locally built Miden images and one patched bridge-service
image:

| Image | Source used by repository scripts |
|---|---|
| `miden-genesis` | `https://github.com/0xMiden/node.git` at `v0.18.4` |
| `miden-validator` | same checkout and ref |
| `miden-node` | same checkout and ref |
| `miden-ntx-builder` | same checkout and ref |
| `miden-remote-prover` | same checkout and ref |
| `zkevm-bridge-service:v0.6.4-RC4-pendingbridges` | `0xPolygon/zkevm-bridge-service` at `v0.6.4-RC4` + `fixtures/patches/zkevm-bridge-service/*.patch` |

`run-all.sh` is the repository's supported bootstrap for a bare Ubuntu host. It
installs/checks tools, clones companion repositories next to this checkout,
builds missing images from the unmodified upstream node checkout, and
generates missing fixtures:

```bash
./run-all.sh
```

It also runs static checks and a bridge round trip. Use `SKIP_STATIC=1` when
only provisioning and the E2E run are wanted, or `SKIP_PROVISION=1` when all
images and fixtures already exist. Read the environment controls at the top of
`run-all.sh` before using it on a managed host.

### Manual image build

If provisioning manually, clone the node as `../miden-node-src`, check out the
ref printed by `make miden-node-image-coords`, and build the image names that
Compose consumes:

```bash
cd ../miden-node-src
for spec in \
  "miden-genesis 1" \
  "miden-validator 50101" \
  "miden-node 57291" \
  "miden-ntx-builder 50301" \
  "miden-remote-prover 50051"
do
  set -- $spec
  docker build --build-arg BIN="$1" --build-arg PORT="$2" -t "$1" .
done

# REPO = this repository's checkout (the patches live in it)
git clone --branch v0.6.4-RC4 https://github.com/0xPolygon/zkevm-bridge-service.git ../zkevm-bridge-service-v0.6.4-RC4
cd ../zkevm-bridge-service-v0.6.4-RC4
git am "$REPO"/fixtures/patches/zkevm-bridge-service/*.patch
docker build \
  -t zkevm-bridge-service:v0.6.4-RC4-pendingbridges \
  -f Dockerfile .
```

The node source is built as-is. The ntx-builder's remote-prover timeout
(10 seconds by default, too short for a slow B2AGG proof) is raised to 180
seconds at runtime with the `--tx-prover.timeout=180s` flag in
`docker-compose.e2e.yml`, available since node `v0.16.0-rc.4`; older node
refs needed a source patch instead and are refused by `run-all.sh`.

## Generate fixtures

The generator defaults to
`../aggkit-proxy/kurtosis/miden-cdk`. That package's `params.yaml` must select
the L1-snapshot-only mode (`miden.deploy_miden_services: false`), and its local
Kurtosis package replacement requires a sibling `../kurtosis-cdk` checkout.

```bash
kurtosis engine start
KURTOSIS_CDK_DIR=../aggkit-proxy/kurtosis/miden-cdk \
  ./scripts/setup-fixtures.sh
./scripts/ensure-e2e-secrets.sh
./scripts/ensure-sponsor-key.sh
```

The scripts generate the gitignored files consumed by Compose, including:

- `fixtures/combined.json`;
- `fixtures/l1-raw-txs.txt` and `fixtures/l1-transactions.json`;
- `fixtures/*.keystore`;
- `fixtures/.env`.

The tracked TOML files in `fixtures/` are templates/current defaults; the
fixture generator rewrites the deployment-specific values. Do not commit the
generated keystores or `.env`.

## Start and inspect the stack

```bash
make e2e-up
docker compose -f docker-compose.e2e.yml --env-file fixtures/.env ps
```

Host endpoints are loopback-only:

| Service | Endpoint |
|---|---|
| Anvil L1 | `http://127.0.0.1:8545` |
| miden-agglayer JSON-RPC | `http://127.0.0.1:8546` |
| Miden sequencer gRPC | `http://127.0.0.1:57291` |
| bridge-service HTTP | `http://127.0.0.1:18080` |
| bridge-service gRPC | `127.0.0.1:19090` |
| bridge-service Postgres | `127.0.0.1:5433` |
| miden-agglayer Postgres | `127.0.0.1:5434` |
| AggLayer gRPC/read RPC | `127.0.0.1:4443` / `127.0.0.1:4444` |
| AggKit exposed port | `127.0.0.1:5576` |

Use service names instead of generated container names:

```bash
docker compose -f docker-compose.e2e.yml --env-file fixtures/.env \
  logs -f miden-agglayer

curl -fsS http://127.0.0.1:8546/health
curl -fsS http://127.0.0.1:8546/metrics
```

## Run tests

The main targets are:

```bash
make test-e2e          # fresh base stack, full script suite, teardown
make e2e-test          # full script suite against an already-running stack
make e2e-l1-to-l2      # fresh stack, deposit/GER/CLAIM/MINT flow
make e2e-l2-to-l1      # fresh stack, funds wallet, B2AGG/certificate/L1 claim flow
make e2e-restore       # fresh stack, restore regression
make e2e-rd940         # fresh writer-configured stack, six writer scenarios
make e2e-security      # fresh stack, security scenarios
make e2e-l2l2-up       # fresh base stack plus second-rollup overlay
make e2e-l2l2          # L2-to-L2 group; overlay must already be running
make help              # current complete target list
```

`scripts/e2e-test.sh` also accepts a named group, such as `l1-to-l2`,
`l2-to-l1`, `tip-consistency`, `security`, or `l2l2`. Its `case` statement is
the authoritative list.

For an isolated regression matrix in which every suite gets a fresh stack:

```bash
./run-regression.sh
```

Results are written under the gitignored `out/` directory.

To run one script without resetting the chain:

```bash
./scripts/e2e-rpc-tip-consistency.sh
./scripts/e2e-l1-to-l2.sh
./scripts/e2e-l2-to-l1.sh
```

Scripts make assumptions about prior funding and test order; read the header of
the selected script first.

### Fee top-ups

Run the funding regressions with `cargo test --locked --lib fee_funding`.
After starting a fresh local stack, check the running wallet monitor with:

```bash
cargo test --locked --lib fee_funding::note_tests::live_wallet_top_ups \
  -- --ignored --exact --nocapture
```

This uses an isolated client store and the local genesis funding account to
send P2IDs and custom fee notes to both infrastructure wallets. It succeeds
when both P2IDs are consumed and all custom notes remain committed. Run it
before other E2E scripts that spend from the genesis funding account, then
run `make e2e-test` for the full bridge flow on the same chain.

## Manual wallet work

Never point `bridge-out-tool` at the proxy's live store. Create an isolated
wallet store, fund that wallet through the normal L1-to-L2 path, and reuse the
same isolated store for bridge-out:

```bash
docker compose -f docker-compose.e2e.yml --env-file fixtures/.env \
  exec miden-agglayer bridge-out-tool \
  --store-dir /tmp/manual-wallet \
  --node-url http://miden-node:57291 \
  --create-wallet
```

The tool prints the wallet ID. Read `bridge_accounts.toml` through
`docker compose exec miden-agglayer` to obtain the bridge/faucet IDs, then use
`bridge-out-tool --help` for the current bridge-out arguments. The automated
and less error-prone reference is `scripts/lib-isolated-wallet.sh` plus
`scripts/e2e-l2-to-l1.sh`.

## Stop the stack

```bash
make e2e-down
```

This removes Compose volumes. Use a plain Compose `stop` only when retaining
the local chain for later inspection.

## Troubleshooting

- If `e2e-clean-data` reports that `node_data` is in use, stop the old stack
  before retrying. The target intentionally refuses to start a nominally fresh
  chain on stale node state.
- If `bridge-autoclaim` exits because the sponsor key is missing, run
  `./scripts/ensure-sponsor-key.sh` and recreate that service.
- If a certificate proposer is rejected, confirm that
  `fixtures/sequencer.keystore` exists and that AggKit mounts it as configured
  in `docker-compose.e2e.yml`.
- If Miden and the proxy disagree on script roots or genesis, confirm every
  local node image was built from the URL/ref printed by
  `make miden-node-image-coords`, then recreate the fresh stack.
- If the proxy fails with a cross-device sqlite rename error, retain the bind
  mount and `TMPDIR=/var/lib/miden-agglayer-service/tmp` arrangement from the
  checked-in Compose file.

## Full battery (`make e2e-battery`)

`make e2e-battery ITERATIONS=4` runs the whole e2e surface repeatedly, so
intermittent failures separate themselves from real ones. Everything lands under
`e2e-results/<tag>-<UTC timestamp>/` (git-ignored).

### Iteration order

Each iteration starts from a clean stack (`make e2e-down` + `make
e2e-clean-data`) and then runs:

1. **`make test-e2e`** — the full suite, self-contained (brings the stack up,
   tests, tears it down).
2. **Every scenario target.** Targets that provision their own stack (they chain
   to `e2e-up` → `e2e-clean-data`) each get a `make e2e-down` first — mandatory,
   because `e2e-clean-data` hard-stops while a stack still mounts `node_data`.
   Targets that require a stack **already up** run against a live one instead:
   `e2e-claim-provenance` straight after `e2e-l1-to-l2`, and `e2e-l2l2` after
   `e2e-l2l2-up`.
3. **`scripts/e2e-full-db-loss-recovery.sh`** on a dedicated fixture
   (`make e2e-l2-to-l1`), so the drill always has real round-trip state rather
   than whatever the previous target happened to leave behind.
4. **Load**: `N=30 scripts/e2e-bridge-loadtest-isolated.sh`, then
   `scripts/verify-event-completeness.sh`.
5. **Chaos**: `N=30 CHAOS_DURATION=300 GARBO_DURATION=300
   scripts/e2e-chaos-soak.sh`, then the **full-DB-loss drill again** on the
   post-chaos state — recovery from a messy history is the point.

### Result semantics

`results.tsv` is the raw record (one row per target execution) and
`scripts/e2e-battery-matrix.py` regenerates `MATRIX.md` after **every** target,
so the matrix is current mid-run.

| Mark | Meaning |
|---|---|
| `PASS` | target succeeded |
| `**FAIL**` | target failed; the log path is in `results.tsv` |
| `**FLAKY**` | failed, then passed on a later execution **with no code change** — never recorded as a plain PASS |
| `(re-run)` | the target was executed again in that iteration, after a fix or a retry |

A failing target does not stop the battery: the run continues so ~30h of work
still makes progress, and the failure is diagnosed and re-run out of band.

### Snapshotting state

Any scenario that fingerprints or **counts** proxy state must first source
`scripts/lib-quiesce.sh` and call `quiesce_projection`, then bound its
comparison to `projected_height()`. GER injection runs on the aggoracle's own
timer, so a snapshot taken while the pipeline is advancing compares a moving
system — that produced a spurious "#88 GER history was lost or duplicated" on a
perfectly faithful restore. Wall-clock sleeps only narrow that window.

"Quiesced" means **no pending work**, not "the numbers stopped moving". All four
of these must hold on N consecutive samples, and the call fails closed — an
unscrapable `/metrics`, an unreadable store or a missing `cast` blocks rather
than counting as drained:

| | Condition |
|---|---|
| (a) | `agglayer_writer_queue_depth == 0` **and** `agglayer_writer_nonterminal_jobs == 0` |
| (b) | zero pending receipts, zero `prepared` note handoffs, zero parked future-nonce txns |
| (c) | L1's `getLastGlobalExitRoot()` is already in `ger_entries` with `is_injected=true` |
| (d) | the synthetic **log count** — not block height — unchanged across the samples |

Use `agglayer_writer_nonterminal_jobs` (Queued + Submitting), never
`agglayer_writer_inflight_jobs`: the latter counts terminal entries until the
TTL sweeper evicts them, up to `tx_ttl + sweeper interval` (5m30s by default)
after the work finished, so it is not a drain signal.

`scripts/test-quiesce-predicate.sh` (wired into `make test-scripts`) drives the
predicate on stubs with no docker, failing each condition in isolation.

**Block spaces do not mix.** `SNAP_BLOCK` is the projector cursor, a Miden
synthetic block height. `synthetic_logs.block_number` is in that space;
`ger_entries.block_number` is an **L1** block height. Bounding `ger_entries` with
the Miden-space predicate silently shrank the injected-GER set to a near-empty
subset and made its digest assertion unfailable — see `wb_ger()` in
`scripts/e2e-full-db-loss-recovery.sh`, which bounds a GER by its own
UpdateHashChain log instead.
