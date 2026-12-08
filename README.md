# miden-agglayer

`miden-agglayer` connects Polygon AggLayer tooling to a Miden rollup. It exposes
an EVM-shaped JSON-RPC service, translates supported bridge transactions into
Miden notes, and projects consumed Miden notes into an immutable synthetic EVM
history for AggKit and bridge-service.

See [the architecture guide](docs/ARCHITECTURE.md) for the component and flow
diagrams. All repository diagrams are text-based, GitHub-compatible Mermaid.

## What runs

The repository builds these binaries:

| Binary | Purpose |
|---|---|
| `miden-agglayer-service` | JSON-RPC proxy, Miden client, writer, projector, reconciler, monitors, and optional L1 InfoTree indexer |
| `bridge-out-tool` | Creates an isolated Miden wallet or submits a B2AGG bridge-out note |
| `bridge-autoclaim` | Watches this rollup's synthetic `BridgeEvent` logs and sponsors the corresponding L1 `claimAsset` calls |
| `check-burn-root` | Prints/checks the BURN script root used for protocol compatibility diagnostics |

The service supports the EVM-shaped methods used by AggKit and bridge-service,
including `eth_sendRawTransaction`, transaction/receipt lookups, block lookups,
`eth_getLogs`, `eth_call`, `eth_estimateGas`, `eth_syncing`, `eth_chainId`,
`net_version`, and the `zkevm_*` GER methods. The supported method list in
[`src/service.rs`](src/service.rs) is authoritative.

## Runtime model and constraints

- The `SyntheticProjector` is the only live/steady-state producer of synthetic
  logs and the only live owner of the synthetic tip. One-shot `--restore`
  reconstructs those events while the normal service is offline, then exits.
- Run exactly **one service replica per Miden store and synthetic Postgres
  store**. Multiple projectors are not supported.
- The Miden sqlite store, its keystore, and `bridge_accounts.toml` are one
  persistent unit. Do not share that directory between live processes.
- When `DATABASE_URL` is set, the service applies the SQL files embedded from
  `migrations/` at startup under a Postgres advisory lock. Do not add a separate
  migration container.
- The production write path is a bounded single writer. Accepted signed
  envelopes, nonce reservations, and exact note handoffs are persisted in the
  store. Valid future-nonce envelopes are parked in a persisted but
  intentionally ephemeral txpool until promotion or reconciliation; ordinary
  rows still resident at their block TTL may be evicted, while rows stamped
  during accepted full-loss recovery are TTL-exempt. If a submission remains
  pending after a restart, rebroadcast the
  **same signed transaction**; do not construct a replacement with the same
  nonce.

Operational deployment, recovery, and alert guidance lives in
[`docs/operations/`](docs/operations/README.md).

## Prerequisites

- Rust 1.100.1 or newer (matches `rust-version` in Cargo.toml — raised by protocol 0.19.0 / client 0.19.0 / node v0.18.4; the release container builds with the same pinned toolchain)
- Docker with Compose for the integration stack
- Foundry (`cast`) for integration scripts
- `jq`, Python 3, and Bash for the scripts

The one-time fixture generator additionally needs Kurtosis and a compatible CDK
checkout. See [Running the E2E stack](docs/RUNNING-E2E.md).

## Build and inspect the CLI

```bash
make build
./target/debug/miden-agglayer-service --help
./target/debug/bridge-out-tool --help
./target/debug/bridge-autoclaim --help
```

`--help` is the authoritative flag/default reference. Important service
settings include:

| Setting | Environment variable | Purpose |
|---|---|---|
| `--bind`, `--port` | `BIND_ADDR`, none | HTTP listen address and port; defaults are `0.0.0.0:8546` |
| `--miden-node` | none | Miden gRPC URL, or `devnet`/`testnet`; defaults to local port `57291` |
| `--miden-store-dir` | none | Persistent miden-client sqlite, keystore, and account config directory |
| `--database-url` | `DATABASE_URL` | Selects the durable Postgres store. A serving start without it is refused unless `ALLOW_EPHEMERAL_STORE=1` explicitly accepts dev/test data loss |
| `--chain-id` | `CHAIN_ID` | Value returned by `eth_chainId` |
| `--network-id` | `NETWORK_ID` | AggLayer rollup network ID stored in the bridge account |
| `--bridge-address` | `BRIDGE_ADDRESS` | Address stamped on synthetic bridge logs |
| `--l1-rpc-url` | `L1_RPC_URL` | L1 reads, metadata recovery, and GER decomposition |
| `--ger-l1-address` | `GER_L1_ADDRESS` | L1 GER contract used by the InfoTree indexer |
| `--l1-indexer-from-block` | `L1_INDEXER_FROM_BLOCK` | Required on a fresh database under strict H6; start at or before rollup deployment |
| `--l1-evidence-tag` | `L1_EVIDENCE_TAG` | L1 evidence frontier; hardening requires `safe` or `finalized` |
| `--miden-prover-url` | `MIDEN_PROVER_URL` | Remote Miden transaction prover |
| `--signer-url` | `AGGLAYER_SIGNER_URL` | Web3Signer-compatible custody endpoint; hardening accepts only loopback HTTP |
| `--signer-key` | `AGGLAYER_SIGNER_KEYS` | Required distinct `service` and `ger-manager` public-key bindings |
| `--admin-api-key` | `ADMIN_API_KEY` | Bearer token for `admin_*`; without it all admin calls are disabled |
| `--allowed-signers` | `ALLOWED_SIGNERS` | Comma-separated EVM submitter allow-list; without it all signed submissions are rejected |
| `--require-hardening` | `REQUIRE_HARDENING` | Also requires remote-only loopback custody, admin auth, signer allow-list, non-wildcard CORS, reachable remote prover, and complete strict-H6 L1 evidence configuration |
| `--read-only` | `AGGLAYER_READ_ONLY` | Allows reads/reindexing while refusing every Miden transaction submission |

The writer queue is configured with `AGGLAYER_WRITER_QUEUE_DEPTH` (default
`64`) and `AGGLAYER_WRITER_TX_TTL` in seconds (default `300`). Queue-wait TTL
can fail work only before dispatch when no durable handoff exists; the same TTL
also controls eviction of old terminal entries from the in-memory status map.
It never expires queued/submitting work from the maintenance sweeper or turns
an ambiguous post-handoff submission into a failure.

The future-nonce parking queue is separate from the writer channel. Production
persists it in Postgres so a process restart does not silently erase accepted
rows, but it is intentionally an ephemeral txpool rather than a delivery
guarantee: it is bounded at 256 entries per signer and 4096 globally, and any
non-recovery row still resident after 3600 projected Miden blocks may be
evicted. The persistence requirement is why the serving process refuses the
in-memory store by default. Senders must retain and rebroadcast signed
envelopes whose hashes stop resolving.

### Store-directory containment

Absolute `--miden-store-dir` paths are supported. `..` traversal is rejected.
For deployments that template this path, set `MIDEN_STORE_BASE` to a trusted
root; the resolved store directory must remain inside that root, including
after symlink resolution.

## Start a development service

The first start initializes Miden accounts automatically when
`bridge_accounts.toml` is absent. `--init` forces initialization and exits, so
do not pass it to an existing deployment unless creating new account identities
is intentional.

```bash
ALLOW_EPHEMERAL_STORE=1 ./target/debug/miden-agglayer-service \
  --miden-node http://127.0.0.1:57291 \
  --miden-store-dir ./.miden-dev \
  --insecure-local-keystore \
  --bind 127.0.0.1 \
  --port 8546
```

This explicitly accepts local-key and in-memory-store data loss for development.
Because the signer allow-list is fail-closed, `eth_sendRawTransaction` is
rejected until `--allowed-signers` is configured.
`--insecure-allow-any-signer` exists only for a loopback/private development
boundary and is incompatible with `--require-hardening`.

A production-shaped invocation should use Postgres, a persistent store,
explicit signer/admin policy, L1 GER settings, and a remote prover:

```bash
DATABASE_URL="$DATABASE_URL" \
ADMIN_API_KEY="$ADMIN_API_KEY" \
ALLOWED_SIGNERS="$ALLOWED_SIGNERS" \
MIDEN_PROVER_URL="$MIDEN_PROVER_URL" \
AGGLAYER_SIGNER_URL="http://127.0.0.1:9000" \
AGGLAYER_SIGNER_KEYS="$AGGLAYER_SIGNER_KEYS" \
L1_EVIDENCE_TAG="finalized" \
L1_INDEXER_FROM_BLOCK="$ROLLUP_DEPLOYMENT_BLOCK" \
miden-agglayer-service \
  --miden-node "$MIDEN_NODE_URL" \
  --miden-store-dir /var/lib/miden-agglayer-service \
  --chain-id "$CHAIN_ID" \
  --network-id "$NETWORK_ID" \
  --bridge-address "$BRIDGE_ADDRESS" \
  --l1-rpc-url "$L1_RPC_URL" \
  --ger-l1-address "$GER_L1_ADDRESS" \
  --bind 127.0.0.1 \
  --require-hardening
```

Supply secrets through the deployment secret mechanism, not literal shell
history. The example is a first boot on a fresh database; an existing database
with a non-zero, policy-matched L1 evidence cursor does not need
`L1_INDEXER_FROM_BLOCK`. Treat it as a one-boot initial-backfill override and
remove it after catch-up succeeds; it outranks the stored cursor and otherwise
rewinds the scan on every restart. The signer must share the proxy's network
namespace (or sit behind a loopback relay), bind its signing listener only to
loopback, and not publish that listener through a host port, Service, or
Ingress. The binary must include the `postgres` feature. See the
[provisioning guide](docs/operations/provisioning.md) before initializing
accounts. If a reverse proxy or sidecar is the network boundary, adapt `--bind`
to that topology while keeping port `8546` private.

## Health and metrics

The same listener serves:

- `POST /` — JSON-RPC
- `GET /health` — readiness gate (`200` only when the Miden client is alive **and** no historical claim still awaits calldata repair). `503` on node connection loss (`status: degraded`) **or** while the claim-calldata repair backlog is non-zero (`status: recovering`, retained-PostgreSQL + reset-Miden-store recovery); both surface `claims_awaiting_calldata`. See `docs/operations/runbook.md`.
- `GET /metrics` — Prometheus exposition

All routes share the configured per-IP rate limit and 4 MiB + 64 KiB request-body
limit (2 MiB metadata, hex encoding, and claim proof/envelope headroom). The default rate is 500 requests/second with a burst of 500.

## L2 to L1 auto-claimer

`bridge-autoclaim` discovers exits from this proxy's `BridgeEvent` logs, checks
the rollup-qualified L1 `isClaimed` state, obtains a proof from bridge-service,
simulates `claimAsset`, and submits it with a sponsor key. Its sqlite cursor is
only a scan checkpoint; L1 `isClaimed` is the idempotency authority.

```bash
SPONSOR_PRIVATE_KEY="$SPONSOR_PRIVATE_KEY" bridge-autoclaim \
  --l2-rpc-url http://127.0.0.1:8546 \
  --l1-rpc-url "$L1_RPC_URL" \
  --l1-bridge-address "$L1_BRIDGE_ADDRESS" \
  --l2-bridge-address "$L2_BRIDGE_ADDRESS" \
  --bridge-service-url "$BRIDGE_SERVICE_URL" \
  --network-id "$NETWORK_ID" \
  --cursor-db /var/lib/bridge-autoclaim/cursor.sqlite
```

The private key is read from the environment variable named by
`--sponsor-key-env` (default `SPONSOR_PRIVATE_KEY`); there is deliberately no
private-key flag.

## Tests and development

```bash
make test-unit       # library unit tests
make test-scripts    # shell syntax and release-acceptance guards
make test-postgres   # PgStore tests; requires DATABASE_URL
make test-e2e        # fresh full stack, E2E suite, teardown
make e2e-up          # fresh stack left running
make e2e-test        # run the main E2E script against that stack
make e2e-large-metadata # fresh stack: huge metadata round trip and recovery
make e2e-down
make help            # every current target
```

`make e2e-up` deliberately removes local Miden/wallet state and the Docker node
volume before startup. Do not use it as a generic restart command when local
test state must be retained.

See [Running the E2E stack](docs/RUNNING-E2E.md) for required local images and
fixture generation.

The full E2E suite includes a real ERC-20 deposit with 350,208 bytes of
nonzero metadata. It checks exact mint/return balances, byte-for-byte event
metadata, live recovery of a cleared preimage, and missing-row recovery after
resetting the proxy client store. To run only this case against an existing
disposable stack, use `./scripts/e2e-large-metadata.sh`; it restarts the proxy
and changes only its test token's registry row.

## Recovery and upgrades

- [Operations runbook](docs/operations/runbook.md)
- [Diagnostics](docs/operations/diagnostics.md)
- [Monitoring](docs/operations/monitoring.md)
- [In-place upgrade guide](docs/UPGRADE.md)

`--unlock-miden-accounts`, `--reset-miden-store`, `--resweep-from-genesis`, and
`--restore` have different blast radii. Read the runbook before using them.
Never delete the keystore or `bridge_accounts.toml` during recovery.

## License

This project is available under either the
[Apache License 2.0](LICENSE-APACHE) or the [MIT License](LICENSE-MIT), at your
option. The vendored `axum-jrpc` crate retains its own
[MIT license](axum-jrpc/LICENSE).
