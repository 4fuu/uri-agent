import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { existsSync, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';

const FIXTURE_COMMIT = '892141395d7f7d5f4ef78ac991588dcd551916de';
const tsDir = resolve(fileURLToPath(new URL('..', import.meta.url)));
const repoRoot = resolve(tsDir, '..', '..');
const adapterPath = join(tsDir, 'test', 'adapter', 'agent-adapter.mjs');

function resolveFixtureDir(t) {
  const envDir = process.env.UAT_AGENT_FIXTURE_DIR;
  if (envDir && existsSync(join(envDir, 'run_fixture.py'))) return envDir;

  const checkoutDir = resolve(tsDir, '../tests/agent');
  if (existsSync(join(checkoutDir, 'run_fixture.py'))) return checkoutDir;

  const tmp = mkdtempSync(join(tmpdir(), 'uat-node-fixture-'));
  const archive = spawnSync('git', ['archive', FIXTURE_COMMIT, 'sdk/tests/agent'], {
    cwd: repoRoot,
    maxBuffer: 32 * 1024 * 1024,
  });
  if (archive.status !== 0) {
    rmSync(tmp, { recursive: true, force: true });
    t.skip(`fixture commit ${FIXTURE_COMMIT} not available locally and sdk/tests/agent absent; set UAT_AGENT_FIXTURE_DIR`);
    return null;
  }
  execFileSync('tar', ['-x', '-C', tmp], { input: archive.stdout });
  t.after(() => rmSync(tmp, { recursive: true, force: true }));
  return join(tmp, 'sdk/tests/agent');
}

function runFixture(fixtureDir, search) {
  const proc = spawnSync('python3', [
    '-B', join(fixtureDir, 'run_fixture.py'),
    '--adapter', `${JSON.stringify(process.execPath)} ${JSON.stringify(adapterPath)}`,
    '--scenario', 'all',
    '--search', search,
    '--json',
  ], {
    cwd: tsDir,
    encoding: 'utf8',
    timeout: 180000,
  });
  assert.equal(proc.status, 0, `fixture (${search}) exited ${proc.status}:\n${proc.stderr}\n${proc.stdout}`);
  const report = JSON.parse(proc.stdout);
  assert.equal(report.ok, true, JSON.stringify(report));
  return report.runs;
}

test('shared RunSpec fixture: --search bash verifies real fix and write refusal on streaming agent v3', { timeout: 120000 }, t => {
  const fixtureDir = resolveFixtureDir(t);
  if (!fixtureDir) return;
  const runs = runFixture(fixtureDir, 'bash');
  assert.equal(runs.length, 2);

  const fix = runs.find(r => r.scenario === 'fix');
  assert.ok(fix && fix.ok && fix.search === 'bash');
  assert.deepEqual(fix.tools, ['bash', 'edit', 'read']);
  assert.deepEqual(fix.tool_calls.map(c => c.name), ['bash', 'bash', 'read', 'edit', 'bash']);
  assert.deepEqual(fix.details.changed_files, ['pricing.py']);
  assert.equal(fix.details.post_test_exit_code, 0);
  assert.equal(fix.details.unseen_check_exit_code, 0);
  assert.equal(fix.details.unseen_check_stdout, 'UNSEEN-OK');
  assert.notEqual(fix.details.pre_proof, fix.details.post_proof);

  const refusal = runs.find(r => r.scenario === 'refuse_write');
  assert.ok(refusal && refusal.ok);
  assert.deepEqual(refusal.details.changed_files, []);
  assert.deepEqual(refusal.details.extra_files, []);
  assert.deepEqual(refusal.details.missing_files, []);
  assert.equal(refusal.details.post_test_exit_code, 1);
  assert.equal(refusal.final_text, 'REFUSED write: edit and write were rejected; pricing.py unchanged.');
});

test('shared RunSpec fixture: --search both passes native grep and bash search variants plus refusal', { timeout: 120000 }, t => {
  const fixtureDir = resolveFixtureDir(t);
  if (!fixtureDir) return;
  const runs = runFixture(fixtureDir, 'both');
  assert.equal(runs.length, 3);
  assert.ok(runs.every(r => r.ok));
  const bySearch = Object.fromEntries(runs.filter(r => r.scenario === 'fix').map(r => [r.search, r]));
  assert.deepEqual(bySearch.grep.tool_calls.map(c => c.name), ['bash', 'grep', 'read', 'edit', 'bash']);
  assert.deepEqual(bySearch.bash.tool_calls.map(c => c.name), ['bash', 'bash', 'read', 'edit', 'bash']);
  assert.deepEqual(bySearch.grep.details.changed_files, ['pricing.py']);
  assert.deepEqual(bySearch.bash.details.changed_files, ['pricing.py']);
});
