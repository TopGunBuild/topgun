# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

> Versions below 0.12 are pre-release internal milestones — TopGun's public
> history begins at v2.0.0.

## [2.2.3] - 2026-12-30

> A patch of the server, `@topgunbuild/server` 2.2.x, with one security repair.
> Upgrade every server that clients you do not trust can reach. The store format
> is unchanged and no client needs a new version. **2.2.3 does not have every
> security repair of 3.0.0.**

### Security

- **A pattern in a query can no longer end the server or fill its memory** — a
  client that may read one map could send a query with a `regex` that ended the
  server process, or whose matching took far more memory than its size suggests.
  A pattern is now held to limits that rule out both. _Affected:_ every server, 2.0.0
  to 2.2.2, that clients you do not trust can send queries to.
  _To do:_ upgrade; there is no setting that helps instead. What an app may
  notice, in the `regex` and `like` of queries:
  - A pattern longer than 8 KiB matches nothing. The server turns a `like` into a
    `regex` first, so each `%` in it counts double, as does each sign that has a
    meaning in a `regex`, and six bytes are added.
  - A pattern that takes more than 2 MiB once compiled matches nothing; before,
    this was so above 10 MiB. Few patterns come near: `\w{40}` and a `like` with
    2,000 `_` stay below, `\w{150}` and 4,000 `_` do not.
  - As with a pattern that is not valid, the client gets no error: the comparison
    is false. A query then finds no records by it, and under a `not` it finds all
    of them. Every other pattern finds what it found.

  _To do_ where an app uses longer patterns: split them into several joined by
  `or`, or use `in` for a list of values.

  A pattern written in the condition of a policy keeps the limit it had, 10 MiB
  compiled, so your policies decide as before. Only a pattern that a condition
  takes from a record or from the login (`valueRef`) is held to the new limits.
  Above them the comparison is false, as it already was for a pattern that is not
  valid, so **a deny policy with such a condition does not deny**. Write the
  patterns of a deny policy in the policy itself.

### Known, not repaired in 2.2.x

- **A costly query can still delay other clients** — a pattern is still compiled
  for each record it is compared with, so a query with a large pattern over many
  records holds up the queries and searches of others while it runs, as in 2.2.2.
  Reading a large pattern also takes a good deal of memory for a moment, once for
  each thread that does so, so do not run the server at its memory limit.
- Removing one entry of an OR-Map key removes its other entries on the server,
  as described under 2.2.2.

## [2.2.2] - 2026-12-29

> A patch of the server, `@topgunbuild/server` 2.2.x. Upgrade every server that
> clients you do not trust can reach. The store format is unchanged and no
> client needs a new version. **2.2.2 does not have every security repair of
> 3.0.0.**

### Security

- **`POST /sync` needs a valid token on a server with a `JWT_SECRET`** — it
  served requests without one, while the WebSocket of the same server refused
  them. Such a request now gets 401 and nothing of it is applied. _Affected:_
  every server with a `JWT_SECRET`. _To do:_ your own callers of `/sync` must
  send `Authorization: Bearer <token>`; the HTTP mode of the client does so
  already. A server with `TOPGUN_NO_AUTH=1` serves everybody, as before.
- **An empty `TOPGUN_ADMIN_PASSWORD` admits nobody** — an empty value was taken
  as the password. It now counts as not set, and the login answers 500
  `admin password not configured`. _Affected:_ servers where the variable is set
  but empty, as `TOPGUN_ADMIN_PASSWORD=${TOPGUN_ADMIN_PASSWORD:-}` in a compose
  file gives. _To do:_ set a password. **If your server ran with an empty one,
  change `JWT_SECRET` as well:** an admin token from the login is valid for 24
  hours, and the upgrade does not end it. If your app backend signs the tokens of
  your users, give it the new secret at the same time, or their logins are
  refused. All tokens signed with the old secret end, so your users log in again.
  Where `JWT_SECRET` holds a PEM public key, there is nothing to change: such a
  server accepts no token from the login.
- **Records pushed by a reconnecting client go to subscribers only** — the
  OR-Map records a client pushes when it reconnects were sent to every open
  WebSocket, also to one that had not logged in and to one the policies allow no
  read. They now go to the connections with a live query on that map, as
  ordinary writes do, and not back to the client that pushed them. _Affected:_
  apps with OR-Maps. A client that only holds an OR-Map (`client.getORMap(name)`)
  and has no query on it gets such records when it next reconnects. _To do:_
  subscribe to `client.query(name, {})` where they are needed at once. As before,
  a connection that cannot keep up with a large push misses some of them until it
  reconnects.
- **Policies cover topic subscriptions, counter reads and vector searches** —
  a server with policies let every client read every topic and every counter,
  and decided a `VECTOR_SEARCH` message without looking at its map. Each is now a
  `read` of the topic, the counter or the map by its name. (The packaged server
  does not answer `VECTOR_SEARCH` at all, before and after this release; hybrid
  searches were decided by their map already.) _Affected:_ servers with policies;
  without policies, and for clients with the role `admin`, nothing changes.
  _To do:_ **on a server with policies, allow the `read` of every topic and
  counter your app uses.** A refused client is not told: no message of the topic
  arrives, and its request for the counter gets no answer. A client that may
  `write` a counter also receives its value and its later changes, without a
  `read`.

  The permission is an ordinary policy whose `mapPattern` is the name, sent with
  a token of the role `admin`. **Only for servers that already have policies:**
  the first policy of a server denies everything it does not allow, all maps
  included, to every client but admins.

  ```bash
  curl -X POST http://localhost:8080/api/admin/policies \
    -H "Authorization: Bearer $ADMIN_TOKEN" -H "Content-Type: application/json" \
    -d '{"id":"read-chat","mapPattern":"chat.*","action":"read","effect":"allow"}'
  ```

  A pattern is compared segment by segment, split at dots: `chat.*` covers
  `chat.lobby`, but neither `chat`, `chat.lobby.eu` nor `chat/lobby`; `*` alone
  covers every name, maps included. Publishing to a topic and changing a counter
  need `write`, as before. Policies are kept in memory, so send this one again
  after each restart, with the others, and before clients connect: it is checked
  when a client subscribes, and a subscription made earlier stays.

- **A search request that fails no longer ends searches and queries for
  everybody** — some search requests ended a task that all clients of the server
  share, until the restart. A request that fails in this way now ends alone, and
  the server logs it at `ERROR`. A costly query can still delay the searches and
  queries of other clients while it runs. _Affected:_ every server. Search
  requests are also held to limits, which an app may notice:
  - A full-text search returns at most 10,000 results. A larger `limit` counts as
    10,000, and the answer does not say so. A `limit` of 0 returns no results.
  - A hybrid search whose query vector has another length than the vector index
    of the map, or holds `NaN` or infinity, is answered with an error.
  - A live hybrid search whose first search fails is answered with the error and
    is not registered. Before, it got an empty result. The live search of the 2.x
    client does not report the error and stays empty, so look for it in what the
    server sends. _To do:_ correct the request and subscribe again.
- **A search text cannot stop the server, and searched maps no longer use up
  its threads** — some search texts ended the server process or held up the
  searches and queries of all clients, and each map that was searched or had a
  live search kept threads until the restart, also one without a record. A text
  is now held to limits, and only an index that is being written uses threads.
  _Affected:_ every server. What an app may notice, in `search`,
  `searchSubscribe` and the `fullText` part of a hybrid search:
  - Words, `"a phrase"`, `-word`, `AND` and `OR` (in capitals) mean what they
    did. A text with any other operator sign (brackets, `:`, `*`, `~`, `^`, `+`,
    an apostrophe and the like), with `NOT`, with more than 16 words, or that
    cannot be read otherwise is now searched as its words, the first 64
    different ones, and phrases and `-word` lose their meaning in it. So a word
    with an apostrophe is searched as its parts: `machine's` finds every record
    with `machine` or `s`, where it found only records with `machine's`. A
    half-typed `"machine learn` now finds records, where it found none, and
    `title:machine` finds records with either word. The syntax of these signs
    was never documented. _To do:_ nothing for texts that users type; if your app
    builds texts with such signs, send plain words.
  - A text above 4,096 bytes is answered with the error
    `the search text is too long`, and a live search with it is not registered.
    The one-shot searches of the 2.x client reject; its live searches do not
    report the error and stay empty. _To do:_ cut long texts before the search.
  - When the index of a map cannot be written, for example because the system
    gives the server no more threads, live searches of the map get their updates
    later instead of losing them, and a search that needs a new index is answered
    with an error.
- **Large messages before the login are dropped** — on a server with a
  `JWT_SECRET`, a message above 64 KiB from a connection that has not logged in
  is dropped before it is decoded. Nothing changes after the login. _To do:_
  nothing, unless your login message with its token is larger than that.

### Known, not repaired in 2.2.x

- **Removing one entry of an OR-Map key removes its other entries on the
  server** — the server replaces everything it holds under that key by the mark
  of the removed entry. This is so in 2.0.0 to 2.2.2 and is repaired in 3.0.0,
  which is not released yet. _What helps:_ keep one entry per key, or an LWW-Map
  with a key for each entry, where entries are removed one by one.

## [2.0.0] - 2026-05-23

> First general-availability release of TopGun v2. Complete rewrite from the v1
> gun.js port. New Rust server, new client API, embedded backend by default,
> single-node production-ready.

### Breaking Changes

- **SDK API unified on `.subscribe` / `.onDelta`** — removed the old per-handle
  observe/onChange variants. `client.getMap(name).subscribe(fn)` returns an
  unsubscribe handle on both LWW and OR maps.
- **`TopGunClient` is now generic** — `new TopGunClient<TSchema>({...})`. Map
  and query accessors narrow types from the schema. Untyped (no generic) still
  works.
- **`TopGun` facade removed** — import and instantiate `TopGunClient` directly.
- **`@topgunbuild/client` IDBAdapter export removed** — use
  `@topgunbuild/adapters/IDBAdapter` (memory-first queueing implementation).
- **Server binary renamed `test-server` → `topgun-server`** — `cargo run --bin
  topgun-server --release` everywhere. The Docker image artifact path was
  already `/usr/local/bin/topgun-server`.
- **`JWT_SECRET` is required** — the server refuses to boot with the previous
  baked-in default and exits with a clear error if neither `JWT_SECRET` nor
  `TOPGUN_NO_AUTH=1` is set.
- **`@topgunbuild/client` `client.executeOnKey` / `executeOnKeys` and
  `ConflictResolverClient.register` / `unregister` / `list` now throw** —
  server-side custom entry processors and conflict resolvers require a WASM
  sandbox that is on the v2.x roadmap. Built-in CRDT merge logic and
  `useMergeRejections` / `ConflictResolverClient.onRejection` are unchanged.
- **`useEntryProcessor` and `useConflictResolver` React hooks removed.**
- **Default storage backend is embedded redb** (`STORAGE_BACKEND=redb`).
  Postgres still works via `STORAGE_BACKEND=postgres` + `DATABASE_URL`.
  The legacy SQLite server adapter was removed.

### Added

#### Embedded Storage (redb)
- **redb default** — server writes survive restart with no external
  dependency. File location configurable via `TOPGUN_REDB_PATH`
  (default `./topgun.redb`).
- **Production defaults for in-memory cache + write-behind buffer** —
  `TOPGUN_MAX_RAM_MB`, `TOPGUN_EVICTION_HIGH_PCT`, `TOPGUN_EVICTION_LOW_PCT`,
  `TOPGUN_EVICTION_INTERVAL_MS`, `TOPGUN_WRITEBEHIND_FLUSH_INTERVAL_MS`,
  `TOPGUN_WRITEBEHIND_BATCH_SIZE`, `TOPGUN_WRITEBEHIND_CAPACITY`. See
  `CLAUDE.md` for ranges.
- **`TOPGUN_CORS_ORIGINS`** — comma-separated env var to enable browser
  cross-origin access (default deny-all).
- **Scalar index startup rebuild** with durability-before-ack contract.

#### Client SDK
- **`NullConnectionProvider`** — `TopGunClient` boots without a `serverUrl`
  for pure local-only apps.
- **`AuthRequiredError`** + `TopGunClientConfig.onAuthRequired` callback —
  when the server sends `AUTH_REQUIRED` with no token configured, the
  client now logs warn + invokes the callback instead of parking silently.
- **`useSyncState`** + `useMapWithSyncState` + `useORMapWithSyncState`
  React hooks for surface-level write-concern UX.
- **`RecordSyncStateTracker`** in `SyncEngine`.

#### Tooling
- **`create-topgun-app`** — `npx create-topgun-app my-app` scaffolds a
  working Vite + React + TopGun app with a hook-first todo demo.
- **Docker images on GHCR** — `ghcr.io/topgunbuild/topgun-server:latest`
  (multi-arch linux/amd64 + linux/arm64).
- **`@topgunbuild/mcp-server`** — MCP server for Claude Desktop and Cursor.
  Exposes eight tools (`topgun_query`, `topgun_mutate`, `topgun_search`,
  `topgun_subscribe`, `topgun_schema`, `topgun_stats`, `topgun_explain`,
  `topgun_list_maps`).

#### Cluster (single-node stable; cluster-mode partition-routing in progress)
- **Quorum-election state machine** replacing the discover-then-join protocol.
- **Cluster member lifecycle fixes** — `MemberAdded` events, disconnect on
  `MemberRemoved`, rejoin deduplication, no-auth bypass for dev clusters.

#### Docs
- New migration guides: Firebase, Y.js, Replicache, Supabase Realtime.
- New `/docs/guides/security` and `/docs/guides/mcp-server` guides.
- Roadmap, FAQ, troubleshooting, benchmarks rebuilt.
- `building-with-ai.mdx` AI Builder Guide with hook-first canon + MCP snippets.
- `llms.txt` + `llms-full.txt` for AI assistants.
- "Coming from X" comparison landing component.
- `SECURITY.md` responsible-disclosure policy.

### Changed

- Hero / landing positioning to outcome-first: "Build real-time apps that work
  offline."
- Landing fork (`landing-astro-next`) merged into the unified `docs-astro` app.
- Performance benchmarks: fire-and-forget reported as 483K ops/sec
  (corrected from a retired 560K figure).
- `TopGunClient.close()` is now async; all callers updated.

### Fixed

- 3 critical npm advisories in the prod dep tree resolved by bumping
  `better-auth >= 1.4.17` (2FA bypass), `@clerk/clerk-react >= 5.61.6`
  (middleware bypass), and forcing `fast-xml-parser >= 5.3.5` via pnpm
  override (RSS DOCTYPE bypass via `@astrojs/rss`).
- `ClusterState::update_view` made monotonic to prevent stale-view clobber.
- `topgun-server --port` default normalized to 8080; `--port 0` honored for
  ephemeral allocation in tests.
- `STORAGE_BACKEND=null` propagated through cluster spawn env (cluster test
  stability).
- Numerous cluster-routing teardown fixes (await `pool.close()`,
  `verifier.close()`, `removeNode` promises).
- `@topgunbuild/client` `pino-pretty` redirected to stderr.
- `apps/admin-dashboard` Server-Unavailable overlay no longer displays a
  non-existent `cargo run --bin topgun-server` command (the name now
  matches the actual binary).
- `apps/docs-astro/src/content/docs/guides/index.mdx` rewritten to list only
  guides that actually exist (was 22 cards, 9+ pointed at 404).
- 13 stale code samples in docs-astro corrected (`map.getAll()`, `auth: {token}`,
  `useTopic` destructuring, `create({...})`, `client.getTopic`, `cargo run --bin
  test-server`, landing "one binary" claim, `IDBAdapter('my-app')`, port 8090,
  `topgun_get/set`, quick-start slug).
- 14 SPEC-NNN references removed from `packages/server-rust/src/` to honor
  the CLAUDE.md code-comments convention.

### Removed

- **`TopGun` facade** and `TopGun.test.ts`.
- **`@topgunbuild/client` `IDBAdapter` re-export** (use `@topgunbuild/adapters`).
- **Legacy SQLite server adapter** (`BetterSqlite3Adapter`) — superseded by redb.
- **`WHITEPAPER.md`, `MIGRATION.md`, `TESTING.md`, `TODO_NEXT.md`** — outcome-
  level positioning conflicted with `CLAUDE.md`; superseded by docs-astro.
- **`specifications/` directory** (15 monolithic spec files) and `docs/`
  directory (4 legacy markdown pages) — content fully ported to
  `apps/docs-astro/`.
- **`start-clerk-server.sh`** — TS-server-era leftover; the notes-app README
  was rewritten to use `pnpm start:server` directly.
- **`scripts/analyze-bottlenecks.md`** — referenced a non-existent
  `profile-server.sh` and cited stale benchmark numbers.
- **`apps/docs-astro/src/content/blog/conflict-resolution-beyond-lww.mdx`** —
  blog promoted a feature whose backend (WASM sandbox) is on the roadmap.
- **Personal Cloudflare account_id and `easysolpro.workers.dev` URLs** stripped
  from `examples/push-worker`, `examples/storage-worker`, `examples/notes-app`.
- Dead `Hero.tsx` from landing (zero imports).
- 488 phase/spec/bug references from code comments (CLAUDE.md convention).

### Legal

- Apache ICLA at `.github/CLA.md`; cla-assistant.io bot enforcement.
- Grandfathered committers snapshot at `legal/GRANDFATHERED_COMMITTERS.md`.

### Tests

- Parallel 3-node cluster bootstrap integration tests with `serial_test`
  annotation for shared-port suites.
- Cluster failover, partition-routing, rebalance k6 scenarios.
- 4 Jest scaffold tests for `create-topgun-app`.

---

## [0.11.0] - 2026-02-07

### Added

#### HTTP Sync Protocol (`@topgunbuild/core`, `@topgunbuild/client`, `@topgunbuild/server`)
- **Stateless HTTP sync** — new `POST /sync` endpoint enables CRDT synchronization without WebSocket connections, designed for serverless environments
- **`HttpSyncProvider`** — client-side connection provider that translates sync operations into HTTP POST requests with configurable polling interval (`pollIntervalMs`)
- **`AutoConnectionProvider`** — automatically selects WebSocket or HTTP transport with transparent fallback after configurable retry attempts (`maxWsAttempts`)
- **`HttpSyncHandler`** — lightweight, stateless server-side handler for processing sync requests in serverless functions (Vercel Edge, AWS Lambda, Cloudflare Workers)
- **HTTP sync Zod schemas** — `HttpSyncRequestSchema` and `HttpSyncResponseSchema` for request/response validation with msgpackr serialization
- **Delta computation via HLC** — efficient timestamp-based filtering using `HLC.compare()` instead of Merkle tree round-trips

#### Deterministic Simulation Testing (`@topgunbuild/core`)
- **`VirtualClock`** — injectable time source for deterministic test execution
- **`clockSource` injection** — HLC, LWWMap, and ORMap now accept pluggable clock sources
- **DST infrastructure** — `SeededRNG`, `VirtualNetwork`, `InvariantChecker`, `ScenarioRunner` exported from core package

#### Query Optimizer Enhancements (`@topgunbuild/core`)
- **Point lookup optimization** — `QueryOptimizer` detects equality filters on indexed fields and generates `PointLookupStep`/`MultiPointLookupStep` execution plans
- **Network-aware cost model** — distributed query cost estimation accounting for network latency, partition count, and data transfer
- **Index hints** — `QueryOptions.indexHints` allows explicit index selection (`force`, `prefer`, `ignore`) for query planning

### Fixed
- **server**: Correct `HttpSyncError` field types and add optionality markers
- **server**: Preserve TLS status message in HTTP sync handler
- **client**: Align `requestTimeoutMs` default with spec (30s)
- **core**: Consolidate `ClockSource` interface to single definition

### Documentation
- Serverless deployment guide with Vercel Edge, AWS Lambda, and Cloudflare Workers examples
- `HttpSyncProvider` and `AutoConnectionProvider` API reference
- `POST /sync` endpoint reference with request/response schemas
- HTTP Sync section in transport decision guide
- "TopGun Goes Serverless" blog post
- "Merkle Trees & Delta Sync" blog post

---

## [0.10.1] - 2026-01-20

### Fixed
- Minor fixes and stability improvements

---

## [0.10.0] - 2026-02-04

### Breaking Changes

- **client**: Remove deprecated `ClusterClient.sendMessage()` - use `send(data, key)` instead
- **core**: Remove legacy constructor from `QueryOptimizer` - use options object
- **core**: Remove legacy array format from `CRDTDebugger.importHistory()` - use v1.0 format

### Added

#### Observability & Debugging
- **CRDTDebugger** - Full CRDT operation recording, replay, conflict detection, and export (JSON/CSV/NDJSON)
- **SearchDebugger** - BM25 TF-IDF breakdown, RRF rank contributions, timing analysis
- **PrometheusExporter** - Comprehensive metrics: connections, operations, CRDT merges, sync, cluster, storage, queries
- **Grafana Dashboard** - Pre-built dashboard JSON for TopGun monitoring

#### Admin Dashboard
- **SetupWizard** - 6-step guided setup for new deployments
- **DataExplorer** - Browse and edit map data with JSON editor
- **QueryPlayground** - Monaco editor with Cmd+Enter execution
- **ClusterTopology** - Visual cluster ring and partition distribution
- **CommandPalette** - Cmd+K quick navigation
- **Settings** - Hot-reloadable runtime configuration
- **Login/Auth** - JWT-based admin authentication

#### Distributed Search & Subscriptions
- **ClusterSearchCoordinator** - Scatter-gather distributed FTS with RRF merge
- **DistributedSubscriptionCoordinator** - Live query subscriptions across cluster nodes
- **QueryCursor** - Cursor-based pagination for distributed queries
- **SearchCursor** - Cursor-based pagination for distributed search
- **CLUSTER_SEARCH_REQ/RESP** - New cluster protocol messages
- **CLUSTER_SUB_REGISTER/UPDATE** - Distributed subscription protocol

#### CLI & Developer Experience
- **CLI Commands** - `topgun doctor`, `setup`, `dev`, `test`, `config`, `cluster`, `debug:crdt`, `debug:search`
- **BetterSqlite3Adapter** - SQLite storage adapter for server-side persistence
- **DevContainer** - VS Code/Codespaces development environment
- **Docker Compose Profiles** - `admin`, `monitoring`, `dbtools` profiles

#### Infrastructure
- **Environment Validation** - Zod schema for server configuration
- **TOPGUN_DEBUG_ENDPOINTS** - Security control for debug endpoints (disabled by default)
- **foreignKeyMap** - Custom database schema support for better-auth adapter

### Changed

- **server**: Refactor DistributedSubscriptionCoordinator into focused coordinators (Base, Search, Query)
- **server**: Wire SearchCoordinator.dispose() into LifecycleManager for timer cleanup
- **server**: Extract handlers from ServerCoordinator into domain modules
- **core**: Split schemas.ts (1160 lines) into domain-focused modules
- **core**: Structured logging with pino throughout codebase

### Removed

- Dead code from ServerCoordinator (~1,263 lines)
- Phase/Spec/Bug references from code comments (488 occurrences)
- `jest.retryTimes` from flaky tests (proper fixes applied)

### Fixed

- Timer cleanup in SearchCoordinator preventing memory leaks
- Type safety improvements across client message handlers
- WebCrypto polyfill for consistent test environment

### Tests

- CLI command tests (28 tests covering all commands)
- 1814 tests in core package
- Cluster E2E tests for partition routing, node failure, replication

## [0.9.0] - 2026-01-06

### Added

#### MCP Server Package
- **@topgunbuild/mcp-server** - New package enabling AI assistants (Claude Desktop, Cursor) to interact with TopGun databases via Model Context Protocol (MCP)
- Query, mutate, and search data using natural language
- Full-text hybrid search (BM25 + exact matching)
- Real-time subscriptions for watching changes
- Schema inspection and query explanation
- HTTP and stdio transports
- Security controls: restricted maps, read-only mode, auth tokens

#### Documentation
- Comprehensive MCP Server guide

## [0.8.1] - 2026-01-05

### Added

#### Hybrid Search with RRF Fusion (Phase 12)
- **Reciprocal Rank Fusion (RRF)** for merging search results from multiple sources
- **QueryExecutor** with parallel FTS + filter execution
- **LiveFTSIndex** for live hybrid query updates
- **HybridQueryHandle** for client-side hybrid queries
- **useHybridQuery** React hook for faceted search UIs
- **_score sorting** for relevance-based results

#### New Predicates
- FTS: `match()`, `matchPhrase()`, `matchPrefix()`
- Filters: `eq()`, `gt()`, `lt()`, `gte()`, `lte()`, `contains()`
- Logical: `and()`, `or()`

## [0.8.0] - 2026-01-04

### Added

#### Full-Text Search (Phase 11)
- **BM25 Ranked Search** - Industry-standard relevance algorithm with Porter stemming and 174 English stopwords
- **Server-side FTS Indexes** - Centralized indexes with automatic updates on data changes
- **Live Search Subscriptions** - Real-time search results with delta updates (ENTER/UPDATE/LEAVE events)
- **useSearch React Hook** - Easy integration with debounce support for search-as-you-type UIs
- **O(1) Live Updates** - scoreSingleDocument optimization for 1000x faster live search updates
- **Notification Batching** - 16ms batching window to prevent update storms

### Performance
- scoreDocument (1K docs): 1000× faster
- scoreDocument (10K docs): 10000× faster

## [0.7.0] - 2026-01-01

### Added

#### Cluster Replication (Phase 10)
- **ReplicationPipeline** - Async and sync replication with configurable consistency levels (EVENTUAL, QUORUM, STRONG)
- **Gossip Protocol** - Automatic cluster member discovery
- **Partition-aware routing** - Direct operations to partition owners

#### Anti-Entropy Repair
- **MerkleTreeManager** - Efficient hash-based data verification using Merkle trees
- **RepairScheduler** - Automated periodic repair with configurable scan intervals
- **Bucket-level comparison** - Minimizes network traffic

#### Failover Handling
- **PartitionReassigner** - Automatic partition rebalancing on node failure
- **Phi Accrual Failure Detector** - Adaptive failure detection
- **ReadReplicaHandler** - Support for reading from replica nodes

#### Documentation
- New "Cluster Replication" guide

### Tests
- 38 E2E cluster tests covering replication, failover, and partition routing

## [0.6.0] - 2025-12-31

### Added

#### Lazy Index Building (Phase 9.01)
- `LazyHashIndex`, `LazyNavigableIndex`, `LazyInvertedIndex` classes
- Deferred index construction until first query for fast startup
- Progress callbacks for index materialization
- `lazyIndexBuilding` option in `IndexedLWWMap`

#### Attribute Factory (Phase 9.02)
- `generateAttributes<V>()` with curried type inference
- `attr()` and `multiAttr()` helper functions
- `createSchema<V>()` fluent builder
- Nested path support (e.g., `'address.city'`)

#### Compound Index Auto-Detection (Phase 9.03)
- `CompoundIndex` class for multi-attribute O(1) lookups
- Compound query tracking in `QueryPatternTracker`
- Compound index suggestions in `IndexAdvisor`
- Automatic `CompoundIndex` usage in `QueryOptimizer`

### Tests
- 140+ new tests for Phase 9 features
- 1264 total tests in core package

## [0.5.0] - 2025-12-30

### Added

#### Query Engine (Phase 7)
- **HashIndex** - O(1) equality lookups
- **NavigableIndex** - O(log N) range queries with SkipList-based SortedMap
- **QueryOptimizer** - Cost-based query planning with automatic index selection
- **StandingQueryIndex** - Pre-computed results for live queries
- **ResultSet Pipeline** - Lazy, composable query results

#### Full-Text Search Foundation (Phase 8.01)
- **InvertedIndex** - Token-based indexing for text search
- New query predicates: `contains`, `containsAll`, `containsAny`
- Configurable tokenization with filters (lowercase, stop words, min length)
- Multi-value attribute support

#### Adaptive Indexing (Phase 8.02)
- **QueryPatternTracker** - Runtime statistics collection
- **IndexAdvisor** - Intelligent index suggestions based on query patterns
- **AutoIndexManager** - Optional automatic index creation
- **DefaultIndexingStrategy** - Auto-index scalar fields

#### New Classes
- `IndexedLWWMap` - LWWMap with index support
- `IndexedORMap` - ORMap with index support

### Performance
- Equality queries: **100-1000× faster** than full scan
- Range queries: **O(log N)** instead of O(N)
- Text search: Sub-millisecond on 100K+ documents

## [0.4.0] - 2025-12-28

### Added

#### New CRDTs and Data Structures
- **PN Counter** (Phase 5.2) - Positive-Negative counter CRDT supporting increment/decrement operations with eventual consistency
- **Event Journal** (Phase 5.04) - Append-only event log for event sourcing patterns with full CRDT synchronization
- **Entry Processor** (Phase 5.03) - Atomic server-side map operations with sandboxed execution via isolated-vm

#### API Enhancements
- **Custom Conflict Resolvers** (Phase 5.05) - Register custom conflict resolution strategies for domain-specific merge logic
- **Delta Updates for Subscriptions** (Phase 5.1) - Incremental updates instead of full data snapshots for improved performance
- **Offline Persistence for PNCounter** (Phase 5.02) - Full offline support for counter operations

#### React Hooks
- `usePNCounter` - Hook for working with PN Counter in React applications
- `useEventJournal` - Hook for subscribing to Event Journal streams
- Enhanced `useQuery` with delta update support

#### Documentation
- PNCounter guide and API reference
- Entry Processor guide and API reference
- Event Journal guide and API reference
- Conflict resolution blog post with ML/AI integration examples

### Fixed
- **react**: Added `maxChanges` option to prevent memory leaks in change tracking
- **server**: Mark isolated-vm as external for bundling
- **server**: Add production warning when isolated-vm is unavailable

### Changed
- **client**: Replace console.log with logger in QueryHandle for better debugging

## [0.3.0] - 2025-12-25

### Added
- Phase 4 completion: Cluster support with split-brain protection
- FailureDetector and FencingManager for cluster resilience
- Cluster Client documentation

### Fixed
- Test alignment with current implementation

## [0.2.1] - 2025-12-24

### Fixed
- Minor bug fixes and stability improvements

## [0.2.0] - 2025-12-23

### Added
- Phase 0 complete: Core CRDT implementation
- LWWMap and ORMap with HLC timestamps
- MerkleTree for efficient delta sync
- Basic client-server synchronization
