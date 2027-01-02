/** What the logger writes at least; `silent` writes nothing. */
export type LogLevel = 'trace' | 'debug' | 'info' | 'warn' | 'error' | 'fatal' | 'silent';

/** One log call: a message, or fields (an error is one) and a message. */
export interface LogFn {
  (message: string): void;
  (fields: object, message?: string): void;
}

export interface Logger {
  /** May be set at any time. A value that is no level counts as `info`. */
  level: LogLevel;
  debug: LogFn;
  info: LogFn;
  warn: LogFn;
  error: LogFn;
}

const LEVELS = ['trace', 'debug', 'info', 'warn', 'error', 'fatal', 'silent'];
const rank = (level: string) => (LEVELS.includes(level) ? LEVELS.indexOf(level) : 2);

const inNode = typeof window === 'undefined' && typeof process !== 'undefined';
/** On `process.stderr`: some copy of this module has guarded it. Jest loads one per test file. */
const GUARDED = Symbol.for('topgun.logger.guarded');

/** What JSON has no form for. The fields of an error are its own, but not enumerable. */
const plain = (_key: string, value: unknown) => {
  if (typeof value === 'bigint') return String(value);
  if (!(value instanceof Error)) return value;
  const own = value as unknown as Record<string, unknown>;
  const fields = Object.getOwnPropertyNames(own).map((name) => [name, own[name]]);
  const { name: type, message, stack } = value; // not own fields of a DOMException
  return { type, message, stack, ...Object.fromEntries(fields) };
};

const at =
  (name: 'debug' | 'info' | 'warn' | 'error'): LogFn =>
  (fields: unknown, message?: string) => {
    if (rank(name) < rank(logger.level)) return;
    if (fields instanceof Error) {
      message ??= fields.message;
      fields = { err: fields };
    } else if (Object(fields) !== fields) {
      message = String(fields);
      fields = undefined;
    }
    const stderr = inNode && process.stderr;
    if (!stderr) {
      console[name]('[topgun]', ...[message, fields].filter((part) => part !== undefined));
      return;
    }
    const line = { level: (rank(name) + 1) * 10, time: Date.now(), msg: message };
    let text;
    try {
      text = JSON.stringify({ ...(fields as object), ...line }, plain);
    } catch {
      text = JSON.stringify(line); // a field that refers to itself
    }
    // When the reader of stderr goes away, each write raises an `error` event, and one that
    // nobody hears ends the process. A listener of the application's own still hears it.
    if (!(GUARDED in stderr)) Object.assign(stderr, { [GUARDED]: true }).on('error', () => {});
    // Every level to stderr: a program that speaks a protocol on stdout, such as an MCP
    // server, must find nothing else there.
    stderr.write(text + '\n');
  };

export const logger: Logger = {
  level: ((typeof process !== 'undefined' && process.env?.LOG_LEVEL) || 'info') as LogLevel,
  debug: at('debug'),
  info: at('info'),
  warn: at('warn'),
  error: at('error'),
};
