.DEFAULT_GOAL := help

CARGO_PROFILE ?= dev
CARGO_RELEASE_ARG := $(if $(filter release,$(CARGO_PROFILE)),--release,)
CARGO_BIN_DIR := target/$(if $(filter dev,$(CARGO_PROFILE)),debug,$(CARGO_PROFILE))

.PHONY: help
help: ## Show description of all commands
	@grep -E '^[a-zA-Z0-9_-]+:.*?## .*$$' $(MAKEFILE_LIST) | sort | awk 'BEGIN {FS = ":.*?## "}; {printf "\033[36m%-30s\033[0m %s\n", $$1, $$2}'

# --- Linting -------------------------------------------------------------------------------------

.PHONY: clippy-fix
clippy-fix: ## cargo clippy: fix problems if possible
	cargo clippy --workspace --profile=$(CARGO_PROFILE) --all-targets --quiet --fix --allow-dirty -- -D warnings

.PHONY: clippy
clippy: ## cargo clippy
	cargo clippy --workspace --profile=$(CARGO_PROFILE) --all-targets --quiet -- -D warnings

.PHONY: format
format: ## Format Rust files
	cargo fmt --all

.PHONY: format-check
format-check: ## Check Rust files formatting
	cargo fmt --all --check

.PHONY: toml
toml: ## Format TOML files
	RUST_LOG=warn taplo fmt

.PHONY: toml-check
toml-check: ## Check TOML files formatting
	RUST_LOG=warn taplo fmt --check

.PHONY: typos-fix
typos-fix: ## Fix spelling mistakes
	typos --config ./.typos.toml --write-changes

.PHONY: typos-check
typos-check: ## Check spelling mistakes
	typos --config ./.typos.toml

.PHONY: fmt
fmt: format toml ## Format Rust and TOML files

.PHONY: lint-fix
lint-fix: format toml typos-fix clippy-fix ## Perform linting and fix problems if possible

.PHONY: lint
lint: format-check toml-check typos-check clippy ## Perform linting

# --- Documentation -------------------------------------------------------------------------------

.PHONY: doc
doc: ## Generate Rust docs
	RUSTDOCFLAGS="-D warnings --cfg docsrs" cargo doc --lib --no-deps --all-features --keep-going --profile=$(CARGO_PROFILE)

.PHONY: doc-open
doc-open: ## Generate Rust docs and open a browser
	RUSTDOCFLAGS="-D warnings --cfg docsrs" cargo doc --lib --no-deps --all-features --keep-going --profile=$(CARGO_PROFILE) --open

# --- Testing -------------------------------------------------------------------------------------

.PHONY: test
test: test-unit test-e2e ## Run everything: unit tests, then spin up stack and run E2E

.PHONY: test-unit
test-unit: ## Run unit tests (no docker needed)
	# --lib AND --bins: the hardening invariants live in the binary target, and
	# with --lib alone their tests never ran in CI — they sat broken (stale
	# expected reason counts) until a reviewer noticed (PR #162).
	cargo test --workspace --profile=$(CARGO_PROFILE) --lib --bins

.PHONY: test-scripts
test-scripts: ## Syntax-check + run the shell guard test harnesses (no docker needed)
	bash -n scripts/e2e-large-metadata.sh
	python3 -m py_compile scripts/lib-large-metadata.py
	cargo build --locked --profile=$(CARGO_PROFILE) --bin bridge-out-tool
	bash -n scripts/lib-tool-preflight.sh scripts/test-tool-preflight.sh
	bash scripts/test-tool-preflight.sh
	bash -n scripts/release-acceptance.sh
	bash -n scripts/release-acceptance-guards.test.sh
	bash scripts/release-acceptance-guards.test.sh
	bash -n scripts/verify-event-completeness.sh
	bash -n scripts/test-verify-completeness-substitution.sh
	python3 -m py_compile scripts/lib-verify-completeness.py
	TOOL_BIN=$(CARGO_BIN_DIR)/bridge-out-tool bash scripts/test-verify-completeness-substitution.sh
	# Verdict predicates that decide whether a gate passes. This one returned
	# OK for an all-zero operational tuple — a run that did no work certifying
	# itself — so it runs here rather than only inside a docker-bound e2e.
	bash -n scripts/test-chaos-verdict.sh
	bash scripts/test-chaos-verdict.sh
	bash -n scripts/lib-chaos-owned.sh scripts/test-chaos-owned.sh scripts/chaos-garbo.sh scripts/lib-isolated-wallet.sh
	bash scripts/test-chaos-owned.sh
	python3 scripts/test-chaos-owned.py
	bash -n scripts/aggkit-watchdog.sh scripts/lib-aggkit-recovery.sh scripts/aggkit-preserve-heal.sh
	python3 scripts/test-aggkit-recovery.py
	python3 scripts/test-e2e-fee-budget.py
	python3 scripts/test-e2e-funding-readiness.py
	python3 scripts/test-bridge-sync-health.py
	bash -n scripts/e2e-chaos-soak.sh scripts/e2e-loadtest-mixed.sh scripts/e2e-bridge-loadtest.sh scripts/e2e-bridge-loadtest-isolated.sh scripts/lib-l2l2.sh
	# The gate in front of every recovery-drill fingerprint. Wrong-lax and it
	# fingerprints a moving pipeline (spurious #88 data loss); wrong-strict and
	# the drill never runs at all. Both have happened; both were invisible to
	# `bash -n`.
	bash -n scripts/lib-quiesce.sh
	bash -n scripts/e2e-full-db-loss-recovery.sh
	bash -n scripts/test-quiesce-predicate.sh
	bash scripts/test-quiesce-predicate.sh
	bash -n scripts/e2e-recovery-readiness.sh
	python3 scripts/test-recovery-readiness.py

.PHONY: test-e2e
test-e2e: ## Spin up the stack WITH the L2B overlay, run ALL E2E tiers (incl. L2<->L2 + Miden-origin), tear down (fully self-contained)
	@echo "╔══════════════════════════════════════════════════════════════╗"
	@echo "║  Starting E2E stack + L2B overlay (rollup #2)                ║"
	@echo "╚══════════════════════════════════════════════════════════════╝"
	@./scripts/ensure-e2e-secrets.sh
	@$(MAKE) --no-print-directory e2e-l2l2-up
	@echo ""
	@echo "Stack is up — running E2E tests..."
	@echo ""
	./scripts/e2e-test.sh; EXIT_CODE=$$?; \
		echo ""; \
		if [ "$${KEEP_CHAIN:-0}" = "1" ]; then \
			echo "KEEP_CHAIN=1 — leaving the stack UP (the chain must survive this target)"; \
		else \
			echo "Tearing down stack..."; \
			$(L2L2_COMPOSE) down -v; \
		fi; \
		exit $$EXIT_CODE

.PHONY: test-nextest
test-nextest: ## Run unit tests via cargo-nextest (faster, needs install-tools)
	cargo nextest run --workspace $(CARGO_RELEASE_ARG) --lib --no-tests pass

.PHONY: test-postgres
test-postgres: ## Run PgStore integration tests (needs DATABASE_URL)
	cargo test --workspace --profile=$(CARGO_PROFILE) --features postgres --lib -- pgstore

.PHONY: test-docs
test-docs: ## Run documentation tests
	cargo test --doc --profile=$(CARGO_PROFILE)

# --- Integration testing -------------------------------------------------------------------------

NODE_DATA_DIR = ${HOME}/.miden/node-data

.PHONY: node-init
node-init: ## Bootstrap the test node
	rm -rf "$(NODE_DATA_DIR)"
	mkdir -p "$(NODE_DATA_DIR)"
	RUST_LOG=warn ../miden-node/target/release/miden-node bundled bootstrap --data-directory "$(NODE_DATA_DIR)" --accounts-directory "$(NODE_DATA_DIR)" --genesis-config-file ../miden-node/crates/store/src/genesis/config/samples/01-simple.toml

.PHONY: start-node
start-node: ## Start the test node
	if [[ ! -d "$(NODE_DATA_DIR)" ]]; then $(MAKE) node-init; fi
	RUST_LOG=info,miden_node_utils::tracing::grpc=off,miden_node_ntx_builder::builder=warn,miden_node_block_producer::batch_builder=warn,miden-block-producer=warn,miden_node_utils::lru_cache=off,miden-store=warn,miden_node_validator=warn,miden_node_ntx_builder::coordinator=warn,miden_node_ntx_builder::actor=warn,miden-ntx-builder=warn \
	../miden-node/target/release/miden-node bundled start --rpc.url "http://0.0.0.0:57291" --data-directory "$(NODE_DATA_DIR)"

.PHONY: stop-node
stop-node: ## Stop the test node
	@# -pkill -f "test_node"
	-pkill -f "miden-node"
	sleep 1

.PHONY: node
node: start-node ## Start the test node

# --- Building ------------------------------------------------------------------------------------

.PHONY: build
build: ## Build all the binaries
	cargo build --workspace --profile=$(CARGO_PROFILE)

.PHONY: check
check: ## cargo check: compile without producing binaries
	cargo check --workspace --profile=$(CARGO_PROFILE)

.PHONY: fix
fix: ## cargo fix: cargo check and fix warnings if possible
	cargo fix --workspace --profile=$(CARGO_PROFILE) --all-targets --allow-staged --allow-dirty

.PHONY: docker
docker: ## Build a docker image
	docker build . -t miden-infra/miden-proxy:latest

## --- Setup --------------------------------------------------------------------------------------

.PHONY: check-tools
check-tools: ## Check if development tools are installed
	@echo "Checking development tools..."
	@command -v mdbook        >/dev/null 2>&1 && echo "[OK] mdbook is installed"        || echo "[MISSING] mdbook       (make install-tools)"
	@command -v typos         >/dev/null 2>&1 && echo "[OK] typos is installed"         || echo "[MISSING] typos        (make install-tools)"
	@command -v cargo nextest >/dev/null 2>&1 && echo "[OK] cargo-nextest is installed" || echo "[MISSING] cargo-nextest(make install-tools)"
	@command -v taplo         >/dev/null 2>&1 && echo "[OK] taplo is installed"         || echo "[MISSING] taplo        (make install-tools)"

.PHONY: install-tools
install-tools: ## Install development tools
	@echo "Installing development tools..."
	@rustup show active-toolchain >/dev/null 2>&1 || (echo "Rust toolchain not detected. Install rustup + toolchain first." && exit 1)
	@RUST_TC=$$(rustup show active-toolchain | awk '{print $$1}'); \
		echo "Ensuring required Rust components are installed for $$RUST_TC..."; \
		rustup component add --toolchain $$RUST_TC clippy rustfmt >/dev/null
	# Rust-related
	cargo install mdbook --locked
	cargo install typos-cli --locked
	cargo install cargo-nextest --locked
	cargo install taplo-cli --locked
	@echo "Development tools installation complete!"

# --- E2E Testing (docker-compose, no Kurtosis) -------------------------------------------

# The local miden-node container is built from the production
# `0xMiden/miden-node` repo (NOT the miden-client testing-node-builder).
# Agglayer support moved out of the testing harness in v0.14.7+; the
# production miden-node binary now uses a `--genesis-config-file` TOML to
# load pre-built bridge / faucet `.mac` account files into genesis.
# miden-node-store's build.rs auto-generates those files deterministically
# from miden-agglayer's account builders, so the e2e image is fully
# reproducible.
# (Historical context for the v0.14-era `node-init`/`start-node` targets
# below — the 0.16 node no longer ships a `bundled` CLI; see the
# compatibility note at the MIDEN_NODE_GIT_REF pin.)
#
# Protocol 0.16: the node repo is `0xMiden/node`. The old all-in-one
# `bundled bootstrap/start` CLI is GONE (rc.1+ split it into `genesis` +
# per-service `bootstrap`/`start` subcommands across separate binaries), and
# the `02-with-account-files.toml` genesis sample no longer exists upstream —
# the compose file mirrors the official rc.3+ runner (scripts/run-node.sh)
# instead. We pin to the v0.16.0 tag. E2E node images are built by
# run-all.sh FROM THE UPSTREAM CHECKOUT'S OWN Dockerfile — there is no
# repo-local node Dockerfile — and the checkout is built UNMODIFIED: since
# node v0.16.0-rc.4 the ntx-builder's remote-prover timeout is a CLI flag
# (`--tx-prover.timeout`, 0xMiden/node#2537), passed in docker-compose.e2e.yml,
# so the source patch #180 tracked is gone. run-all.sh fails setup if the
# pinned checkout lacks that flag.
#
# COMPATIBILITY: node v0.16.0's official Cargo.lock resolves
# miden-protocol/standards/tx/agglayer 0.16.1 — the SAME protocol release our
# proxy pins — and the VM train (miden-assembly/core/processor) 0.29.4, the
# SAME as ours. The BURN/MINT/CLAIM/B2AGG note MAST roots therefore agree by
# construction across the node/client boundary. Cross-binary evidence from a
# live e2e run against v0.16.0 is pending for this bump. If a bridge-out fails
# with "note script with root <X> not found", tighten the VM-train pin first.
# Node-pin coordination: the Makefile and run-all.sh BOTH carry the pin
# (run-all.sh reads plain constants — no make-in-shell plumbing) and each
# drift-checks the other at setup time. Bump BOTH together: edit
# MIDEN_NODE_GIT_REF + MIDEN_NODE_GIT_COMMIT here and the three constants at
# the top of run-all.sh's provisioning section. `make miden-node-image-coords`
# prints url/ref/commit for docs and compose flows.
#
# Bumping checklist: Makefile (REF + COMMIT) and run-all.sh (URL/REF/COMMIT).
MIDEN_NODE_GIT_URL := https://github.com/0xMiden/node.git
# v0.18.4 (stable). Its lock pins protocol 0.19.0 (ours too) + VM 0.36.6 (ours
# too, exact). No source patch, no vendor patch. v0.18.4 is the first node that
# can run an m-of-n validator quorum; it changed the bootstrap again: genesis
# is built by the separate `miden-genesis` binary (5th image, `--validator.quorum`),
# the validator takes one `--storage-key.file` bundle and a mandatory
# `--recovery.url`, and the sequencer exposes internal + admin listeners —
# all in docker-compose.e2e.yml. (v0.17 history: genesis imports the native
# faucet + funding account as files, the sequencer needs a deployed fee
# collector and a batch-builder wallet id, node account allowlist disabled.)
MIDEN_NODE_GIT_REF := v0.18.4
# The exact commit the tag points at (verified by `git ls-remote` at pin
# time). run-all.sh checks the checkout's HEAD against this so a fork cannot
# shadow the tag. Bump BOTH together.
MIDEN_NODE_GIT_COMMIT := 38f73b2d6062931c4d6847763ce67560a53a346e

# Remote-custody overlay. Applies to the BASE e2e stack too, not just l2l2:
# without it `make e2e-up` can only run local-keystore custody, and every
# recovery one-shot the scripts launch would use a different custody than the
# stack it is repairing (issue #167 validation).
WEB3SIGNER_COMPOSE_EXTRA := $(if $(WITH_WEB3SIGNER),-f docker-compose.web3signer.yml,)
# Site overlay escape hatch, e.g. cloud-KMS credentials for the signer.
# `?=` so it can be set from the environment as well as the command line.
EXTRA_COMPOSE_FILES ?=

E2E_COMPOSE := MIDEN_NODE_GIT_URL=$(MIDEN_NODE_GIT_URL) MIDEN_NODE_GIT_REF=$(MIDEN_NODE_GIT_REF) docker compose -f docker-compose.e2e.yml $(WEB3SIGNER_COMPOSE_EXTRA) $(EXTRA_COMPOSE_FILES) --env-file fixtures/.env

# L2<->L2 overlay (task #25): base stack + the second-rollup overlay. The
# generated configs it mounts must be produced by `make gen-l2b-configs` first.
# WITH_WEB3SIGNER=1 adds the remote-custody overlay to every l2l2 compose
# invocation (up/registration/down all inherit it). The caller must provision
# keys (scripts/gen-web3signer-keys.sh) and export fixtures/web3signer-keys.env
# BEFORE `make e2e-l2l2-up` — the overlay interpolates AGGLAYER_SIGNER_KEYS.
L2L2_COMPOSE := MIDEN_NODE_GIT_URL=$(MIDEN_NODE_GIT_URL) MIDEN_NODE_GIT_REF=$(MIDEN_NODE_GIT_REF) docker compose -f docker-compose.e2e.yml -f docker-compose.l2l2.yml $(WEB3SIGNER_COMPOSE_EXTRA) $(EXTRA_COMPOSE_FILES) --env-file fixtures/.env

.PHONY: miden-node-image-coords
miden-node-image-coords: ## Print the git URL + ref + commit the miden-node image is built from
	@echo "url: $(MIDEN_NODE_GIT_URL)"
	@echo "ref: $(MIDEN_NODE_GIT_REF)"
	@echo "commit: $(MIDEN_NODE_GIT_COMMIT)"

.PHONY: e2e-setup
e2e-setup: ## One-time: extract Anvil snapshot + configs from Kurtosis
	./scripts/setup-fixtures.sh

.PHONY: e2e-clean-data
e2e-clean-data: ## Wipe .miden-agglayer-data/ + .b2agg-store/ + node_data volume so the stack re-inits against fresh genesis
	# Proto 0.16: the node is a microservice stack whose state (genesis block,
	# store, validator + ntx-builder DBs) lives in the `node_data` Docker volume,
	# and the proxy's genesis pin lives in .miden-agglayer-data/store.sqlite3.
	# Mounting stale node state under a fresh proxy (or vice-versa) makes the
	# client's sync fail ("accept header validation failed"), so wipe BOTH for a
	# clean slate. The bootstrap services rebuild genesis (deterministic from the
	# vendored agglayer .mac files) and the proxy's --init redeploys accounts in
	# ~45s — acceptable for E2E.
	#
	# Task #26 hardening — three closed holes:
	#  (1) .b2agg-store/ (the tests' ISOLATED miden-client stores) is wiped too:
	#      an isolated store surviving a stack recreation carries the OLD chain's
	#      genesis commitment in its gRPC Accept header and the new node refuses
	#      the connection (AcceptHeaderError, shown as a bare "RPC error") — one
	#      such store wedged e2e-claim-provenance on 7 consecutive cert runs.
	#      Fresh stack ⇒ no isolated store may outlive it, ever.
	#  (2) Containers create root-owned files in these dirs; a plain `rm -rf` as
	#      the invoking user fails on them and historically failed SILENTLY —
	#      stale "fresh" stacks cost a night of debugging. Fall back to a root
	#      container, then ASSERT the dirs are actually empty (wipe-that-didn't-
	#      wipe is a hard stop, not a warning).
	#  (3) The node_data volume rm distinguishes "absent" (fine) from "in use"
	#      (a live container still mounts it ⇒ `make e2e-down` was not run ⇒
	#      stale node state would survive under a "fresh" stack — hard stop).
	#
	# KEEP_CHAIN=1 — the GROWING-CHAIN battery. One genesis, one node_data
	# volume, one anvil L1 and the SAME bridge/faucet accounts for the whole
	# run, so every drill and scenario acts on accumulated history and the
	# from-genesis restores rebuild an ever-larger chain. That is the property
	# under test; wiping between targets measures a fresh chain N times and says
	# nothing about scale. The wipe still runs ONCE before the first iteration.
	#
	# Note the isolated-store rule in (1) above is respected, not bypassed: the
	# hazard is a `.b2agg-store` outliving its CHAIN and carrying a stale genesis
	# commitment in its gRPC Accept header. Under KEEP_CHAIN the chain does not
	# change, so the store stays valid by construction.
	#
	# KEEP_CHAIN=1 — the GROWING-CHAIN battery. One genesis, one node_data
	# volume, one anvil L1 and the SAME bridge/faucet accounts for the whole
	# run, so every drill and scenario acts on accumulated history and the
	# from-genesis restores rebuild an ever-larger chain. That is the property
	# under test; wiping between targets measures a fresh chain N times and says
	# nothing about scale. The wipe still runs ONCE before the first iteration.
	#
	# The isolated-store rule in (1) is respected, not bypassed: the hazard is a
	# `.b2agg-store` outliving its CHAIN and carrying a stale genesis commitment
	# in its gRPC Accept header. Under KEEP_CHAIN the chain does not change, so
	# those stores stay valid by construction.
	#
	# ONE shell block, deliberately. As separate recipe lines an `exit 0` in the
	# guard ends only that line's subshell and make runs the wipe anyway — which
	# it did, silently, on the first attempt at this.
	@set -e; \
	if [ "$${KEEP_CHAIN:-0}" = "1" ]; then \
		echo "e2e-clean-data: KEEP_CHAIN=1 — preserving node_data, anvil L1, proxy store and .b2agg-store (growing chain)"; \
		mkdir -p .miden-agglayer-data/tmp; \
	else \
		rm -rf .miden-agglayer-data .b2agg-store 2>/dev/null || \
			docker run --rm -v "$(CURDIR):/work" alpine sh -c 'rm -rf /work/.miden-agglayer-data /work/.b2agg-store'; \
		if [ -e .miden-agglayer-data ] || [ -e .b2agg-store ]; then \
			echo "e2e-clean-data: WIPE FAILED — leftover state would poison the fresh stack:"; \
			ls -la .miden-agglayer-data .b2agg-store 2>/dev/null; exit 1; \
		fi; \
		mkdir -p .miden-agglayer-data/tmp; \
		project="$${COMPOSE_PROJECT_NAME:-$(notdir $(CURDIR))}"; \
		volume="$${project}_node_data"; \
		out=$$(docker volume rm "$$volume" 2>&1) || { \
			echo "$$out" | grep -qi "no such volume" || { \
				echo "e2e-clean-data: cannot remove $$volume (stack still up? run 'make e2e-down'): $$out"; exit 1; }; }; \
	fi

.PHONY: e2e-up
e2e-up: e2e-clean-data ## Start full E2E environment (cleans data dir first)
	$(E2E_COMPOSE) up -d --build --wait

# The e2e scripts call `docker compose` directly (for one-shot runs,
# stop/start, etc.), so they need the MIDEN_NODE_GIT_{URL,REF} env vars
# the compose file requires. Each script-invoking target exports them
# explicitly. (Centralising in the script harness itself would mean every
# contributor remembers to source this — easier to inject here.)
COMPOSE_ENV := MIDEN_NODE_GIT_URL=$(MIDEN_NODE_GIT_URL) MIDEN_NODE_GIT_REF=$(MIDEN_NODE_GIT_REF)

.PHONY: e2e-test
e2e-test: ## Run E2E tests (assumes stack is already up)
	$(COMPOSE_ENV) ./scripts/e2e-test.sh

# --- L2<->L2 (second rollup) --------------------------------------------------
.PHONY: gen-l2b-configs
gen-l2b-configs: ## Generate the L2B overlay configs (agglayer/aggkit-l2b/bridge, taplo-normalized)
	./scripts/gen-l2b-configs.sh

.PHONY: e2e-l2l2-up
e2e-l2l2-up: e2e-clean-data gen-l2b-configs ## Bring up base stack + L2B overlay, register rollup #2 (fresh data dir)
	# Bring everything up WITHOUT --wait: aggkit-l2b + bridge-service cannot become
	# healthy until rollup #2 is registered below, so --wait here would deadlock and
	# abort the target (they crash-loop / exit(1) with "invalid rollup id (0)").
	$(L2L2_COMPOSE) up -d --build
	@echo ">> waiting for anvil-l2b (:9545) before registering rollup #2"
	@until cast chain-id --rpc-url http://localhost:9545 >/dev/null 2>&1; do sleep 2; done
	L2B_RPC=http://localhost:9545 ./scripts/setup-l2b.sh
	# Rollup #2 now exists: (re)create the network-2 services and WAIT for them to
	# go healthy — aggkit-l2b and the ISOLATED L2B bridge-service (which must
	# re-index network 2 now that rollup #2 + the L2B bridge/GER exist). NOT
	# anvil-l2b (freshly-deployed in-memory L2B state) and NOT the base Miden
	# bridge-service (indexes L1 + Miden, unaffected by rollup #2).
	# `--wait` reports only a bare exit code, so a crash-looping service used to
	# surface as "Error 1" with the REASON left in a container nobody printed.
	# On failure, dump the tail of every non-running network-2 container before
	# exiting, so the log that explains it is in the run output.
	@$(L2L2_COMPOSE) up -d --force-recreate --wait aggkit-l2b bridge-service-l2b || { \
		echo ""; \
		echo "e2e-l2l2-up: network-2 services did not become healthy — diagnostics:"; \
		proj=$$(docker compose ls --format json 2>/dev/null | grep -o '"Name":"[^"]*miden[^"]*"' | head -1 | cut -d'"' -f4); \
		proj=$${proj:-$$(basename $$(pwd))}; \
		for svc in aggkit-l2b bridge-service-l2b; do \
			c="$$proj-$$svc-1"; \
			st=$$(docker inspect -f '{{.State.Status}} exit={{.State.ExitCode}} health={{if .State.Health}}{{.State.Health.Status}}{{else}}none{{end}}' "$$c" 2>/dev/null || echo "absent"); \
			echo "──── $$c: $$st"; \
			docker logs --tail 40 "$$c" 2>&1 | sed 's/^/    /' || echo "    (no logs)"; \
		done; \
		echo ""; \
		echo "e2e-l2l2-up: if the L2B chain reports 'sovereign genesis already injected',"; \
		echo "  a PREVIOUS l2l2 stack was still running: 'make e2e-down' only tears down the"; \
		echo "  base compose file. Run 'make e2e-l2l2-down' before bringing the stack up."; \
		exit 1; }

.PHONY: e2e-l2l2
e2e-l2l2: ## Run the L2<->L2 group (preflight + forward L2B->Miden + back Miden->L2B + evidence). Stack must be up (make e2e-l2l2-up).
	$(COMPOSE_ENV) ./scripts/e2e-test.sh l2l2

.PHONY: e2e-loadtest-isolated
e2e-loadtest-isolated: e2e-up ## Isolated bridge-out reliability loadtest (N=30, 1 ETH + 9 ERC-20) on a fresh stack
	$(COMPOSE_ENV) env N=$${N:-30} ./scripts/e2e-bridge-loadtest-isolated.sh

.PHONY: e2e-miden-origin-fresh
e2e-miden-origin-fresh: e2e-l2l2-up ## Fresh stack + L2B overlay, then the three Miden-origin round-trips
	$(MAKE) --no-print-directory e2e-miden-origin

.PHONY: e2e-miden-origin
e2e-miden-origin: ## Miden-originated token round-trips (->L2B, ->L1, permissionless ->L2B). L2B overlay must be up (make e2e-l2l2-up).
	for v in "DEST=l2b" "DEST=l1" "REGISTER_MODE=permissionless DEST=l2b"; do env $$v $(COMPOSE_ENV) ./scripts/e2e-miden-origin.sh || exit 1; done

.PHONY: e2e-recovery-readiness
e2e-recovery-readiness: e2e-l2l2-up ## #148: fresh stack -> land a claim -> run the DESTRUCTIVE recovery-readiness test 3x (retained-PG + reset-Miden-store). DEDICATED gate, NOT in e2e-test.sh all: it drops bridge_db + force-recreates aggkit, which would degrade later suite tiers.
	# Land a real ClaimEvent (with calldata) for the recovery test to blank + repair.
	$(COMPOSE_ENV) ./scripts/e2e-l1-to-l2.sh
	# 3x proves the recovery is re-runnable (each run recovers the stack, no DB restore).
	@for r in 1 2 3; do \
		echo ">> #148 recovery-readiness round $$r/3"; \
		$(COMPOSE_ENV) REQUIRE_RECOVERY_READINESS=1 ./scripts/e2e-recovery-readiness.sh || exit 1; \
	done
	@echo ">> #148 recovery-readiness 3x GREEN"

.PHONY: e2e-l1-to-l2
e2e-l1-to-l2: e2e-up ## Spin up stack + run L1→L2 deposit + claim test
	$(COMPOSE_ENV) ./scripts/e2e-l1-to-l2.sh

.PHONY: e2e-claim-watcher
e2e-claim-watcher: e2e-l1-to-l2 ## After L1→L2, assert the chain-tail CLAIM watcher fired (happy path: already_recorded)
	$(COMPOSE_ENV) ./scripts/e2e-claim-watcher.sh

.PHONY: e2e-claim-watcher-synthesis
e2e-claim-watcher-synthesis: e2e-claim-watcher ## After watcher happy path, simulate desync and assert synthesis fires (RD-860/EFAD repro)
	$(COMPOSE_ENV) ./scripts/e2e-claim-watcher-synthesis.sh

.PHONY: e2e-claim-provenance
# Each scenario bakes a starved account into its own chain; in the battery every later
# target shares whatever chain is up, so the target hands back a default-budget stack,
# pass or fail — otherwise the whole tail of the run inherits a service with no reserve.
e2e-fee-exhaustion: ## #201: service, ger_manager and the bridge each run out of fee asset mid-flow and must recover when topped up (fee-charging chain; brings its own stacks)
	rc=0; for a in service ger_manager bridge; do $(COMPOSE_ENV) ./scripts/e2e-fee-exhaustion.sh $$a || { rc=1; break; }; done; \
	echo "e2e-fee-exhaustion: handing back a default-budget stack (rc=$$rc)"; \
	KEEP_CHAIN=0 $(MAKE) e2e-down >/dev/null 2>&1; KEEP_CHAIN=0 $(MAKE) e2e-clean-data >/dev/null 2>&1; $(MAKE) e2e-up >/dev/null 2>&1 || echo "WARN: default-budget bring-up failed"; \
	exit $$rc

e2e-claim-provenance: ## Deploy a FOREIGN bridge on the same chain, drive a claim through it, assert zero ClaimEvent leakage (stack must be up)
	$(COMPOSE_ENV) ./scripts/e2e-claim-provenance.sh

.PHONY: e2e-l2-to-l1
e2e-l2-to-l1: e2e-l1-to-l2 ## Spin up stack + L1→L2 to fund wallet + run L2→L1 bridge-out test (strict)
	$(COMPOSE_ENV) ./scripts/e2e-l2-to-l1.sh

.PHONY: e2e-l2-to-l1-best-effort
e2e-l2-to-l1-best-effort: e2e-l1-to-l2 ## L2→L1 with extended timeout + miden-node crash detection (exits 2 on upstream miden-node v0.14.10 crash-loop, 1 on real regression)
	$(COMPOSE_ENV) ./scripts/e2e-l2-to-l1-best-effort.sh

.PHONY: ensure-sponsor-key
ensure-sponsor-key: ## Decrypt claimsponsor.keystore -> SPONSOR_PRIVATE_KEY in fixtures/.env (for the Rust bridge-autoclaim)
	./scripts/ensure-sponsor-key.sh

.PHONY: e2e-l2-to-l1-autoclaim
# ensure-sponsor-key MUST precede e2e-l1-to-l2: the latter triggers e2e-up,
# which starts the bridge-autoclaim service reading SPONSOR_PRIVATE_KEY from
# fixtures/.env. Prerequisites are built left-to-right (serial make).
e2e-l2-to-l1-autoclaim: ensure-sponsor-key e2e-l1-to-l2 ## Spin up stack + L1→L2 to fund + L2→L1 bridge-out claimed automatically by the Rust bridge-autoclaim
	$(COMPOSE_ENV) ./scripts/e2e-l2-to-l1-autoclaim.sh

.PHONY: e2e-cantina13
e2e-cantina13: e2e-up ## Spin up stack + run Cantina #13 Layer-2 metadata recovery test (recover, validate, quarantine)
	$(COMPOSE_ENV) ./scripts/e2e-cantina13-metadata-recovery.sh

.PHONY: e2e-large-metadata
e2e-large-metadata: e2e-up ## Huge L1 metadata: round trip, live recovery, and reset-client restore/replay
	$(COMPOSE_ENV) ./scripts/e2e-large-metadata.sh

.PHONY: e2e-restore
e2e-restore: e2e-up ## Spin up stack + run disaster recovery restore test
	$(COMPOSE_ENV) ./scripts/e2e-restore.sh

.PHONY: e2e-reconciler-private-note
e2e-reconciler-private-note: e2e-up ## Spin up stack + reconciler private-note wedge regression (0.15.5 hotfix, PR #110)
	$(COMPOSE_ENV) ./scripts/e2e-reconciler-private-note.sh

.PHONY: e2e-ger-decomposition
e2e-ger-decomposition: e2e-up ## Spin up stack + run GER decomposition bug regression test
	$(COMPOSE_ENV) ./scripts/e2e-ger-decomposition.sh

.PHONY: e2e-security
e2e-security: e2e-up ## Spin up stack + run security E2E tests
	$(COMPOSE_ENV) ./scripts/e2e-security.sh

.PHONY: e2e-fuzz
e2e-fuzz: e2e-up ## Spin up stack + run bridge fuzz/stress tests
	$(COMPOSE_ENV) ./scripts/e2e-fuzz-bridge.sh

.PHONY: e2e-cantina12-getlogs-returns-all
e2e-cantina12-getlogs-returns-all: e2e-up ## Spin up stack + assert eth_getLogs returns ALL matches, never truncates (Cantina #12)
	$(COMPOSE_ENV) ./scripts/e2e-cantina12-getlogs-returns-all.sh

.PHONY: e2e-cantina6-faucet-identity-restore
e2e-cantina6-faucet-identity-restore: e2e-up ## Spin up stack + assert --restore rebuilds a lost non-ETH faucet identity row (Cantina #6)
	$(COMPOSE_ENV) ./scripts/e2e-cantina6-faucet-identity-restore.sh

.PHONY: e2e-rd913-restart-burn-collision
e2e-rd913-restart-burn-collision: e2e-up ## Spin up stack + verify monitor state survives proxy restart (RD-913)
	$(COMPOSE_ENV) ./scripts/e2e-rd913-restart-burn-collision.sh

.PHONY: e2e-reconciler-cursor-persistence
e2e-reconciler-cursor-persistence: e2e-up ## Spin up stack + verify the reconciler sweep cursor survives proxy restart (no genesis re-sweep)
	$(COMPOSE_ENV) ./scripts/e2e-reconciler-cursor-persistence.sh

.PHONY: e2e-cantina10
e2e-cantina10: e2e-up ## Spin up stack + Cantina #10 concurrent first-claim faucet registration test
	$(COMPOSE_ENV) ./scripts/e2e-cantina10-concurrent-faucet.sh

# --- RD-940 e2e -----------------------------------------------------------
# The single writer is always active; this helper only applies worker-specific
# queue/receipt settings used by the RD-940 scenarios.

.PHONY: e2e-rd940-up
e2e-rd940-up: e2e-clean-data ## Bring up the stack with RD-940 test settings
	AGGLAYER_WRITER_QUEUE_DEPTH=$${AGGLAYER_WRITER_QUEUE_DEPTH:-64} \
	  AGGLAYER_WRITER_TX_TTL=$${AGGLAYER_WRITER_TX_TTL:-300} \
	  AGGLAYER_CLAIM_RECEIPT_EXPIRATION_BLOCKS=$${AGGLAYER_CLAIM_RECEIPT_EXPIRATION_BLOCKS:-120} \
	  $(E2E_COMPOSE) up -d --build --wait

.PHONY: e2e-rd940-async-submit
e2e-rd940-async-submit: e2e-rd940-up ## Golden async-submit + metric registration
	$(COMPOSE_ENV) ./scripts/e2e-rd940-async-submit.sh

.PHONY: e2e-rd940-pending-receipt
e2e-rd940-pending-receipt: e2e-rd940-up ## Spec D wire-shape: null vs status:0x0 contract
	$(COMPOSE_ENV) ./scripts/e2e-rd940-pending-receipt.sh

.PHONY: e2e-rd940-queue-backpressure
e2e-rd940-queue-backpressure: e2e-rd940-up ## -32005 mapping under concurrent burst
	$(COMPOSE_ENV) ./scripts/e2e-rd940-queue-backpressure.sh

.PHONY: e2e-rd940-restart-inflight
e2e-rd940-restart-inflight: e2e-rd940-up ## SIGTERM -> graceful drain -> dropped_on_restart accounting
	$(COMPOSE_ENV) ./scripts/e2e-rd940-restart-inflight.sh

.PHONY: e2e-rd940-worker-panic
e2e-rd940-worker-panic: e2e-rd940-up ## Failure-metric registration + claim_watcher floor
	$(COMPOSE_ENV) ./scripts/e2e-rd940-worker-panic.sh

.PHONY: e2e-rd940-claim-guard-cancellation
e2e-rd940-claim-guard-cancellation: e2e-rd940-up ## 32 concurrent disconnects, no leaked locks
	$(COMPOSE_ENV) ./scripts/e2e-rd940-claim-guard-cancellation.sh

.PHONY: e2e-rd940
e2e-rd940: e2e-rd940-up ## Run all 6 RD-940 e2e scripts in sequence
	@# Seed the writer: the rd940 scripts (e.g. async-submit) probe writer
	@# metrics that the metrics-exporter only renders AFTER the first
	@# dispatch. On a cold stack nothing has gone through the writer yet
	@# (init.rs never enqueues — only the runtime eth_sendRawTransaction
	@# path does), so an L1->L2 flow is run first to route a claim through
	@# the worker. This is the "L1->L2 path seeded" pre-req the scripts
	@# document.
	@echo ""; echo "── RD-940 seed: L1→L2 (routes a claim through the writer) ──"
	$(COMPOSE_ENV) ./scripts/e2e-l1-to-l2.sh
	@set -e; \
	for s in async-submit pending-receipt queue-backpressure restart-inflight \
	         worker-panic claim-guard-cancellation; do \
	    echo ""; echo "── RD-940 e2e: $$s ──"; \
	    $(COMPOSE_ENV) ./scripts/e2e-rd940-$$s.sh; \
	done

.PHONY: repro-rd862
repro-rd862: ## Run RD-862 GER-injection race repro (assumes stack is up); prints orphan rate
	N_DEPOSITS=$${N_DEPOSITS:-30} INTER_DELAY_MS=$${INTER_DELAY_MS:-0} POLL_TIMEOUT=$${POLL_TIMEOUT:-300} \
		./scripts/e2e-rd862-repro.sh

.PHONY: test-e2e-coverage
test-e2e-coverage: SHELL := /bin/bash
test-e2e-coverage: ## Regression-protect all three production fixes (RD-862 GER race + claim_watcher synthesis + L2→L1) on a single fresh stack
	@echo "╔══════════════════════════════════════════════════════════════════════════╗"
	@echo "║  test-e2e-coverage: locks production fixes in CI                           ║"
	@echo "║    1) e2e-l1-to-l2                  baseline L1→L2 flow                    ║"
	@echo "║    2) e2e-claim-watcher             watcher happy path (already_recorded)  ║"
	@echo "║    3) e2e-claim-watcher-synthesis   watcher synthesis path (EFAD repro)    ║"
	@echo "║    4) repro-rd862                   orphan-rate canonical metric           ║"
	@echo "║    5) e2e-l2-to-l1-best-effort      L2→L1 round-trip (env-skip aware)      ║"
	@echo "╚══════════════════════════════════════════════════════════════════════════╝"
	@$(MAKE) e2e-down >/dev/null 2>&1 || true
	@set -o pipefail; \
		$(MAKE) e2e-claim-watcher-synthesis; EXIT_CODE=$$?; \
		if [ $$EXIT_CODE -eq 0 ]; then \
			echo ""; \
			echo "Running RD-862 repro on the live stack..."; \
			$(MAKE) repro-rd862; EXIT_CODE=$$?; \
		fi; \
		if [ $$EXIT_CODE -eq 0 ]; then \
			echo ""; \
			echo "Running L2→L1 best-effort (extended timeout + miden-node crash detection)..."; \
			$(COMPOSE_ENV) ./scripts/e2e-l2-to-l1-best-effort.sh; L2L1_EXIT=$$?; \
			case $$L2L1_EXIT in \
				0) echo "  L2→L1: PASS" ;; \
				2) echo "  L2→L1: SKIP (upstream miden-node v0.14.10 instability) — not a regression" ;; \
				*) echo "  L2→L1: FAIL (real regression candidate)"; EXIT_CODE=$$L2L1_EXIT ;; \
			esac; \
		fi; \
		echo ""; \
		echo "Tearing down..."; \
		$(MAKE) e2e-down >/dev/null 2>&1 || true; \
		exit $$EXIT_CODE

.PHONY: e2e
e2e: test-e2e ## Alias for test-e2e (start, test, teardown)

.PHONY: e2e-battery
e2e-battery: ## Run the FULL e2e battery N times (ITERATIONS=4). Results + MATRIX.md under e2e-results/
	ITERATIONS=$(or $(ITERATIONS),4) ./scripts/e2e-battery.sh

.PHONY: e2e-down
e2e-down: ## Stop E2E environment (base AND the l2l2 overlay — see below)
	# Tear down with the l2l2 overlay too, and --remove-orphans. `$(E2E_COMPOSE)
	# down -v` covers only the services in docker-compose.e2e.yml, so after any
	# l2l2 target the network-2 containers (anvil-l2b, aggkit-l2b,
	# bridge-service-l2b, postgres-l2b) SURVIVED a "teardown". The next
	# e2e-l2l2-up then reused that live L2B chain — setup-l2b.sh reported
	# "L2B sovereign genesis already injected — skipping" and
	# bridge-service-l2b exited(1) against the stale state.
	# e2e-clean-data does not catch this: it guards the node_data volume, which
	# the base teardown had already released.
	$(L2L2_COMPOSE) down -v --remove-orphans

.PHONY: e2e-l2l2-down
e2e-l2l2-down: ## Stop the L2<->L2 stack (base + L2B overlay). --remove-orphans so anvil-l2b/aggkit-l2b/bridge-service don't linger on a reused (self-hosted) host
	$(L2L2_COMPOSE) down -v --remove-orphans

.PHONY: e2e-logs
e2e-logs: ## Tail all E2E service logs
	$(E2E_COMPOSE) logs -f
