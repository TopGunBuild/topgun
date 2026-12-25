# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

TopGun lets developers build real-time apps that work offline. Local writes are instant and survive disconnects; reconnecting clients sync seamlessly without manual conflict handling. The Rust server is single-node stable today, ships with an embedded backend for zero-config local development, and keeps its data in an embedded store, so there is no database to run; the TypeScript client is browser-and-Node-compatible with IndexedDB persistence. AI agents can read and mutate your live data natively through the bundled MCP server. The project is Apache-2.0 licensed and self-hostable end-to-end.

**Positioning note for agent-authored content:** When drafting landing, marketing, README, or external-facing copy, lead with the user outcome (what they build) before the mechanism (how it works). Internal architecture terminology (the merge primitives, the delta-sync tree, the logical-clock timestamping, the Rust transport layer) belongs in architecture sections or supporting bullets, not in H1 or hero copy. **Avoid:** opening with phrases like "hybrid offline-first in-memory data grid" or naming the conflict-resolution primitives in the lead sentence — those are mechanism, not outcome.

**Key Design Principles:**
- Local-first: Data lives in memory, reads/writes never wait for network
- CRDT conflict resolution using LWW-Map and OR-Map with Hybrid Logical Clocks (HLC)
- Merkle tree synchronization for efficient delta sync
- Server-authoritative cluster architecture with client offline capability

## Common Commands

```bash
# Install dependencies
pnpm install

# Build all packages
pnpm build

# Run all tests
pnpm test

# Run tests for a specific package
pnpm --filter @topgunbuild/core test
pnpm --filter @topgunbuild/client test
# Test coverage
pnpm test:coverage
pnpm --filter @topgunbuild/core test:coverage

# Integration tests (TS client → Rust server)
pnpm test:integration-rust

# Simulation tests (deterministic, with fault injection)
pnpm test:sim

# k6 load tests (requires k6 installed)
pnpm test:k6:smoke
pnpm test:k6:throughput
pnpm test:k6:write
pnpm test:k6:connections

# CRDT micro-benchmarks
pnpm --filter @topgunbuild/core bench

# Rust load harness (in-process perf test)
cargo bench --bench load_harness

# Load harness: fire-and-forget mode
cargo bench --bench load_harness -- --fire-and-forget --interval 0

# Start Rust development server
pnpm start:server

# Start documentation site
pnpm start:docs
```

## Architecture

### Package Hierarchy

```
@topgunbuild/core (no internal deps)
    ↓
@topgunbuild/client (depends on core)
    ↓
@topgunbuild/adapters, @topgunbuild/react, @topgunbuild/adapter-better-auth,
@topgunbuild/mcp-server (depend on client)

core-rust (no internal deps)
    ↓
server-rust (depends on core-rust)
```

Note: The server is implemented in Rust (`packages/server-rust/`). The TS-side `@topgunbuild/server` package is gone — the only consumers of `core-rust` are Rust crates.

### Packages

| Package | Purpose |
|---------|---------|
| `core` | CRDTs (LWWMap, ORMap), Hybrid Logical Clock, MerkleTree, message schemas (Zod), serialization (msgpackr) |
| `core-rust` | Rust port of CRDT primitives (`MerkleTree`, `HLC`, `Timestamp`); depended on by `server-rust`. Internal — not published to crates.io |
| `client` | Browser/Node SDK: `TopGunClient`, `SyncEngine`, `QueryHandle`, storage adapter interface |
| `server-rust` | Rust server: axum WebSocket, clustering, embedded RocksDB storage, tokio runtime |
| `react` | React bindings: `TopGunProvider`, `useQuery`, `useMap`, `useORMap`, `useMutation`, `useTopic`, `useSyncState`, `useWriteRejections` |
| `adapters` | Storage implementations: `IDBAdapter` (IndexedDB for browsers) |
| `adapter-better-auth` | BetterAuth integration |
| `mcp-server` | `@topgunbuild/mcp-server` — MCP server (Claude Desktop, Cursor); eight tools over stdio |
| `schema` | `@topgunbuild/schema` — Zod schemas + `topgun codegen` source-of-truth |
| `create-topgun-app` | `npx create-topgun-app` scaffold CLI — publishes as bare `create-topgun-app` on npm |

### Key Abstractions

**Core:**
- `HLC` (Hybrid Logical Clock) - Global causality tracking: `{millis, counter, nodeId}`
- `LWWMap` - Last-Write-Wins Map, conflict resolution by highest timestamp
- `ORMap` - Observed-Remove Map, supports concurrent additions with unique tags
- `MerkleTree` - Efficient delta sync by comparing hashes

**Client:**
- `TopGunClient` - Main entry point, manages maps/queries/topics
- `SyncEngine` - Orchestrates synchronization, handles WebSocket connection and state machine
- `IStorageAdapter` - Interface for local persistence (IndexedDB, etc.)

**Server (Rust):**
- `packages/server-rust/` - Rust server built with axum, tokio, RocksDB
- ServiceRegistry with Tower middleware pipeline for operation routing
- Domain services: CRDT, Sync, Query, Search, Messaging, Persistence, Coordination
- Cluster protocol with partition-based data distribution (271 partitions)

### Data Flow

1. Client writes locally to LWWMap + OpLog (IndexedDB)
2. UI updates immediately
3. SyncEngine batches and sends to server when online
4. Server merges using HLC timestamps, appends the write to its WAL, persists it to the embedded **RocksDB** store (`STORAGE_BACKEND=rocksdb`, the default and the only durable store), broadcasts to subscribers
5. Clients reconnecting use MerkleTree for efficient delta sync

## Build System

- Package manager: pnpm 10.13.1 (monorepo with workspaces)
- Build tool: tsup (outputs CJS, ESM, and type declarations)
- Test runner: Jest with ts-jest
- Benchmarks: Vitest (bench mode)

## Commit Message Format

```
type(scope): description

Types: feat, fix, docs, test, chore, refactor, perf
Examples:
  feat(core): add new CRDT merge strategy
  fix(client): resolve sync race condition
  test(server): add cluster integration tests
```

## Code Comments Convention

- **Do NOT** add **provenance** references in code comments — markers whose only job is to answer
  "where did this come from" (e.g., `// Phase 8.02`, `// BUG-06`, `// SPEC-011`)
- Such references belong in **commit messages**, not in code
- Instead, write WHY-comments explaining the reason for the code:
  ```typescript
  // BAD: // Merge defaults (Phase 3 BUG-06)
  // GOOD: // Merge defaults to prevent race condition when topics subscribe before connection
  ```
- **Allowed exceptions** (these are not provenance — they are load-bearing, machine-checkable
  citations that a reader needs at the code):
  - `TG-<DOMAIN>-<NNN>` **invariant IDs** from `INVARIANTS.md`. They are stable identifiers under
    a CI-gated catalog (`scripts/check-invariants.sh`), so citing one in a doc-comment or a
    violation variant tells the reader *which contract this code upholds*, not which ticket
    produced it.
  - A **tracker pointer inside a doc-contract for an invariant that is explicitly known-false or
    deferred** — because a doc-contract asserting a property the code does not have is a
    false-invariant hazard, and naming the tracker is what makes the gap honest rather than
    silent.
- **Spec identifiers (`SPEC-NNN`) have no exception.** They are provenance by definition and are
  forbidden in code comments without qualification. When code needs to point at a spec, cite the
  `TG-<DOMAIN>-<NNN>` invariant instead and let the `INVARIANTS.md` row carry the spec reference —
  the catalog is the sanctioned home for spec routing.

## Pre-Existing Errors Are Owned, Not Deferred

When the user asks "подготовь / проверь проект" (or any audit / release / cleanup task), every failing check in the repository is in scope — regardless of whether the cause predates the session.

**Prohibited phrasings:** "это было до меня", "не моё изменение, не трогаю", "pre-existing, обхожу через --filter", "stale, but not introduced by my changes". These reframe ownership and cause CI breakage to surface at merge time instead of fix time.

**Required behaviour:** any failure surfaced by `pnpm -r build`, `pnpm test`, `pnpm lint`, `pnpm format:check`, `cargo build --release`, `cargo test`, `cargo clippy --all-targets --all-features -- -D warnings`, `cargo fmt --check`, `pnpm --filter apps-docs-astro build`, or any equivalent must be either:

1. Fixed in the same session (commit + verify), OR
2. Explicitly recorded as a deferred blocker with: (a) WHY deferral is acceptable, (b) where the follow-up is tracked (TODO marker, issue, roadmap row, audit finding), (c) who owns the fix.

Working around a failure by narrowing scope (`pnpm --filter "./packages/*"` instead of `pnpm -r`) is **never** an acceptable mitigation — it's a bandaid that pushes the problem to CI or the next contributor.

**Pre-merge sanity gate:** before opening a PR / merging / publishing, run at minimum (a fuller release matrix is not tracked in the repository yet, TODO-687): `pnpm install --frozen-lockfile && pnpm -r build && pnpm lint && pnpm format:check && cargo build --release && cargo test --release -p topgun-server --lib`.

## Test Notes

- Rust server tests: `SDKROOT=$(/usr/bin/xcrun --sdk macosx --show-sdk-path) cargo test --release -p topgun-server`
- Integration tests (TS client to Rust server): `pnpm test:integration-rust`
- That default run leaves out the files listed in `tests/integration-rust/opt-in-suites.js` (used by CI too) and prints which and why. That file names the environment variables and the server build each one needs. Run them with `pnpm test:integration-rust:two-binary` (upgrade and rollback against an older server build), `pnpm test:integration-rust:liveness` (needs a server built with the fault-injection feature) and `pnpm test:integration-rust:slow-link` (on Linux needs `sudo sysctl -w net.ipv4.tcp_moderate_rcvbuf=0`, restored afterwards); all three fail, never skip, without what they need. `store-broken` is not opt-in: it runs in the default run against the release binary.
- The server refuses to start when `DATABASE_URL` is set (an empty value counts), because the Postgres backend has been removed; the test harnesses drop it from the environment they pass to the server, and a server started by hand needs it unset.
- Doc tests (G2 gate — every doc snippet run against the real server / type-checked against real types / explicitly skipped with a reason): `pnpm test:docs` (set `RUST_SERVER_BINARY` to a prebuilt binary to skip cargo). Authoring contract: `tests/doc-tests/README.md`. New snippets are picked up automatically — no allowlist; to exclude a block add an explicit `doctest skip reason="…"` directive.
- Run TS tests sequentially in CI to avoid port conflicts: `pnpm test --runInBand`

## Server Operations Reference

The full operator reference is under `packages/server-rust/docs/`. **Read the matching file before you change, configure or explain the behaviour it covers**; the summary below is not enough for that. The files are long: find the heading or the variable with `grep -n` and read that part.

| File | Read it for |
|------|-------------|
| [`CONFIGURATION.md`](packages/server-rust/docs/CONFIGURATION.md) | The variables listed below: default, what each bounds, which values are fatal at startup; replay de-duplication; the startup line |
| [`DURABILITY.md`](packages/server-rust/docs/DURABILITY.md) | WAL fsync policies, what happens while the store refuses writes, write-behind log lines and metrics, WAL growth, exit codes 70, 71 and 72 |
| [`ENCRYPTION_AT_REST.md`](packages/server-rust/docs/ENCRYPTION_AT_REST.md) | Turning encryption on and off, master-key rotation, what is and is not protected, WAL format v3 |
| [`ROLLBACK.md`](packages/server-rust/docs/ROLLBACK.md) | The store migrations, what older binaries do on a newer directory, every rollback procedure, backup |

Variables, by group:

- Store: `TOPGUN_DATA_DIR`, `TOPGUN_REDB_PATH` (the legacy store file and the marker file; while `TOPGUN_DATA_DIR` is unset, its directory also decides where the store lives, so do not just remove it), `TOPGUN_WAL_DIR`, `STORAGE_BACKEND` (`null` keeps nothing), `TOPGUN_ENGINE_CACHE_MB`
- Record cache: `TOPGUN_MAX_RAM_MB`, `TOPGUN_EVICTION_HIGH_PCT`, `TOPGUN_EVICTION_LOW_PCT`, `TOPGUN_EVICTION_INTERVAL_MS`
- Write-behind: `TOPGUN_WRITEBEHIND_FLUSH_INTERVAL_MS`, `TOPGUN_WRITEBEHIND_BATCH_SIZE` (no effect), `TOPGUN_WRITEBEHIND_CAPACITY`, `TOPGUN_WRITEBEHIND_CAPACITY_MB`, `TOPGUN_WRITEBEHIND_SHUTDOWN_TIMEOUT_MS`
- WAL: `TOPGUN_WAL_FSYNC_POLICY`, `TOPGUN_WAL_WATERMARK_STALL_BOUND_MS`, `TOPGUN_OR_DELTA_WAL`
- Journal, TTL, tombstones: `TOPGUN_JOURNAL_ENABLED`, `TOPGUN_JOURNAL_CAPACITY`, `TOPGUN_EXPIRY_SWEEP_INTERVAL_MS`, `TOPGUN_EXPIRY_SWEEP_ROWS_PER_SEC`, `TOPGUN_RECLAMATION_MARGIN_EPOCHS`, `TOPGUN_EPOCH_WIDTH`, `TOPGUN_PRUNE_RECORD`
- Encryption: `TOPGUN_ENCRYPTION_AT_REST`, `TOPGUN_MASTER_KEY_PROVIDER`, `TOPGUN_MASTER_KEY_FILE`, `TOPGUN_MASTER_KEY_PREVIOUS_FILE`
- Network and auth: `PORT`, `TOPGUN_BIND_ADDR`, `JWT_SECRET`, `TOPGUN_NO_AUTH`, `TOPGUN_ALLOW_NO_AUTH_PUBLIC_BIND`, `TOPGUN_JWT_ISSUER`, `TOPGUN_JWT_AUDIENCE`, `TOPGUN_CORS_ORIGINS`, `TOPGUN_TRUSTED_PROXY`, `INSECURE_FORWARD_AUTH_ERRORS`
- Admin: `TOPGUN_ADMIN_USERNAME`, `TOPGUN_ADMIN_PASSWORD`, `TOPGUN_ADMIN_SUBJECTS`, `TOPGUN_ADMIN_DIR`
- Indexes and embeddings: `TOPGUN_INDEX_PATH`, `TOPGUN_VECTOR_INDEX_PATH`, `TOPGUN_EMBEDDING_PROVIDER`, `TOPGUN_EMBEDDING_MODEL`, `TOPGUN_EMBEDDING_BASE_URL`, `TOPGUN_EMBEDDING_API_KEY`, `TOPGUN_EMBEDDING_DIMENSION`, `TOPGUN_VECTOR_MAPS`
- Logging: `RUST_LOG`, `TOPGUN_LOG_FORMAT`
- Tenancy, token expiry, limits: `TOPGUN_TENANT_CLAIM`, `TOPGUN_GUEST_CLAIM`, `TOPGUN_CLOSE_ON_TOKEN_EXPIRY`, `TOPGUN_OP_RATE_PER_SEC`, `TOPGUN_OP_RATE_BURST`

What to know without opening them:

- **The default does not guarantee acked-implies-durable.** `TOPGUN_WAL_FSYNC_POLICY=batched` acks a write without waiting for its fsync, so an operating-system crash or a power loss can lose acknowledged writes (a process crash does not). `per_op` is the policy that guarantees it. Both statements hold for the durable store only: `STORAGE_BACKEND=null` has no WAL and loses everything at a stop. Never state the stronger promise for the default in code, docs or marketing copy.
- **A failed WAL fsync or stream write aborts the process** (exit 134), under every policy. It is never retried.
- **While the node runs, an acknowledged write the store refuses is retried, never dropped** (unless the refusal is one that stops the node, exit 72 below; the write then stays in the WAL for the next start), and a full write-behind buffer refuses new keys with a transient error. Startup recovery is different: a WAL frame the store refuses there is logged and skipped until the next restart, and the node serves the key's previous value (TODO-823).
- **Exit codes.** 72: a flush or drain commit met an I/O error, corruption or an inconsistent row in RocksDB, or a value that cannot be encoded or stored (a restart does not always heal these). 70: the flush task or the watchdog panicked. 71: the shutdown after such a failure failed itself. 1: a refused start, a store that does not open included. A read that meets an I/O error or corruption returns the error and does not stop the node.
- **One server process per data directory; nothing enforces it.** The data directory and the WAL directory are one unit: back up, restore and move them together, with the server stopped by a stop that exits 0 and logs `drained=true`. Before upgrading a node whose store is still the single file at `TOPGUN_REDB_PATH`, copy that file to another disk as well. The lists of indexes are in the data directory by default and are copied with it; a file at a path set with `TOPGUN_INDEX_PATH` or `TOPGUN_VECTOR_INDEX_PATH` needs a copy of its own.
- **A backup of an encrypted store cannot be restored without the master key that wrapped it.** That does not make the backup safe to hand out: record keys, map names and anything written before encryption was turned on can still be in it as plaintext. Keep a retired master key until every backup taken under it has expired. Turning encryption off does not end the need for the key: the store refuses every later start without it.
- **A rollback to a binary built before the RocksDB engine loses, on the server, every write acknowledged since the migration**, and also the acknowledged writes the older binary had not yet stored (WAL frames above the applied watermark) if its last stop before the upgrade was a crash or logged `drained=false`. So stop the older binary with `drained=true` before upgrading. Follow the steps in `ROLLBACK.md`; never delete `engine.redb.pre-rocksdb`, the `.pre-migration` file or the marker file at `TOPGUN_REDB_PATH` without reading it.

**Keep it there.** A new or changed variable, log line, metric, exit code or on-disk format is documented in these files, in the same change as the code. A variable users set also goes into `apps/docs-astro/src/content/docs/reference/server.mdx`. This file gets at most the variable's name in the list above, or a changed line of the summary.

## Simulation Testing

The simulation testing framework provides deterministic testing of distributed behavior under network faults and node failures, without real networking or timers.

### Architecture

- **SimCluster** (`packages/server-rust/src/sim/cluster.rs`) — orchestrates N in-memory nodes with `write`/`read`/`advance_time` convenience methods
- **SimNetwork** (`packages/server-rust/src/sim/network.rs`) — structural fault injection: `partition`, `heal`, `delay`, `reorder` between node pairs
- **SimNode** — single node built via `SimNode::build()`, wiring all 7 domain services with NullDataStore + HashMapStorage

### Running Simulation Tests

```bash
pnpm test:sim
# Equivalent to: cargo test --profile ci-sim --features simulation -p topgun-server -- sim
```

### When to Write Simulation Tests

Changes to domain services under `packages/server-rust/src/service/domain/` should be accompanied by simulation tests that exercise the changed behavior under at least one fault scenario (network partition or node failure). This ensures distributed correctness is validated before merge.

### Proptest Async Bridge

Proptest closures are synchronous, but the simulation harness is async. The bridge pattern uses `block_in_place` + `Handle::block_on` inside `#[tokio::test(flavor = "multi_thread")]` to run async sim code from within sync proptest strategies. The `multi_thread` flavor is required because `block_in_place` panics on a single-threaded runtime.

## Performance Testing

The load harness (`packages/server-rust/benches/load_harness/`) boots a full server instance (all 7 domain services, partition dispatcher, WebSocket handler) in-process, opens N WebSocket connections, and runs configurable scenarios while recording latency with HDR histograms. Results are printed as ASCII tables and optionally written as JSON for CI.

### Modes

- **Fire-and-wait** (default): sends an OpBatch, waits for OP_ACK, and records round-trip latency. Use this to measure end-to-end request latency.
- **Fire-and-forget** (`--fire-and-forget`): sends batches without waiting for acknowledgement. Use this to measure raw push throughput.

### CLI Flags

| Flag | Default | Description |
|------|---------|-------------|
| `--connections` | 200 (50 outside `cargo bench`) | Number of concurrent WebSocket connections |
| `--duration` | 30s (10s outside `cargo bench`) | Total test duration |
| `--interval` | 50ms | Delay between sends per connection |
| `--fire-and-forget` | off | Enable fire-and-forget mode |
| `--json-output` | off | Write results as JSON (for CI consumption) |

### Running Locally

```bash
# Quick smoke test
cargo bench --bench load_harness -- --connections 50 --duration 10

# Full run (default: 200 connections, 30s)
cargo bench --bench load_harness

# Fire-and-forget throughput test
cargo bench --bench load_harness -- --fire-and-forget --interval 0
```

### Baseline Assertions

The harness enforces two pass/fail checks:
- **Acked ratio** >= 80%
- **p99 latency** < 500ms

Both must pass for exit code 0. Baseline thresholds for CI are defined in `packages/server-rust/benches/load_harness/baseline.json`.

### CI Perf-Gate

The `perf-gate` job in `.github/workflows/rust.yml` runs both fire-and-wait and fire-and-forget scenarios (200 connections, 15s each), compares results against baseline.json thresholds using `jq`, and is currently informational (`continue-on-error: true`).

### Flamegraph Profiling

See `packages/server-rust/docs/profiling/FLAMEGRAPH_ANALYSIS.md` for flamegraph methodology, baseline numbers, and hot-path analysis. Flamegraphs use the `release-with-debug` Cargo profile and can be generated with `cargo flamegraph` or macOS Instruments.

### When to Run the Load Harness

Changes to hot-path code should be verified with the load harness before merge:
- Service routing: `service/dispatch/`, `service/middleware/`
- CRDT merge: `service/domain/crdt/`
- WebSocket handling: `network/handlers/`
- Serialization

Run at minimum a fire-and-wait scenario and compare ops/sec against the baseline. Regressions over 20% require investigation or justification in the PR.
