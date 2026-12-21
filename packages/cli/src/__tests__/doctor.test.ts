import { execFileSync, execSync } from 'child_process';
import fs from 'fs';
import path from 'path';
import { runCli, withTempDir } from './test-utils';

const CLI_PATH = path.join(__dirname, '../../dist/topgun.js');
// Run from the repo root so doctor finds the server binary + .env
const CLI_CWD = path.join(__dirname, '../../../..');

describe('topgun doctor', () => {
  // `doctor` intentionally exits non-zero when an optional dependency is absent
  // (e.g. the Rust toolchain, which the Node CI runner does not install), so the
  // raw execSync would throw before any assertion. runCli captures stdout/stderr
  // regardless of exit code; the environment-check report still prints in full.
  it('should run doctor command', () => {
    const { stdout, stderr } = runCli(['doctor'], CLI_CWD);
    const out = stdout + stderr;

    expect(out).toContain('TopGun Environment Check');
    expect(out).toContain('Node.js');
    expect(out).toContain('pnpm');
  });

  it('should detect Node.js version', () => {
    const { stdout, stderr } = runCli(['doctor'], CLI_CWD);
    const out = stdout + stderr;

    expect(out).toMatch(/Node\.js.*v\d+/);
    expect(out).toContain('✓');
  });

  it('should check for dependencies', () => {
    const { stdout, stderr } = runCli(['doctor'], CLI_CWD);
    const out = stdout + stderr;

    expect(out).toContain('Dependencies');
  });
});

describe('topgun doctor PORT handling', () => {
  // doctor loads .env from the current directory, which may belong to a checkout
  // the user does not control, and uses PORT in a shell command.
  function runDoctorIn(cwd: string): string {
    const env = { ...process.env };
    delete env.PORT;
    try {
      return execFileSync('node', [CLI_PATH, 'doctor'], {
        cwd,
        env,
        encoding: 'utf8',
        stdio: ['pipe', 'pipe', 'pipe'],
      });
    } catch (error: unknown) {
      const err = error as { stdout?: string; stderr?: string };
      return (err.stdout ?? '') + (err.stderr ?? '');
    }
  }

  it('does not run shell syntax smuggled in through PORT', () => {
    withTempDir({}, (dir) => {
      const marker = path.join(dir, 'injected');
      fs.writeFileSync(path.join(dir, '.env'), `PORT=1; touch ${marker}\n`);

      const out = runDoctorIn(dir);

      expect(fs.existsSync(marker)).toBe(false);
      expect(out).toContain('Invalid PORT value');
    });
  });

  it('rejects a port outside 1..65535', () => {
    withTempDir({ '.env': 'PORT=70000\n' }, (dir) => {
      expect(runDoctorIn(dir)).toContain('Invalid PORT value');
    });
  });

  it('checks a valid PORT from .env', () => {
    withTempDir({ '.env': 'PORT=45123\n' }, (dir) => {
      const out = runDoctorIn(dir);
      expect(out).toMatch(/Port: 45123 (available|in use)/);
      expect(out).not.toContain('Invalid PORT value');
    });
  });
});

describe('topgun --version', () => {
  it('should display version from @topgunbuild/cli package.json', () => {
    const output = execSync(`node ${CLI_PATH} --version`, {
      encoding: 'utf8',
      cwd: CLI_CWD,
    });

    expect(output.trim()).toMatch(/^\d+\.\d+\.\d+$/);
  });
});

describe('topgun --help', () => {
  it('should display help with all 15 commands', () => {
    const output = execSync(`node ${CLI_PATH} --help`, {
      encoding: 'utf8',
      cwd: CLI_CWD,
    });

    expect(output).toContain('TopGun CLI');
    expect(output).toContain('doctor');
    expect(output).toContain('setup');
    expect(output).toContain('dev');
    expect(output).toContain('test');
    expect(output).toContain('config');
    expect(output).toContain('cluster:start');
    expect(output).toContain('cluster:stop');
    expect(output).toContain('cluster:status');
    expect(output).toContain('docker:start');
    expect(output).toContain('docker:stop');
    expect(output).toContain('docker:status');
    expect(output).toContain('docker:logs');
    expect(output).toContain('debug:crdt');
    expect(output).toContain('search:explain');
    expect(output).toContain('codegen');
  });
});
