import { TopGunClient, Predicates } from '@topgunbuild/client';
import { evaluatePredicate } from '@topgunbuild/core';
import type { BetterAuthOptions } from 'better-auth';
import type {
  AdapterFactoryCustomizeAdapterCreator,
  CustomAdapter,
  DBAdapter,
  Where,
} from 'better-auth/adapters';
import type { LWWMap, PredicateNode } from '@topgunbuild/core';

/**
 * Base interface for all BetterAuth records stored in TopGun.
 * Allows string-indexed properties for flexibility with different model types.
 */
interface AuthRecord {
  id: string;
  [key: string]: unknown;
}

export interface TopGunAdapterOptions {
  client: TopGunClient;
  /**
   * Map model names to TopGun map names.
   * Default: "auth_user", "auth_session", etc.
   */
  modelMap?: Record<string, string>;
  /** Wait for client storage to be ready before accepting requests (default: true) */
  waitForReady?: boolean;
}

/**
 * Options for cursor-based pagination via findManyWithCursor.
 * Cursor pagination always uses sort by id asc for stable page results.
 */
export interface TopGunAdapterCursorOptions {
  /** ID of the last record from the previous page. Results will start after this record. */
  afterCursor?: string;
}

/**
 * Extended adapter type that includes the TopGun-specific findManyWithCursor method.
 * This type exposes the cursor-based pagination extension without modifying BetterAuth's
 * DBAdapter interface contract.
 *
 * The sortBy parameter is intentionally absent from findManyWithCursor — cursor pagination
 * always enforces sort by id asc to guarantee stable pages with string IDs.
 */
export type TopGunDBAdapter = DBAdapter & {
  findManyWithCursor(params: {
    model: string;
    where?: Where[];
    limit?: number;
    cursor?: TopGunAdapterCursorOptions['afterCursor'];
  }): Promise<{ data: Record<string, unknown>[]; nextCursor: string | null }>;
};

const ADAPTER_ID = 'topgun-adapter';

/** What BetterAuth calls since its later 1.6 releases; the types of earlier ones do not have it. */
interface IncrementOne {
  incrementOne(args: {
    model: string;
    where: Where[];
    increment: Record<string, number>;
    set?: Record<string, unknown>;
  }): Promise<never>;
}

/** The fields that say when a session, a code or a token ends. */
const ENDS = /(^e|E)xpiresAt$/;
const LONG_AGO = new Date(0).toISOString();

/** A field as rows are ordered by it: nothing, or something without an order, comes first. */
const sortValue = (value: unknown) =>
  value === undefined || typeof value === 'object' ? null : (value as string | number | boolean);

/** For `mode: 'insensitive'`; what is not a text stays as it is. */
const lower = (value: unknown): unknown =>
  Array.isArray(value) ? value.map(lower) : typeof value === 'string' ? value.toLowerCase() : value;

/** The name under which a row is given the lower-case copy of a field. */
const lowered = (field: string) => `lower ${field}`;

const compare = (a: unknown, b: unknown): number => {
  const [x, y] = [sortValue(a), sortValue(b)];
  if (x === y) return 0;
  if (x === null || y === null) return x === null ? -1 : 1;
  return x < y ? -1 : 1;
};

export const topGunAdapter = (
  adapterOptions: TopGunAdapterOptions,
): ((options: BetterAuthOptions) => TopGunDBAdapter) => {
  return (options: BetterAuthOptions): TopGunDBAdapter => {
    const { client, modelMap = {} } = adapterOptions;

    const getMapName = (model: string) => {
      return modelMap[model] || `auth_${model}`;
    };

    // Ready state tracking for cold start race condition fix
    const shouldWaitForReady = adapterOptions.waitForReady ?? true;
    let opened: Promise<void> | undefined;
    /** Ends as the open of the client's storage does; one promise for all requests. */
    const storageOpened = () => (opened ??= client.start());

    const ensureReady = async (): Promise<void> => {
      if (shouldWaitForReady) await storageOpened();
    };

    /**
     * @param storage For storage and the server, which have no lower-case copies: a clause
     *   without case lets every row through, and `matcher` decides. A clause sent with case
     *   would leave out rows that match.
     */
    const whereToPredicate = (
      where: Where[] | undefined,
      storage = false,
    ): PredicateNode | undefined => {
      if (!where || where.length === 0) return undefined;

      const toPredicate = (w: Where): PredicateNode => {
        // It would find nothing, or by null everything, without a word: a sign-up would then make
        // a second account.
        if (w.field.includes('.')) {
          throw new Error(
            `The better-auth adapter cannot filter by the field "${w.field}": a dot in its name is a step into an object. Rename it in the options of better-auth ("fields" or "fieldName").`,
          );
        }
        const anyCase = w.mode === 'insensitive';
        if (anyCase && storage) return Predicates.and();
        const field = anyCase ? lowered(w.field) : w.field;
        // BetterAuth makes text of a single date, but not of the dates in a list.
        const given = Array.isArray(w.value)
          ? (w.value as unknown[]).map((v) => (v instanceof Date ? v.toISOString() : v))
          : w.value;
        const value = anyCase ? lower(given) : given;
        // A value the caller does not have must not select the rows that lack it too.
        if (value === undefined) return Predicates.or();

        switch (w.operator) {
          case 'eq':
            // A row without the field counts as null too.
            if (value === null) return Predicates.isNull(field);
            return Predicates.equal(field, value);
          case 'ne':
            if (value === null) return Predicates.isNotNull(field);
            return Predicates.notEqual(field, value);
          case 'lt':
            return Predicates.lessThan(field, value);
          case 'lte':
            return Predicates.lessThanOrEqual(field, value);
          case 'gt':
            return Predicates.greaterThan(field, value);
          case 'gte':
            return Predicates.greaterThanOrEqual(field, value);
          case 'contains':
            return Predicates.contains(field, value);
          case 'starts_with':
            return Predicates.startsWith(field, value as string);
          case 'ends_with':
            return Predicates.endsWith(field, value as string);
          case 'in':
            if (Array.isArray(value)) {
              return Predicates.or(...value.map((v) => Predicates.equal(field, v)));
            }
            return Predicates.equal(field, value);
          case 'not_in':
            if (Array.isArray(value)) {
              return Predicates.and(...value.map((v) => Predicates.notEqual(field, v)));
            }
            return Predicates.notEqual(field, value);
          default:
            return Predicates.equal(field, value);
        }
      };

      // As BetterAuth's SQL adapters read it: every AND clause, and one of the OR clauses if any.
      const all = where.filter((w) => w.connector !== 'OR').map(toPredicate);
      const oneOf = where.filter((w) => w.connector === 'OR').map(toPredicate);
      if (oneOf.length > 0) all.push(Predicates.or(...oneOf));
      return all.length === 1 ? all[0] : Predicates.and(...all);
    };

    /** What storage holds, or what the server sent if that came first. */
    const readStored = (mapName: string, predicate?: PredicateNode) =>
      new Promise<(AuthRecord & { _key: string })[]>((resolve, reject) => {
        const handle = client.query<AuthRecord>(mapName, { predicate });
        const unsubscribe = handle.subscribe((rows) => {
          unsubscribe();
          resolve(rows);
        });
        const fail = (error: unknown) => {
          unsubscribe();
          reject(error);
        };
        handle.whenLocalRead().catch(fail);
        // A storage that never opened reads as an empty one: every account would seem absent.
        storageOpened().catch(fail);
      });

    const customAdapter: AdapterFactoryCustomizeAdapterCreator = ({
      schema,
      getDefaultModelName,
      getFieldName,
    }) => {
      const mapOf = (model: string) =>
        client.getMap<string, AuthRecord>(getMapName(getDefaultModelName(model)));

      const dateFields = (model: string) =>
        Object.entries(schema[getDefaultModelName(model)].fields)
          .filter(([, field]) => field.type === 'date')
          .map(([name, field]) => ({ name, key: field.fieldName || name, field }));

      /**
       * A copy of a row with its dates as this version stores them, as text. Earlier versions left
       * a Date, or the `{}` that a Date became on the wire. No comparison with `{}`, with an
       * unreadable text or with nothing is ever true, so an end that holds one would never come:
       * it counts as passed. An end the schema does not require may be absent, which means none.
       */
      const withDates = (model: string, stored: AuthRecord): AuthRecord => {
        const row = { ...stored };
        for (const { name, key, field } of dateFields(model)) {
          const value = row[key];
          const readable =
            (typeof value === 'string' || value instanceof Date) &&
            !Number.isNaN(new Date(value).getTime());
          if (readable) {
            if (value instanceof Date) row[key] = value.toISOString();
          } else if (ENDS.test(name) && (field.required || (value ?? null) !== null)) {
            row[key] = LONG_AGO;
          }
        }
        return row;
      };

      /**
       * Tells whether a stored row matches; it is copied only for a question about its dates or
       * without case.
       */
      const matcher = (model: string, where: Where[] | undefined) => {
        const predicate = whereToPredicate(where);
        if (!predicate) return () => true;
        const dates = new Set(dateFields(model).map(({ key }) => key));
        const hasDates = where?.some((w) => dates.has(w.field));
        const anyCase = where?.filter((w) => w.mode === 'insensitive').map((w) => w.field) ?? [];
        return (stored: AuthRecord) => {
          const row = hasDates ? withDates(model, stored) : stored;
          if (anyCase.length === 0) return evaluatePredicate(predicate, row);
          const copies = anyCase.map((field) => [lowered(field), lower(row[field])]);
          return evaluatePredicate(predicate, { ...row, ...Object.fromEntries(copies) });
        };
      };

      /**
       * The rows that match, as stored. Memory goes before storage, which is behind it while a
       * write is under way and stays behind when a write fails; storage gives the rows that memory
       * has not loaded yet. So nothing is cut or ordered before both are together, and a read costs
       * one pass over the map in memory and one over the storage.
       */
      const read = async (
        model: string,
        where?: Where[],
        sortBy?: { field: string; direction: 'asc' | 'desc' },
      ): Promise<AuthRecord[]> => {
        const map = mapOf(model);
        const stored = await readStored(
          getMapName(getDefaultModelName(model)),
          whereToPredicate(where, true),
        );

        const rows: AuthRecord[] = [];
        for (const { _key, ...row } of stored) {
          if (!map.getRecord(_key)) rows.push(row as AuthRecord);
        }
        for (const [, row] of map.entries()) rows.push(row);

        const found = rows.filter(matcher(model, where));
        if (sortBy) {
          const field = getFieldName({ model, field: sortBy.field });
          const sign = sortBy.direction === 'desc' ? -1 : 1;
          return found
            .map((row) => ({ row, by: withDates(model, row)[field] }))
            .sort((a, b) => sign * compare(a.by, b.by))
            .map(({ row }) => row);
        }
        return found;
      };

      /**
       * Reads the matching rows and hands them to `write` one by one, each as memory holds it now
       * and only while it still matches. No other request comes between that check and the write,
       * so of two requests in this process one uses up a code, and neither undoes the other's
       * fields or brings back a row the other removed.
       */
      const change = async <R>(
        model: string,
        where: Where[] | undefined,
        write: (map: LWWMap<string, AuthRecord>, row: AuthRecord) => R,
        atMost = Infinity,
      ): Promise<R[]> => {
        const rows = await read(model, where);
        const map = mapOf(model);
        const matches = matcher(model, where);
        const written: R[] = [];
        for (const { id, ...stored } of rows) {
          if (written.length >= atMost) break;
          const row = map.getRecord(id) ? map.get(id) : { ...stored, id };
          if (!row || !matches(row)) continue;
          written.push(write(map, row));
        }
        return written;
      };

      const updateWith =
        (model: string, changes: (row: AuthRecord) => object) =>
        (map: LWWMap<string, AuthRecord>, row: AuthRecord) => {
          const updated = { ...withDates(model, row), ...changes(row), id: row.id };
          map.set(row.id, updated);
          return withDates(model, updated);
        };
      const removeFrom = (model: string) => (map: LWWMap<string, AuthRecord>, row: AuthRecord) => {
        map.remove(row.id);
        return withDates(model, row);
      };

      // `as never`: BetterAuth lets the caller name the row type, which nothing here can check.
      const adapter: CustomAdapter & IncrementOne = {
        async create({ model, data }) {
          // BetterAuth gives no id when the app turned its generator off.
          const id = (data.id as string | undefined) ?? crypto.randomUUID();
          const row = { ...data, id };
          // Writes to memory at once; storage and the server follow.
          mapOf(model).set(id, row);
          return row as never;
        },
        async findOne({ model, where }) {
          const [row] = await read(model, where);
          return (row ? withDates(model, row) : null) as never;
        },
        async findMany({ model, where, limit, sortBy, offset = 0 }) {
          const rows = await read(model, where, sortBy);
          return rows
            .slice(offset, limit && offset + limit)
            .map((row) => withDates(model, row)) as never;
        },
        async update({ model, where, update }) {
          const rows = await change(
            model,
            where,
            updateWith(model, () => update as object),
          );
          return (rows[0] ?? null) as never;
        },
        async updateMany({ model, where, update }) {
          return (
            await change(
              model,
              where,
              updateWith(model, () => update),
            )
          ).length;
        },
        async delete({ model, where }) {
          await change(model, where, removeFrom(model));
        },
        async deleteMany({ model, where }) {
          return (await change(model, where, removeFrom(model))).length;
        },
        async consumeOne({ model, where }) {
          return ((await change(model, where, removeFrom(model), 1))[0] ?? null) as never;
        },
        async incrementOne({ model, where, increment, set }) {
          const counted = (row: AuthRecord) => ({
            ...set,
            ...Object.fromEntries(
              Object.entries(increment).map(([key, by]) => [key, Number(row[key] ?? 0) + by]),
            ),
          });
          return ((await change(model, where, updateWith(model, counted), 1))[0] ?? null) as never;
        },
        async count({ model, where }) {
          return (await read(model, where)).length;
        },
      };
      return adapter;
    };

    let inner: Promise<DBAdapter> | undefined;

    /**
     * BetterAuth's own adapter factory around the reads and writes above. It knows the schema, the
     * plugins' tables included: joins, defaults, ids, renamed fields and dates are its work.
     *
     * Loaded at the first request because better-auth ships ES modules only: a static import would
     * stop the CommonJS build of this package from loading on Node versions that cannot require
     * them.
     */
    const ready = async (): Promise<DBAdapter> => {
      await ensureReady();
      inner ??= import('better-auth/adapters').then(({ createAdapterFactory }) =>
        createAdapterFactory({
          config: {
            adapterId: ADAPTER_ID,
            adapterName: 'TopGun Adapter',
            supportsJSON: true,
            supportsArrays: true,
            // A Date does not survive the wire; its ISO text does, and sorts by time.
            supportsDates: false,
            // Devices that write offline cannot share a counter.
            supportsNumericIds: false,
          },
          adapter: customAdapter,
          // Joins as separate queries, made by the factory: this adapter has no join of its own.
        })({ ...options, experimental: { ...options.experimental, joins: false } }),
      );
      return inner;
    };

    const outer: TopGunDBAdapter & IncrementOne = {
      id: ADAPTER_ID,
      create: async (args) => (await ready()).create(args),
      findOne: async (args) => (await ready()).findOne(args),
      findMany: async (args) => (await ready()).findMany(args),
      count: async (args) => (await ready()).count(args),
      update: async (args) => (await ready()).update(args),
      updateMany: async (args) => (await ready()).updateMany(args),
      delete: async (args) => (await ready()).delete(args),
      deleteMany: async (args) => (await ready()).deleteMany(args),
      consumeOne: async (args) => (await ready()).consumeOne(args),
      incrementOne: async (args) =>
        ((await ready()) as DBAdapter & IncrementOne).incrementOne(args),

      /**
       * WARNING: Not atomic. TopGun uses CRDTs (conflict-free replicated data types)
       * which do not support traditional ACID transactions. This method executes
       * the callback sequentially — if an operation fails mid-callback, earlier
       * operations are NOT rolled back.
       *
       * Why this is acceptable for BetterAuth:
       * - BetterAuth uses transactions for user+account creation during signup
       * - CRDT LWW semantics ensure eventual consistency even on partial failure
       * - Worst case: orphaned account record (no user), which is harmless
       *
       * For deployments requiring strict atomicity, use a traditional SQL adapter.
       */
      transaction: async (callback) => (await ready()).transaction(callback),

      /**
       * Cursor-based pagination for TopGun callers who need efficient large-result iteration.
       *
       * Sort order is always id asc — this is not configurable. Cursor pagination requires
       * a stable, deterministic sort to guarantee non-overlapping pages.
       *
       * Callers who need a different sort order should use the standard findMany with offset.
       *
       * This method is NOT part of BetterAuth's DBAdapter interface. It is a TopGun extension
       * accessible to callers who use topGunAdapter directly and type the result as TopGunDBAdapter.
       */
      async findManyWithCursor({ model, where = [], limit, cursor }) {
        const data = await (
          await ready()
        ).findMany<Record<string, unknown>>({
          model,
          where: cursor ? [...where, { field: 'id', operator: 'gt', value: cursor }] : where,
          sortBy: { field: 'id', direction: 'asc' },
          // Without a limit BetterAuth's default would cut the result without a sign.
          limit: limit ?? Infinity,
        });
        // A short page is the last one; without a page size there is no next page.
        const last = limit !== undefined && data.length === limit ? data.at(-1) : undefined;
        return { data, nextCursor: last ? String(last.id) : null };
      },
    };
    return outer;
  };
};
