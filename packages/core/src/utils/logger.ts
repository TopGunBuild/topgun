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

// Cloudflare Workers have a `process` and a stderr too, but that stderr prints nothing.
const inNode =
  typeof window === 'undefined' &&
  typeof process !== 'undefined' &&
  process.release?.name === 'node';
/** On `process.stderr`: some copy of this module has guarded it. Jest loads one per test file. */
const GUARDED = Symbol.for('topgun.logger.guarded');

/** What JSON has no form for. What an error hides stays hidden, except what every error has. */
const plain = (_key: string, value: unknown) => {
  if (typeof value === 'bigint') return String(value);
  if (!(value instanceof Error)) return value;
  const { name: type, message, stack, cause, errors } = value as Error & Record<string, unknown>;
  return { type, message, stack, cause, errors, ...(value as object) };
};

const at =
  (name: 'debug' | 'info' | 'warn' | 'error'): LogFn =>
  (fields: unknown, message?: string) => {
    if (rank(name) < rank(logger.level)) return;
    // A field may refer to itself, or throw when it is read: each attempt asks for less.
    for (const part of [
      () => {
        if (fields instanceof Error) {
          const err = fields;
          fields = { err };
          message ??= err.message;
        } else if (Object(fields) !== fields) {
          message = String(fields);
          fields = undefined;
        }
        const { msg } = (fields ?? {}) as { msg?: unknown };
        if (msg !== undefined) message ??= String(msg);
        return fields as object | undefined;
      },
      () =>
        Object.fromEntries(
          Object.entries(fields as Record<string, { stack?: unknown }>).map(([key, value]) => [
            key,
            value?.stack,
          ]),
        ),
      () => undefined,
    ]) {
      try {
        const shown = part();
        const stderr = inNode && process.stderr;
        if (!stderr) {
          console[name]('[topgun]', ...[message, shown].filter((each) => each !== undefined));
          return;
        }
        const line = { ...shown, level: (rank(name) + 1) * 10, time: Date.now(), msg: message };
        const text = JSON.stringify(line, plain);
        // When the reader of stderr goes away, each write raises an `error` event, and one that
        // nobody hears ends the process. A listener of the application's own still hears it.
        if (!(GUARDED in stderr)) {
          stderr.on?.('error', () => {});
          Object.assign(stderr, { [GUARDED]: true });
        }
        // Every level to stderr: a program that speaks a protocol on stdout, such as an MCP
        // server, must find nothing else there.
        stderr.write(text + '\n');
        return;
      } catch {
        // the next attempt, or nothing: a log line never ends what the application does
      }
    }
  };

export const logger: Logger = {
  level: ((typeof process !== 'undefined' && process.env?.LOG_LEVEL) || 'info') as LogLevel,
  debug: at('debug'),
  info: at('info'),
  warn: at('warn'),
  error: at('error'),
};
