/**
 * The logger of core and client: what it writes, where, and what happens when nobody reads it.
 *
 * The first part reads the lines that go to `process.stderr`. What only a process of its own can
 * show (stdout, a closed stderr, a real `DOMException`) runs in a child, from the sources.
 */
import { spawn } from 'child_process';
import * as path from 'path';
import type { Logger, LogLevel } from '../utils/logger';

const LEVELS: LogLevel[] = ['trace', 'debug', 'info', 'warn', 'error', 'fatal', 'silent'];
const CALLS = ['debug', 'info', 'warn', 'error'] as const;

/** The logger as an application loads it: with this `LOG_LEVEL`, and a `window` if it is a browser. */
function load(level?: string, window?: object): Logger {
  const before = process.env.LOG_LEVEL;
  const global = globalThis as { window?: object };
  let logger!: Logger;
  if (level === undefined) delete process.env.LOG_LEVEL;
  else process.env.LOG_LEVEL = level;
  if (window) global.window = window;
  try {
    jest.isolateModules(() => {
      logger = jest.requireActual<{ logger: Logger }>('../utils/logger').logger;
    });
  } finally {
    delete global.window;
    if (before === undefined) delete process.env.LOG_LEVEL;
    else process.env.LOG_LEVEL = before;
  }
  return logger;
}

describe('logger', () => {
  let write: jest.SpyInstance;
  // eslint-disable-next-line @typescript-eslint/no-explicit-any -- parsed lines are inspected field by field
  const lines = (): any[] => write.mock.calls.map(([text]) => JSON.parse(text as string));

  beforeEach(() => {
    write = jest.spyOn(process.stderr, 'write').mockReturnValue(true);
  });
  afterEach(() => jest.restoreAllMocks());

  const callAll = (logger: Logger) => {
    write.mockClear();
    for (const name of CALLS) logger[name](name);
    return lines().map((line) => line.msg);
  };

  const LETS_THROUGH: [LogLevel, string[]][] = [
    ['trace', ['debug', 'info', 'warn', 'error']],
    ['debug', ['debug', 'info', 'warn', 'error']],
    ['info', ['info', 'warn', 'error']],
    ['warn', ['warn', 'error']],
    ['error', ['error']],
    ['fatal', []],
    ['silent', []],
  ];

  test.each(LETS_THROUGH)('LOG_LEVEL=%s lets through what it should', (level, expected) => {
    expect(callAll(load(level))).toEqual(expected);
  });

  test('the level can be changed at run time', () => {
    const logger = load();
    expect(logger.level).toBe('info');
    for (const [level, expected] of LETS_THROUGH) {
      logger.level = level;
      expect(callAll(logger)).toEqual(expected);
    }
    expect(LETS_THROUGH.map(([level]) => level)).toEqual(LEVELS);
  });

  test('an unknown level counts as info, from LOG_LEVEL and at run time', () => {
    const logger = load('nonsense');
    expect(callAll(logger)).toEqual(['info', 'warn', 'error']);
    logger.level = 'debug';
    logger.level = 'verbose' as LogLevel;
    expect(callAll(logger)).toEqual(['info', 'warn', 'error']);
  });

  test('a line holds the fields, the level as a number, the time and the message', () => {
    const logger = load('debug');
    const before = Date.now();
    logger.warn({ mapName: 'notes', n: 1 }, 'with fields');
    for (const name of CALLS) logger[name]('message only');
    const [first, ...rest] = lines();
    expect(first).toEqual({
      mapName: 'notes',
      n: 1,
      level: 40,
      time: expect.any(Number),
      msg: 'with fields',
    });
    expect(first.time).toBeGreaterThanOrEqual(before);
    expect(rest).toEqual(
      [20, 30, 40, 50].map((level) => ({ level, time: expect.any(Number), msg: 'message only' })),
    );
    expect(write.mock.calls.every(([text]) => (text as string).endsWith('}\n'))).toBe(true);
  });

  test('an error as the first argument is kept, and gives the message if there is none', () => {
    const logger = load();
    const error = new TypeError('the reason');
    logger.error(error);
    logger.error(error, 'the text');
    const err = { type: 'TypeError', message: 'the reason', stack: error.stack };
    expect(lines()).toMatchObject([
      { level: 50, msg: 'the reason', err },
      { level: 50, msg: 'the text', err },
    ]);
  });

  test('an error under any key keeps its fields, its cause and its errors', () => {
    const cause = Object.assign(new Error('refused'), { code: 'ECONNREFUSED' });
    const failure = Object.assign(new Error('failed'), { code: 'E_FAILED' });
    // As the constructor does it with the option of ES2022: not enumerable.
    for (const [name, value] of Object.entries({ cause, errors: [new RangeError('first')] }))
      Object.defineProperty(failure, name, { value, enumerable: false });
    load().warn({ failure, deep: { failure } }, 'text');
    const expected = {
      type: 'Error',
      message: 'failed',
      stack: failure.stack,
      code: 'E_FAILED',
      cause: { type: 'Error', message: 'refused', stack: cause.stack, code: 'ECONNREFUSED' },
      errors: [{ type: 'RangeError', message: 'first', stack: expect.any(String) }],
    };
    expect(lines()).toMatchObject([
      { msg: 'text', failure: expected, deep: { failure: expected } },
    ]);
  });

  test('a field named level, time or msg does not replace the one of the line', () => {
    load().warn({ level: 'HIGH', time: 'noon', msg: 'x', other: 1 }, 'the message');
    expect(lines()).toEqual([
      { other: 1, level: 40, time: expect.any(Number), msg: 'the message' },
    ]);
  });

  test('the text of a field named msg is used when no message is given', () => {
    const logger = load();
    logger.warn({ msg: 'the text', a: 1 });
    logger.error({ msg: 'the text', err: new Error('the reason') });
    expect(lines()).toMatchObject([
      { a: 1, level: 40, msg: 'the text' },
      { level: 50, msg: 'the text', err: { message: 'the reason' } },
    ]);
  });

  test('of an error, a field that is not enumerable stays hidden', () => {
    const error = Object.assign(new Error('failed'), { code: 'E_FAILED' });
    Object.defineProperty(error, 'token', { value: 'hidden', enumerable: false });
    load().error(error);
    expect(lines()[0].err).toEqual({
      type: 'Error',
      message: 'failed',
      stack: error.stack,
      code: 'E_FAILED',
    });
  });

  test('an error that refers to itself keeps its stack and the message, under any key', () => {
    const logger = load();
    const error: Error & { request?: unknown } = new Error('the reason');
    error.request = { error };
    logger.error({ mapName: 'notes', err: error }, 'the text');
    logger.error({ reason: error, other: null }, 'the text');
    logger.error(error);
    const line = { level: 50, time: expect.any(Number) };
    expect(lines()).toEqual([
      { ...line, msg: 'the text', err: error.stack },
      { ...line, msg: 'the text', reason: error.stack },
      { ...line, msg: 'the reason', err: error.stack },
    ]);
  });

  describe('a call does not throw', () => {
    const throws = () => {
      throw new Error('thrown while it was read');
    };
    const revoked = () => {
      const { proxy, revoke } = Proxy.revocable({}, {});
      revoke();
      return proxy;
    };

    test.each<[string, () => object]>([
      [
        'a field whose getter throws',
        () => Object.defineProperty({}, 'a', { get: throws, enumerable: true }),
      ],
      ['a msg whose getter throws', () => Object.defineProperty({}, 'msg', { get: throws })],
      ['a revoked proxy', revoked],
      ['a field that is a revoked proxy', () => ({ a: revoked() })],
      ['a field whose toJSON throws', () => ({ a: { toJSON: throws } })],
      [
        'an error whose stack throws',
        () => Object.defineProperty(new Error(), 'stack', { get: throws }),
      ],
    ])('and keeps the message: %s', (_what, fields) => {
      const logger = load();
      expect(() => logger.warn(fields(), 'the text')).not.toThrow();
      expect(lines()).toEqual([{ level: 40, time: expect.any(Number), msg: 'the text' }]);
    });

    test('and keeps the stack: an error whose message throws', () => {
      const error = new Error('the reason');
      const { stack } = error; // V8 reads the message when the stack is first asked for
      Object.defineProperty(error, 'message', { get: throws });
      const logger = load();
      expect(() => logger.error(error)).not.toThrow();
      expect(lines()).toEqual([{ level: 50, time: expect.any(Number), err: stack }]);
    });

    describe('whatever stands for stderr', () => {
      const real = Object.getOwnPropertyDescriptor(process, 'stderr')!;
      const stderr = (descriptor: PropertyDescriptor) =>
        Object.defineProperty(process, 'stderr', { ...descriptor, configurable: true });
      afterEach(() => void Object.defineProperty(process, 'stderr', real));

      test('a stream without listeners still gets every line', () => {
        const written = jest.fn();
        stderr({ value: { write: written } });
        const logger = load();
        logger.warn('first');
        logger.warn('second');
        expect(written.mock.calls.map(([text]) => JSON.parse(text).msg)).toEqual([
          'first',
          'second',
        ]);
      });

      test('a stream that takes the listener only later is guarded then', () => {
        const on = jest.fn().mockImplementationOnce(throws).mockImplementationOnce(throws);
        on.mockImplementationOnce(throws);
        const stream = { on, write: jest.fn() };
        stderr({ value: stream });
        const logger = load();
        logger.warn('first');
        expect(stream.write).not.toHaveBeenCalled();
        logger.warn('second');
        expect(on).toHaveBeenCalledTimes(4);
        expect(stream.write).toHaveBeenCalledTimes(1);
      });

      test.each<[string, PropertyDescriptor]>([
        ['a getter that throws', { get: throws }],
        ['a stream whose write throws', { value: { on: () => {}, write: throws } }],
      ])('%s', (_what, descriptor) => {
        stderr(descriptor);
        const logger = load();
        expect(() => logger.error(new Error('the reason'), 'the text')).not.toThrow();
      });
    });
  });

  test('a BigInt is written as text, and a cycle still writes the message', () => {
    const logger = load();
    const cycle: Record<string, unknown> = { n: 1 };
    cycle.self = cycle;
    logger.info({ big: 12345678901234567890n }, 'big');
    logger.info(cycle, 'cycle');
    expect(lines()).toMatchObject([
      { big: '12345678901234567890', msg: 'big' },
      { level: 30, time: expect.any(Number), msg: 'cycle' },
    ]);
  });

  test('a process that is not Node has its lines on the console, stderr or not', () => {
    const release = Object.getOwnPropertyDescriptor(process, 'release')!;
    const warn = jest.spyOn(console, 'warn').mockImplementation(() => undefined);
    Object.defineProperty(process, 'release', { value: { name: 'workerd' }, configurable: true });
    try {
      load().warn({ n: 1 }, 'the message');
    } finally {
      Object.defineProperty(process, 'release', release);
    }
    expect(warn.mock.calls).toEqual([['[topgun]', 'the message', { n: 1 }]]);
    expect(write).not.toHaveBeenCalled();
  });

  test('several copies of the logger listen once to the errors of stderr', () => {
    load().warn('first copy');
    const listeners = process.stderr.listenerCount('error');
    expect(listeners).toBeGreaterThan(0);
    load().warn('second copy');
    expect(process.stderr.listenerCount('error')).toBe(listeners);
  });

  test('where there is a window, a line goes to the console as it is at the call', () => {
    const logger = load('debug', {});
    const fields = { mapName: 'notes' };
    const error = new Error('the reason');
    const calls: unknown[][] = [];
    for (const name of CALLS)
      jest.spyOn(console, name).mockImplementation((...args) => void calls.push([name, ...args]));
    logger.debug('message only');
    logger.info(fields, 'with fields');
    logger.warn(fields);
    logger.error(error);
    expect(calls).toEqual([
      ['debug', '[topgun]', 'message only'],
      ['info', '[topgun]', 'with fields', fields],
      ['warn', '[topgun]', fields],
      ['error', '[topgun]', 'the reason', { err: error }],
    ]);
    expect(write).not.toHaveBeenCalled();
  });
});

describe('logger in a process of its own', () => {
  const PACKAGE_ROOT = path.resolve(__dirname, '..', '..');
  const ENTRY = path.join(PACKAGE_ROOT, 'src', 'index.ts');
  // `done` reports through a pipe of its own, so that stdout and stderr hold only what was logged.
  const BOOTSTRAP = `
require('ts-node').register({
  transpileOnly: true,
  skipProject: true,
  compilerOptions: { module: 'commonjs', target: 'es2020', esModuleInterop: true },
});
const { logger, HLC } = require(${JSON.stringify(ENTRY)});
let uncaught = null;
process.on('uncaughtExceptionMonitor', (err) => { uncaught = err.code || err.message; });
const done = (tried) => require('fs').writeSync(3, JSON.stringify({ tried, uncaught }));
`;
  const TWENTY_LINES = `
let tried = 0;
process.on('exit', () => done(tried));
const timer = setInterval(() => {
  logger.warn({ tried }, 'tick');
  if (++tried >= 20) clearInterval(timer);
}, 50);
`;

  interface Outcome {
    code: number | null;
    stdout: string;
    stderr: string;
    report: string;
  }

  function run(script: string, reader: 'reads' | 'leaves' | 'never there'): Promise<Outcome> {
    return new Promise((resolve, reject) => {
      const env = { ...process.env };
      delete env.LOG_LEVEL;
      const node = [process.execPath, '-e', BOOTSTRAP + script];
      const [command, ...args] =
        reader === 'never there' ? ['/bin/sh', '-c', 'exec "$@" 2>&-', 'sh', ...node] : node;
      const child = spawn(command, args, {
        cwd: PACKAGE_ROOT,
        env,
        stdio: ['ignore', 'pipe', 'pipe', 'pipe'],
      });
      const limit = setTimeout(() => child.kill('SIGKILL'), 60_000);
      const out = { stdout: '', stderr: '', report: '' };
      child.stdout!.on('data', (data) => (out.stdout += data));
      child.stdio[3]!.on('data', (data) => (out.report += data));
      child.stderr!.on('data', (data) => {
        out.stderr += data;
        if (reader === 'leaves') child.stderr!.destroy();
      });
      child.on('error', reject);
      child.on('close', (code) => {
        clearTimeout(limit);
        resolve({ code, ...out });
      });
    });
  }

  test('every level, and the clock-drift warning of HLC, go to stderr and none to stdout', async () => {
    const { code, stdout, stderr } = await run(
      `
logger.level = 'debug';
new HLC('a').update({ millis: Date.now() + 10 * 60 * 1000, counter: 0, nodeId: 'b' });
for (const level of ['debug', 'info', 'warn', 'error']) logger[level]('at ' + level);
logger.error(new DOMException('disk full', 'QuotaExceededError'));
done(0);
`,
      'reads',
    );
    expect({ code, stdout }).toEqual({ code: 0, stdout: '' });
    const lines = stderr
      .trim()
      .split('\n')
      .map((line) => JSON.parse(line));
    expect(lines.map((line) => line.msg)).toEqual([
      expect.stringMatching(/drift/i),
      'at debug',
      'at info',
      'at warn',
      'at error',
      'disk full',
    ]);
    // Its message is not a field of its own, nor is its name.
    expect(lines[5].err).toMatchObject({
      type: 'QuotaExceededError',
      message: 'disk full',
      stack: expect.stringContaining('disk full'),
    });
  }, 90_000);

  test.each([
    ['closes it after the first line', 'leaves'],
    ['was never there', 'never there'],
  ] as const)(
    'a reader of stderr that %s does not end the process',
    async (_what, reader) => {
      const { code, stdout, stderr, report } = await run(TWENTY_LINES, reader);
      expect({ code, stdout, report }).toEqual({
        code: 0,
        stdout: '',
        report: JSON.stringify({ tried: 20, uncaught: null }),
      });
      expect(stderr.split('\n').length - 1).toBeLessThan(20);
    },
    90_000,
  );
});
