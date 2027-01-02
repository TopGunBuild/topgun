#!/usr/bin/env node
/* eslint-disable no-console -- a command-line check reports to the console */
/**
 * Loads every published library from its built files, as an ES module and as
 * CommonJS, and runs a live query on a local client in both. The unit tests run
 * on the sources, where ts-jest settles how a CommonJS dependency is imported;
 * in the built ES module that is up to Node or the application's bundler.
 * Then bundles a client the way a browser application does, runs it, and fails
 * if the bundle is over budget or holds zod, which a client never calls, if one
 * small import brings the client along, or if it does not load in a worker.
 * And checks what is published: which names core, client and react export, and
 * that core and client ship no module their entry point does not reach.
 *
 * Needs `pnpm -r build`.
 */
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createContext, runInContext } from 'node:vm';
import { gzipSync } from 'node:zlib';

process.env.LOG_LEVEL ??= 'error';
const require = createRequire(import.meta.url);
const PACKAGES = ['core', 'client', 'adapters', 'react', 'adapter-better-auth', 'schema'];
// The size when this was set (64,672) plus 2.1%. Raise it only for a feature that is worth its bytes.
const BUNDLE_BUDGET_GZIP = 66_000;
// An application that imports one small class of the client pays for that class.
const SMALL_IMPORT_BUDGET_GZIP = 1_000;

const names = (text) => text.trim().split(/\s+/);
// The indexed maps answer some queries wrongly, no server runs an entry processor or a resolver, and
// none answers a full-text predicate. SortedMap serves only the unpublished query engine.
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
  MatchOptions SortedMap
`);
// What the other packages import, the messages of the wire, and the full-text search.
const CORE_VALUES = names(`
  DEFAULT_CIRCUIT_BREAKER_CONFIG DEFAULT_CONNECTION_POOL_CONFIG DEFAULT_PARTITION_ROUTER_CONFIG
  HLC LWWMap ORMap ORMapMerkleTree PARTITION_COUNT PNCounterImpl Predicates bytesToVector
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
// No server answers a hybrid query. A hybrid search is another call, which stays. Cluster mode has
// an entry of its own, so that an application without it does not load it.
const NOT_IN_CLIENT = names(`
  ConflictResolverClient ResolverInfo RegisterResult
  HybridQueryHandle HybridQueryFilter HybridResultItem HybridResultSource
  ClusterClient ConnectionPool PartitionRouter DEFAULT_CLUSTER_CONFIG TopGunClusterConfig
`);
const CLIENT_VALUES = names('RecordSyncStateTracker QueryHandle SearchHandle HybridSearchHandle');
const CLUSTER_TYPES = names('CircuitState ClusterClientConfig NodeHealth RoutingMetrics');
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
  isCluster getConnectedNodes getPartitionMapVersion isRoutingActive getClusterHealth
  refreshPartitionMap getClusterStats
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

/** Bundles this source the way a browser application does. */
async function bundle(contents, options = {}) {
  // The esbuild that built the packages, so the check needs no dependency of its own.
  const esbuild = createRequire(require.resolve('tsup'))('esbuild');
  const { outputFiles, metafile } = await esbuild.build({
    stdin: {
      contents,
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
    ...options,
  });
  const code = Buffer.from(outputFiles[0].contents);
  return { code, gzip: gzipSync(code, { level: 9 }).length, metafile };
}

async function bundledClient() {
  const { code, gzip, metafile } = await bundle(`
    export { TopGunClient } from './client/dist/index.mjs';
    export { IDBAdapter } from './adapters/dist/index.mjs';`);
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
  await liveQuery(await import(`data:text/javascript;base64,${code.toString('base64')}`)).catch(
    (err) => problems.push(`it does not run: ${err?.stack ?? err}`),
  );
  if (problems.length > 0) throw new Error(problems.join('; '));
}

/** A bundler drops unused code file by file, so this holds only while the client ships one per module. */
async function smallImport() {
  const { gzip } = await bundle(`export { BackpressureError } from './client/dist/index.mjs';`);
  console.log(
    `     BackpressureError alone: ${gzip} bytes gzip (budget ${SMALL_IMPORT_BUDGET_GZIP})`,
  );
  if (gzip >= SMALL_IMPORT_BUDGET_GZIP)
    throw new Error('it brings other modules of the client along');
}

/** A worker has neither `window` nor `process`. The line goes the way the client's own lines go. */
async function inAWorker() {
  const { code } = await bundle(`export { TopGunClient, logger } from './client/dist/index.mjs';`, {
    format: 'iife',
    globalName: 'topgun',
  });
  const logged = [];
  const context = createContext({
    console: { warn: (...args) => logged.push(args) },
    setTimeout,
    clearTimeout,
    TextEncoder,
    TextDecoder,
    URL,
    crypto,
  });
  runInContext(`${code}; topgun.logger.warn({ n: 1 }, 'a line');`, context);
  if (runInContext('typeof topgun.TopGunClient', context) !== 'function')
    throw new Error('it has no TopGunClient');
  const lines = JSON.stringify(logged);
  if (lines !== '[["[topgun]","a line",{"n":1}]]')
    throw new Error(`the console got ${lines} for one warning`);
}

const FORMATS = [
  ['esm', (p) => import(new URL(`../packages/${p}/dist/index.mjs`, import.meta.url))],
  ['cjs', async (p) => require(`../packages/${p}/dist/index.js`)],
];
const dist = (name) => fileURLToPath(new URL(`../packages/${name}/dist`, import.meta.url));

/** What the declarations of a package export, read by the compiler: comments and aliases name more. */
function declarations(name, entryPoint = 'index') {
  const ts = require('typescript');
  return [`${entryPoint}.d.ts`, `${entryPoint}.d.mts`].map((entry) => {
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

/** Loaded from the files that `exports` names, as an application would. */
async function clusterEntry() {
  const manifest = new URL('../packages/client/package.json', import.meta.url);
  const entry = JSON.parse(readFileSync(manifest, 'utf8')).exports['./cluster'];
  if (!entry) throw new Error('the package exports no ./cluster');
  const loaded = [
    ['esm', await import(new URL(entry.import, manifest))],
    ['cjs', require(fileURLToPath(new URL(entry.require, manifest)))],
  ];
  const problems = [];
  if (entry.types !== './dist/cluster/index.d.ts') problems.push(`its types are ${entry.types}`);
  const compare = (where, found, wanted) => {
    const [is, should] = [found, wanted].map((list) => [...list].sort().join());
    if (is !== should) problems.push(`${where} exports [${is}], expected [${should}]`);
  };
  for (const [format, module] of loaded) {
    const values = Object.keys(module).filter(
      (name) => name !== 'default' && name !== '__esModule',
    );
    compare(format, values, ['ClusterClient']);
  }
  for (const { entry: file, exported } of declarations('client', 'cluster/index'))
    compare(file, exported.keys(), ['ClusterClient', ...CLUSTER_TYPES]);
  if (problems.length > 0) throw new Error(problems.join('\n     '));
}

/** What an application compiles against is the packed package, under each way TypeScript looks it up. */
async function packedTypes() {
  const ts = require('typescript');
  const root = mkdtempSync(join(tmpdir(), 'topgun-pack-'));
  try {
    const into = join(root, 'node_modules/@topgunbuild/client');
    mkdirSync(into, { recursive: true });
    const from = fileURLToPath(new URL('../packages/client', import.meta.url));
    const packed = execFileSync(
      'npm',
      ['pack', '--json', '--ignore-scripts', '--pack-destination', root],
      { cwd: from, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'] },
    );
    const [{ filename }] = JSON.parse(packed);
    execFileSync('tar', ['-xzf', join(root, filename), '-C', into, '--strip-components=1']);
    const problems = [];
    for (const kind of ['Node10', 'Node16', 'NodeNext', 'Bundler']) {
      for (const name of ['@topgunbuild/client', '@topgunbuild/client/cluster']) {
        const { resolvedModule } = ts.resolveModuleName(
          name,
          join(root, 'app.ts'),
          { moduleResolution: ts.ModuleResolutionKind[kind] },
          ts.sys,
        );
        if (!/\.d\.m?ts$/.test(resolvedModule?.resolvedFileName ?? ''))
          problems.push(`${kind} finds no types for ${name}`);
      }
    }
    if (problems.length > 0) throw new Error(problems.join('\n     '));
  } finally {
    rmSync(root, { recursive: true, force: true });
  }
}

/**
 * The CommonJS file of an entry is built from that entry alone, so its map names every
 * module the entry reaches; the ES module is built file by file.
 */
async function packageFiles(pkg, entries = ['index']) {
  const sources = (map) =>
    JSON.parse(readFileSync(map, 'utf8')).sources.map((source) => resolve(dirname(map), source));
  const reached = new Set(entries.flatMap((entry) => sources(join(dist(pkg), `${entry}.js.map`))));
  const shipped = readdirSync(dist(pkg), { recursive: true })
    .filter((file) => file.endsWith('.mjs.map'))
    .flatMap((file) => sources(join(dist(pkg), file)));
  if (reached.size === 0 || shipped.length === 0) throw new Error('its source maps name no source');
  const extra = [...new Set(shipped)].filter((source) => !reached.has(source));
  if (extra.length > 0)
    throw new Error(`it ships modules that no entry reaches: ${extra.join(', ')}`);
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
  ['one small import', smallImport],
  ['client in a worker', inAWorker],
  ['exports of core', () => packageExports('core', NOT_IN_CORE, CORE_VALUES, CORE_TYPES)],
  ['exports of client', () => packageExports('client', NOT_IN_CLIENT, CLIENT_VALUES)],
  ['exports of react', () => packageExports('react', NOT_IN_REACT, REACT_VALUES)],
  ['files of core', () => packageFiles('core')],
  ['cluster entry of client', clusterEntry],
  ['types of the packed client', packedTypes],
  ['files of client', () => packageFiles('client', ['index', 'cluster/index'])],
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
