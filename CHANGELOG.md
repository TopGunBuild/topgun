# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

> Versions below 0.12 are pre-release internal milestones — TopGun's public
> history begins at v2.0.0.

## [Unreleased]

- **Upgrade the server first, then the clients.** A 3.0 client works with a 2.x server, which goes on
  dropping a query it cannot read.
- **Changed (breaking, client): cluster mode is experimental and has its own entry,
  `@topgunbuild/client/cluster`.** An app without a cluster changes nothing and loads 6 KB less, gzipped.
  With a cluster, make the connection yourself and pass it in place of `cluster`:

  ```typescript
  // before
  const client = new TopGunClient({ cluster: { seeds: ['ws://node1:8080'] }, storage });

  // after
  import { ClusterClient } from '@topgunbuild/client/cluster';
  const cluster = new ClusterClient({ seedNodes: ['ws://node1:8080'] });
  const client = new TopGunClient({ connection: cluster, storage });
  ```

  The client connects it and closes it, and each client needs one of its own. `cluster: { ... }` now
  throws and says what to write. The first `ClusterClient` logs one warning;
  [what cluster mode does not do yet](https://topgun.build/docs/reference/client#cluster-mode) is in the
  client reference.

  | Before | After |
  |---|---|
  | `cluster: { seeds }` | `connection: new ClusterClient({ seedNodes: seeds })` |
  | `smartRouting: false` | `routingMode: 'forward'` (the default is `'direct'`, which `ClusterClient` itself had not) |
  | `partitionMapRefreshMs: n` | `routing: { mapRefreshIntervalMs: n }` |
  | `connectionTimeoutMs: n` | `connectionPool: { connectionTimeoutMs: n }` |
  | `connectionsPerNode`, `retryAttempts`, and `enabled` and `maxConnectionsPerNode` of `ClusterClient` | gone; no code read them |
  | `import { ClusterClient } from '@topgunbuild/client'` | from `@topgunbuild/client/cluster` |
  | `ConnectionPool`, `PartitionRouter` and their types, `ClusterClientEvents`, `ClusterRoutingMode`, `TopGunClusterConfig`, `DEFAULT_CLUSTER_CONFIG` | no longer exported |
  | `client.isCluster()` | gone; your app made the connection |
  | `client.getConnectedNodes()`, `isRoutingActive()`, `refreshPartitionMap()` | the same methods of `cluster` |
  | `client.getPartitionMapVersion()` | `cluster.getRouterStats().mapVersion` |
  | `client.getClusterStats()`, `getClusterHealth()` | `cluster.getRouterStats()`, `cluster.getHealthStatus()` |

- **Removed (breaking, client): `ClusterClient.setAuthToken`.** Set the token on the client:
  `client.setAuthToken(token)`, `setAuthTokenProvider` or `auth`. The cluster connection sent a token of
  its own beside the client's on the same socket, and a server refuses the second user there, again and
  again.
- **Fixed (client): a cluster client connects again, as a single-server client does,** after an idle
  time, a silent network, an outage of any length, a refused or a new login and `resetConnection()`.
  Before, it stayed without a connection and mostly said `CONNECTED`. `connectionTimeoutMs` has an effect.
- **Changed (mcp-server): `topgun_stats` no longer shows `Mode: Single Server`** and has no cluster
  block. The MCP server is given one address.
- **Fixed (client, react): a journal subscription lasts until you end it.** One made with
  `getEventJournal().subscribe()` or `useEventJournal` before the client was connected never brought an
  event, and after a reconnect every one went silent. Events of the time without a connection still do
  not come; [the client reference](https://topgun.build/docs/reference/client#event-journal) says how to
  see and read what is missing. A listener that ends itself and subscribes again is no longer called for
  ever for one event.
- **Removed (breaking, client, react): `fromSequence` of a journal subscription and
  `getLatestSequence()`,** from `getEventJournal()` and `useEventJournal`. Neither did what its name says:
  no server since 0.12 reads `fromSequence`, and `getLatestSequence()` gave the oldest number the server
  still held. For events from now on, subscribe. For those you missed, call `readFrom(last.sequence, limit)`
  with the last event you saw, or `readMapEvents` for one map. If the answer begins with that event, the
  rest is what you missed, of all types; if not, the gap cannot be closed.
  [The client reference](https://topgun.build/docs/reference/client#after-a-reconnect) has the code.
- **Fixed (client and server): a map you open holds what the server has, and gets every change
  (`TG-SYNC-006`).** A map opened with `getMap`, `getORMap`, `useMap` or `useORMap` after the client had
  connected stayed empty until the next connection, and a map without a live query on it got no changes
  of other clients at all. Both now work without a query, until the client disconnects; after a reconnect
  the map catches up. The advice of 2.2.2 to add `client.query(name, {})` for an OR-Map is no longer
  needed. The exceptions, and what else changes:
  - **A removed key can stay on a device.** A key of an LWW map (`getMap`, `useMap`) that the device has
    stored stays there if it was removed while the device was not connected, or before the server took up
    the device's request for the map on this connection. So a device that was connected all day can still
    show a removed key, if the app opens the map only after the remove.
  - **A device can lose sight of its own newer value** in an LWW map: if another client removes a key and
    the news of it arrives late, after this device has written the key again and the server has
    confirmed that write, the key disappears from this device until its next connection. The server and
    the other devices have the value.
  - **Many clients can connect at once.** The sync requests of a client now wait for their turn on the
    server, where a busy server used to refuse them and part of a map stayed missing. One that fails all
    the same is sent again, after 1 second at first and up to 30 seconds later. Only a refusal that cannot
    change, such as a missing permission, is not repeated: the client logs it once for the map. Clients
    of version 2.x wait for their turn too, but do not send a failed request again. Many 2.x clients that
    open a large OR-Map for the first time at once may reconnect once.
  - **A device no longer sends back what it has just received** when an OR-Map is synced. It sends the
    keys of which it holds something the server did not list.
  - **Permissions are checked when a map, a query or another subscription is opened.** If you change a
    policy later, a connected client keeps getting the changes of what it already has open; for those the
    change takes effect at its next connection. This now holds for every map it has open, not only for
    its queries.
  - **More events reach a client:** it now gets every change of each map it has open, and of every OR-Map
    the device has ever stored, because the client opens those at each connection. An app that keeps one
    OR-Map per chat room follows every room the device has visited, not only the one on the screen. A
    client too slow for the changes of an OR-Map is disconnected and catches up, as before with a query.
  - **A map you open only to write,** such as with `useMutation`, the MCP tool `topgun_mutate` or the
    better-auth adapter, is loaded and followed too.
  - Over a WebSocket to one server, 3.0 on both sides. A 2.x client gets the changes of the maps it opened
    before it connected. With a 2.x server a map opened late gets its content, but changes only while a
    query on it is open.
- **Security (server, breaking): `POST /sync` requires a token when the server has a `JWT_SECRET`
  (`TG-AUTH-003`).** Before, a request without a valid token was served as an anonymous caller and could
  read and write every map that no policy closed to it. This holds for every 2.x server before
  2.2.2, which repairs it too: until you upgrade, block `/sync` at your proxy if you do not use it. A client with a missing or expired token
  now gets 401, also one whose `Authorization` scheme is not written `Bearer`. At `DEBUG`
  the server's log shows each 401, and the reason when a token was read and refused. For visitors
  without an account, mint guest tokens. `TOPGUN_NO_AUTH` servers are unchanged.
- **Fixed (client and server): queries work over HTTP (`TG-LIVE-006`).** With `HttpSyncProvider` no
  result ever reached its handle, and a query without `where` kept the client disconnecting. A live query
  is now asked again with every poll, with every option it has over a WebSocket, and a refusal reaches
  `onError`. Every poll sends the whole result, so keep such queries few and small. Both sides need 3.0;
  with a 2.x server a query ends in an error that says so. The client also says once, in a warning, when
  something needs a WebSocket, such as a topic or a search.
- **Changed (breaking, server): the `queries` and `queryResults` of `POST /sync`** are the payloads of
  `QUERY_SUB` and `QUERY_RESP`: rows are `{key, value}`, at most 10,000 of them, and an error stands in the
  query's own result instead of `errors`. `filter` and `offset` are gone: use `query.where` and
  `query.cursor`, which needs a `sort` and a `limit`. All queries of one request have 20 seconds together.
- **Changed (client): any good answer clears a query's error.** Before, only one after a new subscription
  did. The same error again no longer calls `onError`, also when a query is refused again after a
  reconnect.
- **Changed (breaking, core, types): `sort` in `QuerySchema` is a list of `{ field, direction }`,** as it
  goes over the wire. It was a record, so `QuerySchema`, `QuerySubMessageSchema` and
  `HttpSyncRequestSchema` refused what the client sends. The `sort` of `client.query` is unchanged.
- **Removed (breaking, client): the option `syncMaps`** of `HttpSyncProvider` and
  `AutoConnectionProvider`. It never had an effect: no Rust server sends the changes of maps over HTTP, as
  the pages said. Delete it, and read with a query.
- **Removed (breaking, core): the parts of the `/sync` schemas that no server filled or read:**
  `SyncMapEntry`, `MapDelta`, `DeltaRecord`, `HttpSearchRequest` and `HttpSearchResult`, and, replaced by the
  payloads above, `HttpQueryRequest` and `HttpQueryResult`, each with its schema (`SyncMapEntrySchema` and
  so on). `HttpSyncRequest` has no `syncMaps` and `searches` any more, `HttpSyncResponse` no `deltas` and
  `searchResults`.
- **Changed (breaking, core and client): a filter means the same offline and on the server
  (`TG-PRED-001`).** Before, the first list from the device, `evaluatePredicate` and your own
  unconfirmed writes followed other rules than the server's answer, so rows appeared and vanished
  again. The device now follows the server:
  - **Nested fields work:** `Predicates.equal('address.city', 'Kyiv')`, and the same path in `where`. A
    dot always means a step, so a field whose own name contains a dot can no longer be named.
  - `notEqual`, comparisons and `isIn` no longer match a field that is null or missing.
    `equal(field, null)` matches nothing: use `isNull`. `undefined` as a value matches nothing.
  - Numbers are not compared with text, and booleans have no order. Arrays and objects are equal if
    their content is. `evaluatePredicate` holds a `Date`, `Map` or `Set` equal to nothing.
  - **`contains` is case-sensitive** and also finds an element of an array; a value that is not a text
    finds elements only. With a server it never worked: the query got no answer. For a search without
    case use `like`.
  - **`containsAll` and `containsAny` work on arrays only.** For words in a text combine `contains`
    with `and` / `or`.
  - New: `Predicates.startsWith` and `Predicates.endsWith`, literal and case-sensitive.
  - In `like`, `*` and `?` are ordinary characters; on the device they matched too much, or threw.
- **Fixed (adapter-better-auth): `contains`, `starts_with` and `ends_with` took characters of the value
  as wildcards.** A `deleteMany` for a name containing `a*` or `%` deleted every row of the table, and
  `_` matched any character. They are now literal, and `mode: 'insensitive'` is honoured; without it they
  are case-sensitive, as better-auth defines it. As with its SQL adapters, `ne` and `not_in` no longer
  return rows without the field. **You see it in the admin plugin:** the search in the list of users
  distinguishes upper and lower case, and the filter `ne` on `banned` leaves out users who have no such
  field; ask for `eq` null as well. **A field renamed to a name with a dot**
  (`fields: { email: 'contact.email' }`) can no longer be filtered by, because a dot is a step into an
  object: such a request, a sign-in included, now throws an error that names the field. Rename the field
  and write its rows again before you upgrade.
- **Fixed (client, react, server): `where: { owner: undefined }` returned every row.** With a 3.0
  client it returns none; a 2.x client still sends the query without the condition, so update the
  clients. `where: { owner: null }` returns none either: use `isNull`. `useQuery` kept the
  rows of the query before when only an `undefined` was added.
- **Fixed (server): a query with both `where` and `predicate`** was answered by `where` alone and updated
  by `predicate` alone. Both must hold now. A nested path in `where`, and `_key` in a filter, gave rows
  that left the list at their next change. `_key` in a query's filter is always the key of the record,
  also offline: a field of your own with that name can no longer be filtered by there. `where: {}`
  now matches every record live and over HTTP `/sync` too, also one that is not an object.
- **Fixed (client): `lock()` returned `true` when another client held the lock (`TG-LOCK-001`).** Client
  locks excluded nobody. It now returns `false`, and also at once when the connection is lost while it
  waits. `isLocked()` turns `false` when the lock's time is over or the connection is gone; before, it
  stayed `true` until `unlock()`. A `ttl` that is not above 0 is refused without asking the server.
  Clients of 2.x still believe that they hold a refused lock: update them all.
  `SyncEngine.requestLock()` now rejects when the lock is refused; it resolved with `false`.
- **Fixed (client): PN counters sync (`TG-CNT-001`).** The client named the fields differently from the
  server, so no increment left the device. **After the update each device sends what it has counted
  since it was installed, so a counter can jump at first. This includes what earlier users of the same
  device counted.** Changes made offline are sent at the next connect. Two tabs no longer overwrite each
  other's stored counts, except within the same few milliseconds, and a configured `nodeId` no longer
  makes a counter lose increments. Stored counts that cannot be read, as with a wrong passphrase of the
  `EncryptedStorageAdapter`, are no longer overwritten. The server keeps counters in memory: after a
  restart they come back from the clients that open them. Use them for tens of clients at a time.
- **Changed (core): `PNCounterImpl.addAndGet` throws a `TypeError` when the count would not be a finite
  number.**
- **Fixed (server): results of `client.search`, `client.searchSubscribe` and `useSearch` hold the record
  (`TG-SRCH-001`).** `value` was always `null`, so `result.value.title` threw. Live updates bring the
  record too. With a 2.x server it stays `null`: upgrade the server first. For a key of an OR-Map it is
  `null`. Answers are larger now: set `limit` to what you show. A `limit` above 10,000 counts as 10,000.
- **Changed (server): what a search text may hold (`TG-SRCH-003`).** Words, `"a phrase"`, `-word`, `AND`
  and `OR` keep their meaning. A text with another operator sign (brackets, `:`, `*`, `~`, `^`, `+`),
  with `NOT` or with more than 16 words is searched as its words; until now that was undocumented
  syntax, or found nothing. So `machine's` and a half-typed `"machine learn` now find records. A text
  above 4,096 bytes is refused.
- **Fixed (server): the text index of a map that is not written uses no threads.** If an index cannot be
  written for a while, live searches now get those writes later, and the log has one `ERROR` line for
  each partition with writes to a map that has a live search. A write that found the queue of the index
  full is found by the next search.
- **Fixed (server): a hybrid search with a vector of the wrong length is answered with an error.** So is
  a vector or hybrid search whose vector holds `NaN` or an infinite value.
- **Changed (server): regular expressions in predicates (`TG-PRED-001`).** The patterns of a predicate
  may be 32 different ones, none longer than 8 KiB, and need 2 MiB compiled, `like` included; more is
  refused, in vector and hybrid searches too. A pattern that would take too much memory to compile or to
  match is refused as well. What `contains` sends does not count. A large
  one does not match a very long text: `\w+` up to about 180 KB. Queries with `regex` or `like` are much
  faster. A `regex` or `like` with a `valueRef`, which no client API makes, is refused in a query and a
  search.
- **Changed (server): a policy condition whose `regex` or `like` takes its pattern from a record or a key
  (`valueRef`) can be unknown where it was matched before:** when the pattern is longer than 8 KiB
  or needs more than 2 MiB compiled, or is large and the text long. The last limit holds for each
  comparison. An `allow` then does not apply, a `deny` does
  (`TG-AUTHZ-003`). Patterns written in the policy are unchanged.
- **Changed (server): a live hybrid search that cannot be brought up to date says so** in `error`, until
  it can. It is tried again at the next write to the map.
- **Fixed (server): a query whose store cannot be read is answered with `QUERY_FAILED`
  (`TG-READ-001`).** Before, it got only the records in memory, without an error.
- **Fixed (server): the `predicate` of `hybridSearch` and `hybridSearchSubscribe` restricts every result
  (`TG-SRCH-002`).** It only fed the `exact` method, so `fullText` and `semantic` returned records that
  break it. A live search now also drops a record that stops matching. **If you used `exact` beside
  `fullText` to add records, you get fewer now:** every one matches the predicate. A 2.x server still
  does not restrict: upgrade the server first.
- **Fixed (server): `k` of a hybrid search is the number you get, if that many match.** The text part
  stopped at 10, and expired or deleted records took places. At most 10,000 hits of the text and of the
  vectors are looked at, so a condition that almost no hit meets can give fewer; a `k` above 10,000
  counts as 10,000.
- **Fixed (server): a live hybrid search sends only the rows that changed.** One with many rows lost its
  connection at every write. When more than 50 rows change at once it sends all rows in one answer.
- **Fixed (server): hybrid search works on every map of a default server (`TG-SRCH-002`).** It failed with
  `index registry not found for map`, and the MCP tool `topgun_search` with it; a live one stayed empty
  until the next write, and with `exact` for ever. Only `semantic` needs an index, a vector index.
- **Changed (server): hybrid searches that could never find anything are errors:** `semantic` on a map
  without a vector index, also beside other methods, `exact` alone without a `predicate`, no method, and a
  live one with `k` above 200. An embedding provider's own error text is in the server log only, and a
  search waits 4 seconds for a provider.
- **Changed (client): `predicate` of a hybrid search is typed `PredicateNode`.** Build it with
  `Predicates`. A function never worked; now it does not compile. Nor does a value typed `unknown` or a
  loose object such as `Record<string, unknown>`: give it the type `PredicateNode`.
- **Changed (mcp-server): `topgun_search` says what its `methods` do.** It refuses a call without
  `fullText`, also `exact` alone, which finds nothing there, and names `topgun_query` for a search by
  fields. It no longer says that the server has no semantic search: the tool does not offer it.
  The record it shows is the one that was found, no longer read a second time, and fused scores have four
  decimals, so that neighbouring ranks differ.
- **Fixed (server): a live semantic search embeds its text once,** not again after every write to the map.
  A live search whose new options are refused no longer goes on with the old ones.
- **Fixed (server): a search that is refused or cannot be read is answered with an error.** Before, there
  was no answer and `client.search` failed after 30 s.
- **Fixed (server): a live search that was left right after it was opened could go on being served**
  until the connection ended.
- **Fixed (server): nothing of a closed connection stays behind (`TG-WS-005`).** When a client went away
  while the server was still busy with its requests, a lock it had just asked for could stay taken with
  nobody holding it, for good if it had no `ttl`, and a subscription or the state of a sync could stay in
  memory until the restart. Now they go when the last of those requests ends. Locks the client already
  held are released as soon as before, and also when all of its 32 request slots are in use. Only if it
  had sent still more requests before it closed, the server notices the close once it has taken those up,
  each of which waits for a free slot, or when the connection has been silent for too long. An expired token now closes a
  connection in that state too.
- **Fixed (react): the hooks render on a server again.** Since they read through `useSyncExternalStore`,
  not released yet, `useQuery`, `useMap` and most other hooks threw `Missing getServerSnapshot` in
  `renderToString`, and so in frameworks that render on a server.
- **Fixed (react): `useSearch` and `useHybridSearchSubscribe`.** `loading` stayed `true` for ever after
  the text had changed, and was `false` before the first answer. An emptied field could show rows, and
  the same text typed again none. Options written in the call that hold an object, such as `boost` or
  `predicate`, crashed the component. A refused search is now in `error`, and `useHybridSearch` drops the
  rows of the search before when a new one fails. If your tests replace the client by a fake, it now also
  needs `getConnectionState`, `onConnectionStateChange` and, on the search handle, `getSnapshotMeta`.
- **Fixed (react): `useHybridSearch` and `useVectorSearch` no longer show the rows or the error of another
  client or map.** After a new client in `TopGunProvider`, as at a change of user, the rows of the user
  before stayed until the new answer, and for good when it did not come. Now they are gone in the same
  render. `loading` is `true` from the first render on, an emptied text or vector shows nothing at once,
  and a failed `useVectorSearch` drops its rows, as `useHybridSearch` does. While another search of the
  same map is loading, the old rows stay, as before.
- **Fixed (react): `loading` of `useQuery` ends, and not too early.** It stayed `true` for ever on an empty
  map, with and without a server, and it could end before the server had answered. It is now `true` while
  the device is being read, and then while an answer is on its way and there is nothing to show. It ends
  with rows, the server's answer, an error, or when nobody is left to ask, and does not come back until
  the query changes. After a new client, map or filter, all that the old one showed is gone in the same render, also `error`, `changes`,
  `hasMore` and `syncState`. If your tests replace the client by a fake, `loading` ends with the first
  list. If the fake has a `getConnectionState` that says `CONNECTED`, an empty list ends it only when it
  comes as the server's: call the listener with `([], { settled: true })`.
- **Fixed (react): `useMap` and `useORMap` show a change made while the component mounts.** A write in the
  first effect of a child, or a record of the server that came between the first render and its effects,
  was in the map but not on the page until the next change. The same held after a new map name, and for
  `useMapWithSyncState` and `useORMapWithSyncState`. A map that did not change is still rendered once.
- **Changed (react): `useHybridSearch` and `useVectorSearch` ask again on every new connection.** A search
  made while the client was still connecting failed with `Not connected to server` until the text
  changed; it now waits for the connection. After a login on the same client, the rows of the user before
  stayed for good; they now go with the new answer or its error.
- **Fixed (client): a live search gives a changed row as a new object.** Before, it changed the object
  you already had, so a memoized component kept the old one.
- **Fixed (client): `sort` and `limit` offline** give the rows and the order the server gives. With mixed
  types or missing fields the local list could keep other rows, and with a `limit` but no `sort` it
  kept the first ones of the storage instead of the first by key. `limit: 0` gives no row offline;
  before, it gave all. If `fields` leaves out a sort field, the right rows are shown but their order may
  be wrong, online too: name the sort field in `fields`.
- **Changed (server, protocol): a query the server cannot read is answered with `QUERY_FAILED`** instead
  of silence: an operator it does not know (`Predicates.match` or `contains` from a 2.x client,
  which does not show the error), or a `regex` that does not compile. This entry does not change
  how permission policies are evaluated; what does is under `TG-AUTHZ-002` and `TG-AUTHZ-003` below.
- **Security (server): a malformed comparison in a policy condition no longer opens access
  (`TG-AUTHZ-003`).** A `regex` that does not compile, a `startsWith` with a number, a `between` without
  two bounds, a comparison with `null` other than `== null` and `!= null`, a bare `data`: each read as
  false (`data == null` as true). Inside `not` that was true, so an allow applied to everybody; and a
  deny without `not` never applied. An `and` or a `not` whose `children` were missing, for example misspelt, was true as well.
  - **The admin API refuses such a policy with 400,** as JSON or as `conditionExpr`, and also an `and` or
    `or` with an empty list. **A field it does not know beside the condition is refused with 422:**
    `conditon` used to give a policy without any condition.
  - **A script that creates such a policy now gets 400, so check its answer. One already stored by a
    build of `main` since June 2026 (2.x from npm stores none) fails closed:** as an allow it does not
    match by that part, as a deny it applies. **Look for a `WARN` that names a policy at the first start:**
    a deny that did nothing until now may shut out clients. A stored `and` or `or` with an empty list keeps
    its answer and is named too.
  - In a JSON `condition` use `isNull` and `isNotNull`; `"value": null` never matched anything. The field
    that names a reference is `valueRef`; the guides said `value_ref`, which the server ignores. A
    pattern that a `valueRef` names is checked at each operation.
- **Security (server): a policy condition that compares the caller with a value of another kind no longer
  opens access (`TG-AUTHZ-003`).** `auth.roles` is a list, so `!(auth.roles == 'banned')` was true for
  every caller, and in builds since `TG-AUTHZ-002` so was `auth.roles != 'banned'`; 2.x compared it with a
  field `auth.roles` of the record. The admin API refuses such a comparison with 400, for `auth.roles`,
  `auth.id`, `auth.tenant`, `auth.kind`, `resource.map` and `resource.key` on either side
  (`data.role == auth.roles` too), and a comparison with the whole of `auth` or `data`.
  - **To ask for a role write `auth.roles contains 'banned'`,** which `conditionExpr` now accepts, or in
    JSON `in` with one role and `containsAny` with several. For a role that the record names write
    `data.role in auth.roles`; `auth.roles contains data.role` is the same. A JSON `in` with
    `"attribute": "auth.roles"` and a `valueRef` to a record field is refused: a list in the record would
    turn the question round.
  - **Policies that a script creates:** the call now fails with 400, so check its answer; the policy is
    not stored.
  - **Policies stored by a build of `main` since June 2026** (2.x from npm keeps none): such a comparison
    is unknown. An `allow` with `auth.roles != 'banned'` stops matching, and a `deny` with
    `auth.roles == 'banned'` applies to everybody. A `WARN` at the start names each policy and says which
    kind the field has. Send the policy again with the same `id` and a corrected condition: it replaces
    the stored one, which stays if the call is refused. Do not delete a `deny` first.
- **Security (server): a `conditionExpr` was cut at a character the parser does not know.**
  `data.public == true & auth.id == 'bob'`, with one `&`, was stored as `data.public == true` and answered
  with 201. It is now refused with 400. A policy that is already stored does not show it: compare the
  `condition` in `GET /api/admin/policies` with the expression you wrote.
- **Fixed (server): `auth.id > data.x` in a `conditionExpr` was stored as `data.x > auth.id`,** and so were
  `>=`, `<` and `<=` with the caller on the left and the record on the right. They now mean what they say.
  A stored policy keeps its old, reversed meaning, and the server cannot recognise it: look for `gt`,
  `gte`, `lt`, `lte` with a `valueRef` `auth.…` in `GET /api/admin/policies` and send such a policy again
  with the same `id`, which replaces it. If you had turned the sign yourself to make it work, turn it back.
- **Fixed (server): a `conditionExpr` with some 500 nested `!` was stored and then kept the server from
  starting,** and about a thousand nested parentheses ended the running server. More than 64 nested `!`
  and `(` are now refused with 400.
- **Security (server): a policy condition on record fields no longer opens reads (`TG-AUTHZ-003`).** A
  read is decided for a whole map, without a record. So `deny read if data.secret == true` hid nothing, and
  `allow read if !(data.secret == true)` or `if data.deletedAt == null` let everybody read the whole map.
  The admin API now accepts a condition on record fields for `write` only and answers 400 for `read`,
  `all` and `remove`.
  - **What to write instead:** for `all`, one policy for `write` with the condition. A `deny` for `all`
    no longer refuses reads then: to keep that, first store a `deny` for `read` under another id. Add an
    `allow` for `read` only for callers who may read the whole map: without a condition it opens every
    record. To keep
    records apart, use maps of their own: `mapPattern: "{auth.id}.**"`.
  - **Check the answer in a script that creates policies.** 2.x answered 201. A refused policy is not
    stored: a refused `deny all` no longer protects writes, **under an id that exists the earlier policy
    stays in force,** and **a server on which no policy was ever stored allows everything.**
  - **Policies stored by a build of `main` since June 2026** (2.x from npm keeps none) fail closed: the
    comparison with the record field is unknown, so alone it opens no read as an allow and refuses all
    reads of the map as a deny; beside `auth` or `resource` the other part still decides. A `WARN` at the
    start names each.
- **Security (server): a condition on record fields could be passed by a write (`TG-AUTHZ-003`).**
  `deny write if data.secret == true` let an OR-Map add through, and a client could show the condition
  another record than the one it stored. A client could also send a field name twice: the condition read
  the first, the server stored the last. Under a policy for `write` with a condition on a record field, a
  put is now refused if its value holds a field name twice, a field name that is no text, an extension
  value (a MessagePack date is one) or an integer above 2^63-1. This concerns senders that write the
  MessagePack themselves, and a 2.x app that stores a `bigint` above 2^63-1. An object or a list in a
  condition equals one with the same content, whatever the order of its fields. Such a deny now refuses
  every OR-Map add, topic message and counter update under its `mapPattern`, unless another part of its
  condition rules it out, and an allow whose condition needs the record field never admits them. **If your
  pattern also covers OR-Maps, topics or counters, name the maps the condition is meant for;** a `WARN`
  names such a policy once. The client is told of a refused OR-Map add, not of a refused topic message or
  counter update. Deletes are judged as before.
- **Changed (breaking, client): a value is stored as JSON would store it, as a copy, and a value that
  cannot be stored without loss is refused (`TG-VAL-001`).** It holds for `LWWMap.set`, `ORMap.add`,
  `topic.publish` and the values in a query's filter.
  - **A `Date` comes back as its ISO text, also on the device that wrote it.** Before, the writer read a
    `Date` and everybody else `{}`. Declare such fields as `string`; `new Date(x.createdAt)` works for
    old and new values alike. Dates now sort and filter by time, offline and on the server, and a
    `Date` in a filter is converted too. So if a field holds numbers (`Date.now()`), compare it with
    `date.getTime()`: a `Date` there is a text and matches no number.
  - An object with a `toJSON` method (dayjs, luxon, `Decimal`, `URL`) is stored as what it returns.
    An instance of a class comes back as a plain object, on the writer too. A `bigint` within ±(2^53 − 1)
    becomes a number, an `ArrayBuffer` a `Uint8Array`.
  - **The stored value is a copy:** `get(key) !== value`, and a later change of your own object needs
    another `set`.
  - `ORMap.remove(key, value)` with an object that `get` returned removes that one. With your own
    object, or an equal one, it removes every equal value.
  - **These throw a `TypeError` that names the field** (`queryOnce` and `queryOncePaged` reject), and
    nothing is written: `Map` (use a plain object or an array), `Set` and typed arrays other than
    `Uint8Array` (use `Array.from(value)`), a larger `bigint` (use `String(value)`), an invalid `Date`
    (use `null`), functions, symbols, `RegExp`, `Error`, `Promise`, `Blob` and other built-ins, a value
    that contains itself or has more than 200 levels, and a field named `__proto__`.
  - The 200 levels hold for a filter too, and each `and` / `or` inside another takes two. Write
    `Predicates.or(...list)` or `Predicates.isIn(field, values)`, not a long chain of `or(or(…), …)`.
  - **Code that calls a `Date` method on a value it reads now throws,** as in `v.at.getTime()`.
    Use `new Date(v.at).getTime()`.
  - **Dates written before this version.** The device that wrote one still holds it in IndexedDB,
    unless its storage is encrypted, and now reads it as text. The server and other devices hold `{}`,
    which nobody can tell from an empty object. To send the date again, run this on the device that wrote
    it, once the map has loaded and the device is in sync, and only where the field is still a date:
    `const v = map.get(key); if (typeof v?.createdAt === 'string') map.set(key, v);`. Never write a
    record back whose field is `{}`: it would win over the good one. The other fields of the record are
    written again too.
  - **Old records that hold a value which is now refused** (a `Map`, a `Set`) are read as they were, so
    their dates stay `Date`: a filter by date misses them, and writing such a record back throws. Replace
    that field first: `map.set(key, { ...old, tags: Object.fromEntries(old.tags) })`.
  - **Mixed versions:** a 2.x client goes on writing `{}` for a `Date`, over a good value too, and reads
    text where its code expects a `Date`. Update all clients of an app together.
- **Removed (breaking, core): `IndexedLWWMap`, `IndexedORMap` and the query engine behind them.** Some
  of their queries gave wrong answers without an error: `neq` on a field with a hash or a navigable
  index returned the equal rows; without a suitable index `in`, `between` and `has` returned nothing and `and` of two
  ranges returned every row; a standing query never saw later writes. No other package of TopGun used
  them, so `client.query`, `useQuery` and `client.search` are not affected.
  - Gone with them: attributes (`simpleAttribute`, …), indexes (`HashIndex`, `NavigableIndex`,
    `InvertedIndex`, `FallbackIndex`, `StandingQueryIndex`, `IndexRegistry`), result sets,
    `TokenizationPipeline` with its tokenizers and filters, `QueryOptimizer` and the plan types,
    `StandingQueryRegistry`, `LiveQueryManager` and `QueryCursor`.
  - **Use instead:** `client.query` or `useQuery` with `Predicates` for live results (offline: over the
    records on the device); `client.queryOnce` for one answer from the server; `client.search` for
    ranked text search on the server; `FullTextIndex` from `@topgunbuild/core` for ranked text search
    over records you hold on the device. If you used the maps without a client, use `LWWMap` / `ORMap`
    and filter with `evaluatePredicate`.
- **Removed (breaking, client, react and core): `client.hybridQuery()`, `useHybridQuery` and the
  full-text predicates.** With a full-text condition no server ever answered a hybrid query, so the list
  was empty or wrong. Without one it showed only what the device held, read once.
  - **Use instead:** without a text, `client.query` or `useQuery` with the same `where`, `predicate`,
    `sort` and `limit`; a row is the record itself with `_key`, not `{ value, _key }`. With a text,
    `client.search` or `useSearch` with a `limit`, and a filter over `result.value`: see "Search and
    filter together" in the guide on search. With a 3.0 server `client.hybridSearch` with a `predicate`
    does both in one call.
  - Gone from `@topgunbuild/client`: `HybridQueryHandle`, `HybridQueryFilter`, `HybridResultItem`,
    `HybridResultSource`, and `subscribeToHybridQuery`, `unsubscribeFromHybridQuery` and
    `runLocalHybridQuery` of `SyncEngine`. From `@topgunbuild/react`: `UseHybridQueryOptions` and
    `UseHybridQueryResult`.
  - Gone from `@topgunbuild/core`: `Predicates.match`, `matchPhrase`, `matchPrefix` and `multiMatch`, the
    type `MatchOptions` and the fields of `PredicateNode` for them. No query accepted them: the server
    answered with an error, and offline `not(match(…))` returned every row. For words in a text use
    `client.search`. Offline, `Predicates.contains('title', 'Machine')` finds a part of a text, and case
    counts; `like('title', '%machine%')` ignores case, needs the `%` and matches within one line.
  - `query`, `search`, `hybridSearch`, `hybridSearchSubscribe` and their hooks are unchanged.
- **Removed (breaking, client and core): `executeOnKey` and `executeOnKeys`,** with `BuiltInProcessors`,
  `EntryProcessorDef`, `EntryProcessorDefSchema`, `EntryProcessorFn`, `EntryProcessorResult`,
  `validateProcessorCode`, `FORBIDDEN_PATTERNS`, `DEFAULT_PROCESSOR_RATE_LIMITS` and
  `ProcessorRateLimitConfig`. The two methods of `TopGunClient` have thrown since 2.0.1, and the Rust
  server has never run a processor. `SyncEngine.executeOnKey` / `executeOnKeys` go too: they sent the
  request, and the server always answered "not implemented". For a counter use `client.getPNCounter`.
  There is no direct replacement for other read-modify-write steps. The wire messages are unchanged.
- **Removed (breaking, client, react and core): `client.getConflictResolvers()` and
  `useMergeRejections`.** They did nothing: `register`, `unregister` and `list` have thrown since
  2.0.1, and the Rust server has never sent the event that `onRejection` and `useMergeRejections`
  wait for.
  - **Use instead:** `client.onWriteRejected` or `useWriteRejections`, which report a write the
    server refused (or, above about 2 MB, the client itself before sending it), with the cause.
    `useSyncState` shows such a record as `conflicted`, as before, unless the key has a later write.
    Nothing reports a write that was accepted and later replaced by another one.
  - Gone from `@topgunbuild/client`: `ConflictResolverClient`, `ResolverInfo`, `RegisterResult` and
    `SyncEngine.getConflictResolverClient`. From `@topgunbuild/react`: `UseMergeRejectionsOptions`
    and `UseMergeRejectionsResult`. From `@topgunbuild/core`: `MergeRejection`, `BuiltInResolvers`,
    `ConflictResolverDef`, `ConflictResolverDefSchema`, `ConflictResolverFn`, `MergeContext`,
    `MergeResult`, `validateResolverCode`, `RESOLVER_FORBIDDEN_PATTERNS`,
    `DEFAULT_RESOLVER_RATE_LIMITS`, `ResolverRateLimitConfig`, `deepMerge` and
    `compareHLCTimestamps` (use `HLC.compare`).
  - `RecordSyncStateTracker.onRejection` takes the `mapName`, `key` and `timestamp` of a
    `WriteRejection`.
  - The wire messages are unchanged.
- **Changed (server): the lists of indexes created through the admin API live in the data directory.**
  `TOPGUN_INDEX_PATH` and `TOPGUN_VECTOR_INDEX_PATH` defaulted to `./scalar_indexes.json` and
  `./vector_indexes.json`: a server started from another directory came up without its indexes and did
  not say so, and a backup of the data directory did not hold them. Without the variables they are now
  `scalar_indexes.json` and `vector_indexes.json` in `TOPGUN_DATA_DIR`. **Upgrade:** start this version
  once from the directory you started the old one from. It copies the two files and keeps the old ones;
  delete those later. If you set the variables, nothing changes; an empty value now counts as unset. A
  path of your own may lie in the data directory only under these two names, each list only under its
  own default name. Each start logs both paths.
- **Security (server): a pattern in a query can no longer end the server or fill its memory
  (`TG-PRED-001`, GHSA-2xvf-xw4x-h6hc).** A client that may read one map could send a `regex`
  that ended the server process, or one whose matching took far more memory than its size
  suggests. This holds for 2.0.0 to 2.2.2 and for builds of `main` before this entry; 2.2.3 repairs it too.
  Patterns now have limits, see "regular expressions in predicates" above.
- **Security (server): an empty `TOPGUN_ADMIN_PASSWORD` no longer admits anyone.** Set to an empty
  value, as `${TOPGUN_ADMIN_PASSWORD:-}` in a compose file gives when nobody set one, it was taken as
  the password, so `POST /api/auth/login` gave an admin token for the user name and an empty password.
  An empty value now counts as no password: the server starts, and every login is answered 500
  `admin password not configured`. On an earlier version, set a password or remove the variable. Repaired in 2.2.2 too.
- **Security (server): the admin API checks `TOPGUN_JWT_ISSUER` and `TOPGUN_JWT_AUDIENCE`.** Only
  client connections did. With `JWT_SECRET` = the key of a shared identity provider, a token issued
  for another application with `admin` in `roles` opened the admin API. Now a token without the
  configured claim, or with another value, gets 401, and the log says why. **After the upgrade:** if
  one of the two is set, sign in to the dashboard again, and give the tokens your scripts use for
  the admin API the configured claims. Tokens of the built-in login carry
  `iss: "topgun-admin-login"`. If neither is set, nothing changes, unless something reads that new
  `iss`: with `TOPGUN_TENANT_CLAIM=iss` the login no longer opens the admin API (403), and a custom
  validator that checks `iss` now sees it. **If the key is shared, set both.**
- **Security (server): a client could write forged lines into the server's log.** The reason of a
  refused token was logged as it came, and it can repeat text from the token, line breaks included;
  no valid token was needed. It is now escaped and cut to 200 characters.
- **Fixed (client): values that were lost without an error.** A `Date`, a `Map` and other objects without
  plain fields reached the server and other devices as `{}`. A write of a reactive object (Vue
  `reactive`, MobX `observable`) was neither stored in IndexedDB nor sent; it is now stored like a plain
  object. A `bigint` beyond 64 bits or an object that contains itself kept every later write of the
  client from being sent. New ones cannot arise, but one that is already stuck stays stuck until the
  site's data is cleared or the app deletes it from the storage before the client starts
  (`getPendingOps()`, `deleteOp(id)`).
  A write that changed only a `Date` did not show in a live query.
- **Fixed (server): a removed OR-Map value no longer comes back after a restart (`TG-OR-010`).** Once
  every known device has confirmed a remove, the server drops its record of it (the tombstone). How
  far it had done so was kept in memory only, so after a restart a device that had been away since
  before the remove was taken for one in good order and pushed the removed value back for everyone.
  The server now stores that boundary durably before it drops the first tombstone, and answers a
  device behind it with a full resync, however often and however abruptly it was restarted. Three
  further faults of the same mechanism are fixed: a device that needed a full resync was answered
  with one again on every later connection of that server process, and what its syncs pushed was
  dropped; after a restart the first device to sync could force every other one into a full resync
  although nothing had been dropped; and a device the server did not know could be admitted while the
  first tombstones went during its sync. A device more than 1000 epochs (a million removes at the
  default `TOPGUN_EPOCH_WIDTH`) behind no longer keeps tombstones from being dropped; up to that
  distance every device does, a new one from its first add or sync, so a server with many one-time
  visitors holds up to about a million tombstones in memory.

  A 2.0.x client keeps its own writes and live updates with a 3.0.0 server, but once a removed OR-Map
  value has been stored the server no longer takes back OR-Map records that only this client holds,
  and the client can go on showing a value that was removed while it was away; upgrade the client.
- **Fixed (server): a removed OR-Map value no longer returns when the server restarts while a device
  that added it is away (`TG-OR-010`).** A device that lost the answer to its add sends the add again
  when it returns, and the server tells that from a new add by its record of the remove. It dropped
  that record as soon as the other devices had confirmed it: after a restart in every case, and without
  one if the device had never finished a sync. The server now waits for a device from its first add on,
  and goes on waiting for the same devices after a restart. An add made offline arrives as before.
  - **Limits.** It does not wait for a device that is more than 1000 epochs (a million removes at the
    default `TOPGUN_EPOCH_WIDTH`) behind, for a client that uses HTTP `/sync` only, or for a published
    2.0.x client. A start that finds more than about a million of these records gives up the devices
    that are away and resyncs every device, with a `WARN`. Nor does it wait for a device whose first
    add came milliseconds before the server was killed.
  - **Memory.** Up to about two million records of removed values, about 400 MB by estimate, outside
    `TOPGUN_MAX_RAM_MB`, however often the server restarts (twice
    `TOPGUN_RECLAMATION_MARGIN_EPOCHS` epochs more, if that is set); and about 300 bytes for each device that
    added or synced, without a bound on their number.
- **Fixed (server, client): a removed OR-Map value no longer comes back because the answer to its add
  was lost (`TG-OR-009`).** When the answer to an add was lost, the client sends it again. The server
  recognises it and does not add the value twice, but it answered as if the value were still there. It
  now sends an ordinary `SERVER_EVENT` `OR_REMOVE` for that value to this client, ahead of the
  `OP_ACK`; earlier clients understand it too. The client in turn no longer offers a value in a sync
  while the add of it has no answer: until then the value is only sent as that add. Before, a device
  that had been away kept the value and gave it back to everyone. The limits that remain: where the
  server did not wait for the device (the limits above) it may have dropped its record of the remove,
  and if it no longer knows either that it applied the add, for example after a restart, it stores the
  value as a new one. An add that is not in the client's op log is not held back: one still being
  stored, or waiting for room there, and one that was given up by `drop-oldest` or refused after its
  first copy was applied. A client that uses HTTP `/sync` is not told, and shows the value until it next
  starts over WebSocket. A second tab that still holds an add the first tab got the answer for can bring
  the value back.
- **Fixed (client): a device gives back OR-Map records the server lost (`TG-MRK-002`).** After a
  power loss, or when the server's store was restored from a backup, a sync gave back only records of
  keys the server still had, or almost had: a lost key, a lost part of a map or a whole lost map
  stayed on the devices that held it. Now a device sends all the live records the server lacks (one
  whose add still waits for its answer goes as that add), and the server passes them on to every other
  device. A very large map may take several syncs. Records whose TTL has passed are no longer sent; one
  the server had lost used to come back with its whole TTL.
  The repair is likely, not guaranteed. A device that the server answers with a full resync takes over
  the server's state instead, and while the server keeps records of removed values that includes every
  device that was reloaded. If the store was restored from before a value was added and removed, a device that
  never heard of the remove brings the value back.
- **Fixed (server): a refused entry of an OR-Map push no longer holds back the rest of the push
  (`TG-AUTHZ-004`, `TG-MRK-001`, `TG-WB-012`).** With this message a syncing device gives back what the
  server lacks. One entry the policy denied, or whose tag is inadmissible, had the whole message
  refused, at every sync; one over the per-record limit stopped the entries behind it. Now only that
  entry is left out. The client is not told, as before: the refused record stays on its device and is
  offered again at every sync, so it is stored once the policy allows its key, and a refused remove
  takes effect then.
  - New counter `topgun_or_push_entries_refused_total{reason="policy"|"tag"|"record_limit"}`, one for
    each refused entry, present at zero from the start, and one `WARN` line per reason at most every
    60 s.
  - A push that loses only some entries counts as `ok` in `topgun_operations_total` and no longer in
    `topgun_operation_errors_total{error="forbidden"}`; one whose entries the policy all denied still
    does.
  - A push sends an `OR_ADD` event only for a record it newly stored, no longer for a value the server
    already had.
  - The start-up `WARN` about a legacy tombstone corpus no longer advises to recreate the datastore,
    which would lose the data. It says to leave the corpus in place.
- **Fixed (client): a device that holds an OR-Map the server has nothing of gets back to normal after a
  full resync.** It waited for an answer the server never gives and never confirmed that it was up to
  date, so every later connection was a full resync of all its OR-Maps, and what its syncs pushed was
  dropped. The same happened after a confirmation that was lost with its connection.
- **Changed (on-disk format): the store can remember removed keys (`TG-ENG-004`, `TG-ENG-006`).** With
  the delete of a record it can keep one small row, the key and the time of the remove, in the new
  keyspace `0x13`; the write-ahead log's frame of such a remove carries the same time. This is the
  ground for telling a device that was away which of its keys were removed. No write path stores such a
  row yet. Nothing has to be done on an upgrade.
  - The server forgets a removed key after 30 days, and sooner in a map with more than 1 000 000 of
    them, but never one of today or yesterday. There is no setting.
  - New metrics, at zero from the start: the gauge `topgun_removed_keys` and the counter
    `topgun_removed_keys_dropped_total`.
  - The rows are not sealed under encryption at rest: they hold keys, which are plain already.
  - Every RocksDB server binary built before this change refuses a data directory that holds such a row
    (`store format: refusing to open: …`, exit 1, changing no record). The text names the keyspace
    `0x13` or, by the binary's age, `0x12` or `prune_boundary`.
- **Changed (on-disk format): the store holds the prune boundary (`TG-OR-010`, `TG-ENG-006`).** One new
  metadata row, `prune_boundary`, is written once a device has confirmed an OR-Map epoch, and by a
  start that finds too many records of removed values. Nothing has to be done on an upgrade. A RocksDB server
  binary built before this change refuses a data directory that holds the row (`store format: refusing
  to open: unknown metadata "prune_boundary"`, exit 1, changing no record), because it would drop
  tombstones without recording it.

- **Changed (server, protocol): a replayed operation is confirmed on the replaying connection's
  live queries (`TG-LIVE-008`, `TG-SYNC-005`).** When a client resends over WebSocket a
  Last-Write-Wins write with an operation id that the server has already applied — a `PUT` that
  carries a record, or a `REMOVE` — typically after a dropped connection, its `OP_ACK` now carries
  `replayStamps` (`[{ opId, millis, counter, nodeId }]`), a timestamp the server minted for the
  replay, and every live query of that connection on the map passes it: with one `QUERY_UPDATE` of
  the key stamped with it, or higher when a later change of the key was merged into the frame (the
  key's current row, or a `LEAVE` of a key the query does not show); in `ownStamps`, for a query
  whose snapshot is still being built; or with a snapshot whose `watermark` is above it, for one the
  server is resynchronizing. It is not the record's timestamp and never appears in `stamps`; nothing
  is applied again, no `SERVER_EVENT` or journal entry is made, and no other connection receives anything. Such a replay may now be
  refused with a transient error (`Overloaded` when its key's fan-out is at a bound, `Internal`
  when its record cannot be read), and the client resends it. An `OP_ACK` without the field is byte
  for byte what earlier servers send, and older clients, which do not read it, settle as before.
  Replays over HTTP `/sync`, of OR operations or without an id are answered as before.

- **Changed (server, protocol): a live query's snapshot says which writes it covers
  (`TG-LIVE-008`).** Every live `QUERY_RESP` without `code` — a subscribe's snapshot or a
  re-snapshot, empty or not, with or without a cursor — now carries `watermark` (`{ millis, counter,
  nodeId }`), minted from the clock that stamps writes, after the snapshot's scan and before its
  fence: the snapshot holds every write whose server timestamp is below it. It also carries
  `ownStamps` (`[{ key, millis, counter, nodeId }]`, sorted by key), the highest timestamp of the
  connection's own writes the snapshot captured per key while it was built, omitted when there is
  none. An own write with an `OP_ACK.stamps` timestamp below `watermark`, or at most its key's
  `ownStamps` entry, is in the snapshot; any other own write is followed by its stamped
  `QUERY_UPDATE` or by a later snapshot of the query (the re-snapshot of a stream that overflowed,
  or the resubscribe's snapshot after `QUERY_SNAPSHOT_OVERFLOW`). Neither field is sent on one-shot
  answers, on answers that set `code`, or on the leading snapshot of a pair the coded overflow
  follows (a subscribe whose live changes overflowed, a live subscribe shed under load). A
  `QUERY_RESP` without the fields is byte for byte what earlier servers send, and older clients,
  which do not read them, see the same rows. Cost: one clock read per live subscribe or
  re-snapshot, and one timestamp plus one entry per captured own key in its snapshot.

- **Changed (server, protocol): each of a connection's live queries confirms its own writes
  (`TG-LIVE-008`).** For every Last-Write-Wins write a client sends over WebSocket with an operation
  id — a `PUT` that carries a record, or a `REMOVE` — every live query of that connection on the map
  now receives one `QUERY_UPDATE` of the key stamped with the timestamp `OP_ACK.stamps` names for the
  write: the change the write makes to the query's rows as before, or, when it changes nothing there,
  a `LEAVE` of the key with a nil value (a confirm). A confirm is an ordinary stamped `LEAVE` of a
  key the query does not show — no new change type, no new message type — so older clients, which
  ignore a `LEAVE` of a key they do not hold, are unaffected. The writer's own `REMOVE` deltas now
  carry its ack stamp on its own queries; other connections still receive them unstamped, byte for
  byte as before, and `SERVER_EVENT` `REMOVE`s stay unstamped (TODO-918). Writes over HTTP `/sync`,
  OR ops, operations without an id and writes sent on another connection or applied by another node
  are confirmed nowhere. A confirm is a staged delta like any other: a bulk writer with live queries
  its writes leave unchanged stages one per key per query, under the existing stage bounds
  (TODO-1137 tracks coalescing them).
- **Fixed (server, protocol): an exchange that refuses an operation and accepts others whose ids are not
  decimal integers now ends in a partial acknowledgement (`TG-SYNC-001`).** The `OP_ACK` (over HTTP, the
  `ack` of the `/sync` response) names the accepted operations in `results`, where the server used to send
  no acknowledgement after the refusals and left them pending, to be sent again. Its `lastId` is then one of the
  accepted ids, as a non-decimal `lastId` already reached such clients on the path where nothing is
  refused. SDK clients always send decimal ids and see no change.
- **Fixed (server, protocol): a connection's `QUERY_SUB`s and `QUERY_UNSUB`s now take effect in the
  order it sent them (`TG-LIVE-006`).** A `QUERY_UNSUB` sent right after its `QUERY_SUB` — as a
  component that mounts and unmounts at once does (React StrictMode, fast route changes) — could
  reach the server's query worker first and be a no-op, leaving a subscription the client believed
  gone, fed with `QUERY_UPDATE`s until the connection closed. A `QUERY_SUB` sent right after a
  `QUERY_UNSUB` of the same id could be removed by it. The server now reads a connection's next
  frame only once each `QUERY_SUB` and `QUERY_UNSUB` of the current one is queued for the worker (or
  refused), so a frame that carries only a `QUERY_UNSUB` is also waited for — at the cost of one
  wake-up, as a `QUERY_SUB` frame already paid. A refused `QUERY_UNSUB` (server overloaded, or
  dropped by the op rate limit) still leaves its subscription live.

- **Changed (server, protocol): a connection receives the live query updates of its own writes,
  and the written key's update names the write's timestamp (`TG-LIVE-001`, `TG-LIVE-004`).**
  Until now the server left the writing connection out of the live delivery: a client was never sent
  a `QUERY_UPDATE` of its own write, and its server-side window of a sorted, limited query never saw
  its own writes after the snapshot, so later updates computed against it could be wrong for it. Now:
  (i) on the wire, a `QUERY_UPDATE` of the written key may carry `stamp` (`{ millis, counter,
  nodeId }`), the timestamp of the LWW `PUT` that produced it — a null-valued `PUT` included — which
  for a client write is the value `OP_ACK.stamps` carries for that op — when several writes of the
  key fold into one delta it carries the highest of their stamps, so a write counts as confirmed
  once a frame's stamp is at or above its ack's; promotions, displacements,
  removes and OR-Map updates carry none, and older clients ignore the field; (ii) a connection now
  receives the live `QUERY_UPDATE`s of its own writes like any subscriber (it still receives no
  `SERVER_EVENT` of its own write), so an earlier client shows its own writes in its live queries one
  round trip after the write (this release's client shows them at once, see the `Fixed (client)`
  entry on live queries below), and an MCP `topgun_subscribe` feed reports its own session's mutations;
  (iii) the writer's limited live window now follows its own writes: the promotion and displacement
  updates its own write causes are sent to it; (iv) a subscriber that reads slowly may receive a
  `LEAVE` of a key it does not hold — the delta stage keeps a stamped `ENTER` followed by a `LEAVE`
  of one key as that `LEAVE`, so the timestamp is not lost — which clients ignore; (v) upgrade the
  server before or with the client.

- **Fixed (client): creating the client is enough, the storage opens by itself
  (`TG-SYNC-004` (f)).** Only `client.start()` opened it. An app that did not call it, like the one
  on the quickstart page, showed what the user wrote but never stored or sent it, and all was gone
  after a reload; an engine built without `TopGunClient` had no way to open its storage at all. A
  client that called it late never presented its stored device credential. Now the client opens its
  storage when it is created. `client.start()` is optional: it resolves once the storage is open and
  rejects with the storage's own error if it cannot be opened, where it used to return before that.
  **If the storage cannot be opened,** one error is logged and the app goes on for as long as the
  page is open: data is shown, from the user and from the server, but not stored, and the user's
  writes are not sent. Before, such writes stayed pending for ever, `confirmWrite` never returned,
  and the failure was an unhandled rejection. Where there is no IndexedDB (a server-side render,
  Node) it is a warning. A storage that opens slowly holds back the login for at most 2 s.
  `confirmWrite` answers `'timeout'` after its timeout also when the storage does not answer.
- **Changed (core, client): the client adds 54% less to a browser bundle.** `TopGunClient` with
  `IDBAdapter`, minified and gzipped with esbuild, goes from 141.6 KB to 64.7 KB. A bundler now leaves
  out zod and the message schemas, which a client never runs, and the parts of the client that your app
  does not import, and cluster mode has its own entry (above). `pino`, `sorted-btree` and a second `idb`
  are no longer installed with core and client.
  Nothing to change in your app, unless it uses `logger` (next entry); a bundle made from the CommonJS
  build (`require`) still carries the schemas. The client also loads again on Node 18 before 18.19.
- **Changed (breaking, core and client): `logger` is a small logger of TopGun's own, not pino.** Core and
  client export the same one, with the types `Logger`, `LogLevel` and `LogFn`.

  | | Before | Now |
  |---|---|---|
  | `logger` of client and core | two, each with its own level | one, with one level for both |
  | Methods | all of pino's | `debug`, `info`, `warn`, `error` and the property `level`; no `child`, `trace`, `fatal` or `bindings`, and no format arguments: `logger.info('hello %s', name)` prints `hello %s` |
  | In a browser | one object `{time, level, msg, ...}` | `[topgun]`, the message, the fields |
  | In Node | client: stderr, pretty if `pino-pretty` is installed; core: stdout | JSON lines on stderr, without `pid` and `hostname` |
  | An error in a log line | its own fields under `err`, `{}` under any other key | the same under any key, with `cause` and `errors`. If the fields cannot be written, as when one refers to itself, the line keeps the message and the stack of each error among them |
  | An unknown `LOG_LEVEL` | the import fails | counts as `info` |

  `LOG_LEVEL` in Node and `logger.level = 'warn'` anywhere work as before. **In Node, the first line adds
  an `error` listener to `process.stderr`:** if whatever reads stderr goes away, as in
  `node app.js 2>&1 | head`, your process goes on instead of ending with `EPIPE`, also when your own code
  writes there. A listener of your own still gets the event.
- **Removed (breaking, core): `SortedMap`.** It was not documented, and nothing published uses it any
  more. If you imported it, use the package `sorted-btree`, which it wrapped.
- **Fixed (client): the client loads in a web worker or service worker.** The import ended with
  `ReferenceError: process is not defined`.
- **Fixed (core): nothing is logged to stdout in Node.** The warning about a clock that is off went there,
  and so into the JSON-RPC stream of a program such as `topgun-mcp`.
- **Changed (client, adapters): apps that call `adapter.initialize(name)` themselves.** *If your app
  calls `adapter.initialize('some-name')`: it must stand **before** `new TopGunClient(…)`, or it has
  no effect. If your app also calls `client.start()`, your data is in the default database: delete
  the `initialize` line, and it stays there.* The first `initialize` of an `IDBAdapter` decides the
  name of its database; a later one is ignored while that database is open or opening, with one
  warning in the console, where it used to open a second database. After `close()` every read and
  write of an `IDBAdapter` rejects until `initialize` is called again. The client's own call never
  replaces a name you chose, also after `close()` or an open that failed.
- **Changed (client): what a custom storage adapter must do.** The client calls `initialize` in its
  constructor. It may be called again on a storage that is open or opening: that call opens nothing
  and ends as the first. Any other method may be called before the storage is open; it waits for the
  open, and rejects if the open failed. If `initialize` returns before the storage is open, the
  adapter needs `waitForReady`; `EncryptedStorageAdapter` has it now and passes it on. An adapter that
  opens again on a second `initialize` now ends in `topgun_offline_db` also in an app that opened it
  itself under another name and never called `client.start()`: that app's data then looks gone, until
  the adapter ignores the second call.
- **Fixed (client, adapters): an encrypted store keeps its key.** A store made with
  `EncryptedStorageAdapter.fromPassphrase` could get a new salt over the one it had, and everything
  stored before was then unreadable. It happened when the adapter was used before `initialize()`, and
  when two tabs opened a new store at the same moment. Now the salt is stored only if there is none. A
  salt that was replaced before this release cannot be brought back.
- **Fixed (client): `EncryptedStorageAdapter.close()` waits for the writes made before it.** One that
  was still being encrypted was refused by the closed database.
- **Fixed (adapters): `commitWrite` and `batchPut` of `IDBAdapter` store everything or nothing.** If
  one entry could not be stored, the entries before it stayed, a record without its pending operation
  among them, so it was never sent. A failed call also left an unhandled rejection.
- **Changed (adapters): `IDBAdapter` answers no read before its database is open.** A read made before
  `initialize()` answered that nothing is stored. Now it waits, and rejects if the open fails. If you use
  the adapter without a client, call `initialize()`, or its reads never end.
- **Changed (breaking, client): an empty `serverUrl` throws.** `new TopGunClient({ serverUrl: '' })`, for
  example from `TOPGUN_URL=` in a file or an empty secret, made a client without a server: the app
  worked and never synced. Set the address, or leave `serverUrl` out if you want no server. A variable
  that is not set at all gives `undefined`, which still means "no server": check it yourself if your app
  needs one. `TopGunMCPServer` with an empty `topgunUrl` throws too.
- **Changed (client): `queryOnce` and `queryOncePaged` with `allowLocal: true` wait for the device's
  storage.** Offline, `localData` was empty although rows were stored, because the call did not wait for
  IndexedDB. It now waits, at most `timeoutMs`, and an empty `localData` means that nothing stored
  matches. **If the device cannot answer** (its storage is not open, fails or is too slow, or only the
  server can evaluate the query), the call rejects with `QueryOnceUnsettledError`, whose new field `cause` says why.
  Before, it was always `QueryOnceLocalError` with an empty list: code that catches only that one must
  catch both.
- **Changed (client): a client without a server says so.** Its connection state is `INITIAL`, where it
  was `CONNECTING` for ever. `queryOnce` and `confirmWrite` answer that the client is offline at once, not
  after 5 s, and `useSearch` and `useHybridSearchSubscribe` no longer show `loading: true` for ever.
- **Changed (client): a login no longer looks like a lost connection.** `setAuthToken` and
  `setAuthTokenProvider` on an open connection to a single server take the state to `CONNECTING` at once;
  it was `DISCONNECTED` for about a second first. In that second `queryOnce` failed as offline, a search
  field said "nothing found", and an offline sign showed. `DISCONNECTED` now follows only if the new
  connection cannot be made, also when the network is lost right after the login.
- **Fixed (client): a login while the client is reconnecting no longer leaves it offline.** The login
  made one connection, the retry that was already planned made another, and the end of the unused one was
  taken for the end of both: on a slow network the client could say `DISCONNECTED` for good while it had
  an open connection. With a single server it now has at most one connection or one planned retry.
- **Fixed (client): an app that logs in each time it sees `DISCONNECTED` no longer hangs without a
  network.** Without a network, `setAuthToken` on a disconnected client now only stores the token, and the
  state stays `DISCONNECTED`. With a single server, the client logs in with it once the network is back.
- **Fixed (client): a login the server never answers is given up after 15 s.** On a connection that had
  died without a sign the client waited, and synced nothing, until the system closed it. This holds for a
  connection to a single server over a WebSocket.
- **Added (client): the optional `IStorageAdapter.setMetaIfAbsent(key, value)`.** It stores the value if
  the key has none and returns the one that is stored, in one atomic step. An adapter without it works
  as before, but two tabs that open a new encrypted store at once can still lose one tab's data.
- **Fixed (client): stored writes are kept, ordered and sent in the order they were made
  (`TG-SYNC-004` (f)).** While the client read the writes an earlier session had stored, it already
  sent new ones. A newer write of a key could reach the server before the stored older one, and the
  older value then won on every device. A write made during the read left memory and was not sent
  until the next start, and one acknowledged during it was sent again. Now the client sends no
  operation until its storage has answered the read of the stored operations, keeps everything
  written meanwhile, and sends the stored operations first. Reading, writing, queries and sync do not wait. If the read fails,
  one error is logged, new writes are sent, and the unread ones stay stored for the next start; if
  the storage does not answer for 30 s, one error is logged and nothing is sent until it does. Three
  more places kept the wrong order: `IDBAdapter`, for a write made just after the database opened;
  `EncryptedStorageAdapter`, for a small write or a `remove` made after a larger write, whose
  encryption took longer; and back-pressure `pause`, for a write made while earlier ones were paused.
  A custom storage adapter must give writes effect in the order of the calls.
- **Fixed (client): the later of two quick writes of one key wins (`TG-SYNC-004` (f)).** Of two quick
  writes of one key the later one wins, also when the server refused the first for a moment. Before,
  the first was sent again after the second and won on every device. For this, fast writes of one key
  reach other clients at most once per round trip; the writer sees each at once. When the server
  refuses a write for a moment, or its answer is lost, later writes of that key wait about 10 s, until
  the first is sent again; writes of other keys go on. All of them count as pending meanwhile, so a key
  written 100 times a second can reach the limit of 1 000 pending writes (`maxPendingOps`) in that time.
  For a faster stream, such as the position of a dragged object, use a topic.
- **Fixed (client): a client with more than 2 MB of unsent writes syncs (`TG-SYNC-004` (f)).** It sent
  them in one message, on which the server ended the connection, and the next connection did the same;
  over HTTP the request was refused again and again. Now they go in messages of at most 128 KiB, and
  an OR-Map's records too. A single write above about 2 MB can never be sent: it no longer holds up the
  others, and `onWriteRejected` reports it with `cause: 'value_too_large'`, at once when connected.
  Over HTTP the same follows a `413` for one write that was sent alone, also from a proxy with a smaller
  limit.
- **Fixed (client): an app without a server keeps every write.** After 1 000 writes it stored nothing
  more: new values showed up but were gone after a reload, because the limit of pending writes
  (`maxPendingOps`) waits for a server's answer. With `throw` new writes failed, with `drop-oldest` the
  oldest were left out when a server was added later. A client made without `serverUrl` and `connection`
  now has no limit, whatever its `backpressure` option says, and `getBackpressureStatus()` gives
  `max: Infinity`. Every write stays in storage and in memory until a server has accepted it, so store
  a value that changes many times a second only when it settles. Once you add a `serverUrl`, the stored
  writes are sent and the limit applies; the client reference names the exceptions under Backpressure.
  With a server nothing changes, also while it cannot be reached.
- **Fixed (client): many unsent writes no longer block the start of an app.** With a live query on a map
  (`useQuery`), the client worked out the sync state of the whole map again for every stored write it
  read, and for every write the server acknowledged. At the default limit of 1 000 that took 0.1 s; with
  the limit raised, or without one, 20 000 writes took 30 s. It now does so once for each start and
  each acknowledgement. A listener of the sync state is called once for them, no longer once per write.
- **Fixed (client): a write costs the same however many writes wait.** Each write went through the whole
  log of unsent writes, and rebuilt the sync state of every key of its map also when nobody listened.
- **Fixed (client, core): opening a large stored map no longer freezes the page.** With `useMap`,
  `useORMap` or `map.subscribe`, the listeners got a new copy of the whole map for every record that was
  read from the device or came from the server: for 10,000 records that was seconds of work, for 20,000
  over ten. A stored map is now shown in a few steps, after 1, 10, 100, 1,000 and then every 10,000 keys
  and at the end, and each message of the server in one. Your own writes are shown at once, as before.
  **If your code counts on a call for each record,** compare the entries with those of the last call.
- **Fixed (client, core): a map listener that throws no longer keeps records or other listeners from
  their turn.** It ended the reading of a stored LWW map, and a record of the server was shown but not
  stored. The error is now logged. At a write of your own, that write still throws it, but only after
  every listener was called; the value is then in the map, but, as before, neither stored nor sent, so
  a listener should not throw. And when a listener writes to the map, the listeners after it no longer
  get the older state last.
- **Fixed (client): an OR-Map keeps what it stored, whenever it is written to (`TG-SYNC-004` (g),
  `TG-MRK-002`).** A value added or removed right after `getORMap()`, before the map had been read
  from local storage, replaced the stored values of its key and the stored removes of the map with
  this session's part; so did every write after a read that failed, for the rest of the session. Now
  the write itself is stored and sent at once, and what is stored of the map changes only once it has
  been read; an entry that cannot be read is left as it is and shown again when it can. Offline
  writes of an earlier session are in their map from the start, also if the server confirms them
  before the map is opened. `getORMap()` no longer replaces a map the sync had already opened, which
  lost what the server had sent it. A key must be a string: `add()` with an object, a function or a
  symbol as its key throws a `TypeError`, where all such keys used to share one stored entry. The
  server is told that removes were applied only once they are stored.
  **After a long absence** the server has the client replace its OR-Maps by the server's. That full
  resync used to discard the OR-Map writes made before it that the server had not acknowledged, and
  whatever was written or received while it ran. Now they stay and are sent: a real offline write
  goes before the risk that a value removed long ago returns.
- **Fixed (client): `resetConnection()` treats the old connection as lost.** On a connection to a
  single server, pending writes are sent on the new connection as soon as it is admitted, where they
  waited up to 10 s, and a server record older than a pending write no longer replaces it after the
  reset, in memory and in storage (`TG-LWW-002`). `onWriteRejected` listeners stay registered, and
  the sync state of records (`useSyncState`) goes on, where every record read `synced` after a reset.
- **Fixed (client): a key removed while its map is being restored from local storage stays removed**,
  also when the stored record carries a later timestamp than the remove (`TG-LWW-001`).
- **Fixed (adapter-better-auth): signing in and sessions work.** With better-auth 1.4.17 and later,
  `signInEmail` answered "Invalid email or password" for the right password and `getSession`
  returned `null`, because the adapter gave joined rows under names better-auth does not read. The
  adapter is now built on better-auth's own `createAdapterFactory`, so joins, default values, ids
  and renamed fields follow better-auth's schema, plugins included. Tested with 1.4.17, 1.6.11,
  1.6.35 and 1.7.31, whose `consumeOne` and `incrementOne` (magic links, database rate limiter) are
  supported. Also fixed: `delete` and `update` act on every row that matches, not on the first, so
  a used code is refused and wrong attempts are counted when several codes were sent; `OR` clauses
  were read as `AND`; a `where` with `null` missed rows without the field, and one without a value
  matched them; an update stored the query's `_key` in the row.
- **Fixed (adapter-better-auth): a request sees what earlier requests did.** The adapter read only
  the client's storage, which is behind its memory. With a slow storage, a session was still accepted
  after sign-out, the old password after a change, and a code twice. Reads now go by memory first,
  and two updates of one row at once keep both changes. When the storage cannot be read, the request
  fails; it used to hang.
- **Fixed (adapter-better-auth): sessions and one-time codes expire.** A date is now stored as ISO
  text, because a `Date` arrives on the server as `{}`, and better-auth always gets a `Date` back.
  Before, `findMany` could hand it a text; better-auth checks `row.expiresAt < new Date()`, which
  is never true for a text, so an expired code from `emailOTP` was accepted. A stored `expiresAt`
  (or `…ExpiresAt`) that is `{}` or not a readable date now counts as expired: its users sign in
  again. So does one that is missing where better-auth requires it. Filters on dates, such as
  better-auth's cleanup of expired codes, now find their rows, those of earlier versions included.
- **Changed (breaking, adapter-better-auth): the adapter follows better-auth's contract.**
  - Joined rows are under the model's name (`user.session`, not `user.sessions`): one row or `null`
    on the side that holds the foreign key, a list on the other.
  - The option `foreignKeyMap` is gone. Declare the key in better-auth's schema instead:
    `references: { model: 'user', field: 'id' }`.
  - Called directly, `create` ignores an `id` unless you pass `forceAllowId: true`, `findMany`
    returns at most 100 rows unless you give a `limit`, and a model that better-auth does not know
    is an error.
  - A field renamed in better-auth's options (`user.fields.email: 'mail'`) is stored under the new
    name; rows stored before under the old name are not found. Map names do not change.
  - `advanced.database.generateId: 'serial'` is refused: devices that write offline cannot share a
    counter.

- **Fixed (client): a live query shows the client's own writes at once, offline too
  (`TG-LIVE-008`).** `client.query(...).subscribe` and `useQuery` showed a write their own client made
  only when the server's update of it came back: one round trip later online, never offline. A
  `map.set()` or `map.remove()` now changes the rows of the client's live queries of that map in the
  same step, by each query's filter, sort, limit and `fields`. While the write is on its way no older
  value of the key replaces it, across a reconnect too; once the server confirms the write the query
  shows the server's row again. A write the server refuses for good, or one that is dropped by
  back-pressure or cannot be stored locally, leaves the query's rows, while the map keeps the value as
  before (`client.onWriteRejected`). Consequences: `onDelta`, the change events of `useQuery` and an
  MCP `topgun_subscribe` feed carry an own write when it is made and, if it is refused, its reversal;
  editing a row loaded by `loadMore()` keeps it in the list; rows a query reads from local storage
  before the server answers hold only the `fields` asked for, and arrive together with writes made
  meanwhile; a page of `loadMore()` that arrives late no longer replaces a newer live row; a listener
  that subscribes again offline to a query object it had left is given the rows the object kept,
  where it used to hear nothing. Not covered:
  queries with a `cursor` and live searches, which show an own write at the server's
  update; OR-Map entries, which are no query rows. After several quick writes of one key the
  query may end on an earlier one of them, if that is the one the server applied last. Against a server
  that does not confirm writes (every published 2.x) and in cluster mode the own value stays after the
  acknowledgement until the key's next change or the next snapshot; over HTTP `/sync` that is the next
  poll.

- **Fixed (client): a device whose clock is ahead of or behind the server no longer keeps a losing
  write as synced (`TG-LWW-002`).** The server keeps the last LWW write of a key to reach it, but a
  device compared the server's records with the timestamp its own clock had put on its write: a
  device an hour ahead kept its earlier write, reported it `synced` and stored it, while the server
  and every other device held a later one. The client now places every server record of a key by
  the server's timestamps: at the acknowledgement it takes the timestamp the server minted for its
  write (`OP_ACK.stamps`), a server record that arrives while a write of the key is still pending
  waits and is settled at its acknowledgement — or at its refusal, which now ends on the server's
  record instead of the local value when one arrived meanwhile — and a key acknowledged without a
  timestamp (a replayed write) takes the next server record whatever its timestamp. After an online
  write the writer's LWW Merkle root equals the server's, so its next sync walks nothing. One
  consequence for TTL records: the client still decides expiry by its own clock, and the writer's
  own TTL record now carries the server's timestamp, so on a device whose clock is ahead by more
  than the TTL the writer's own record is hidden locally from its acknowledgement on, as every TTL
  record written by another device already was there; the server and devices with a correct clock
  are unaffected. Not covered: a server without `OP_ACK.stamps`, cluster mode, HTTP `/sync`, and
  records acknowledged before the upgrade, which keep their timestamp until the key changes again.

- **Added (server): `OP_ACK` names the timestamp the server minted for each LWW write.** An
  acknowledgement over WebSocket now carries `stamps`, one `{ opId, millis, counter, nodeId }` per
  acknowledged LWW `PUT` with a record and per `REMOVE`: the timestamp the server minted for that
  write under the key's writer — for a `PUT` the one it stored and broadcast — so for one key the
  stamps follow the server's apply order (`TG-KEY-001`); the order of the entries is unspecified,
  match them by `opId`. `OR_ADD` and `OR_REMOVE`, operations without an id, a `PUT` without a
  record and an operation answered as already applied (`TG-SYNC-005`) get no entry, while an
  explicit `REMOVE` is stamped whatever the map's kind; the field is absent when there is none, and
  HTTP `/sync` acknowledgements do not carry it. Each entry carries its own node id. An older client ignores the field.

- **Changed (server): a client operation applied before a crash is still known after the restart,
  while its write-ahead-log entry is (`TG-WAL-016`).** The WAL entry of a client operation with an
  id and `opOrigin` from an authenticated client now carries the operation's replay mark — the
  writer's tenant, principal id and kind, the origin and the operation id — under the payload key
  `opMark`, and the recovery after a crash rebuilds the mark of every entry it stores, so a re-send
  of such an operation after the restart is acknowledged and not applied again. It covers the
  entries above each partition's applied watermark at the restart, at most 3870 per WAL partition
  (the newest); an operation the store already held before the stop — so every operation after a
  clean stop — is applied again when re-sent, as before. The `WAL recovery complete` line gains
  `op_marks` and `op_marks_dropped`. No format change: unmarked entries are byte for byte what they
  were, the segment format is unchanged, and an older binary that reads this WAL replays a marked
  entry as before and ignores the mark. With encryption at rest off, WAL segments now hold the
  tenant, principal id, origin and operation id of marked writes until they are collected.

- **Changed (server): each floors entry is charged to the op budget like one operation
  (`TG-RATE-001`, `TG-RATE-002`, `TG-SYNC-005` (i)).** An `OP_BATCH` now costs its operations plus
  the decoded entries of its `opOriginFloors`, and a `/sync` request its operations, queries and
  floors entries, at least one. A floors frame of 64 entries cost one token before, so one subject
  could replace every stored floor within one burst; now what one subject displaces of others'
  replay evidence is bounded by its op budget. No per-principal or per-tenant quota is kept. A
  client with one origin pays what it paid before; a client that holds n floors pays n tokens per
  floors frame, which matters only with a budget below about 64/s or a burst below 64.

- **Fixed (server): a slow live query no longer stalls the node, and every failed query gets an
  answer (`TG-LIVE-006`).** A query's scan ran on the one worker that also answers heartbeats,
  sync requests and every other query of the node, for up to the 5 s operation timeout: one slow
  scan stalled them all, and a scan that needed longer was cut off every time, so its live query
  ended after three resubscribes. Now only the query's registration runs there; the scan runs in a
  task of its own that lasts as long as its connection, with at most `available_parallelism`
  (1–16) scans running at once on a node, subscribes and re-snapshots together, at most 256
  queries at work at once on a node, and at most 32 at once from one connection, whose further
  queries wait instead of being refused, so a client that resubscribes many live queries on
  reconnect gets every snapshot. A heartbeat sent behind a query of the same connection that waits
  for one of its 32 places waits with it. A live query whose connection's outbound queue is full
  waits for a place in it instead of getting `QUERY_SNAPSHOT_OVERFLOW`, so a slow client's
  resubscribes no longer meet the same full queue; the `reason="channel"` series of
  `topgun_query_snapshot_overflow_total` is removed. A query that waits for room in its client's
  outbound queue does not count against the node's 256, so a client that stops reading its
  socket cannot keep other clients' queries refused. A one-shot or live query that fails —
  refused by a policy, a tenant or the map name rule, a cursor that does not decode, a server
  error — now gets a `QUERY_RESP` with its query id and `code: QUERY_FAILED` instead of no answer,
  and a one-shot query the node sheds gets it instead of an `ERROR 429` no query could be matched
  to. New metrics: `topgun_query_subscribe_tasks`, `topgun_query_scan_waiters`,
  `topgun_query_scan_oldest_wait_seconds`, `topgun_query_sub_failures_total{kind}`,
  `topgun_query_subscribe_slot_waiters`, `topgun_query_subscribe_slot_oldest_wait_seconds`,
  `topgun_query_subscribe_task_waiters`, `topgun_query_subscribe_task_oldest_wait_seconds`.

- **Fixed (server): a connection whose socket writer stopped is closed (`TG-LIVE-003`).** When the
  task that writes a client connection's socket ended — a write error its read side did not see, or
  a panic inside it — the connection stayed open and subscribed: its client's pings kept it alive,
  and the live events it was owed were dropped with no disconnect, so its views could stop
  updating with no signal until the client's own heartbeat noticed (15–20 s for the TypeScript
  client; never for a client without one). Now the end of that task, whatever its cause, cancels
  the connection: it is torn down with its live queries and searches, its socket closes, and the
  client reconnects and resyncs, also when closing the socket's write half never completes (a
  client that stopped reading). A writer that panicked is logged at `ERROR` with its connection
  (`the writer task of a client connection panicked; the connection is closed`). No such writer
  failure is known to have occurred; shown in-process with a writer made to fail or panic.
- **Changed (server): a client operation the server has already applied is acknowledged and not
  applied again (`TG-SYNC-005`).** An operation that is sent again — after a lost acknowledgement,
  a timeout, a reconnect or a reload, by another tab on the same store, or once over WebSocket and
  once over HTTP — used to be applied a second time under a fresh server timestamp, so an LWW write
  or a remove could undo a newer write another device had made meanwhile. Now, while the server
  runs, such a re-send from an authenticated client is acknowledged as accepted and changes
  nothing: the server remembers, per principal and per `opOrigin`, the operations it applied, and
  takes the floors the client reports as proof that every operation of that origin below the floor
  was accepted. After a restart only operations below a floor the client reports again are skipped;
  an operation applied before the restart and never acknowledged is applied again when re-sent, as
  before. Not de-duplicated: operations without `opOrigin` or with an id that is not the decimal
  text of a safe integer, `TOPGUN_NO_AUTH` servers and anonymous HTTP requests, and a re-send that
  reaches another node of a cluster. The memory is bounded and never refuses or delays a write (see
  "Replay de-duplication" in
  `packages/server-rust/docs/CONFIGURATION.md`); new metrics, present from the first scrape:
  `topgun_op_replay_skipped_total{evidence}`, `topgun_op_replay_evictions_total{evidence}`,
  `topgun_op_replay_marks` and `topgun_op_replay_floors`.
- **Changed (client, protocol): every operation carries the origin of the client that wrote it, and
  the client reports a floor per origin (`TG-SYNC-004` (e)).** An operation's row holds `opOrigin`,
  32 lowercase hex characters minted from `crypto.getRandomValues` by the client instance that
  wrote it, and every send of the operation — a resend after a lost acknowledgement, a reconnect,
  a reload, or another tab on the same store — carries the row's value. The client also sends
  floors frames, an `OP_BATCH` with no operations and an `opOriginFloors` map, on each new
  connection and within a second of a floor's rise; over HTTP the map rides on the request body.
  This change alone changes no server behaviour; the server uses both fields to apply each operation
  once (`TG-SYNC-005`, above). Rows written before this release are sent without an origin.
- **Fixed (server): an OR-Map add is stored under the client's tag (`TG-OR-009`).** The server used
  to store every OR-Map add under a tag of its own, which the client never learned except from its
  next sync. An add that was sent again — a lost acknowledgement, a timeout, a reload — was stored
  once more under yet another tag, and the client's next sync pushed its own tag back beside the
  server's, so one add became several entries; and a remove made offline named the client's tag and
  removed nothing on the server, so the value came back. Now an add keeps the client's tag: an add
  is no longer duplicated by a resend or by the next sync, and a remove made offline removes it on
  the server. This holds for adds made after the upgrade; an entry stored before it keeps its server
  tag, which an offline remove names only after a sync. Nothing is newly refused: a client tag that
  is empty or holds `|` or `#`, as an old client with such a `nodeId` makes, is replaced by a server
  tag as before. A configured `nodeId` must be unique per live client instance.
- **Changed (server): a client that reads its live-query updates slowly is re-snapshotted instead of
  disconnected (`TG-LIVE-004`).** Updates a connection cannot take yet wait in a per-connection
  stage, one per query and row: a newer update of a row replaces the waiting one, and an ENTER
  followed by a LEAVE is dropped. A connection's stage holds at most 20 000 updates or 64 MiB, and
  all connections' stages of a node 1 GiB together; past either, the query with the most waiting
  updates (on the node, the connection with the most waiting bytes) drops them and gets a fresh
  `QUERY_RESP` under the same query id, which the client applies as a full replacement — no client
  change. Before, the first update lost on a full outbound queue disconnected the client
  (`TG-LIVE-003`), which then resubscribed everything; an update whose value could not be encoded did
  so too and now re-snapshots its queries. Still disconnected: a client too slow for its map events
  or live-search updates, a client whose re-snapshot cannot be built, and the subscribers of a map
  whose fan-out delivery panicked. New metrics, present from the first scrape:
  `topgun_live_stage_entries`, `topgun_live_stage_bytes`,
  `topgun_live_stage_oldest_entry_age_seconds` and `topgun_outbound_queue_depth_max` (the last two
  sampled once a second), `topgun_live_stage_folds_total{result}` and
  `topgun_live_resnapshots_total{outcome}`.
- **Changed (server): a client that reads its LWW map events slowly waits in its stage instead of
  being disconnected at the first one lost (`TG-LIVE-004`).** A `PUT` or `REMOVE` `SERVER_EVENT` of
  an LWW map now waits in the connection's stage, one entry per map and key that holds the key's
  last `PUT` and last `REMOVE` in the order they came (at most two frames), encoded once and shared
  by every connection it is staged for; OR-Map events still go straight to the outbound queue and
  still disconnect a client too slow for them (`TG-LIVE-003`). A map has no fresh result of its
  own, so the client is disconnected with the new cause `stage_overflow`
  (`topgun_live_event_loss_disconnects_total{cause="stage_overflow"}`, present from the first
  scrape) when its stage is past a bound with no live-query update left to re-snapshot, when map
  events (at least half a bound: 10 000 entries or 32 MiB) drive a fifth overflow of it within 10 s,
  or, once no connection of the node has a live-query update waiting, when it holds the most
  waiting map-event bytes of a node over its 1 GiB stage budget. It reconnects and resyncs as after
  any lost event. `topgun_live_stage_entries`, `topgun_live_stage_bytes`,
  `topgun_live_stage_oldest_entry_age_seconds` and `topgun_live_stage_folds_total{result="replaced"}`
  now count map events too. A connection whose only excess is a fresh result still being written
  is not disconnected for it, and while a node is over its budget only by the fresh results in
  flight it sheds, counts and disconnects nothing (it can stay over by at most those results, one
  per connection). A subscriber can now receive an OR-Map event before an LWW event of the same map that
  was applied earlier (each key's events keep their order). Events a stage drops with no
  disconnect counted for them are counted in `topgun_live_stage_dropped_total{reason}`
  (`after_loss`, `no_owner`, `peer_overflow`), present from the first scrape.
- **Fixed (server): a live subscribe that the operation timeout ends, or that is shed, is answered
  (`TG-LIVE-001`).** It used to get no answer the client could route to the query: a timed-out one
  got nothing, a shed one a generic `ERROR` 429, and the client waited for the query's snapshot for
  ever: a query resubscribed after a reconnect kept its stale rows and was never fed again. It is now
  answered with an empty snapshot and then `QUERY_SNAPSHOT_OVERFLOW` (not counted in
  `topgun_query_snapshot_overflow_total`), on which the client resubscribes after a backoff. The
  TypeScript client applies the empty snapshot as an answer: until the resubscribe's snapshot
  arrives the query is settled with no rows and no error — `whenSettled()` resolves, the rows it
  held leave with change events, and an MCP `subscribe` takes `[]` as its baseline. An overflow
  that comes after three resubscribes in one chain raises the overflow error, and the query stays
  empty until the next reconnect, or until the query gets a listener again after its last one
  left. Still unanswered: a one-shot query that times out, and a live subscribe that ends in an
  internal error (a handler panic, a snapshot that cannot be encoded).
- **Changed (server): a write is checked against the live queries it can concern, not against every
  live query of its map (`TG-LIVE-005`).** Live queries are indexed by an equality, `in` or range
  condition of their filter, so a write among 10 000 selective live queries no longer evaluates and
  locks all of them; a filter without such a condition (`or`, `not`, `like`, `!=`, …) is still
  evaluated for every write. A live result no longer re-sorts all its rows when one changes, and a
  live query without a limit no longer keeps a copy of its rows' values in memory. No API, wire or
  filter semantics change.
- **Fixed (client, adapters): an acknowledgement deletes exactly the stored operations it accepts
  (`TG-SYNC-004`).** It used to delete every stored operation up to an id. An unsent write of another
  tab of the same database, a write of an earlier session while the operation log was still loading,
  or a write whose commit had not returned could be deleted with it and was then lost if its tab
  closed. Operations accepted out of order stayed stored and were sent again after a restart; they
  are now deleted by their own acknowledgement. A delete the storage refuses is retried after 10, 20,
  40 and then every 60 s, and once more on `close()`, instead of being forgotten; a refused write is
  not sent again while its delete fails. `IDBAdapter` reclaims, at the load, the acknowledged rows
  that 2.0.0 marked `synced: 1` and kept. A tab that still runs an older client on the same database
  keeps deleting by prefix until it is reloaded.
- **Changed (client): `IStorageAdapter.deleteOps`, and `markOpsSynced` deprecated.** An adapter may
  implement `deleteOps(ids)`, which deletes the given rows in one atomic step (the engine passes at
  most 100); without it the engine calls `deleteOp` once per row. `markOpsSynced` is deprecated, not
  called by the engine, and optional in the interface, so a custom wrapper that forwards it no longer
  compiles until it checks for it or drops it. `EncryptedStorageAdapter.markOpsSynced` is removed. A
  row id must never be issued twice in the life of a store, deleted rows included: an adapter that
  reuses ids can have a late delete remove a newer, unsent write.
- **Fixed (server): a panic in an operation's handler costs that operation only (`TG-DISP-002`).** It
  used to end the worker task for good: a partition worker's writes were refused until a restart, and
  with the global worker went queries, sync, search and the heartbeat of every client. The operation
  is now answered with the transient `internal error: the operation's handler panicked` (a single
  message still gets no frame), logged at `ERROR` and counted in `topgun_operation_panics_total`.
- **Fixed (packages): published packages depend on each other by caret range, not an exact
  version.** Internal dependencies were declared `workspace:*`, which pnpm publishes as the exact
  version current at publish time, so `@topgunbuild/react` 2.0.1 required `@topgunbuild/client`
  2.0.1 and `@topgunbuild/adapters` 2.0.0 required 2.0.0. A fresh `create-topgun-app` project
  therefore installed three copies of the client (2.0.0, 2.0.1, 2.0.2), and `npm run build` failed
  with `TS2322` ("Types have separate declarations of a private property 'nodeId'"). They are now
  `workspace:^` and publish as `^<version>`, so an app resolves one client. Takes effect with the
  next npm release of every package that depends on another.
- **Added (mcp-server): `mcpName` in `package.json`** (`io.github.TopGunBuild/topgun`), which the
  official MCP registry requires to match a published npm package before it lists a server. Takes
  effect with the next npm release of `@topgunbuild/mcp-server`.
- **Fixed (client): the HTTP transport recovers by itself.** With `HttpSyncProvider`, directly or
  through `AutoConnectionProvider`, one failed poll left the client disconnected for good: writes
  made after it were never sent, and a failed first connect polled nothing. Now the next answered
  poll connects it again, and each pending write is sent. `connect()` rejects when its request fails
  **and** keeps polling: call `close()` to stop; Node stays alive until then. `connected` is emitted
  on every establishment, exactly once, and `reconnected` follows it after a recovery. The engine no
  longer waits 500 ms after connecting over HTTP, and runs no heartbeat there (it reconnected an idle
  client about every 20 s). One request is in flight at a time, its timeout covers the response body,
  and `close()` ends the session: no request, event or timer follows it, and a pending `connect()`
  rejects; `forceReconnect()` after it does nothing. `connect()` and `forceReconnect()` on a
  connected provider emit `disconnected` first, with node id `'http'` (`forceReconnect()` gave
  `'default'`). When part of a response cannot be processed, the operations it acknowledged are not
  sent again. The readiness and the missing heartbeat apply to every provider that declares
  `transport: 'http'`: it must emit `connected` only once the server admitted the client, and detect
  a lost connection itself. Direct users of the provider: queries queued or in
  a failed request are dropped when the connection is lost (the engine subscribes its own again),
  and a frame whose operations are all still held by the provider is not queued twice.
  `AutoConnectionProvider` keeps one HTTP provider per session, `resetConnection()` no longer
  orphans it, `close()` ends a `connect()` that is still probing WebSocket, and of two overlapping
  `connect()` calls the first to install a provider wins. The end of an earlier connection attempt
  no longer changes the state of a later one. On every transport, a
  refused write is not sent again while its removal from storage is in progress.
- **Fixed (server): a sort value a client writes can no longer panic a query or a live window, and
  paging no longer loses rows.** A map that held `NaN`, array, map or binary values in a sort field
  could panic the server's sort. On a fan-out lane that disconnected the map's live subscribers; in
  a subscribe or a one-shot sorted query it ended the worker that serves every query, search and
  sync start of the node, until a restart. Cursor paging skipped or repeated rows that tied on the
  sort value when the records held a field named `key` or `_key`, dropped tied groups, and lost the
  rows after a page that ended on `NaN` or an infinity. Neighbour selection of the vector index no
  longer relies on its input being sorted.
- **Changed (server): one sort order for every query (`TG-SORT-001`).** The page, the rows of a
  filtered or unlimited query, cursor paging and the live window now use one total order: booleans <
  numbers < strings < missing, `desc` reversing a field.
  (1) Under `desc`, rows with a missing or null sort value come first in every query; they were last
  in filtered or unlimited queries and in paging.
  (2) Booleans sort `false < true` before numbers in every query and in live windows.
  (3) Arrays, maps, binary and ext values sort as missing everywhere.
  (4) `NaN` sorts after the other numbers everywhere.
  (5) Ties are broken by the record key, not by a record field named `_key` or `key`; tied groups
  page correctly.
  (6) Sorting by `_key` sorts by the record key, in live queries and on the client too. A field
  `_value` is no longer a way to sort a map of scalars (it worked in one plan only).
  (7) Cursor contents changed; cursors stay opaque, and one issued by an older server is still read,
  though one page boundary may skip or repeat rows whose position changed. After a rollback an older
  server misreads a newer cursor (under `desc` the paging can end early): restart the query. Sorted
  queries on a cluster are right once all its nodes run one version.
- **Changed (server): client sockets have `TCP_NODELAY` set.** Before, a small message (a live-query
  update, an acknowledgement) written while an earlier one was unacknowledged waited for the
  client's ACK, which a Linux client typically delays by 40 ms. `NetworkModule`'s TLS connections
  are now tuned as plain ones are (`TCP_NOTSENT_LOWAT` on Linux included).
- **Changed (server): map events and live-query updates are delivered off the write path, and a
  write can now be refused with 429 when delivery falls behind (`TG-FAN-001`).** A write's
  `SERVER_EVENT` and `QUERY_UPDATE`s used to be produced by the write itself while it held its key's
  writer. They are now queued, in the key's write order, on one of the node's fan-out lanes (one per
  CPU core, at most 16; the lane is chosen by the key) and delivered by that lane's own thread after
  the write returns, so a writer's acknowledgement can reach it before other subscribers get the
  change. Writes of different keys — also from one connection in sequence, and of one map — can
  now reach a subscriber in another order than they were applied; one key's changes keep their
  order, and the subscriber still ends on the same state. A write is now refused with the transient `429 Overloaded`, before it changes anything,
  when its key already has 1024 deliveries pending, or when it would be queued (its map has a live
  subscription, or its key still has deliveries pending — so a map whose last subscription has
  just left can refuse too) and its lane holds 16 384 entries or 64 MiB. The client keeps a refused
  write and sends it again 10 s after its send, then at 20 s, 40 s and every 60 s; the writes of a
  refused batch that were applied before the refused one are applied again, with new timestamps.
  The expiry sweep keeps a refused removal and backs off, so an expired record can stay stored
  (hidden from every read) for as long as its lane refuses. A live subscribe now waits, before it
  sends its first result, until every write applied before it is delivered, so its first result
  carries writes still queued for delivery, the subscriber's own included (`TG-LIVE-001`). A
  `SERVER_EVENT` that cannot be encoded no longer skips the live-query delivery of the same write
  nor fails a write that took effect. New metrics, present at zero from the first scrape:
  `topgun_fanout_lane_entries{lane}`, `topgun_fanout_lane_bytes{lane}`,
  `topgun_fanout_lane_oldest_entry_age_seconds{lane}`, `topgun_fanout_lane_entries_total{lane}`,
  `topgun_fanout_lane_refusals_total{lane, bound}` (`entries`, `bytes`, `key`) and
  `topgun_fanout_lane_panics_total{lane}`; `topgun_fanout_lane_fence_wait_seconds` appears with the
  first live subscribe. A delivery that panics disconnects the map's live subscribers, who reconnect
  and resync, under the new `topgun_live_event_loss_disconnects_total{cause="fanout_failed"}`
  (`TG-LIVE-003`).
- **Changed (server): the data-plane op-rate limit is one budget per caller, not per connection
  (`TG-RATE-002`).** The data-plane op-rate limit (20 000 ops/s, burst 40 000) is now one budget per
  authenticated principal (tenant, `sub`, kind) or, on a `TOPGUN_NO_AUTH` server, per client address,
  shared by all of its WebSocket connections and HTTP `/sync` requests on a node; guests of one
  tenant from one address also share a second budget. A client that relied on several connections
  for more throughput is now held to one budget. `/sync` answers 429 with `Retry-After` when the
  budget is spent. Configure with `TOPGUN_OP_RATE_PER_SEC` / `TOPGUN_OP_RATE_BURST`.
  `NetworkModule` serving TLS now passes the client address to handlers, as plain serving does,
  and no longer panics while it builds its TLS configuration. With
  `TOPGUN_TRUSTED_PROXY=1`, the budget and the admin/login rate limiter read only the rightmost
  `X-Forwarded-For` entry: when it is not an IP address (`unknown`, an address with a port) the
  header counts as absent (then `X-Real-IP` is used, as when it is absent), where before the
  next parseable entry to its left — one the client wrote — was taken. The k6 scenarios sign one
  token per VU from `JWT_SECRET`; `JWT_TOKEN` and `pnpm test:k6:token` are gone.
- **Changed (client): `setAuthToken` and `setAuthTokenProvider` on a connected client reconnect.**
  Called while the client is connected, or after its handshake `AUTH` went out, either one closes
  the connection and opens a new one with the new credentials, and pending writes are sent again
  under the new principal; a write the new principal's policies refuse is reported on
  `onWriteRejected`. Before, the new credentials took effect only at the next reconnect. A guest
  that logs in switches with `setAuthTokenProvider(userProvider)`. With a token provider the client
  now refreshes in band: it asks the provider again at `max(30 s, R - min(60 s, R/2))` after each
  `AUTH_ACK` (`R` the time left until the token's `exp`) and sends a different token on the open
  connection, which keeps its state, queries and subscriptions; with no answer in 10 s it keeps the
  connection and sends no further refresh on it. Each connection now carries one handshake `AUTH`;
  before, `AUTH_REQUIRED` made the client send a second one. After `AUTH_FAIL` `4401` the client
  never sends the refused token, or one whose `exp` is not later, again: with a provider it closes
  the connection and asks the provider again, after 1 s doubling to 30 s, before it opens a new
  one; without a provider it drops the token and calls `onAuthRequired`, as before. After `4409`
  it reconnects at once and asks the provider again. With a provider the handshake sends exactly
  what the provider returns: a `null` no longer falls back to an earlier token, and
  `setAuthTokenProvider` drops a static token set before it. The MCP server is unchanged.
- **Fixed (client): the browser's `online` event reconnects again after `resetConnection()`.**
  `SingleServerProvider.connect()` after `close()` now restores the provider's `online` / `offline`
  listeners; before, `resetConnection()` removed them for good, so after it an offline browser did
  not reconnect when the network returned.
- **Changed (server): a WebSocket connection closes when its token expires (`TG-AUTH-001`).** At
  the token's `exp` plus the 60 s JWT leeway the server sends `AUTH_FAIL` with `code: 4401`, closes
  the connection and counts it in `topgun_ws_token_expiry_closes_total`; a handshake with an
  expired token is refused with the same code. Before, a connection outlived its token for as long
  as it stayed open. `TOPGUN_CLOSE_ON_TOKEN_EXPIRY=false` keeps the earlier behaviour; any value
  other than `true`, `1`, `on`, `yes`, `false`, `0`, `off`, `no` (any case) stops the server at
  startup, and the startup summary line reports `close_on_token_expiry`. A client can refresh in
  band by sending a new `AUTH` on the open connection: a token for the same tenant, `sub`, kind and
  set of roles moves the deadline and is acknowledged; any other token gets `AUTH_FAIL` (`4409`
  another principal, `4401` expired, no code otherwise) and the close, whether or not the closing
  is on. Before, such an `AUTH` was ignored. `4401` and `4409` are `AUTH_FAIL` codes, not WebSocket
  close codes. The MCP server holds one token and does not refresh: with the closing on, give it a
  token that outlives its session.
- **Security (server): the admin API refuses guest tokens.** With `TOPGUN_GUEST_CLAIM` set, a token
  whose guest claim is `true` is refused with 403 whatever its roles, and one whose guest claim is
  not a boolean with 401. Before, a guest token carrying the `admin` role was admitted.
- **Added (server): a guest's device credential is kept in memory only (`TG-AUTH-002`).** A guest
  connection is given a device credential of the same shape as a user's, but signed with a key the
  server draws at start and never stores, so a guest leaves no row in `_topgun_device_credentials`.
  It re-binds the guest's device within one server process and only for the tenant, kind and `sub`
  it was issued to; after a restart the guest is given a new device. A user's credential is stored
  and survives restarts as before. A device credential issued to a token before it carried the
  guest claim is replaced once.
- **Added (server): guest principals, which never get the admin bypass (`TG-AUTHZ-005`).** With
  `TOPGUN_GUEST_CLAIM` naming a top-level JWT claim, a token whose claim is `true` is a guest and
  one where it is absent or `false` a user; any other value refuses the token, on the WebSocket
  handshake and on HTTP `/sync`. Unset, every token is a user. Conditions gain `auth.kind`
  (`"user"` or `"guest"`). A guest is held to the policies even when its `sub` is listed in
  `TOPGUN_ADMIN_SUBJECTS`. The app backend mints guest tokens; TopGun ships no mint endpoint. The
  claim `tg_link` is reserved: a token whose `tg_link` is not a string is refused, whether or not
  guests are on, and a string is ignored. The server refuses to start when `TOPGUN_GUEST_CLAIM` is
  empty, not Unicode, set with `TOPGUN_NO_AUTH`, names `sub`, `roles`, `exp`, `iat`, `nbf`, `iss`,
  `aud` or `tg_link`, or names the tenant claim, and when `TOPGUN_TENANT_CLAIM` is `tg_link`. The
  startup summary line reports `guest_claim`. Earlier binaries ignore `TOPGUN_GUEST_CLAIM`, so
  after a rollback guest tokens are users there.
- **Added (server): policy templates scope one policy set to each principal's own maps, keys and
  topics (`TG-AUTHZ-003`, `TG-AUTHZ-004`).** A whole `mapPattern` segment `{auth.id}` or
  `{auth.tenant}` matches only the caller's own value (`{auth.tenant}.visitor.{auth.id}.**`), and an
  optional `keyPattern` on a write rule, split at `:`, limits the keys it covers
  (`keyPattern: "{auth.id}:*"`); every key a write names is checked. A placeholder the caller
  cannot fill — no caller, an empty value, or a value containing the separator — never makes an
  allow match and never stops a deny, and is logged once per policy. Conditions gain
  `resource.map` and `resource.key` (the evaluated map and key) and `auth.tenant`. The admin API
  refuses a malformed placeholder, a `keyPattern` on a rule other than `write`, `{auth.tenant}`
  with tenancy off, and a condition reference outside `auth`, `data`, `resource.map` and
  `resource.key` (`resource.to` is reserved).
- **Changed (server): a policy condition that references an unknown namespace now fails closed.**
  A `valueRef` outside `auth`, `data` and `resource`, and bare `resource` or a `resource` field
  other than `map` and `key`, make their comparison unknown: an allow does not match and a deny
  applies, also under `!`. Before, such a `valueRef` never resolved, so its comparison was
  false, and an attribute `resource…` read a record field of that name. A stored attribute
  `resource.map` or `resource.key` now names the evaluated map or key instead of a record field,
  and a stored `valueRef` `resource.map` or `resource.key`, which used to resolve to nothing,
  now names the evaluated map or key too, so a stored allow such as `data.owner == resource.key`
  can start to match. Each stored policy whose meaning changes is named by one `WARN` at start.
- **Rollback note (server):** a policy that uses a placeholder or a `keyPattern` is stored in an
  encoding earlier binaries do not read: on a store that holds one, they stop at start with
  `FATAL: policy recovery failed: decode policy '<id>'`. Delete such policies before rolling back.
  A policy stored by an earlier binary whose `mapPattern` contains `{` or `}` stops this one at
  start the same way; the troubleshooting guide has the way out.
- **Security (server): a permission-policy condition's `auth.…` now reads the authenticated
  caller, never the written record (`TG-AUTHZ-002`).** A condition comparing `auth`, `auth.<f>` or
  `auth.<f>.<g>` with a literal (`auth.id == 'bob'`), or `auth.<f>` with another `auth.<g>`, was
  decided by the record's own `auth` field, so a writer could satisfy an allow by putting
  `{auth: {id: 'bob'}}` in its value, or escape a deny by leaving it out. Such conditions now read
  the principal for every operator, also in policies stored before the upgrade and in JSON
  `condition` nodes; nothing needs re-creating. A reference the principal cannot answer — no
  authenticated caller, or an `auth.…` field other than `id`, `roles`, `kind` and, for a tenanted
  caller, `tenant` — is unknown: an allow
  does not match and a deny applies, also for the documented forms such as
  `data.ownerId != auth.id`, whose deny did not apply to an anonymous caller before. `auth == null`
  and `auth != null` are unchanged. An operation evaluated without a record — a read, a remove, an
  OR-Map write, and every other write that carries no LWW record value — now decides
  `auth`-only conditions from the principal; before, they never matched. `conditionExpr` refuses
  `data.auth.…` and `data.resource.…` with 400. A stored condition whose compared field was a
  record field named `auth` (`data.auth.<f> <op> …` with any operator, or `auth.<g> <op>
  data.auth.<f>`) now reads the principal and has to be re-authored; a record field `auth` used
  only on the right (`data.x == data.auth.y`) still reads the record. Query predicates are
  unchanged.
- **Changed (server): one refused flush commit starts a store-wide hold (`TG-WB-009`).** When the
  store refuses a flush commit, every write of the pass goes back to the buffer unchanged, and the
  server does not call the store for 0.5 s, then for 1, 2, 4 and 5 s while it keeps refusing; each
  retry is an ordinary pass over everything due, and the first accepted pass ends the hold. Before,
  a refused commit was split in halves down to single writes, a write refused on its own got a
  retry schedule of its own, a hold began only after both halves were refused, and a one-write
  probe ended it. Those mechanisms existed for a record the store refuses on its own, which is now
  refused before it is acknowledged or stops the node. A store that refuses every commit is called
  15 times in the first minute. The shutdown drain keeps a hold in force when the stop begins and
  retries a refused commit on the same lengths until `TOPGUN_WRITEBEHIND_SHUTDOWN_TIMEOUT_MS`,
  instead of splitting it, so a stop while the store refuses can take up to that long; what it did
  not store stays in the write-ahead log and replays at the next start.
- **Changed (server): the retry warning and the refusal age follow the hold.**
  `Write-behind entries are being retried: the store refuses them` is logged when a hold begins and
  then at most once per 30 s, with the fields `buffered`, `oldest_refusal_age_s`, `hold`,
  `refused_passes` and `error`, which now carries the whole error chain of the last refused
  commit; the fields `retrying`, `attempts`, `map` and `key` are gone.
  `topgun_write_behind_oldest_refusal_age_seconds` is now the time since the first refused commit
  of the hold in force, 0 when no hold is in force; before, it read 0 when a hold began.
- **Changed (server): an in-place OR-Map write is held to the per-record limit (`TG-WB-012`).** An
  OR add, an OR remove, a tombstone prune or a client's push diff that would grow its key's slot
  past 64 MiB of estimated size is refused before it changes anything, with the temporary
  `record too large: …` error, counted in
  `topgun_write_behind_capacity_refusals_total{bound="record"}`; so is an OR remove of a tag the
  key does not hold, which adds a tombstone. A write that does not grow the slot is always
  admitted, so a key at the limit shrinks as its entries are removed. A push diff loses only the
  entry of that key, which also counts in
  `topgun_or_push_entries_refused_total{reason="record_limit"}`.
- **Changed (server): a buffered value that cannot be encoded stops the node (`TG-WB-010`).** The
  flush logs the broken-store line with `cause="inconsistent"` and `site="encode"`, and the node
  exits 72, instead of retrying the value for ever; at the next start recovery keeps that write's
  frame unapplied with `cause="prepare"`. No such value is known.
- **Removed (server): `topgun_write_behind_retrying_entries`.** No write is refused on its own any
  more; watch `topgun_write_behind_store_hold` and
  `topgun_write_behind_oldest_refusal_age_seconds`.
- **Fixed (server): an acknowledged write whose stored value exceeded 4 GiB is no longer lost
  silently.** RocksDB drops a batch entry above its per-entry limit with a status its Rust binding
  does not return, and wrote the rest of the batch — the key's version row and the advanced
  write-ahead-log watermark included — so such a write was acknowledged and then lost for good. An
  OR-Map key has no size limit of its own, so a slot that accumulated enough adds could get there.
  The engine now checks every key and value against RocksDB's limits before it builds a batch and
  refuses the whole batch; on the flush path that stops the node with exit 72,
  `cause="inconsistent"`, and the write stays in the write-ahead log (`TG-WB-012`).
- **Changed (server): writes the store could refuse on its own are refused before they are
  acknowledged, for every origin (`TG-WB-012`).** A map name the store refuses (empty, ending in
  `__backup`, containing U+0000) is refused at write-behind admission also for trusted origins,
  which skipped the ingress check; a put to a new map is refused once the store has no map id left
  to give (2³² − 1 per store, never reissued; `map id space exhausted: no new map can be created in
  this store`); and one plain record is limited to 64 MiB of estimated size, its key included
  (`record too large: …`, counted in `topgun_write_behind_capacity_refusals_total{bound="record"}`).
  Each is the temporary `internal` error (500); before, such a write was acknowledged and then
  retried by the flush for the life of the process.
- **Changed (server): the store's own consistency failures stop the node.** A flush commit that
  meets a record version row or a registry row that does not decode, a version or applied-watermark
  regression, or a malformed next-map-id row was retried for ever; it now stops the node with exit
  72 and the new cause `inconsistent` (`topgun_write_behind_store_broken_total{cause="inconsistent"}`,
  rendered at 0 from the first scrape). The fatal line's `map` and `key` name the failing record and
  its `error` field carries the whole error chain. Every line of a frame recovery leaves unapplied
  now has a `cause` field (`prepare`, `inconsistent` or `refused`). What the next start does depends
  on what the store met: a version row or registry row that does not decode is met when recovery
  reads the key's version, so the frame is held with `cause="prepare"` and the next write of that key
  stops the node again; a version regression's frame is at or below the stored version, so recovery
  skips it as already applied and the node runs on; `cause="inconsistent"` is logged only when the
  recovery commit itself is refused (a malformed next-map-id met by the first write of a new map, an
  applied-watermark refusal, an entry above RocksDB's size limit), and the frame is held. Where the
  frame is held a restart does not heal the node; the remedy is a restore from backup
  (`TG-WB-010`).
- **Fixed (client and server): the heartbeat no longer reconnects while a large message arrives on
  a slow link.** A `TopGunClient` on a single-server connection reconnected whenever one server
  message took longer than about 10–15 s to arrive — a ~4.1 MB live snapshot below about
  3.5 Mbit/s — because its heartbeat counted only `PONG`s, which wait behind that message; the
  resubscribe then resent the same snapshot, which never finished. The client now opens `/ws` with
  `tg_chunks=1`; on such a connection the server sends a message longer than 64 KiB as `CHUNK`
  messages that the client reassembles (`TG-WS-002`), and the heartbeat counts every inbound message
  and expires only while a `PING` is outstanding (`TG-WS-003`). Shown against a real server through
  a bandwidth-capped proxy, with the client in Node: a ~4.1 MB live snapshot at 1 Mbit/s and a
  ~512 KiB one at 0.4 Mbit/s with no reconnect, and in the recorded evidence ~4.1 MB at 0.3 and
  3.5 Mbit/s. A dead link is still detected within about 20 s of the last message (measured
  19.8–19.9 s, idle and in the middle of a transfer). Older clients, clients that do not send the
  pair and cluster-mode clients get whole messages as before.
- **Fixed (client and server): live writes during a large query or search answer no longer
  reconnect a slow link.** While a long answer arrived as `CHUNK`s, every other message waited
  behind it, so on a slow link live events filled the connection's outbound queue, the server
  disconnected the client (`TG-LIVE-003`), and the resubscribe resent the whole answer. Now, on a
  connection opened with `tg_chunks=1`, the server writes messages of at most 64 KiB between the
  `CHUNK`s of a `QUERY_RESP`, `SEARCH_RESP` or `HYBRID_SEARCH_RESP`; every other order is kept
  (`TG-WS-004`). The client accepts such messages inside a `CHUNK` sequence, applies a live query's
  updates after its snapshot, and sends every `QUERY_SUB` under a new id, so an answer of an
  earlier subscribe is ignored. On Linux the server also keeps at most 16 KiB of unsent bytes in
  each client socket (`TCP_NOTSENT_LOWAT`). Shown against a real server through a 1 Mbit/s proxy,
  on a Mac: a ~4.1 MB live snapshot with live writes to its own map at 7 and 20 writes/s, 3 runs
  each, completes with no reconnect and ends equal to a fresh query; before this change 20
  writes/s reconnected. A client built from `main` between the large-message change and this one
  reconnects at the first passed message. On Linux (Hetzner ccx33, 8 vCPU AMD EPYC-Milan, kernel
  6.1, `net.ipv4.tcp_moderate_rcvbuf=0`), at 1 Mbit/s, 3 runs each: a `queryOnce` of a 10-row map
  sent 8 s into that transfer settled in 1.90–1.95 s, with about 1.25 MB of it passed, and a write
  to a second live query of the same client arrived 1.96–2.01 s after its acknowledgement, before
  any row of the snapshot; before this change the `queryOnce` did not settle within its 5 s
  timeout and the write arrived after the whole snapshot (one run each). Nothing is claimed at
  lower rates. Large live events and sync responses still hold the messages behind them, and
  buffers below the server's socket (the network, reverse proxies, receive buffers that Linux
  auto-tunes up to megabytes by default, and on macOS the server's own send buffer) still delay a
  passed message.
- **Fixed (server): large answers reach the client.** An outbound WebSocket message larger than
  512 KB — a query, search or sync answer, or a live snapshot — closed the connection instead of
  reaching the client, and the client reconnected into the same failure. Such messages are now sent
  as WebSocket continuation frames (RFC 6455 fragmentation) of at most 393 206 bytes at the default
  settings, and the client receives them whole; messages up to that size go on the wire as before
  (`TG-WS-001`). Shown against the TypeScript client in Node: a `queryOnce` answer above 0.5 MB and
  one above 2 MB, and a ~4.4 MB live query snapshot, each with no disconnect.
- **Fixed: a live search no longer misses a write made while it is being set up.** A
  `searchSubscribe`, or the full-text and exact legs of a `hybridSearchSubscribe`, could miss a
  write made while the server built its first result — including on the first live search of a
  map, and a write made while the server rebuilt the map's search index — and the handle then did
  not receive that change until the key was written again. On a single server, a live search now
  ends with the same keys as a fresh search once writes stop (`TG-LIVE-002`). The semantic leg of a
  hybrid search is not covered.
- **Fixed: live searches keep working after a reconnect.** On a WebSocket connection to a single
  server, the handles of `searchSubscribe` and `hybridSearchSubscribe` are now subscribed again on
  every reconnect, as live queries and topics already were, and the server's fresh result then
  replaces their rows, so a row removed while the client was disconnected leaves them. Before, they
  received nothing after the first disconnect, and a handle created before the client was
  authenticated never received anything. The HTTP transport does not restore them, and a cluster
  client does when it had lost all its nodes, not when it lost one of several.
  Also fixed: after `setAuthToken` during a disconnect, or after `resetConnection`, every later
  connection sent two `AUTH` frames and delivered each server message twice.
- **Fixed: a live subscriber that misses an update is disconnected and resyncs.** When the server
  could not queue a live event a subscriber was owed — a map's `SERVER_EVENT`, a live query's
  `QUERY_UPDATE` or a live search's update — because the connection's outbound queue was full, or
  could not encode it, it dropped the event without telling the client: map and query events
  disconnected the subscriber only after 256 misses in a row, search updates never, so a subscriber
  that read more slowly than the writers wrote kept a view that no fresh query gives. The first such
  miss now disconnects the subscriber; the client reconnects, subscribes its live queries and
  searches again and re-syncs its maps (`TG-LIVE-003`). Each such disconnect logs one `WARN` and
  counts in the new `topgun_live_event_loss_disconnects_total{cause}` (`channel_full`,
  `encode_failed`), present at zero from the first scrape. Event Journal, counter, topic and
  partition-map pushes are unchanged. Shown against a local server with a `TopGunClient` subscriber in
  its own process holding a live query and a live search of a 4 000-key map with ~1 KiB values: with
  its event loop blocked during a write burst, then rewrites and removals, its query view equalled a
  fresh query and its search key set a fresh search in 10 of 10 runs; on the previous build, the same
  subscriber draining intermittently (8 ms busy every 10 ms) ended with a query view unlike a fresh
  query, without being disconnected, in 5 of 10 runs.
- **Fixed: the client sends each local write once per connection.** n writes made before an
  acknowledgement now put n operations on the wire; the previous code re-sent every unacknowledged
  write on each new write (about n²/2). A write whose batch gets no verdict (a lost acknowledgement,
  a transient error) is sent again 10 s after it was sent, then 20 s and 40 s later and every 60 s
  after that, where before it waited for the next write or a reconnect; a reconnect sends every
  pending write once on the new connection. Against a local server, a 4 000-key burst through the
  client put exactly 4 000 operations on the wire, and a client holding a 5 000-row live query of the
  map stayed connected and received every key (the previous code did not finish the same burst
  within 60 s).
- **Fixed: a live query's client-side cost per update no longer grows with the number of rows.** A
  burst of 1 000 live updates over a 5 000-row sorted query, delivered in one macrotask, blocked the
  event loop for at most 7.4 ms, against 14 101 ms for the previous code in the same test (an Apple
  M1 Max, Node 22). An update from the server is only noted; subscribers get the new rows at most
  once per timer turn.
- **Changed: when live query updates are delivered, and how rows are ordered.**
  - Live updates are delivered once per timer turn: one `subscribe` call and one `onDelta` array
    holding every change of the turn in arrival order. A server snapshot and a `loadMore()` page are
    still delivered before the call returns. The pull methods (`consumeChanges()` and the others)
    still see a change at once.
  - A `subscribe` listener receives its own array; the row objects are shared between deliveries and
    with `getSnapshot()` and must not be mutated.
  - Rows of a query without `sort` are ordered by key, the order the live window and an unfiltered
    query with `limit` use; a page without `limit`, or with a filter, has no server order.
  - Rows of a sorted query follow the server's sort-key order (booleans, numbers, strings, then
    `null` and missing values; `desc` reverses a field; ties by key), which the server's page and
    its live updates share for finite numbers, strings, `null` and missing values under ascending
    sort, and for finite numbers and strings under descending sort. Object and array sort values
    now rank as missing on the client, as on the server. A `Date` is stored as text and sorts by time.

- **Fixed: a query no longer stops at 4096 rows.** A query or live subscription with no limit, or with
  a limit of 4096 or more, that matched more than 4096 rows returned at most 4096 of them and no
  `has_more`; a smaller limit was not affected. A `groupBy` query over more than 4096 groups returned
  4096 of them. It now returns every matching row up to `max_query_records`
  (10 000 by default). Above that it returns `max_query_records` rows with `has_more: true`, as before.
- **Fixed: `topgun_subscribe` applies its `filter`.** The MCP change feed applied no field
  condition from `filter` and reported changes to every record of the map; it now applies `filter`
  as field equality, as `topgun_query` does: a write of a record that does not match is not
  reported, a new matching record is an add, and a record that stops matching is a remove. Keys
  such as `where`, `limit`, `sort` or `groupBy` in `filter` are field names, so a feed can no longer
  be windowed, sorted or grouped through `filter`.
- **Fixed: a server error on a query no longer replaces its rows.** The client applied a
  `QUERY_RESP` that carries `error` / `code` as an empty result set: a live query's rows
  disappeared and every `onDelta` listener saw a `remove` per row.
  - The rows are kept. On `QUERY_SNAPSHOT_OVERFLOW` a live query resubscribes on its own, at most
    three times per subscription, after at most 250 ms, 1 s and 4 s (each scaled by a random
    factor between 0.5 and 1); a fourth overflow, or any other error code, is raised as a
    `QueryError` on the handle: `QueryHandle.getError()` and `QueryHandle.onError(listener)`.
    `QueryErrorCode` gains `QUERY_SNAPSHOT_OVERFLOW` and `QUERY_FAILED` (a code this client does not know).
  - `queryOnce()`, `queryOncePaged()` and `loadMore()` reject with the `QueryError` instead of
    resolving to an empty result; `loadMore()` also unsubscribes its page query on that rejection.
  - `useQuery` returns the error in `error`, keeps `data`, and reports `loading: false` while the
    error is set.
  - MCP: `topgun_subscribe` reports a refused feed as an error with its code instead of "offline",
    and a poll reports the query's error together with the changes that arrived; `topgun_query`
    reports the error with its code.
  - Read from source, not tested: a client older than this release still applies an error
    `QUERY_RESP` as an empty result, so its rows flash out.

- **Fixed: a live query's snapshot holds the writes made while it was built.** A write that
  landed while the server was building a live query's first result could be missing from it
  without ever reaching the client as a change, and a change could reach the client before the
  first result it belongs to (`TG-LIVE-001`).
  - The snapshot now holds every write made to the map while it was built, the subscriber's own
    included, and no change of the query reaches the client before its snapshot. A value that
    expired before the snapshot was sent is left out of it.
  - `QUERY_SNAPSHOT_OVERFLOW` is now sent: when more than 4096 distinct keys of the map are written
    while one snapshot is built (a key written several times, by any kind of write, counts once).
    It follows the snapshot, the server drops that subscription, and the client's resubscribe
    brings the rows back. Shown
    on a real server by `query-snapshot-overflow.test.ts`: after 4097 new keys written while one
    snapshot was built, the client received the snapshot, then the overflow, resubscribed once and
    ended with every key of the map, without losing a row it showed and without a reconnect.
  - New counter `topgun_query_snapshot_overflow_total{reason}`, `reason` = `buffer`; it appears
    with the first overflow.
  - Read from source, not tested: a client older than this release applies the overflow frame as
    an empty result, so it shows no rows and gets no changes until it subscribes again.
  - Performance, measured on a Mac (M1 Max) with the in-process load harness, fire-and-wait,
    50 connections, 10 s, three alternating runs each, medians: 9 018 ops/s and p99 9.61 ms against
    9 021 ops/s and p99 9.74 ms on main before this change. The harness opens no subscription, so
    this shows only that writes with no live query did not slow down.
  - The snapshot's captured writes are applied to the query's sorted window in one pass, and so is
    the first load of the window from the scan, each sorting the window once instead of once per
    row. Measured in-process: closing a snapshot with 4096 captured writes over a sorted
    10 000-row window — folding them, rebuilding the page's cursor, encoding and sending it, all
    under the lock every writer of that map waits on — takes 16.0 ms (median of five); loading a
    10 000-row window from a scan takes 13.8 ms, against 11.3 s on main before this change.

- **Changed (breaking for an undocumented option): a live query refuses `groupBy` and
  `aggregations`.** A live query receives per-record changes, which mixed raw records into its
  grouped rows after the first write.
  - `client.query()` (and so `useQuery` and `new QueryHandle(...)`) throws a `QueryError` with
    `code: 'QUERY_LIVE_AGGREGATE_UNSUPPORTED'` for a filter with a non-empty `groupBy` or
    `aggregations`; nothing is sent. `QueryError` and `QueryErrorCode` are exported from
    `@topgunbuild/client`.
  - The server answers a live `QUERY_SUB` with a non-empty `groupBy` or `aggregations` with a
    `QUERY_RESP` carrying `code: 'QUERY_LIVE_AGGREGATE_UNSUPPORTED'` and no rows, and registers
    nothing.
  - Grouped results stay available from `queryOnce()` and `queryOncePaged()`. They, and the page
    handle of `loadMore()`, now send `snapshotOnly: true` in their `QUERY_SUB`, and this server does
    not register them as live subscriptions.
  - Compatibility, read from source and not tested: a client older than this release that calls
    `queryOnce` with `groupBy` against this server receives an empty result, because it ignores
    the refusal code — upgrade the client. An older server ignores `snapshotOnly` and answers a
    one-shot query as before.

- **Security (breaking for `topgun-mcp --http` and `HTTPTransport` users): the MCP HTTP transport
  requires a bearer secret, binds loopback by default and refuses cross-origin requests.** Released
  in `@topgunbuild/mcp-server` 2.0.3 too.
  - `topgun-mcp --http` now binds `127.0.0.1` (it bound `0.0.0.0`) and requires
    `TOPGUN_MCP_HTTP_TOKEN`: at least 32 characters of `A-Z a-z 0-9 - . _ ~ + /` with optional
    trailing `=` (`openssl rand -base64 32`), read from the environment only. Every request,
    `/health` included, must send `Authorization: Bearer <secret>`; without the exact secret the
    answer is `401` and nothing runs. Previously anyone who reached the port ran every enabled
    tool, mutations included, with the server's TopGun identity.
  - An authenticated request whose `Origin` is not allowlisted gets `403`; a request without the
    secret gets the same `401` whatever its `Origin`. The default allowlist is empty (it was `*`),
    and `*` is refused; an entry must be a serialized origin (no path, no default port).
  - New `--host <ip>` / `TOPGUN_MCP_HOST` (an IP literal) and `--allow-public-bind` /
    `TOPGUN_MCP_ALLOW_PUBLIC_BIND=1`, required for an address outside `127.0.0.0/8` and `::1`.
  - An unsafe or malformed setting — the secret, the host, or a `--port` / `TOPGUN_MCP_PORT` that
    is not an integer from 1 to 65535 (such a port was parsed leniently before) — exits with code
    1 and one stderr line, `topgun-mcp: refusing to start: …`. stdio mode needs nothing new.
  - Library: `HTTPServerConfig.bearerToken` is required (so `createHTTPServer`'s config argument
    is too), `host` defaults to `127.0.0.1`, `corsOrigins` to `[]`, and `port` must be an integer
    from 1 to 65535 (`0` is refused); the constructor throws the new `HTTPTransportConfigError`
    (with a `field`) on these settings and on a missing config, and `isLoopbackHost` is exported.
    `address()` returns the bound address. `GET /mcp` reports `transport: 'http'` (it said
    `http+sse`) and no longer lists `eventPath`: only stateless `tools/call` works over HTTP.
  - `topgun-mcp --debug` logs only named config fields; the TopGun URL is reduced to its origin.
  - An authenticated request that cannot be handled, as one whose target is not a URL, is answered
    500; it ended the process.
  - A request with a `Host` header that is not a valid URL authority no longer crashes the
    process.
- **Fixed (mcp-server): text sent over the MCP HTTP transport is stored as it was sent.** Released in
  `@topgunbuild/mcp-server` 2.0.4 too. A character outside ASCII whose bytes arrived in two chunks was
  replaced by `�`, without an error, so `topgun_mutate` could store a damaged value; long requests
  were the likely ones. _Affected:_ `topgun-mcp --http` and `HTTPTransport` up to 2.0.3; stdio mode is
  not. A request body above 2 MiB is now answered with 413, and one that is not UTF-8 runs no tool.
- **Changed (defaults): writes reach the store without a 1 s delay.** A write the server has
  acknowledged used to wait in the write-behind buffer for at least one second before it was
  stored, which limited the writes of new keys a node accepts to about
  `capacity / (1 s + the wait to the next flush)`. Measured on a Mac (M1 Max) with the open-loop
  load harness, the server in-process on RocksDB, offering writes of new keys with values of tens
  of bytes, and counting the writes acknowledged per second over 60 s after a 10 s warm-up: at
  10 000 writes/s the previous release acknowledged about 5 150 per second and refused the rest
  as `Write-behind capacity exceeded`; this release acknowledged all 10 000 and refused none. At
  2·10⁴ writes/s this release acknowledged 19 206–19 331 per second, against 19 130–19 222 for the
  previous release run with `TOPGUN_WRITEBEHIND_CAPACITY=0`: on that Mac the acknowledgement path
  carries about 1.9·10⁴ writes/s with or without this change (TODO-965).
  - **No write delay.** A write is due for the store as soon as it is buffered; the write delay
    (never an environment variable) defaults to 0. Each flush pass is one engine commit of up to
    1000 writes or 8 MiB. A pass cut by one of those limits is followed by the next one at once;
    after a pass that took every due write the flush task waits up to the flush interval, so
    writes arriving meanwhile are stored together instead of in many small passes.
  - **`TOPGUN_WRITEBEHIND_FLUSH_INTERVAL_MS` defaults to `100`** (was `1000`) and is now the
    longest a buffered write waits while the flush task is idle, the window in which a pass
    forms. Measured with the same harness and conditions at 2·10⁴ writes/s, against the previous
    release run with `TOPGUN_WRITEBEHIND_CAPACITY=0`: a 10 ms linger, run with capacity `0`,
    formed passes of about 270 writes and acknowledged 3–4 % fewer writes per second than that
    comparator; 100 ms, at the default capacity, formed passes of about 800 and matched it. `0`
    refuses to start (see the breaking change below). A value of `500` or more, with a non-zero `TOPGUN_WRITEBEHIND_CAPACITY`,
    logs one startup `WARN`, `the write-behind flush interval is at least 500 ms: new-key
    admission is limited to about capacity / interval`. **Remove an explicit
    `TOPGUN_WRITEBEHIND_FLUSH_INTERVAL_MS=1000`** copied from older example configurations: it
    keeps the old ceiling of about 10⁴ new keys per second.
  - **Two metrics**, present from the first scrape at 0:
    `topgun_write_behind_capacity_refusals_total` (writes of new keys refused because the
    buffer was at its capacity — a temporary error, the client resends; a `remove_all` is
    admitted or refused whole and counts once) and
    `topgun_write_behind_oldest_entry_age_seconds` (the age of the oldest buffered write, refused
    or not, counted on the server's clock from when it was buffered; it rises through a store
    outage).
  - **Hot keys are coalesced less.** A key rewritten while its write is still buffered is stored
    once; without the delay that window is about one pass or one flush interval instead of at
    least a second, so a key rewritten many times a second is stored up to that many times a
    second. The write-ahead log already wrote every write.
  - **A byte bound on the write-behind buffer: `TOPGUN_WRITEBEHIND_CAPACITY_MB`** (default
    `256`; `0` disables it). Beside the key bound, the buffered values' memory now has a soft
    budget: at or above it a plain write that grows its key's buffered value is refused, and so is
    every in-place OR write (OR add and remove, tombstone prune, the TTL sweep's OR removals, a
    client's OR push diff) — before it changes anything. A remove, a `remove_all`, an LWW write of
    a top-level `null` and a rewrite that does not grow are never refused by the byte bound; the
    key bound is unchanged and still refuses a remove of a key that is not buffered at the key
    capacity. A single value larger than the budget is admitted into a buffer below it. A refusal
    is the transient `internal` error (500, `Write-behind byte capacity exceeded`); the client
    keeps the write and resends it. A pushed OR diff is merged up to the refused entry and the
    rest at the client's next connection. Values are counted by a structural estimate of their
    stored encoding, not by heap bytes. An unparseable value warns and uses the default; a value
    whose bytes do not fit in 64 bits ends the process with the panic message on stderr and exit
    status 101. Before this, a buffer of large values could exhaust the process's memory before
    the key bound refused anything.
  - **A buffered value is held once**, shared by the queue and the read overlay, instead of twice.
  - **A write refused at either bound is no longer visible to reads or subscribers.** Both bounds
    are now decided before a write changes anything, so a write refused at a bound leaves memory,
    subscribers, the write-ahead log and the counters as they were, and a write admitted by them is
    not refused at a bound afterwards. Before this, a write refused at the key bound had already
    replaced the record in memory, where reads saw it and eviction could not drop it, and
    subscribers had been sent it. Not covered: a write refused after that decision — because the
    store failed or began shutting down, its tenant was being closed, or its write-ahead-log append
    failed — still leaves its change in memory, visible to reads and subscribers (TODO-992).
  - **Measured.** Measured on Linux (Hetzner ccx33, 8 vCPU AMD EPYC-Milan) with the in-process
    open-loop load harness on RocksDB, at the default bounds, values of 0 bytes, three runs of this
    release against six of the release before it: at 2·10⁴ and at 4·10⁴ new keys/s both acknowledged
    the offered rate with no refusal in every run, and at 4·10⁴/s the service latency of this
    release was p50 1.12–1.15 ms and p99 9.37–11.06 ms, against 1.13–1.16 ms and 9.93–11.12 ms. No
    throughput or latency difference between the releases is claimed: in an earlier series on the
    same host class the release before it reached its 10 000-key bound at 4·10⁴/s and refused writes
    in 4 of 6 runs, in this one in none, and the latencies of both releases were about 0.5 ms lower
    in this series. With 4 KiB values at 10⁴/s (key bound off) the buffered charge (the structural
    estimate, not heap bytes) peaked at 4.7–49.1 MB in three runs, with 64 KiB values at 10³/s at
    7.8–9.6 MB; the byte bound refused nothing at the default budget. Throughput smoke (median of
    three, 50 connections, 10 s): fire-and-wait 9 542 ops/s against 9 553, fire-and-forget 534 080
    against 540 334. Not shown: that the key bound is never reached at 4·10⁴/s (peak 4 456 of 10 000
    keys in three runs), any figure at 8·10⁴/s (the load generator was the limit), a throughput
    gain, or a latency difference between the releases.
  - **Metrics.** `topgun_write_behind_capacity_refusals_total` carries `bound="keys"|"bytes"`,
    both at 0 from the first scrape; the new gauge `topgun_write_behind_buffered_bytes` is the
    count the byte bound uses. Both depth gauges and the head-age gauge are set at the end of a
    flush pass, so they hold their last values while a commit is blocked inside the store engine
    (TODO-980).
  - **The startup line** carries `write_behind_capacity` and `write_behind_capacity_mb`.

- **Breaking (server, configuration): `TOPGUN_WRITEBEHIND_FLUSH_INTERVAL_MS=0` refuses to
  start.** Earlier releases accepted `0`; with no write delay the idle flush loop would spin, so the
  server now exits at startup with a message naming the variable. Set a positive value, or remove
  the variable to take the default of `100`.

- **Changed (on-disk format): WAL replay discards a frame its key's stored state already
  reflects.** The store now keeps, beside each primary record written ahead of its partition's
  applied watermark, a record version — the WAL sequence of the newest write the stored state
  reflects, and whether that write removed the key — in the reserved keyspace `0x12`, committed in
  the same engine batch as the record. Recovery discards a frame at or below its key's version, of
  every frame kind, so replaying a frame again, or a stale frame alone, no longer overwrites newer
  stored state: a stale `Store` no longer brings back a removed key, a stale `Remove` no longer
  deletes a newer value, and an OR add applied again no longer moves its tag (`TG-WAL-015`). The
  earlier gate, which compared an LWW frame's HLC stamp with the stored value's, is gone.
  - **The rows stay small.** A version row is dropped once its partition's durable applied
    watermark passes it (no frame there is ever replayed again), by the WAL collection tick, at
    most 1 000 rows per hold of the commit lock; one `DEBUG` line per pass,
    `record versions reclaimed`, gives `rows_seen`, `rows_dropped` and `elapsed_ms`. One
    node-wide `max_version` row is kept for good, and the WAL sequence counter is seeded above it,
    so a write made after a restart is never sequenced below a stored version, also when the WAL
    ends below one (a `batched` power loss). Version rows hold record keys and sequences and are
    not sealed under encryption at rest.
  - **Rolling back.** Every earlier binary that opens the RocksDB store refuses a data directory
    in which this binary has made a write through the WAL (every client write), at its store open — before it opens the WAL and before it listens — and exits 1:
    `Error: store open: refusing to start: store format: refusing to open: a key in the reserved keyspace 0x12`.
    It changes no record or metadata row and no WAL file. A data directory this binary only opened, with no write, holds no
    `0x12` row and is served by the earlier binary, if it also holds no list of indexes. There is no tool that removes version rows;
    the way back is the engine rollback ("Rolling a node BACK across the engine change" in
    `packages/server-rust/docs/ROLLBACK.md`), unchanged. Proven against the build of `67ff9b67` by `version-rollback`.
  - **Upgrade note.** Stop the older binary until its stop logs `drained=true` before upgrading.
    After an unclean stop of an older binary under `batched` fsync, its store can hold a key's
    value whose frame was never fsynced while an older frame of the key is still in the WAL; this
    binary's first boot has no version for the key yet and replays the older frame over that
    value. That is within the `batched` loss contract, and a drained stop leaves no frame to
    replay.
  - **Held frames.** A frame recovery leaves unapplied (the store refuses it at the start, or it
    fails to prepare, TODO-823) is not applied again once a live write of its key has been
    stored above it: the node served the key without that frame and the live write was made over
    that state. The non-subsuming frames of a key that follow such a failed frame, with no written
    `Store` or `Remove` of the key above the latest failed frame of the key before them, share
    that outcome: they are left unapplied at that boot with their failed predecessor, served
    without, and lost for good once a live write of the key is stored above them. A frame that
    follows a written `Store` or `Remove` of its key above every failed frame of the key before it
    is applied at that boot.

- **Changed (on-disk format): the server stores its data in RocksDB.** The data directory now
  holds `engine.rocksdb/`, and the server moves an existing `engine.redb` there by itself, once,
  at the first start of this version. Nothing has to be run by hand, and the redb store is kept.
  - **Upgrade through this release.** The redb store, and both one-time migrations (from
    `engine.redb` and from the table-per-map file of `TOPGUN_REDB_PATH`), are removed in the next
    release. **Upgrading from a version before this release: start this release first, then the
    next one.** A node still on the table-per-map file goes through both migrations in one start.
  - **`STORAGE_BACKEND`** defaults to `rocksdb`. `redb` is deprecated: this release accepts it as
    another name for the embedded store — it starts RocksDB, migrating an existing redb store —
    and logs one `WARN`, `STORAGE_BACKEND=redb is deprecated: …`; the next release refuses it
    with exit 1. Any other value is refused:
    `Unknown STORAGE_BACKEND='…' (expected: rocksdb, null)`.
  - **The one-time migration** runs inside the store open, before the write-ahead log is opened
    and before the server listens. It copies every row byte for byte — records, map registry,
    metadata, keyring and applied watermarks; sealed values stay sealed — verifies the copy,
    renames `engine.redb` to `engine.redb.pre-rocksdb`, and then serves RocksDB; WAL recovery
    then replays every frame above the watermark into it. Log lines (`INFO`):
    `store engine: migrating {D}/engine.redb into {D}/engine.rocksdb`,
    `store engine: migration progress` (at most every 10 s), `store engine: resuming after …` or
    `store engine: resuming at the verification` after an interruption,
    `store engine: migration complete`, and at every later start, while the kept file exists,
    `store engine: the redb store is kept at {D}/engine.redb.pre-rocksdb; delete it once this store is confirmed`.
    The boot summary line reports `store_engine=rocksdb`.
  - **Free space and time.** The migration refuses to start, changing nothing, unless
    `1.5 × the size of engine.redb + 64 MiB` is free on the file system of the data directory.
    Measured in-process on a Mac (APFS, release build, through the store open with the default
    256 MiB engine budget, not through the server binary) on an `engine.redb` of 1 000 000 rows of
    1 KiB values in 100 maps (2.16 GB): 6.56 s, 152 362 rows/s; `engine.rocksdb/` came out at
    0.49 × the redb file (1.05 GB), and the migration used at most 1.45 GB of free space on the
    way. Time grows with the number of rows; Linux is not measured. Measured at `949d8872`, before
    RocksDB was opened with `avoid_flush_during_recovery=false` and a `max_open_files` limit. While the kept file exists
    the node holds both stores.
  - **Resumable.** Every copy batch (at most 10 000 rows or 8 MiB of values) is synced together
    with the mark that says how far the copy got, so a start killed after the first batch
    resumes at the next start and ends with the same content as an uninterrupted one. A start
    killed while the first batch is still being written leaves an `engine.rocksdb/` with no row
    and no mark; the next start removes it with a `WARN` (`store engine: removing …`) and
    migrates `engine.redb` anew.
  - **Refusals.** Two stores in one data directory, a kept file with no store, an
    `engine.rocksdb/` with engine data but no `CURRENT` file, an engine that does not open
    (another process's lock included), too little free space and a failed verification each exit
    1, and none moves, deletes or overwrites `engine.redb` or `engine.redb.pre-rocksdb`, but
    not every refusal changes nothing: an `engine.rocksdb/` holding no row is removed before the
    start looks further; the migration's own refusals come after `engine.redb` was opened for
    writing — its records are unchanged, or sealed when encryption was just turned on, but its
    bytes may change; and a failed verification leaves the filled `engine.rocksdb/`, refused until
    it is moved away. The reason is always on stderr as
    `Error: store open: refusing to start: …`; most refusals also log one `ERROR` line, but some
    — a raw I/O error while checking the location, `store engine: cannot open` or
    `store engine: cannot create` of the migration's target, a failed copy-batch or seal-pass
    write — reach only stderr. Run one server process per data directory: a start that finds an
    `engine.rocksdb/` holding no row removes it without RocksDB's lock. The troubleshooting
    guide lists each refusal and what to do.
  - **Older binaries refuse.** Every data-directory binary built before this version finds no
    `engine.redb` in a migrated data directory and refuses it at its store open
    (`store location: {D} is not a store directory, an empty directory or absent`), exit 1,
    before it opens the WAL and before it listens, changing no file (tested for the build of
    `7692c380`). This also replaces the refusals named in the entries below: a data-directory
    binary from before encryption at rest or before the applied-watermark move now stops at this
    line first. A binary from before the data-directory layout (such as `07d009f0` or `b346e277`)
    reads only `TOPGUN_REDB_PATH` and stops on the marker file there with
    `Error: I/O error: invalid data`, as before.
  - **Rollback** is a return to the kept file: stop this version until its stop exits 0 and logs
    `drained=true`, move `{D}/engine.rocksdb` away, rename `{D}/engine.redb.pre-rocksdb` to
    `{D}/engine.redb`, move the WAL directory away and create an empty one (its new segments are
    unreadable to the older binary), and start the older binary. **Every write acknowledged since
    the migration is then absent on the server**, and so is every write the older binary left in
    its WAL above its watermark before the upgrade — after a `kill -9`, a crash, or a stop that
    logged `drained=false` — because this version replays those into RocksDB, not into the kept
    file. To lose only the writes since the migration, stop the older binary until its stop logs
    `drained=true` before upgrading. There is no tool that exports RocksDB back to redb, and none
    is planned.
  - **Memory: `TOPGUN_ENGINE_CACHE_MB`** (default `256`) is the memory budget of RocksDB — its
    block cache, index and filter blocks and memtables share it. It comes on top of
    `TOPGUN_MAX_RAM_MB`, which bounds only the record cache, and it is approximate. A set-but-empty
    value or one below `64` is fatal at startup; one that does not parse warns and takes the
    default. The boot summary line gains `engine_cache_mb`.
  - **File descriptors.** Before the store opens, the server raises its soft `RLIMIT_NOFILE` to
    the hard limit and lets RocksDB keep half of it open (at least 20, at most 40 960); the boot
    summary line gains `nofile_soft` and `rocksdb_max_open_files`. A raise the system refuses, and
    a soft limit below 1024, each log a `WARN`; the node still starts. Give the service a high
    `LimitNOFILE=`.
  - **New metrics:** `topgun_store_l0_files`, `topgun_store_pending_compaction_bytes`,
    `topgun_store_write_stopped`, `topgun_store_delayed_write_rate`,
    `topgun_store_block_cache_usage_bytes` and `topgun_store_table_readers_mem_bytes`, read every
    5 s and present from the first scrape.
  - **When the store is synced.** Under the write-ahead log a flush pass is committed to RocksDB
    without a sync: the WAL holds every frame of the pass, and the store is synced by each WAL
    collection tick (every 5 s) and by a clean stop, before any WAL frame they cover is
    collected. RocksDB is opened with its recovery flush on (`avoid_flush_during_recovery=false`),
    so rows a killed process left unsynced are durable once the next start has opened the store.
    Under `TOPGUN_WAL_FSYNC_POLICY=none` (tests and benchmarks) a power loss now also loses
    records the store held since the last tick. A tick whose store sync fails collects nothing,
    logs `WAL collection skipped: the store could not be synced` and counts
    `topgun_wal_gc_skipped_total{reason="store_sync_failed"}`; a stop whose store read or sync
    fails writes no rollback hint and logs
    `write-behind shutdown: the WAL's rollback hints could not be written; …` instead of
    `rollback hints written` with `drained=true`.
  - **Exit code 72 on RocksDB.** RocksDB is taken for broken after an I/O error (`cause="io"`) or
    corruption (`cause="corrupted"`); `io_kind` is always `"Other"`, so a full disk is not told
    apart from another I/O error, and the `error` field carries RocksDB's own text. A store that
    fails already at its open exits 1 (`store engine: cannot open …`) at every start until the
    cause is gone. Every other RocksDB error is retried as before.
  - **Throughput above the write buffer's limit.** Measured on a Mac with the in-process load
    harness (open loop, 60 s, three runs per build, default settings; release build of `5de49bfe`,
    which differs from this version only by the `max_open_files` floor and the refusal logging): at 10 000 offered writes/s
    this version acknowledges 5 231–5 234 writes/s against 6 466–6 495 on the redb build before it,
    about 19 % fewer, at a lower durable p99 (16.8–18.9 ms against 61.3–77.1 ms); the rest are
    refused as a temporary error, which clients retry. The cause is the write-behind flush loop,
    which falls into step with the faster store passes (TODO-930), not the store itself. At
    5 000 offered writes/s both builds acknowledge 4 937–4 973 writes/s.
  - **Store size, one workload.** After 60 s at 3 000 writes/s of new keys with empty values
    (180 000 writes), sampled with `du` every 0.5 s around the end of the stop's drain on a Mac:
    24 672–24 680 KiB for `engine.rocksdb/` against 44 156–44 300 KiB allocated for `engine.redb`
    (a 67.9 MB file), three runs each. This is not a general ratio.
  - **Build and binary.** RocksDB is compiled into the server binary (Apache-2.0, see `NOTICE`),
    without any compression library. The macOS arm64 release binary grew from 17 409 504 bytes
    (`7692c380`) to 24 036 000 bytes, about 6.3 MiB (file sizes of local release builds, read
    with `stat`); Linux is not measured here. Building it needs
    `clang` and `libclang`; the container image builds on `rust:1.93.1-bookworm`, the toolchain of
    `rust-toolchain.toml`.

- **Changed (on-disk format): WAL format v3, one log stream per node.** The write-ahead log
  stores the frames of every partition in one stream, `stream-{n:016}.log`: one writer thread
  appends them, and a separate thread fsyncs what was written, so one fsync covers a whole group
  of writes however many partitions it spans, and a write never waits behind an fsync. Every
  segment starts with a 57-byte header (`TGWS`, header version 3), and every frame carries its
  partition and sequence; a sealed frame authenticates both. Segments of the per-partition
  formats (v2 and v1) are still read and leave by ordinary collection; both readers are removed
  in the next release. No earlier binary reads a v3 segment.
  - **The policies keep their meaning.** `batched` (the default) acknowledges a write once its
    frame is written and fsyncs once the oldest unfsynced frame of the node is 10 ms old or 100
    frames are unfsynced — one window per node instead of one per partition. `per_op`
    acknowledges a write only after an fsync that covers it. Measured with the WAL append
    benchmark on a Mac M1 Max (10 concurrent writers over 271 partitions, 100-byte values, three
    10 s runs per policy, release build of `df0f0317`, whose server and `wal_append` sources are
    those of `4820cc02`): `per_op` 1 091–1 210 writes/s against 20 492–22 211 for `batched`. In
    an earlier A/B on the same benchmark group commit raised `per_op` 3.3-fold over the
    per-partition log it replaces (medians 1 231 and 1 356 writes/s against 269 and 286). Linux
    is not measured.
  - **Behaviour change: a failed WAL fsync stops the node, also under `batched`.** It used to log
    `WAL batch fsync failed; acked frames may not be durable` and go on. After a failed fsync the
    operating system may already have dropped the unwritten data and cleared the error, so a
    later fsync that succeeds proves nothing, and going on would keep acknowledging writes whose
    durability is unknown. The node now logs `WAL fail-stop: unrecoverable condition, terminating process`
    and aborts, exit code 134; so does a WAL writer that makes no progress for 30 s while writes
    wait. Check the disk; a restart replays the WAL.
  - **Collection and sealing.** The active segment is sealed once it holds 8 MiB or 30 to 35 s
    after its first frame; a sealed segment is deleted once every partition with a frame in it is
    covered by the watermark the store holds. While the store refuses, one unstored write therefore
    keeps every segment that holds a later frame of its partition, which under ongoing writes is
    the WAL of the whole node, not only of its partition, until it is stored; watch
    `topgun_wal_retained_bytes_total`.
  - **Metrics.** `topgun_wal_retained_bytes{partition}` is removed; `topgun_wal_retained_bytes_total`
    stays. New: `topgun_wal_fsyncs_total`, `topgun_wal_fsync_seconds`, `topgun_wal_group_frames`,
    `topgun_wal_queue_depth`, `topgun_wal_queue_head_age_seconds` and
    `topgun_wal_unsynced_frames`.

- **Fixed (server): vector search works on the server binary.** `VECTOR_SEARCH` used to get no
  answer from the shipped binary, so `client.vectorSearch` waited for its timeout; the server now
  answers it. Vector indexes, including the `_embedding` indexes of `TOPGUN_VECTOR_MAPS`, are
  rebuilt from the stored records at every start, where they used to be empty after a restart
  until their records were written again; start-up time grows with the stored records of vector
  maps. Vector search no longer returns a record that was deleted or has expired while it was not
  in memory, returns records that are not in memory with their value, and applies its `filter` to
  them. When several records hold the same vector, each of them is found, also after a restart.
- **Fixed (client): vector and hybrid search with a `queryVector` reach the server.** The TS SDK
  sent the query vector as a map instead of bytes, and the server refused the request.
- **Changed (`@topgunbuild/core`, `@topgunbuild/client`): a `Uint8Array` or `Buffer` value is
  stored and synced as binary.** It used to be sent as an object with numeric keys. An
  `ArrayBuffer` value, previously sent as an empty object, is now stored as binary too and reads
  back as a `Uint8Array` (a `Buffer` in Node), not as an `ArrayBuffer`. Other typed arrays (for
  example a `Float32Array`) are unchanged and still sent as an object with numeric keys; a
  `DataView` is unchanged too and still sent as an empty object, so its bytes are lost. Records
  written earlier keep their old shape.
- **Deprecated (server): `dedupEnabled` of vector indexes.** The field of
  `POST /api/admin/indexes/vector` and of stored vector index descriptors is still accepted and has
  no effect: every record is indexed under its own entry, including records that share a vector.
- **Added (server): records written with a TTL expire on the server.** The `ttlMs` of
  `map.set(key, value, ttlMs)` and `orMap.add(key, value, ttlMs)` used to be kept by clients only:
  the server dropped it, kept the record for good and returned it to every query, HTTP `/sync`,
  search and client that loaded the map later. The server now stores the TTL with the record and
  counts it from the moment it stores the write (its own timestamp, never the client's). Once that
  moment plus `ttlMs` has passed, query snapshots, HTTP `/sync`, full-text and hybrid search, and
  vector search leave the record out, and a background sweep then deletes it the ordinary way: live-query
  subscribers get a LEAVE, clients get the usual remove event, and the event journal records a
  DELETE with `metadata.reason = "expired"`. The delete can lag the expiry by up to the sweep
  interval plus one sweep cycle. The TTL is part of the stored value, so it survives the
  write-ahead log, eviction and restarts. A `ttlMs` of `0` is kept as no TTL. Readers whose clocks
  differ can disagree about an expiring record for as long as their clocks differ.
- **Added (server): `TOPGUN_EXPIRY_SWEEP_INTERVAL_MS` (default `10000`) and
  `TOPGUN_EXPIRY_SWEEP_ROWS_PER_SEC` (default `4096`).** The least time between the starts of two
  sweep cycles, and how many stored rows the sweep reads per second. An interval below `1000` or a
  rate of `0` is fatal at startup; a value that does not parse warns and takes the default. The
  boot summary line gains `expiry_sweep_interval_ms` and `expiry_sweep_rows_per_sec`.
- **Added (server): expiry metrics**, present from the first scrape:
  `topgun_expiry_removed_total{kind="lww_record"|"or_tag"}`,
  `topgun_expiry_skipped_total{reason="absent"|"changed"|"not_expired"}`,
  `topgun_expiry_sweep_rows_scanned_total`, `topgun_expiry_sweep_candidates_total{kind="lww"|"or"}`,
  `topgun_expiry_dispatch_overloaded_total`, `topgun_expiry_dispatch_failed_total`,
  `topgun_expiry_sweep_cycles_total`, `topgun_expiry_sweep_last_cycle_seconds`,
  `topgun_expiry_sweep_task_alive`, `topgun_expiry_sweep_pass_panics_total` and
  `topgun_expiry_sweep_maps_skipped_total`.
- **Added (`@topgunbuild/core`, `@topgunbuild/client`): `LWWMap.pruneExpired()`.** It drops every
  expired LWW record from the map and its Merkle tree, writes no tombstone and sends nothing.
  `TopGunClient` runs it once a second while at least one LWW map is open, also offline, and
  before it compares a map's Merkle root with the server, and removes the dropped records from
  local storage; a key with an unsynced local write is kept until the server has it. Without it a
  client would keep the Merkle leaf of a record the server deleted, and its sync would never find
  the map in step again.
- **Changed (server): an OR-Map entry that arrives by `ORMAP_PUSH_DIFF` is stamped at receipt.** A
  tag the server does not hold yet is stored with a timestamp of the server's clock instead of the
  client's, as an `OR_ADD` already was, because the timestamp is now the entry's expiry anchor. A
  tag the server already holds keeps its stored timestamp and TTL. The tag itself is unchanged.
- **Changed (wire):** a record without a TTL is sent without a `ttlMs` key, where the server used
  to send `ttlMs: nil`, and the Merkle sync responses (leaf, bucket and diff, LWW and OR-Map) now
  carry each record's `ttlMs`. `ttlMs` stays optional everywhere; the Merkle hashes do not include
  it.
- **Note (server): records written before this release do not expire.** The server never kept
  their TTL, and nothing migrates them.
- **Removed (server): the store-level expiry configuration.** `StorageConfig::default_ttl_millis`
  and `default_max_idle_millis`, `ExpiryPolicy` and `ExpiryReason`, the `expiry` parameter of
  `RecordStore::put` and `RecordStore::update_in_place`, and `RecordStore::has_expired`,
  `evict_expired` and `is_expirable` are gone. Nothing in the server set them: every value was
  `0` or `ExpiryPolicy::NONE`, so no behaviour changes. A record expires by its own `ttlMs`
  (`TG-TTL-001`). The internal `expiration_time` parameter of the store's write methods and the
  `expiration_time` field of the write-ahead log's store frame are gone too; nothing set them
  either. Frames written by earlier versions that carry the field are still read, and the field is
  ignored.
- **Note (rollback):** the store format is unchanged. A server built before this release starts
  on a store and write-ahead log written by this one: it serves records with a TTL as records
  without one, and drops the TTL of any record, or of every entry of an OR-Map key, that it
  rewrites. A record it did not rewrite still expires once this release runs again.
- **Fixed (client): a key deleted on one client, or removed by the server's expiry sweep, now
  disappears from other online clients.** Until now `map.get` on another connected client kept
  returning the old value and `useMap` kept rendering it until a reload. Now the key is dropped
  from that client's map and from its local storage as soon as the delete arrives, unless that
  client has its own unsynced write of the same key, which is kept and sent. The server is
  unchanged, so older client versions keep the old behaviour until they are upgraded.
- **Fixed (server): a scalar index created on a map that already holds records receives
  every later write and delete of that map.** Writes to the map's existing partitions did not
  reach an index created at runtime: its `entryCount` stayed at the backfill count, and deleted
  keys kept their entries. A restart repaired it.
- **Fixed (server): after a restart, a scalar index restored at start and one created with
  `create_index` cover the stored records, not only the ones in memory.** Start-up time now grows
  with the stored rows of indexed maps.
- **Fixed (server): a scalar index no longer loses the keys of evicted records, and a rewrite
  replaces the key's entry instead of adding a second one.**
- **Fixed (server): HTTP `/sync`, full-text search and hybrid search see stored records after a
  restart or eviction.** They answered only over the records loaded in memory, so after a restart
  `/sync` returned nothing, `SEARCH` and hybrid `fullText` found nothing, hybrid `exact` dropped
  matches (also where a scalar index existed on the predicate attribute) and `includeValue` left
  values out; after eviction they left out the evicted records. Each now reads the stored map,
  merged with the records in memory, without loading the map into memory. A read the store
  refuses is answered with an error (a 500 entry for that `/sync` query, `error` on the search
  response, and no subscription registered), never with a partial result. A key deleted while it
  was not in memory no longer stays in the full-text index. The cost: the first full-text search
  of a map in a process, and the first after writes made while the map had no search
  subscription, reads the whole stored map to build its index, and every `/sync` query and hybrid
  `exact` request reads the whole stored map.
- **Added (server): `TOPGUN_TENANT_CLAIM` (opt-in).** Names the top-level JWT claim that carries
  a caller's tenant, taken verbatim (so a namespaced claim such as `https://example.com/tenant`
  works). When it is set, every client token on the WebSocket handshake and on HTTP `/sync` must
  carry in that claim a tenant of 1 to 128 characters from `A-Z`, `a-z`, `0-9`, `_` and `-` that
  does not start with `_topgun_` or `__topgun_` (in any letter case); any other token is refused as
  a token without `sub` is, before a custom auth validator runs. A set but empty value, a value
  that is not valid Unicode, and the variable together with `TOPGUN_NO_AUTH` are fatal at startup.
  The boot summary line gains `tenant_claim` (the claim name, or `off`). Unset, nothing changes:
  the claim is never read.
- **Added (server): `tenantClaim` in a token-exchange provider's `claims` mapping.** With
  `TOPGUN_TENANT_CLAIM` set, the exchange copies that external claim's string value into the minted
  token under the `TOPGUN_TENANT_CLAIM` name (a missing or non-string value mints no tenant), and
  refuses to mint when `TOPGUN_TENANT_CLAIM` is `sub`, `roles`, `exp` or `iat`. With it set, the
  admin API also refuses (403, naming the claim) any token that carries the tenant claim.
- **Added (server): the tenant boundary.** With `TOPGUN_TENANT_CLAIM` set, a client of tenant `t`
  reaches only maps, topics, counters and locks named `t.…`, before any policy and whatever the
  policies, the admin-subject list or an empty policy store allow; `SqlQuery` is refused, and a
  journal read or subscription without a map returns only the tenant's events. HTTP `/sync`
  queries now also refuse a reserved map (`_topgun_*`, `__topgun_*`) with a 403 entry, with or
  without tenancy, where they returned an empty result.
- **Added (server): tenant deletion, `DELETE /api/admin/tenants/{tenant}`.** With
  `TOPGUN_TENANT_CLAIM` set and RBAC configured, the admin API deletes every map a tenant owns:
  it writes the deny policy `tenant-deleted:{tenant}` (`{tenant}.**`, all actions), drops the maps
  once every write of them is durable, including maps whose first write is still buffered, and
  removes their scalar and vector index descriptors. It refuses, changing nothing, with tenancy off
  (409), without a configured policy store (409) and for an invalid tenant (400); every other
  answer leaves the tenant denied, and re-running finishes what an earlier run left. An accepted
  delete runs to the end even if the client disconnects, and logs `tenant delete finished`.
  Deletion is logical: values stay in sealed WAL segments until collected, in backups and in a
  kept `.pre-migration` file. Re-onboarding a deleted tenant takes deleting its policy and a
  restart. See the "Tenants and tenant deletion" section of the RBAC guide.
- **Changed (server): `GET /api/admin/maps` lists the store's maps.** The listing now comes from
  the store, so a map not touched since the last start is listed too (its `entryCount` is the
  resident count, 0 for a map not loaded), and reserved maps are left out in any letter case. On
  `STORAGE_BACKEND=null` the listing is empty.
- **Changed (server): policy patterns are checked.** `POST /api/admin/policies` refuses (400,
  naming the segment) a `mapPattern` segment that contains `*` and is neither `*` nor `**`, such as
  `users/*` or `a*`, which would match only a name spelled with that star. Stored policies are not
  rewritten.
- **Removed (core-rust): `RequestContext.tenant_id`.** The field was never filled; a caller's
  tenant is carried by `Principal`.
- **Added (server): encryption at rest.** With `TOPGUN_ENCRYPTION_AT_REST=on`,
  `TOPGUN_MASTER_KEY_PROVIDER=file` and `TOPGUN_MASTER_KEY_FILE` (64 hex characters, mode `0600`
  or `0400`), a stolen disk, a copied data directory or WAL directory, or a backup is unreadable
  without the master key: record values and WAL frames are sealed with XChaCha20-Poly1305 under
  data keys, which the data directory keeps only wrapped by the master key. Turning it on, or off,
  is a restart; the start rewrites every stored value in a resumable pass before it accepts a
  connection, and each value grows by 47 bytes. Record keys and map names stay plaintext, and so
  does whatever was written before encryption was turned on, so disk encryption is still
  required. Once a store has had encryption on, every start needs its master key — also after it
  was turned off; without it the node logs `encryption: refusing to start: …` and exits 1 before
  it opens the WAL, writing nothing. The master key is rotated by a start with
  `TOPGUN_MASTER_KEY_PREVIOUS_FILE` set to the old key, which rewrites only the wrapped keys.
  The boot summary line gains `encryption_at_rest` (`off` or `on:file`). The only key provider is
  a local file; AWS KMS and Vault Transit are not available yet. See the "Encryption at rest"
  guide.
- **Changed (on-disk format): WAL format v2.** This release writes v3 stream segments instead
  (see "WAL format v3" above) and still reads v2 ones. A v2 segment starts with a 61-byte header (`TGWS`, header version 2) that names, besides the partition, the
  first sequence, a random salt and the data key id, three format fields: `layout` = 0 (the
  partition function), `payload_schema` = 1 (the WAL entry schema) and `cipher` = 0 (plaintext)
  or 1 (XChaCha20-Poly1305, sealed under the data key the header names). A reader that does not
  know a value refuses the segment by name. The header is written and fsynced before the first
  frame, and a process never appends to a segment it did not create. Segments of the earlier
  format are still read, and leave by ordinary collection; this reader stays for one version.
  - **Older binaries refuse:** every binary built before this version — including the
    `feacb7d4`…`727db547` binaries that read OR delta frames — reads a v2 segment as a frame with
    the wrong magic at offset 0 and refuses to start before it accepts a connection. A store that
    has had encryption on is refused by every older binary at its store open
    (`store format: refusing to open: unknown metadata …`, naming `keyring`), also after
    encryption was turned off. There is no tool that rewrites v2 segments as v1 or takes the
    keyring out of a store, and none is planned.
  - **Rollback:** a stop that logs `drained=true` now unlinks every WAL segment whose frames the
    store holds, so with nothing left above the watermark the WAL directory holds no segment, and
    the documented return to the pre-migration file keeps working. After a crash, a non-zero exit
    or `drained=false`, v2 segments remain and an older binary refuses them: start the new binary
    again and stop it until the line reads `drained=true`. A store that has had encryption on goes
    back to an older binary only by that return to the pre-migration file.
- **Fixed (server):** a store file left by a crash while the embedded store grew it (power loss
  or `kill -9` during a commit) made the server exit with code 101 and only a Rust panic trace at
  every start: the embedded redb store asserts inside its open on a header whose layout is longer
  than the file. The server now refuses such a file like any store that does not open: it exits 1
  with one `ERROR` line, `store open: {file} does not open with this version: redb panicked while
  opening it (…)`, which names the file, says to keep it (its records are probably intact) and to
  restore the data directory and the WAL directory from the same backup to bring the node back.
  The same holds for the old store file a one-time migration reads. A redb panic after the open
  is still not caught.
- **Fixed (server):** a crash while the embedded store grows its file no longer leaves a store file
  that refuses to open. The server now builds against redb 2.6.3 with the upstream fix that makes
  the grown file length durable before the larger layout can reach the store's header (one extra
  file sync per growth; the file doubles while it is small). The file format is unchanged. A file
  left by an earlier version after such a crash is still refused with exit 1 and the
  `store open: … redb panicked while opening it` line above.
- **Security (server):** OR-Map push-diff events were delivered to connections not subscribed to
  the map. They now reach only the connections with a query subscription on that map, other than
  the one that pushed, as events of ordinary writes already did. A client that subscribes to the
  map receives them as before. Repaired in 2.2.2 too.
- **Security (server):** a lock release, a counter read, and the unsubscribe operations of
  queries, search, hybrid search and the event journal did not check the caller's ownership or
  policy. A lock is now released only by the connection that holds it; a counter read is checked
  as a read of the counter name, as a counter update is checked as a write; an unsubscribe removes
  only the calling connection's subscription, and two connections that choose the same
  subscription id now each keep their own. **Behaviour change:** under policies, reading a counter
  needs a read permission on its name (`client.getPNCounter()` on a counter the policy does not
  let the caller read is refused).
- **Security (server):** vector search, journal reads and subscriptions that name a map, conflict
  resolver registration, removal and listing, and topic subscriptions were not authorized against
  their map or topic. Each is now checked by the same policies as its neighbours: vector search,
  journal operations, resolver listing and topic subscriptions as reads, resolver registration and
  removal as writes; a reserved map name is refused for all of them. **Behaviour change:** a
  journal read or subscription that names no map (`getEventJournal()` / `useEventJournal` without
  a map) still succeeds, but now returns and pushes only the events of maps the caller may read,
  and never events of the server's reserved maps — also on a server without policies. A caller
  allowed to read every map sees the same events as before.
- **Removed (server):** `WalWriter::new`, the WAL constructor that kept the applied watermark in
  files beside the log, is gone. Open the WAL with `WalWriter::open_over_store` over a store that
  keeps applied watermarks, as the server does.
- **Changed (server):** a start after an unclean stop replays the write-ahead log in batches.
  The frames a partition has not yet stored are applied up to 1000 frames or 8 MiB of encoded
  values at a time, each batch one store commit that also records how far the log is stored,
  instead of one commit per frame — so a restart after a full write buffer takes seconds rather
  than the better part of a minute. The result is the same as replaying frame by frame: a batch
  reads the values its own earlier frames wrote. A frame the storage refuses is retried alone and
  does not hold up the other frames, as before; a broken storage still stops the replay of that
  partition and the node exits at its first flush. The start now logs one `WAL recovery complete`
  line with the number of frames and batches and the time it took.
- **Fixed (server):** a WAL segment that the collection could not delete no longer stops the
  collection of the other partitions, and is no longer forgotten until the next restart: it stays
  counted in `topgun_wal_retained_bytes_total` and is deleted by a later collection.
- **Changed (server):** the write buffer is stored in batches. A flush pass now takes up to
  1000 buffered writes or 8 MiB of encoded values, whichever comes first, and stores them,
  together with how far the write-ahead log has been stored, in one store commit instead of
  one store call per write (on RocksDB not synced at once; see "When the store is synced"
  above). A pass that one of those limits cut is followed by the next one
  without waiting for `TOPGUN_WRITEBEHIND_FLUSH_INTERVAL_MS`, so a full buffer is emptied in a
  few passes. What a refused commit does is in the store-wide hold entry at the top of this
  section. What changes for whoever runs the server:
  - **Shutdown stores the buffer in the same batches.** The drain at a stop runs passes of the
    same limits, each a store commit that the clean stop then syncs, so a clean stop leaves
    nothing to replay; after a failed stop the drained writes' frames stay in the WAL and replay
    at the next start. A commit that has started is not cut, so a stop can overrun
    `TOPGUN_WRITEBEHIND_SHUTDOWN_TIMEOUT_MS` by one commit.
  - **`TOPGUN_WRITEBEHIND_BATCH_SIZE` stays without effect.** The pass limits are fixed; the
    setting is still accepted so that a configuration that sets it still starts.
  - **New metrics:** `topgun_write_behind_flush_passes_total` (passes that committed at least
    one write) and `topgun_write_behind_flush_pass_entries_total` (writes those passes
    stored), both from the first scrape, and the histogram
    `topgun_write_behind_flush_pass_seconds` (how long one committed pass took).
    `topgun_write_behind_flush_refusals_total` now counts refused commits.

- **Changed (on-disk format):** each write-ahead-log partition's applied watermark — how far the
  WAL has been stored — lives in the data directory, committed in the same batch as the records
  it covers. The data directory and the WAL directory (`TOPGUN_WAL_DIR`) are one unit from now
  on: back them up and restore them together.
  - **One-time import:** the first start of this version reads the WAL directory's
    `partition-*.applied` files into the data directory once, together with an import marker,
    deletes the files, and writes `wal-collected` (how far the WAL has been collected) into the
    WAL directory. Nothing has to be run by hand.
  - **Older binaries refuse:** once this version has opened a store, the binary built from
    `6a030bb6`, and every data-directory binary before it, exits non-zero at its store open on
    the import marker (`store format: refusing to open: unknown metadata …`), before it opens
    the WAL or listens, and changes no file of the WAL directory. There is no tool to go back,
    and none is planned.
  - **Rollback to the pre-migration file** stays possible, now with a stricter first step: the
    new binary must exit 0 **and** log `write-behind shutdown: rollback hints written` with
    `drained=true`. That stop writes a `partition-{p:03}.applied` rollback hint into the WAL
    directory for each partition that has a segment or a watermark — the watermark the data
    directory holds — for the older binary to read; keep the WAL directory in place. After a crash, a non-zero exit or `drained=false`,
    start the new binary again and stop it until the line reads `drained=true`.
  - **Consistency check at start:** a data directory older than the WAL directory beside it is
    refused before the server listens, with nothing written:
    `WAL directory check: refusing to start: the data directory is older than the WAL directory …`
    ending `Restore the data directory and the WAL directory from the same backup, taken with
    the server stopped`. A WAL directory older than the data directory is accepted: nothing at
    or below the data directory's watermark is replayed and no sequence number is reused.
  - **Collection and sealing:** the WAL is collected on a tick every 5 s, up to the watermark
    the data directory holds, synced first; the active segment is sealed once it holds 8 MiB or
    30 to 35 s after its first frame, not on every write.
  - **Metrics:** `topgun_wal_retained_bytes_total` reports the bytes the WAL keeps, from the
    first scrape; it grows while the store refuses writes.
    `topgun_wal_gc_skipped_total{reason="watermark_read_failed"}` and
    `{reason="store_sync_failed"}` count ticks that could not read the watermark or sync the
    store and collected nothing.

- **Changed (on-disk format):** the server keeps its store in a **data directory** and moves an
  existing store there by itself, once, at the first start of this version. Nothing has to be
  run by hand; the old store file is kept. An older server binary started on the node refuses
  to start instead of serving an empty store.
  - **Where the store lives:** `TOPGUN_DATA_DIR` names the store directory, which holds
    `engine.rocksdb/` (see the RocksDB entry above). Its default is `{directory of TOPGUN_REDB_PATH}/topgun-data` when
    `TOPGUN_REDB_PATH` is set (so a store on a volume stays on it), else `./topgun-data`. The
    container image sets `TOPGUN_DATA_DIR=/data/topgun-data` and the Helm chart
    `{mountPath}/topgun-data`. A set-but-empty value is refused at startup. Every start logs
    `store location: data directory {D}` with `data_dir`, `data_dir_source` and
    `legacy_path`.
  - **`TOPGUN_REDB_PATH`** (default `./topgun.redb`) now names only the legacy store file of
    earlier versions — the source of the migration — and the place of the marker file below.
  - **One-time, resumable migration:** a table-per-map store file at `TOPGUN_REDB_PATH` with no
    store in the data directory is copied at start-up, before the WAL is opened and before the
    server listens. Rows and the progress mark are written in one batch, so a migration killed
    at any point resumes at the next start and ends with the same content; a supervisor that
    restarts the node converges, provided each run lives longer than start-up plus 2 s plus two
    batches (a batch is at most 10 000 rows or 8 MiB). The copy is verified byte for byte
    before anything is renamed. Log lines (`INFO`): `store format: migrating {L} into {D} from
    the table-per-map format`, `store migration progress` (at most every 10 s),
    `store migration: resuming from table {T}`, `store format: migration complete`.
  - **Free space:** the migration refuses to start, changing nothing, unless
    `1.5 × the size of the old file + 64 MiB` is free on the file system of the data directory:
    `store migration: refusing to start: … bytes are free on the file system of {D}, … are needed (1.5 × the size of {L}, plus 64 MiB); nothing was changed`.
  - **The old file is kept** as `{TOPGUN_REDB_PATH}.pre-migration`, and every start logs
    `store format: the pre-migration store file is kept at {K}; delete it once this store is confirmed`
    until an operator deletes it.
  - **A marker file at the old path:** while a store is open, `TOPGUN_REDB_PATH` holds a small
    text file starting with `TOPGUN-STORE-MOVED 1` that points at this entry. Do not delete it
    while an older binary may be started with that path: an older binary refuses the marker
    file, but on an absent path it would create an empty store.
  - **Older binaries refuse:** a binary built before this version, started with the same
    environment or with `TOPGUN_REDB_PATH` pointing at the data directory, exits 1 at its
    store open, before it opens the WAL or listens, and changes no file (tested for the build
    of `b346e277`, read from the source for `07d009f0`).
  - **Two stores refuse the start:** a table-per-map file at `TOPGUN_REDB_PATH` beside a data
    directory that already holds a store is refused, naming both; move one of them aside. Every
    refusal at the store open exits 1 with its reason on stderr and creates, moves or deletes
    nothing; most also log one `ERROR` line. The troubleshooting guide lists each refusal and
    what to do.
  - **Rollback** is supported only as a return to the pre-migration file: stop the new binary
    cleanly (exit 0), move the data directory away, delete the marker file, rename
    `{TOPGUN_REDB_PATH}.pre-migration` back to `TOPGUN_REDB_PATH`, start the old binary. **Every
    write the new binary acknowledged is then absent on the server**; no recovery path for those
    writes is claimed. There is no tool that exports the new format back, and none is planned. A
    rollback after a `kill -9` of the new binary is out of contract. Rolling forward again
    migrates the old file anew, including what the old binary wrote meanwhile.
  - **Not claimed:** an older binary pointed at the data directory's `engine.redb` itself
    (`TOPGUN_REDB_PATH={D}/engine.redb`) is not protected — it opens that file as a store with
    no maps and serves empty maps. Never point an older binary there.
  - **Backup:** stop the server cleanly and copy the whole `TOPGUN_DATA_DIR` directory
    recursively, together with the WAL directory (`TOPGUN_WAL_DIR`); a copy of a running
    server's directory is not a consistent backup. Before upgrading, copy the
    `TOPGUN_REDB_PATH` file elsewhere: the migration keeps it beside the store, but only a copy
    on another disk survives the loss of this one.
  - **Size and order:** every record key is 9 bytes longer on disk (a keyspace byte, the
    partition and the map id precede the key). A scan of a map now returns its records in
    partition order, and by key within a partition, rather than in key order.
- **Removed (server):** the Postgres backend. TopGun keeps its data in the embedded store
  inside the server, so there is no database to run. Gone are the `postgres` cargo feature,
  `STORAGE_BACKEND=postgres`, reading `DATABASE_URL`, the Postgres service and the `dbtools`
  profile of `docker-compose.yml`, the PostgreSQL choice of the `topgun` CLI setup and its
  `dev --no-db` flag (the flag did nothing), the opt-in suite `map-name-postgres`, and
  `examples/push-worker/n8n-workflow.json`.
  - **If you ran on Postgres:** the server now refuses to start when `STORAGE_BACKEND=postgres`
    is set or when `DATABASE_URL` is set (an empty value counts), and says why in its first
    log line. Unset `DATABASE_URL` to start on the embedded store.
    There is no migration tool: data kept by the Postgres backend remains available with the server built from the tag `postgres-backend-last`.
  - **Backup:** stop the server (`SIGTERM`), copy the data directory (`TOPGUN_DATA_DIR`, see
    "Changed (on-disk format)" above) and the WAL directory (`TOPGUN_WAL_DIR`), start it again;
    restore by putting both back with the server stopped. A copy of a running server's files is
    not a supported backup.
- **Changed (deployment):** the `cluster` and `auto-setup` services of `docker-compose.yml`
  keep their data on named volumes, and every server service sets
  `TOPGUN_WAL_DIR=/data/topgun-wal` (the image's existing default, so no WAL moves). The Helm
  chart gets a persistent volume, correct probe paths (`/health/ready`), `replicaCount: 1`
  and the disruption budget off by default. Kubernetes does not allow `volumeClaimTemplates`
  to change on an existing StatefulSet, so `helm upgrade` of a release installed from an
  earlier chart is refused; install such a release anew (the earlier chart kept no data on a
  volume).

- **Fixed (server):** a server on the embedded store no longer runs on while storing
  nothing after the database reports a fault (described here for redb; for RocksDB, the store
  of this release, see "Exit code 72 on RocksDB" above): it now stops by itself with exit code 72, and
  a restart brings every acknowledged write back. Before, once redb reported an I/O error —
  a full disk included — it refused every later write on the same handle, also after the
  disk had room again, while the server kept acknowledging writes, retried each for as long
  as the process ran, and on a stop reported a clean exit 0. Now, when redb reports an I/O
  error, a previous I/O error, corruption or a poisoned lock, the server stops calling it,
  refuses writes arriving meanwhile as a temporary error (the client keeps them and sends
  them again), answers 503 on `/health/ready`, and shuts down with exit code 72. The
  acknowledged writes redb did not take stay in the write-ahead log and are replayed at the
  next start, which opens a fresh database handle. A remove is also no longer reported
  stored when redb could not read its table list. What changes for whoever runs the server:
  - **Run it under a supervisor that restarts on a non-zero exit code** (as for exit codes
    70 and 71). While the disk is still full, each restart exits with code 1 when it opens
    the database, until there is room; give the restart a delay of several seconds.
  - **New log lines and a metric.** One error line names the cause (`io` with its
    `io_kind`, `previous_io`, `corrupted` or `lock_poisoned`); the binary logs
    `the durable store is broken; shutting the node down` with `exit_code=72`. The new
    counter `topgun_write_behind_store_broken_total{cause}` renders all four causes at 0
    from the first scrape.
  - **Other store errors are unchanged:** they are retried until stored, as before. Postgres
    classifies none of its errors.
  - **For embedders:** `MapDataStore` gains `classify_error`, whose default answer is
    `StoreErrorClass::Unknown` (retry as before), so existing implementations compile
    unchanged; `WriteBehindDataStore::hard_flush` returns an error when the inner store
    reported itself broken, and the failure that `background_failure()` reports gains the
    methods `store_broken()` and `cause_label()`.

- **Fixed (server):** a write the server acknowledged is no longer lost when the storage
  refuses it. Before, the server tried to store a write three times and then gave up on
  it. The write stayed readable only while its record was in memory: after the record was
  evicted, a read returned the previous value, or nothing for a new key; a delete the
  storage had refused came back at once; and the next write to the same record was built
  on that old value and stored that way. Only a restart brought the write back. Now a
  write the storage refuses stays in the server's write buffer, stays readable, and is
  retried until the storage takes it — a storage outage of any length loses no
  acknowledged write on a running server. The retry limit is gone (it was never a
  setting). The server spaces its retries, however many writes are waiting; how is in the
  store-wide hold entry at the top of this section. What changes for whoever runs the
  server, and what remains:
  - **During an outage the write buffer fills, and then new writes are refused.** Nothing
    leaves the buffer while the storage refuses, so once `TOPGUN_WRITEBEHIND_CAPACITY`
    keys are buffered, a write of a key that is not buffered yet is refused as a
    temporary error; the client keeps it and sends it again. Writes of keys that are
    already buffered are still accepted. `TOPGUN_WRITEBEHIND_CAPACITY=0` together with a
    storage that refuses writes is not supported: nothing then limits the buffer.
  - **New log lines and metrics.** One warning, at most every 30 s, says that writes are
    being retried; one line says when the backlog has cleared.
    After an outage has lasted `TOPGUN_WAL_WATERMARK_STALL_BOUND_MS` (60 s by default)
    the existing `WAL watermark stalled` error is also logged, every 6 s per affected
    partition, until the storage returns; that is expected. Four new metrics,
    `topgun_write_behind_flush_refusals_total`, `…_buffered_entries`,
    `…_oldest_refusal_age_seconds` and `…_store_hold`, show the
    backlog; `topgun_write_behind_buffered_entries` is the one to watch against the
    capacity.
  - **Cleanup of deleted records stops on the whole server while any write is
    refused,** and that partition's write-ahead log is not collected. For an outage that
    ends this is intended.
  - **A write the storage refuses while the server starts** — during recovery from the
    write-ahead log — is not retried this way: the server serves the previous value of
    that record until its next restart.
  - **Postgres was not measured,** and no performance measurement was made.
- **Changed (client):** the client now applies the server's map-name rule before anything
  is stored, so a bad name fails at the call that used it instead of coming back later as a
  refused write. Names with `-`, `/` and `.` are accepted — `user-profiles`,
  `users/profiles`, `todo/<uuid>`. `getMap` and `getORMap` throw for a name that is empty,
  contains `:`, ends in `__backup` or is longer than 512 bytes (UTF-8 bytes, not
  characters); each case has its own message. A write the server refuses for its name — one
  queued by an older client, for example — is reported as a write rejection with the new
  cause `invalid_map_name` instead of `unknown`. After a restart, pending writes the client
  holds back for their name (empty, or containing `:`) are listed by name in the warning it
  logs.
- **Breaking (client):** queries refuse a name the server cannot serve. `client.query('')`
  throws, and `queryOnce('')` / `queryOncePaged('')` reject their promise; the same holds
  for a name that ends in `__backup` or is longer than 512 bytes. `useQuery('')` does not
  throw: it returns an `error`, `loading: false` and empty data, and does not subscribe.
  Before, `useQuery('')` returned no error and empty data, with `loading` turning `false`
  once the local read finished, so some apps passed `''` to mean "do not subscribe". There
  is no option to skip a query yet: such an app now gets an `error` from the hook and has to
  stop rendering the hook or pass a real name. The rule covers exactly these methods:
  `getMap` and `getORMap` (the full client rule, `:` included) and `query`, `queryOnce`,
  `queryOncePaged` and `useQuery` (the same rule without the `:` restriction, so a map that
  already has `:` in its name can still be read). `search`, `vectorSearch` and
  `searchSubscribe` are not covered.
- **Fixed (server):** a server whose background flush stops working no longer keeps
  accepting writes it will never store. Before, if the background task that carries
  acknowledged writes to the store crashed, the server went on acknowledging writes, reported
  itself healthy and, when stopped later, exited with code 0 as after a clean stop. Now the
  server stops itself: writes that arrive at that moment are refused as a temporary error, so
  the client keeps them and sends them again once the server is back; `/health/ready` answers
  503; the server stores what is still queued and exits with code 70, or 71 if that final
  step fails or takes too long. Run the server under a supervisor that restarts it on a
  non-zero exit code, and let it tolerate up to 70 s (with default settings) for this stop.
  After the restart, the writes the crashed task was holding are replayed from the write-ahead
  log. The same applies when the task that watches for stalled flushes crashes. One change
  reaches a healthy server too: an ordinary stop now synchronises the write-ahead log to disk
  before the process exits. The mechanism: a panic of the write-behind flush task or of the
  stall watchdog is caught on the dying task and puts the store in a failed state that it
  never leaves; the exit code is non-zero whether the panic came before or after a stop
  signal. For embedders, `hard_flush` returns an error on a failed store. Two new metric
  series, `topgun_write_behind_background_task_panics_total` with `task="flush"` and
  `task="stall_watchdog"`, count these failures and read 0 on a healthy server.
- **Fixed (server):** with the embedded store, the server's memory no longer grows with the
  number of different map names it has seen. Before, every new map name the server read or
  wrote stayed in memory until the process stopped, so an application that keeps creating
  maps under fresh names (one per document, session or user) made the server grow for as
  long as it ran. Stored data and its format on disk are unchanged.
- **Fixed (server):** writes packed into a batch envelope now count against the connection's
  rate limit like the same writes sent directly. Before, a batch of writes placed inside an
  envelope counted as one request however many writes it held. A client that packs batches
  into envelopes can now be told to slow down (error 429) where it was not before; the
  message and the handling are the ones a direct batch gets. The stock TopGun client sends no
  envelope, so applications built on it see no change. This closes the difference the entry
  below left open. What changed is how much one request counts for; the limit itself, its
  defaults and how it treats a single request larger than its burst are as they were.
- **Internal (server):** no visible change. The server's code that writes a record must now
  present proof that it holds that record's write lock, and the build fails where it does
  not; a write that presents the lock of a different record is refused and logged as a
  server error. Before, this rule was kept by review and by counting call sites.
- **Fixed (server):** writes sent inside a batch envelope are now handled exactly like
  writes sent directly, including refusals and back-off. Before, a batch of writes packed
  into an envelope was processed as one unit: if the server refused a single write in it,
  none of the batch was stored and the client was told nothing; when the server was
  overloaded the client got no signal to slow down. Now each write of a batch in the
  envelope is accepted or refused on its own and the client is told which, and an
  overloaded server answers with the same back-off message it sends for a direct write.
  What a direct write is not told, a write in an envelope is not told either: a single
  write sent outside a batch gets no message when it is refused for a reason other than
  overload, and a batch the server was too loaded to finish gets the back-off message
  and no acknowledgement. One difference remains: the request rate limit counts an
  envelope by the messages packed in it, not by the writes inside them.
- **Fixed (server):** two writes to the same record that reached the server at the same
  moment could leave it holding the older value after a restart, although it had
  acknowledged and served the newer one. A write that arrived while the server was
  attaching an embedding to the same record could be overwritten by that embedding update.
  Every write of a record is now serialised per record, so the case in which a restart
  kept the older of two values can no longer arise. One gap remains on maps with
  automatic embeddings: after an unclean stop, a write that followed an embedding update
  can still be lost on restart. This change does not fix that.
- **Fixed (server):** after a storage outage with clients still writing, the server could
  keep counting writes that had already been replaced by newer ones. Over time that shrank
  its write buffer, stopped the cleanup of deleted records and kept part of its
  write-ahead log from being collected, until the server was restarted. It now returns to
  a clean state when the storage recovers. The cause was a write the store had refused:
  if a newer write of its key was already waiting in the write buffer when the refused
  write came up for its retry, the older write was dropped without its bookkeeping. It
  is now folded into that newer write. No
  acknowledged write was lost by the defect. Measured on the embedded (redb) backend with
  six keys refused while they were still being written: before the fix, three partitions
  stayed behind their log for the whole 15 s that were measured, in 3 of 3 runs; after
  it, every partition caught up within about 2 s, in 5 of 5 runs. What remains:
  - **A write the server gives up on is folded into a newer write only if that newer
    write is already waiting in the write buffer at that moment.** If the newer write
    has been logged but has not reached the buffer yet, if it arrives later, or if
    there is none, the write the server gave up on is still applied again only by a
    restart, and until then that partition's write-ahead log is not collected, as
    described in the next entry.
  - **Shutdown during an outage, and a crash of the background flush task,** are not
    covered by this fix.
  - **Postgres was not measured.**
- **Fixed (server):** a write the store refused could stop the whole server. It answered
  no new connection, logged nothing more, ignored SIGTERM and had to be killed. The
  cause was a lock kept during the wait between two store retries; the lock is now
  released before that wait. What was measured is narrower than "any storage failure":
  a refusal injected into the embedded (redb) backend, with one or two refused keys. In
  that case the server keeps answering reads and new connections, reports each write it
  gave up on in the log (`Write-behind entry discarded after max retries`, with its map
  and key) and exits on SIGTERM. Limits that remain:
  - **A discarded write is not stored.** After the maximum number of retries it stays
    readable from memory until it is evicted or the server restarts, and it stays in
    the WAL. Only a restart applies it again; until then that partition's WAL is not
    collected.
  - **Shutdown during an outage can take the full
    `TOPGUN_WRITEBEHIND_SHUTDOWN_TIMEOUT_MS`.** Measured with 40 refused entries and
    the default 30 s: 30.00 s. With one or two refused entries it took under 2 s. A
    supervisor with a shorter grace period (`docker stop` waits 10 s) will kill the
    process first.
  - **Postgres was not measured.**
- **Fixed (`@topgunbuild/client`):** a client closed before its socket had opened no
  longer comes back to life. Before, a socket that reported "open" after `close()`
  made the closed client authenticate, start its heartbeat and then reconnect for
  ever. In Node, the client's background timers (heartbeat, reconnect, token refresh,
  cluster health check) also no longer keep a process running by themselves; an open
  connection still does.
- **Breaking (server, map names):** map names that are empty, longer than 512 bytes,
  end in `__backup` or contain a NUL character are now refused for client operations.
  Data already stored under such a name is not deleted: it stays in the store, but
  clients can no longer address it. No rename tool is provided. How a client sees the
  refusal depends on the request. A batched write (what the SDK sends) and an HTTP
  `/sync` operation are refused explicitly with `InvalidMapName` (code 400). A sync
  request gets an error that names it, a query, `query('')` included, the error
  `QUERY_FAILED`, and a search an error too. A single un-batched write on such a name gets
  **no response**: the server refuses it and logs a warning, but sends nothing back.
- **Fixed (server, embedded backend):** names with `-`, `/`, `.` and other characters
  outside the identifier class (`^[a-zA-Z_][a-zA-Z0-9_]*$`) are now durable on the
  embedded (redb) backend. Before, a write to such a map was acknowledged and then
  missing after a restart.
- **Behavior change (server, upgrade):** maps whose writes were stranded reappear after
  the upgrade. Writes the previous version acknowledged for such names and could not
  store are replayed from the WAL on first boot. An application that renamed its map
  since then will see the old map's data come back under the old name. The first boot
  after the upgrade replays every stranded write, so it can take longer than usual, and
  it registers every stranded map name in the store.
- **Breaking (`@topgunbuild/client`, `@topgunbuild/core`, server):** a node id may no
  longer contain `|` or `#` (`:` was already refused). `new TopGunClient({ nodeId })`
  and `new HLC(nodeId)` throw for such an id, and a server started with such a
  `--node-id` exits at startup with a `FATAL:` line, before it opens a port. Ids you
  did not choose are unaffected: the client's auto-generated id and the server's
  default id are always valid. New in `@topgunbuild/core`: `HLC.assertValidNodeId(nodeId)`
  checks an id without creating a clock and throws the same error as the constructor.
- **Breaking (server, OR-Map):** the server refuses an OR-Map tag that is empty or
  contains `|` or `#`. A write carrying such a tag is rejected as a schema-validation
  refusal, and an entry of a pushed OR-Map difference that carries one is left out,
  without an answer, while the other entries are merged. The SDK builds its tags from the node id, so with a valid node id it
  never sends such a tag; this concerns code that speaks the wire protocol with tags
  of its own. A tag the server already stores can still be removed.
- fix(client): creating a client with a refused node id no longer leaves `online` /
  `offline` listeners behind in the browser. The id is now checked before anything
  else is set up, so a constructor that throws leaves nothing running.
- fix(sync): a write made while offline or still waiting to be sent is no longer
  dropped after a search unsubscribe or an OR-Map sync. The server used to answer those
  requests (and an empty batch of writes) with an operation acknowledgement, which the
  client read as "everything pending was saved" and discarded writes the server had
  never received. The server no longer sends an acknowledgement for them, and the client
  now treats an acknowledgement as confirming only the writes of a batch it actually
  sent — so it is also protected against servers that are already deployed.
- **Breaking (`@topgunbuild/client`):** a custom connection provider that implements
  `sendBatch` must report each batch it sends through the new second argument,
  `onBatchSent(opIds)` — once per `OP_BATCH` it puts on the wire, with that batch's
  operation ids in order, before `sendBatch` returns. A provider that does not report
  its batches still sends them, but its writes are not confirmed: they stay pending and
  are sent again. The client logs a warning the first time this happens. The built-in
  providers, including cluster mode, already report their batches.
- feat(client): `IConnectionProvider` has a new optional member, `transport`. A custom
  provider may declare `transport: 'websocket'` or `transport: 'http'`; the built-in
  providers do. A provider that omits it keeps working, without the extra check the
  client applies to acknowledgements that arrive over a WebSocket.
- **Supported servers (`@topgunbuild/client`):** this client requires a TopGun server
  `2.0.0` or later. The TypeScript server (`@topgunbuild/server` `0.11.0` and earlier)
  is not supported: against it, writes are not confirmed.
- fix(client): in cluster mode, a message that arrives late on a node connection the
  client has already dropped is ignored instead of being read as coming from that node's
  new connection.
- fix(sync): an OR-Map client and the server now compute the same Merkle leaf hash
  for a key that holds the same tags on both sides. Previously the two used different
  formulas, so an OR-Map key could never compare equal during sync. Both sides now hash
  only the key's tags — the live ones and the removed ones — not values or timestamps.
- **Behavior change (OR-Map sync):** a client pushes to a key only the removals that
  belong to that key, instead of every removal it knows about for the whole map. A key
  whose values were all removed keeps its place in the Merkle tree for as long as its
  removals are remembered, so the removal itself is compared during sync rather than
  the key simply looking absent.
- **Breaking (`@topgunbuild/core`):** `hashORMapEntry` and `hashORMapRecord` are
  removed. Use `hashORMapLeaf(key, liveTags, tombstoneTags)`, which is the one hash
  the client and the server share.
- **Breaking (`@topgunbuild/core`):** `ORMapMerkleTree.update(key, records)` is now
  `update(key, liveTags, tombstoneTags)`. Passing two empty sets removes the key from
  the tree.
- **Breaking (`@topgunbuild/core`, types):** `ORMapSnapshot` has a new required field,
  `keyTombstones: Map<K, Set<string>>`. Code that only reads `ORMap.getSnapshot()` is
  unaffected; code that constructs an `ORMapSnapshot` itself must now supply it (an
  empty `Map` when there are none).
- feat(core): `ORMap.getKeyTombstones(key)` and `ORMap.setKeyTombstones(key, tags)`
  read and replace the removed tags recorded against a single key, and
  `ORMap.applyTombstone(tag, key?)` takes an optional `key` to record a remote removal
  against the key it belongs to. `ORMap.remove(key, value)` does this automatically.
  Omitting `key` keeps the previous behaviour: the tag is suppressed map-wide and
  belongs to no key.
- fix(query): a top-N page (a `limit` with no filter, cursor, or aggregation) over a
  map larger than RAM now streams the durable records through a bounded `limit+1` heap
  in the scan itself — it no longer materializes every non-resident row just to return a
  small page. Peak memory for such a page is O(resident) + O(limit) + one scan batch.
- fix(query): full-scan pager uses cap=limit+1 for correct pagination + mandatory _key
  tie-break shared by the scan pager and the sort stage (deterministic top-N boundary)
- **Behavior change (query result ordering):** sorted queries now break ties on the
  record key (`_key` ascending). Rows that compare equal on the sort field may surface
  in a different order than before, but the order is now deterministic across runs.
- **Behavior change (query result ordering):** a query with `limit` but no sort now
  returns rows in ascending key order. Previously the order was unspecified.
- feat(query): full-scan reads stream durable (non-resident) records and merge them
  HLC-LWW against the in-memory snapshot, so queries see records that were evicted from
  or never loaded into memory — without ever materializing the whole map in RAM.
- feat(query): new typed response code `QUERY_SNAPSHOT_OVERFLOW` (too many concurrent
  writes during a live snapshot; the client should resubscribe). A sort without a `limit`
  over a resident map is permitted (an O(result) in-memory sort, soft-capped by
  `max_query_records` — the same profile as a no-`limit` scan); the `QUERY_UNBOUNDED_SORT`
  code is reserved for a future size/residency-gated reject (sorting over a
  larger-than-RAM, non-resident match set).
- note(query): per-query Merkle is retired on the full-scan path (SYNC/QUERY separation);
  `merkleRootHash` is no longer returned. Reconnect falls back to a full snapshot
  (correct, less efficient) until the map-level Merkle tree-walk SYNC lands; clients
  degrade gracefully (`merkleRootHash` undefined → full snapshot).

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

## @topgunbuild/mcp-server [2.0.4] - 2026-12-29

- **Fixed: text sent over the MCP HTTP transport is stored as it was sent.** A character outside ASCII
  whose bytes arrived in two chunks was replaced by `�`, without an error, so `topgun_mutate` could
  store a damaged value; long requests were the likely ones. _Affected:_ `topgun-mcp --http` and
  `HTTPTransport` in every version up to 2.0.3; stdio mode is not. Values that were stored damaged stay
  so: look for `�` in what was written over HTTP.
- **Changed:** over HTTP, a request body above 2 MiB is answered with 413, and one that is not UTF-8 runs
  no tool.

## @topgunbuild/mcp-server [2.0.3] - 2026-12-29

- **Security (breaking for `topgun-mcp --http` and `HTTPTransport` users): the MCP HTTP transport
  requires a bearer secret, binds loopback by default and refuses cross-origin requests.** Before,
  anyone who reached the port ran every enabled tool, mutations included, with the server's TopGun
  identity. stdio mode is unchanged and needs nothing new.
  - `topgun-mcp --http` binds `127.0.0.1` (it bound `0.0.0.0`) and requires `TOPGUN_MCP_HTTP_TOKEN`,
    read from the environment only: at least 32 characters of `A-Z a-z 0-9 - . _ ~ + /` with optional
    trailing `=` (`openssl rand -base64 32`). Every request, `/health` included, must send
    `Authorization: Bearer <secret>`; without it the answer is `401` and nothing runs.
  - An authenticated request whose `Origin` is not allowlisted gets `403`. The default allowlist is
    empty (it was `*`), and `*` is refused.
  - New `--host <ip>` / `TOPGUN_MCP_HOST` and `--allow-public-bind` / `TOPGUN_MCP_ALLOW_PUBLIC_BIND=1`,
    required for an address outside `127.0.0.0/8` and `::1`.
  - An unsafe or malformed secret, host or port exits with code 1 and one line on stderr.
  - Library: `HTTPServerConfig.bearerToken` is required, `host` defaults to `127.0.0.1` and
    `corsOrigins` to `[]`; the constructor throws `HTTPTransportConfigError` on an unsafe setting.
  - A malformed `Host` header or request path no longer ends the process.
  - `GET /mcp` reports `"transport": "http"` (it said `http+sse`) and no `eventPath`, because
    sessions over the event stream are not supported.
  - An empty `TOPGUN_MCP_PORT` is refused; it was read as 3000.
  - The config line of `--debug` names its fields and leaves out the auth token. Tool calls are still
    logged with their arguments under `--debug`, and the TopGun URL at every start, so put no secret
    into that URL.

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
