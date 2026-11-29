// Verifies the strict MSW factory still fails a test that makes an unmocked
// HTTP request. Runs a throwaway test that must FAIL; exits 0 only if it fails
// with the factory's message. Keeps the committed suite green.
import { execFileSync } from 'node:child_process';
import { mkdtempSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';

const dir = mkdtempSync(path.join(tmpdir(), 'strict-'));
const probe = path.join(process.cwd(), 'src/test/__strict_probe.test.ts');
writeFileSync(
  probe,
  `import { it } from 'vitest';
import { createStrictServer } from './strictServer';
createStrictServer();
it('probe', async () => { await fetch('http://unmocked.invalid/x').catch(() => undefined); });
`,
);
let out = '';
try {
  out = execFileSync('npx', ['vitest', 'run', probe], { encoding: 'utf8', stdio: 'pipe' });
  console.error('FAIL: probe passed; unmocked request was not caught');
  process.exitCode = 1;
} catch (e) {
  out = String(e.stdout ?? '') + String(e.stderr ?? '');
  if (out.includes('unmocked HTTP request')) {
    console.log('ok: strict server fails an unmocked request');
  } else {
    console.error('FAIL: probe failed for an unexpected reason');
    process.exitCode = 1;
  }
} finally {
  rmSync(probe, { force: true });
  rmSync(dir, { recursive: true, force: true });
}
