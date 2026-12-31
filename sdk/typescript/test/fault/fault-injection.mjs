import assert from 'node:assert/strict';
import { execFile, execFileSync } from 'node:child_process';
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import test from 'node:test';
import { promisify } from 'node:util';

const execFileAsync = promisify(execFile);
const tsDir = fileURLToPath(new URL('../..', import.meta.url));
const faultDir = fileURLToPath(new URL('.', import.meta.url));
const bindingCc = join(tsDir, 'binding.cc');
const hooksCc = join(faultDir, 'hooks.cc');
const scenarioJs = join(faultDir, 'scenario.mjs');
const ffiDir = resolve(tsDir, '..', 'uat-ffi');
const ffiLibDir = resolve(process.env.CARGO_TARGET_DIR
  ? join(process.env.CARGO_TARGET_DIR, 'debug')
  : join(ffiDir, 'target', 'debug'));
const headers = process.env.NODE_INCLUDE_DIR || resolve(process.execPath, '../../include/node');

// Build isolated fault-injected addon (never touches dist/uat.node) plus LD_PRELOAD hooks.
const buildDir = mkdtempSync(join(tmpdir(), 'uat-fi-build-'));
try {
  mkdirSync(join(buildDir, 'dist'), { recursive: true });
  const cpp = process.env.CXX || 'c++';
  execFileSync(cpp, [
    '-std=c++17', '-Wall', '-Wextra', '-Werror', '-shared', '-fPIC', '-pthread',
    `-I${headers}`, `-I${join(tsDir, 'node_modules', 'node-addon-api')}`, `-I${join(ffiDir, 'include')}`,
    bindingCc, hooksCc,
    '-Wl,-Bsymbolic',
    '-Wl,--wrap=napi_call_threadsafe_function',
    '-Wl,--wrap=napi_release_threadsafe_function',
    '-Wl,--wrap=uat_v2_free',
    '-Wl,--wrap=napi_create_threadsafe_function',
    '-Wl,--wrap=napi_create_object',
    `-L${ffiLibDir}`, `-Wl,-rpath,${ffiLibDir}`, '-Wl,-z,nodelete', '-luat_ffi',
    '-o', join(buildDir, 'dist', 'uat.node'),
  ], { stdio: 'pipe' });

  execFileSync(cpp, [
    '-std=c++17', '-Wall', '-Wextra', '-Werror', '-shared', '-fPIC', '-DFAULT_PRELOAD',
    `-I${headers}`,
    hooksCc, '-o', join(buildDir, 'preload_hooks.so'),
  ], { stdio: 'pipe' });

  execFileSync(cpp, [
    '-std=c++17', '-Wall', '-Wextra', '-Werror', '-shared', '-fPIC',
    join(faultDir, 'preload_size.cc'), '-o', join(buildDir, 'preload_size.so'),
  ], { stdio: 'pipe' });

  copyFileSync(join(tsDir, 'dist', 'index.js'), join(buildDir, 'dist', 'index.js'));
  writeFileSync(join(buildDir, 'package.json'), JSON.stringify({ type: 'module', private: true }));
} catch (err) {
  rmSync(buildDir, { recursive: true, force: true });
  throw err;
}

const useUnshare = (() => {
  try {
    execFileSync('unshare', ['-Urpfm', '--mount-proc', 'true'], { stdio: 'ignore' });
    return true;
  } catch {
    return false;
  }
})();

test.after(() => {
  rmSync(buildDir, { recursive: true, force: true });
});

let scenarioSeq = 0;
async function runScenario(scenario, { preload = null, statsPrefix = 'FAULT_STATS' } = {}) {
  const scriptArgs = ['--expose-gc', scenarioJs, scenario, buildDir, tsDir];
  const env = { ...process.env };
  for (const k of Object.keys(env)) {
    if (k.startsWith('UAT_FAULT_') || k.endsWith('_API_KEY') || k === 'LD_PRELOAD') delete env[k];
  }
  env.UAT_FAULT_EVENT_FILE = join(buildDir, `events-${++scenarioSeq}-${scenario}.log`);

  let file;
  let argv;
  if (useUnshare) {
    file = 'unshare';
    const pre = ['-Urpfm', '--mount-proc'];
    argv = preload
      ? [...pre, 'env', `LD_PRELOAD=${join(buildDir, preload)}`, process.execPath, ...scriptArgs]
      : [...pre, process.execPath, ...scriptArgs];
  } else {
    file = process.execPath;
    argv = scriptArgs;
    if (preload) env.LD_PRELOAD = join(buildDir, preload);
  }

  const { stdout, stderr } = await execFileAsync(file, argv, { env, timeout: 60000, maxBuffer: 8 * 1024 * 1024 });
  assert.match(stdout, /SCENARIO_RESULT /, `missing SCENARIO_RESULT in stdout:\n${stdout}\n${stderr}`);
  const statsLines = stderr.split('\n').filter(l => l.startsWith(statsPrefix + ' '));
  assert.equal(statsLines.length, 1, `expected one ${statsPrefix} line, got: ${stderr}`);
  const stats = JSON.parse(statsLines[0].slice((statsPrefix + ' ').length));
  const resultLine = stdout.split('\n').find(l => l.startsWith('SCENARIO_RESULT '));
  const result = JSON.parse(resultLine.slice('SCENARIO_RESULT '.length));
  return { stats, result };
}

test('delivery failure of 1 call is absorbed by retry for open, wait and close', async (t) => {
  for (const [name, expectedFailed] of [['tsfn-retry-open', 1], ['tsfn-retry-wait', 1], ['tsfn-retry-close', 1]]) {
    const { stats } = await runScenario(name);
    t.diagnostic(`${name}: tsfnFailed=${stats.tsfnFailed}`);
    assert.equal(stats.tsfnFailed, expectedFailed, `${name} expected exact failed delivery count`);
  }
});

test('persistent delivery failure reclaims handles and workers; later close resolves', async () => {
  const openR = await runScenario('tsfn-persistent-open');
  assert.equal(openR.stats.tsfnFailed, 2); // initial attempt + one retry, both failed; handle/worker still cleaned

  const closeR = await runScenario('tsfn-persistent-close');
  assert.equal(closeR.stats.tsfnFailed, 2);
});

test('queued wait blocks submit until JS delivery', async () => { await runScenario('queued-wait'); });
for (const mode of ['persistent', 'closing', 'null-env']) {
  test(`${mode} wait delivery failure frees the buffer and poisons the session`, async () => {
    const { stats } = await runScenario(`wait-${mode}`);
    assert.equal(stats.tsfnFailed, mode === 'persistent' ? 2 : 0);
  });
}

test('close retries when setup and its failure notification both fail', async () => {
  const { stats } = await runScenario('close-setup-loss');
  assert.equal(stats.objFailed, 2);
});

test('MakeDispatcher N-API failures settle promises and submit unknown poisons session', async (t) => {
  const { stats, result } = await runScenario('make-tsfn-failures');
  assert.equal(stats.makeTsfnFailed, 3, `expected exact 3 MakeDispatcher failures (close, submit, open): ${JSON.stringify(stats)}`);
  assert.equal(result.makeTsfnFailures, 3);
  assert.equal(result.unknownPoisonedOnMakeTsfn, true);
  t.diagnostic(`MakeDispatcher exact failures: ${stats.makeTsfnFailed}; unknown poison contract verified`);
});

test('Napi::Object::New failure poisons session per UNKNOWN contract and cleans failed opens', async (t) => {
  const { stats, result } = await runScenario('obj-fail-fallback');
  assert.equal(stats.objFailed, 4, `expected 1 turn result object failure + 3 open object failures in n=1..6 sweep: ${JSON.stringify(stats)}`);
  assert.equal(result.poisonContractVerified, true);
  t.diagnostic(`obj sweep: ${JSON.stringify(result.sweep)}; UNKNOWN poison contract verified`);
});

for (const start of [1, 5, 9, 13]) {
  test(`background open/wait/close perform zero C++ operator new at ${start}..${start + 3}`, async () => {
    const { stats } = await runScenario(`alloc-sweep-${start}`, { preload: 'preload_hooks.so' });
    assert.equal(stats.newCalls, 0, 'expected zero C++ operator new calls on armed background threads');
    assert.equal(stats.newFailed, 0);
  });
}

for (let batch = 1; batch <= 5; batch++) {
  test(`exact-size operator new fault cannot leak or hang turns (batch ${batch})`, async (t) => {
    const { stats, result } = await runScenario('preload-size-fault', { preload: 'preload_size.so', statsPrefix: 'SIZE_STATS' });
    t.diagnostic(`1MiB+1 new fault: failed=${stats.failed}, completed=${result.completed}, RSS delta=${result.deltaMb} MB`);
    assert.equal(stats.failed, 0, 'fixed wait threads should perform no C++ string allocations');
    assert.equal(result.completed, 6);
    assert.ok(result.deltaMb < 20, `unexpected RSS growth under buffer test: ${result.deltaMb} MB`);
  });
}
