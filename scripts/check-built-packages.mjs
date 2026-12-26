#!/usr/bin/env node
/* eslint-disable no-console -- a command-line check reports to the console */
/**
 * Loads every published library from its built files, as an ES module and as
 * CommonJS, and runs a live query on a local client in both. The unit tests run
 * on the sources, where ts-jest settles how a CommonJS dependency is imported;
 * in the built ES module that is up to Node or the application's bundler.
 * Then bundles a client the way a browser application does, runs it, and fails
 * if the bundle is over budget or holds zod, which a client never calls.
 * And checks what is published: which names core, client and react export, and
 * that core ships no module its entry point does not reach.
 *
 * Needs `pnpm -r build`.
 */
import { readdirSync, readFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { gzipSync } from 'node:zlib';

process.env.LOG_LEVEL ??= 'error';
const require = createRequire(import.meta.url);
const PACKAGES = ['core', 'client', 'adapters', 'react', 'adapter-better-auth', 'schema'];
// The size when this was set (78,191) plus 3%. Raise it only for a feature that is worth its bytes.
const BUNDLE_BUDGET_GZIP = 80_500;

const names = (text) => text.trim().split(/\s+/);
// The indexed maps answer some queries wrongly, no server runs an entry processor or a resolver, and
// none answers a full-text predicate.
const NOT_IN_CORE = names(`
  IndexedLWWMap IndexedORMap ORMapQueryResult ORMapSearchResult
  SimpleAttribute MultiValueAttribute simpleAttribute multiAttribute Attribute
  HashIndex NavigableIndex StandingQueryIndex FallbackIndex InvertedIndex createPredicateMatcher
  IndexRegistry Index IndexQuery IndexStats InvertedIndexStats IndexRegistryStats
  StandingQueryChange StandingQueryIndexOptions
  TokenizationPipeline WhitespaceTokenizer WordBoundaryTokenizer NGramTokenizer LowercaseFilter
  StopWordFilter MinLengthFilter MaxLengthFilter TrimFilter UniqueFilter DEFAULT_STOP_WORDS
  Tokenizer TokenFilter TokenizationPipelineOptions
  SetResultSet LazyResultSet IntersectionResultSet UnionResultSet FilteringResultSet
  SortedResultSet LimitResultSet createFieldComparator
  ResultSet IteratorFactory PredicateFn CompareFn
  QueryOptimizer COST_WEIGHTS calculateTotalCost isSimpleQuery isLogicalQuery
  QueryOptimizerOptions QueryExpression QueryNode SimpleQueryNode LogicalQueryNode QueryOptions
  QueryPlan PlanStep IndexScanStep FullScanStep IntersectionStep UnionStep FilterStep NotStep
  QueryContext DistributedCost
  StandingQueryRegistry LiveQueryManager StandingQueryRegistryOptions StandingQueryRegistryStats
  LiveQueryManagerOptions LiveQueryManagerStats LiveQueryCallback LiveQueryEvent
  LiveQueryInitialEvent LiveQueryDeltaEvent
  QueryCursor DEFAULT_QUERY_CURSOR_MAX_AGE_MS QueryCursorData CursorableQueryResult
  QueryCursorOptions QueryResultWithCursor
  BuiltInProcessors EntryProcessorDefSchema validateProcessorCode FORBIDDEN_PATTERNS
  DEFAULT_PROCESSOR_RATE_LIMITS EntryProcessorDef EntryProcessorFn EntryProcessorResult
  ProcessorRateLimitConfig
  BuiltInResolvers ConflictResolverDefSchema validateResolverCode RESOLVER_FORBIDDEN_PATTERNS
  DEFAULT_RESOLVER_RATE_LIMITS compareHLCTimestamps deepMerge ConflictResolverDef ConflictResolverFn
  MergeContext MergeResult ResolverRateLimitConfig MergeRejection
  MatchOptions
`);
// What the other packages import, the messages of the wire, and the full-text search.
const CORE_VALUES = names(`
  DEFAULT_CIRCUIT_BREAKER_CONFIG DEFAULT_CONNECTION_POOL_CONFIG DEFAULT_PARTITION_ROUTER_CONFIG
  HLC LWWMap ORMap ORMapMerkleTree PARTITION_COUNT PNCounterImpl Predicates SortedMap bytesToVector
  compareCodePoints sameContent
  decodeBase64Url deserialize evaluatePredicate hashString serialize toStorable vectorToBytes
  EntryProcessRequestSchema EntryProcessBatchRequestSchema EntryProcessResponseSchema
  EntryProcessBatchResponseSchema EntryProcessorSchema EntryProcessKeyResultSchema
  ConflictResolverSchema RegisterResolverRequestSchema RegisterResolverResponseSchema
  UnregisterResolverRequestSchema UnregisterResolverResponseSchema ListResolversRequestSchema
  ListResolversResponseSchema MergeRejectedMessageSchema
  FTSTokenizer FTSInvertedIndex BM25Scorer FullTextIndex ENGLISH_STOPWORDS porterStem
`);
const CORE_TYPES = names(`
  Aggregation AuthAckMessage AuthFailMessage AuthMessage BatchMessage CircuitBreakerConfig
  ClusterClientConfig ConnectionPoolConfig ConnectionState DeviceAckMessage
  DeviceHelloMessage ErrorMessage GcPruneMessage JournalEvent JournalEventType LWWRecord
  ListResolversResponse MergeRejectedMessage NodeHealth
  ORMapDiffResponsePayload ORMapRecord ORMapSyncRespBucketsPayload ORMapSyncRespLeafPayload
  ORMapSyncRespRootPayload OpAckMessage OpRejectedMessage PNCounter PNCounterState
  PNCounterStateObject PartitionChange PartitionMap PartitionMapDeltaMessage PartitionMapMessage
  PartitionRouterConfig PredicateNode PredicateOp QueryRespMessage QueryRespPayload
  QueryUpdateMessage QueryUpdatePayload RegisterResolverResponse SearchMethodType SearchOptions
  SearchRespPayload SearchUpdateType ServerBatchEventMessage ServerEventMessage
  SyncResetRequiredPayload SyncRespBucketsPayload SyncRespLeafPayload SyncRespRootPayload Timestamp
  UnregisterResolverResponse WriteRejection WriteRejectionCause
  EntryProcessRequest EntryProcessBatchRequest EntryProcessResponse EntryProcessBatchResponse
  EntryProcessor EntryProcessKeyResult
  ConflictResolver RegisterResolverRequest UnregisterResolverRequest ListResolversRequest
  FTSTokenizerOptions TermInfo Posting BM25Options ScoredDocument FullTextIndexConfig
  FTSSearchOptions FTSSearchResult SerializedIndex
`);
// No server answers a hybrid query. A hybrid search is another call, which stays.
const NOT_IN_CLIENT = names(`
  ConflictResolverClient ResolverInfo RegisterResult
  HybridQueryHandle HybridQueryFilter HybridResultItem HybridResultSource
`);
const CLIENT_VALUES = names('RecordSyncStateTracker QueryHandle SearchHandle HybridSearchHandle');
const NOT_IN_REACT = names(`
  useMergeRejections UseMergeRejectionsOptions UseMergeRejectionsResult
  useHybridQuery UseHybridQueryOptions UseHybridQueryResult
`);
const REACT_VALUES = names(`
  useWriteRejections useSyncState useQuery useSearch useHybridSearch useHybridSearchSubscribe
`);
const NOT_ON_THE_CLIENT = names(`
  executeOnKey executeOnKeys getConflictResolvers getConflictResolverClient
  hybridQuery subscribeToHybridQuery unsubscribeFromHybridQuery runLocalHybridQuery
`);
const NOT_ON_PREDICATES = names('match matchPhrase matchPrefix multiMatch');

const storage = () => {
  const never = () => undefined;
  const none = async () => [];
  return {
    initialize: async () => {},
    close: async () => {},
    get: async () => never(),
    getMeta: async () => never(),
    put: async () => {},
    remove: async () => {},
    setMeta: async () => {},
    batchPut: async () => {},
    getAllKeys: none,
    getPendingOps: none,
    appendOpLog: async () => 1,
    commitWrite: async () => 1,
    deleteOp: async () => {},
    markOpsSynced: async () => {},
  };
};

async function liveQuery({ TopGunClient }) {
  const client = new TopGunClient({ storage: storage() });
  let rows = [];
  const stop = client.query('notes', { sort: { n: 'asc' } }).subscribe((r) => (rows = r));
  const notes = client.getMap('notes');
  notes.set('b', { n: 2 });
  notes.set('a', { n: 1 });
  if (notes.get('a')?.n !== 1) throw new Error('a value just set was not read back');
  const deadline = Date.now() + 5_000;
  while (rows.length < 2 && Date.now() < deadline) await new Promise((r) => setTimeout(r, 10));
  stop();
  client.close();
  const keys = rows.map((r) => r._key).join();
  if (keys !== 'a,b') throw new Error(`a live query showed [${keys}], expected [a,b]`);
}

async function bundledClient() {
  // The esbuild that built the packages, so the check needs no dependency of its own.
  const esbuild = createRequire(require.resolve('tsup'))('esbuild');
  const { outputFiles, metafile } = await esbuild.build({
    stdin: {
      contents: `export { TopGunClient } from './client/dist/index.mjs';
                 export { IDBAdapter } from './adapters/dist/index.mjs';`,
      resolveDir: fileURLToPath(new URL('../packages', import.meta.url)),
    },
    bundle: true,
    minify: true,
    format: 'esm',
    platform: 'browser',
    target: 'es2020',
    define: { 'process.env.NODE_ENV': '"production"' },
    metafile: true,
    // Its warnings are about files outside node_modules, where an application has them.
    logLevel: 'error',
    write: false,
  });
  const code = Buffer.from(outputFiles[0].contents);
  const gzip = gzipSync(code, { level: 9 }).length;
  console.log(
    `     bundled client: ${code.length} bytes, ${gzip} gzip (budget ${BUNDLE_BUDGET_GZIP})`,
  );

  const problems = [];
  const zod = Object.entries(Object.values(metafile.outputs)[0].inputs)
    .filter(([file]) => file.includes('node_modules/zod/'))
    .reduce((sum, [, { bytesInOutput }]) => sum + bytesInOutput, 0);
  if (zod > 0) problems.push(`it holds ${zod} bytes of zod`);
  if (gzip > BUNDLE_BUDGET_GZIP)
    problems.push(`it is ${gzip - BUNDLE_BUDGET_GZIP} bytes over budget`);
  // The bundle has the browser's logger, which the client picks by this global.
  globalThis.window ??= globalThis;
  await liveQuery(await import(`data:text/javascript;base64,${code.toString('base64')}`)).catch(
    (err) => problems.push(`it does not run: ${err?.stack ?? err}`),
  );
  if (problems.length > 0) throw new Error(problems.join('; '));
}

const FORMATS = [
  ['esm', (p) => import(new URL(`../packages/${p}/dist/index.mjs`, import.meta.url))],
  ['cjs', async (p) => require(`../packages/${p}/dist/index.js`)],
];
const dist = (name) => fileURLToPath(new URL(`../packages/${name}/dist`, import.meta.url));

/** What the declarations of a package export, read by the compiler: comments and aliases name more. */
function declarations(name) {
  const ts = require('typescript');
  return ['index.d.ts', 'index.d.mts'].map((entry) => {
    const program = ts.createProgram([join(dist(name), entry)], { skipLibCheck: true, types: [] });
    const checker = program.getTypeChecker();
    const file = program.getSourceFile(join(dist(name), entry));
    if (!file) throw new Error(`packages/${name}/dist/${entry} is missing`);
    const exported = new Map(
      checker.getExportsOfModule(checker.getSymbolAtLocation(file)).map((s) => [s.name, s]),
    );
    return { entry, exported, checker, ts };
  });
}

async function packageExports(pkg, unwanted, values, types = []) {
  const problems = [];
  const compare = (where, has, wanted) => {
    const extra = unwanted.filter(has);
    const missing = wanted.filter((name) => !has(name));
    if (extra.length > 0) problems.push(`${where} exports ${extra.join(', ')}`);
    if (missing.length > 0) problems.push(`${where} does not export ${missing.join(', ')}`);
  };
  for (const [format, load] of FORMATS) {
    const loaded = await load(pkg);
    compare(format, (name) => name in loaded, values);
  }
  for (const { entry, exported } of declarations(pkg))
    compare(entry, (name) => exported.has(name), [...values, ...types]);
  if (problems.length > 0) throw new Error(problems.join('\n     '));
}

/**
 * The CommonJS file is built from `src/index.ts` alone, so its map names every
 * module the entry point reaches; the ES module is built file by file.
 */
async function coreFiles() {
  const sources = (map) =>
    JSON.parse(readFileSync(map, 'utf8')).sources.map((source) => resolve(dirname(map), source));
  const reached = new Set(sources(join(dist('core'), 'index.js.map')));
  const shipped = readdirSync(dist('core'), { recursive: true })
    .filter((file) => file.endsWith('.mjs.map'))
    .flatMap((file) => sources(join(dist('core'), file)));
  if (reached.size === 0 || shipped.length === 0) throw new Error('its source maps name no source');
  const extra = [...new Set(shipped)].filter((source) => !reached.has(source));
  if (extra.length > 0)
    throw new Error(`it ships modules that src/index.ts does not reach: ${extra.join(', ')}`);
}

/** No query accepts a full-text predicate: a server refuses it, and offline its `not` matches every row. */
async function predicateMethods() {
  const problems = [];
  for (const [format, load] of FORMATS) {
    const { Predicates } = await load('core');
    const extra = NOT_ON_PREDICATES.filter((method) => method in Predicates);
    if (extra.length > 0) problems.push(`${format} Predicates has ${extra.join(', ')}`);
  }
  if (problems.length > 0) throw new Error(problems.join('\n     '));
}

/**
 * No server runs an entry processor or a resolver, and none answers a hybrid query, so nothing may
 * offer one, not even the engine.
 */
async function clientMethods() {
  const problems = [];
  const compare = (where, has) => {
    for (const method of NOT_ON_THE_CLIENT)
      if (has(method)) problems.push(`${where} has ${method}`);
    if (!has('onWriteRejected')) problems.push(`${where} has no onWriteRejected`);
  };
  for (const cls of ['TopGunClient', 'SyncEngine']) {
    for (const [format, load] of FORMATS) {
      const { prototype } = (await load('client'))[cls];
      compare(`${format} ${cls}`, (method) => method in prototype);
    }
    for (const { entry, exported, checker, ts } of declarations('client')) {
      const symbol = exported.get(cls);
      const type = checker.getDeclaredTypeOfSymbol(
        symbol.flags & ts.SymbolFlags.Alias ? checker.getAliasedSymbol(symbol) : symbol,
      );
      if (!type.isClass()) throw new Error(`${entry} declares no class ${cls}`);
      compare(`${entry} ${cls}`, (method) => type.getProperty(method) !== undefined);
    }
  }
  if (problems.length > 0) throw new Error(problems.join('\n     '));
}

let failed = 0;
for (const [format, load] of FORMATS) {
  for (const name of PACKAGES) {
    try {
      const loaded = await load(name);
      if (name === 'client') await liveQuery(loaded);
      console.log(`ok   ${format} ${name}`);
    } catch (err) {
      failed++;
      console.error(`FAIL ${format} ${name}: ${err?.stack ?? err}`);
    }
  }
}
for (const [what, check] of [
  ['bundled client', bundledClient],
  ['exports of core', () => packageExports('core', NOT_IN_CORE, CORE_VALUES, CORE_TYPES)],
  ['exports of client', () => packageExports('client', NOT_IN_CLIENT, CLIENT_VALUES)],
  ['exports of react', () => packageExports('react', NOT_IN_REACT, REACT_VALUES)],
  ['files of core', coreFiles],
  ['predicates of core', predicateMethods],
  ['methods of the client', clientMethods],
]) {
  try {
    await check();
    console.log(`ok   ${what}`);
  } catch (err) {
    failed++;
    console.error(`FAIL ${what}: ${err?.message ?? err}`);
  }
}
process.exit(failed === 0 ? 0 : 1);
