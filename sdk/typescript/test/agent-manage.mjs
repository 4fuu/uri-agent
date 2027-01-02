import assert from 'node:assert/strict';
import { mkdirSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { manageSessions, ManageError, SessionOpenError } from '@4fu/uat-sdk';
import { makeFixture, replyText, withTimeout } from './lib/v3-fixture.mjs';

const skip = process.platform !== 'linux';

async function setupManagedSessions(t, promptsA = ['alpha first question', 'alpha second question']) {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'model-reply-ok'), { prefix: 'uat-manage-real' });
  const sA = await f.open();
  const idA = sA.id;
  for (const p of promptsA) {
    const r = await withTimeout(sA.run(p), 8000, 'populate A turn');
    assert.equal(r.status, 'completed');
  }
  assert.deepEqual(await sA.close(), { status: 'closed' });

  const sB = await f.open({ queue: true });
  const idB = sB.id;
  const rb = await withTimeout(sB.run('queue session question'), 8000, 'populate B turn');
  assert.equal(rb.status, 'completed');
  assert.deepEqual(await sB.close(), { status: 'closed' });

  const requestsAfterSetup = f.requests.length;
  return { f, idA, idB, data: f.base.data, cwd: f.cwd, requestsAfterSetup };
}

test('real uat_v3_manage: list pagination with string cursors, summary fields, default limit 50 and project scoping', { skip }, async t => {
  const { f, idA, idB, data, cwd, requestsAfterSetup } = await setupManagedSessions(t);
  const owners = new Set();

  const page1 = await manageSessions({ cwd, data, command: { op: 'list', limit: 1 } });
  assert.equal(page1.has_more, true);
  assert.equal(typeof page1.next_after, 'string');
  assert.equal(page1.sessions.length, 1);
  assert.ok(Object.isFrozen(page1) && Object.isFrozen(page1.sessions));
  const row0 = page1.sessions[0];
  assert.ok(row0 && typeof row0 === 'object');
  assert.equal(typeof row0.id, 'string');
  assert.equal(typeof row0.archived, 'boolean');
  owners.add(row0.owner);

  const page2 = await manageSessions({ cwd, data, command: { op: 'list', after: page1.next_after, limit: 50 } });
  assert.equal(page2.has_more, false);
  assert.equal(page2.next_after, null);
  assert.equal(page2.sessions.length, 1);
  assert.ok(page2.sessions[0] && typeof page2.sessions[0].id === 'string');
  owners.add(page2.sessions[0].owner);

  const ids = [row0.id, page2.sessions[0].id];
  assert.deepEqual(new Set(ids), new Set([idA, idB]), 'pages cover exact real session IDs without overlap');
  assert.deepEqual(owners, new Set(['uat-ffi/3', 'uat-ffi/3/queue']), 'default and queue roots carry their respective owners');

  const defaultLimit = await manageSessions({ cwd, data, command: { op: 'list' } });
  assert.equal(defaultLimit.sessions.length, 2);
  assert.equal(defaultLimit.has_more, false);
  assert.equal(defaultLimit.next_after, null);

  const otherCwd = join(f.root, 'other-project');
  mkdirSync(otherCwd);
  const otherList = await manageSessions({ cwd: otherCwd, data, command: { op: 'list' } });
  assert.deepEqual(otherList.sessions, [], 'only SDK roots for the matching project cwd are listed');
  assert.equal(otherList.has_more, false);
  assert.equal(otherList.next_after, null);

  // Native INVALID (1) on non-absolute cwd.
  await assert.rejects(
    manageSessions({ cwd: 'relative-cwd', data, command: { op: 'list' } }),
    err => err instanceof ManageError && err.code === 'invalid' && err.statusCode === 1,
  );

  assert.equal(f.requests.length, requestsAfterSetup, 'offline list never calls the model endpoint');
});

test('real uat_v3_manage: history first sequence=0 and exclusive string cursor pages match full history', { skip }, async t => {
  const { f, idA, data, cwd, requestsAfterSetup } = await setupManagedSessions(t);

  const full = await manageSessions({ cwd, data, command: { op: 'history', session_id: idA, limit: 100 } });
  assert.ok(full.events.length >= 3, 'history contains multiple persisted events');
  assert.equal(full.has_more, false);
  assert.equal(full.next_after, null);
  assert.equal(full.events[0].sequence, 0, 'first history event has sequence 0');
  for (let i = 1; i < full.events.length; i++) {
    assert.ok(full.events[i].sequence > full.events[i - 1].sequence, 'history events strictly ordered');
  }

  const p1 = await manageSessions({ cwd, data, command: { op: 'history', session_id: idA, limit: 1 } });
  assert.equal(p1.events.length, 1);
  assert.equal(p1.has_more, true);
  assert.equal(p1.next_after, '0', 'next_after is decimal string of last sequence (sequence 0 -> "0")');

  const collected = [...p1.events];
  let cursor = p1.next_after;
  for (let guard = 0; guard < 200 && cursor !== null; guard++) {
    const page = await manageSessions({ cwd, data, command: { op: 'history', session_id: idA, after: cursor, limit: 3 } });
    collected.push(...page.events);
    cursor = page.has_more ? page.next_after : null;
    if (!page.has_more) assert.equal(page.next_after, null);
    if (page.has_more) assert.equal(typeof page.next_after, 'string');
  }
  assert.equal(cursor, null);
  assert.deepEqual(collected, full.events, 'string-cursor pagination reconstructs full events exactly');

  await assert.rejects(
    manageSessions({ cwd, data, command: { op: 'history', session_id: 'nonexistent-session-id-xyz', limit: 5 } }),
    err => err instanceof ManageError && err.code === 'failed' && err.statusCode === 2,
  );
  assert.equal(f.requests.length, requestsAfterSetup, 'offline history never calls model');
});

test('real uat_v3_manage: rename conflict suffix, archive/restore effects on list/history/resume, FAILED(2) errors not retried', { skip }, async t => {
  const { f, idA, idB, data, cwd, requestsAfterSetup } = await setupManagedSessions(t);

  const rn1 = await manageSessions({ cwd, data, command: { op: 'rename', session_id: idA, name: 'Review' } });
  assert.deepEqual(rn1, { name: 'Review' });
  const rn2 = await manageSessions({ cwd, data, command: { op: 'rename', session_id: idB, name: 'Review' } });
  assert.deepEqual(rn2, { name: 'Review 2' }, 'conflicting rename receives numeric suffix per native store rules');

  const listed = await manageSessions({ cwd, data, command: { op: 'list' } });
  const byId = new Map(listed.sessions.map(s => [s.id, s]));
  assert.equal(byId.get(idA).name, 'Review');
  assert.equal(byId.get(idB).name, 'Review 2');

  assert.deepEqual(await manageSessions({ cwd, data, command: { op: 'archive', session_id: idA } }), { archived: true });
  const afterArchive = await manageSessions({ cwd, data, command: { op: 'list' } });
  assert.equal(afterArchive.sessions.find(s => s.id === idA).archived, true);

  // Archived session refuses normal open; opening never happens via manage.
  await assert.rejects(f.open({ resume: idA }), err => err instanceof SessionOpenError);

  const hArchived = await manageSessions({ cwd, data, command: { op: 'history', session_id: idA, limit: 100 } });
  const archEvents = hArchived.events.filter(e => e && e.kind === 'session_archived');
  assert.deepEqual(archEvents.map(e => e.archived), [true]);

  assert.deepEqual(await manageSessions({ cwd, data, command: { op: 'restore', session_id: idA } }), { archived: false });
  const hRestored = await manageSessions({ cwd, data, command: { op: 'history', session_id: idA, limit: 100 } });
  assert.deepEqual(hRestored.events.filter(e => e && e.kind === 'session_archived').map(e => e.archived), [true, false]);

  assert.equal(f.requests.length, requestsAfterSetup, 'rename/archive/restore made zero model calls');
  const reopened = await f.open({ resume: idA });
  assert.equal(reopened.id, idA, 'restored session resumes with exact ID');
  const r = await withTimeout(reopened.run('post-restore question'), 8000, 'run after restore');
  assert.equal(r.status, 'completed');
  assert.deepEqual(await reopened.close(), { status: 'closed' });

  // Inaccessible/missing session IDs and invalid name map to FAILED(2), never auto-retried.
  for (const command of [
    { op: 'archive', session_id: 'missing-session-999' },
    { op: 'restore', session_id: 'missing-session-999' },
    { op: 'rename', session_id: idA, name: '' },
  ]) {
    await assert.rejects(
      manageSessions({ cwd, data, command }),
      err => err instanceof ManageError && err.code === 'failed' && err.statusCode === 2,
    );
  }
});

test('real uat_v3_manage: exclusive directory lock conflict is FAILED(2) (not retried), then recovers after closing open session', { skip }, async t => {
  const f = await makeFixture(t, (_req, res) => replyText(res, 'open-session-answer'), { prefix: 'uat-manage-lock' });
  const data = f.base.data;
  const cwd = f.cwd;

  const openS = await f.open();
  const r = await withTimeout(openS.run('seed session before lock conflict'), 8000, 'seed turn');
  assert.equal(r.status, 'completed');

  // Session is still open -> exclusive lock conflict on data directory.
  await assert.rejects(
    manageSessions({ cwd, data, command: { op: 'list' } }),
    err => err instanceof ManageError && err.code === 'failed' && err.statusCode === 2,
  );
  await assert.rejects(
    manageSessions({ cwd, data, command: { op: 'rename', session_id: openS.id, name: 'ShouldNotApply' } }),
    err => err instanceof ManageError && err.code === 'failed' && err.statusCode === 2,
  );

  assert.deepEqual(await openS.close(), { status: 'closed' });

  const afterClose = await manageSessions({ cwd, data, command: { op: 'list' } });
  assert.equal(afterClose.sessions.length, 1);
  assert.notEqual(afterClose.sessions[0].name, 'ShouldNotApply', 'rejected conflicting rename never applied');
  assert.equal(f.requests.length, 1, 'management under lock conflict made no model calls');
});

test('real uat_v3_manage: main thread event loop stays live during blocking C call and strict JS TypeError validation', { skip }, async t => {
  const { f, data, cwd, requestsAfterSetup } = await setupManagedSessions(t);

  // Pure JS TypeError validation never spawns a native call (verify via nonexistent dir still TypeError vs valid call).
  assert.throws(() => manageSessions({ cwd: '/tmp', data: '/tmp', command: { op: 'list', limit: 0 } }), TypeError);
  assert.throws(() => manageSessions({ cwd: '/tmp', data: '/tmp', command: { op: 'list', after: 123 } }), TypeError);
  assert.throws(() => manageSessions({ cwd: '/tmp', data: '/tmp', command: { op: 'history', sessionId: 's' } }), TypeError);

  const { sessions } = await manageSessions({ cwd, data, command: { op: 'list' } });
  const tSync0 = performance.now();
  const p = manageSessions({ cwd, data, command: { op: 'history', session_id: sessions[0].id, limit: 10 } });
  const syncMs = performance.now() - tSync0;
  let timerFired = false;
  const immediate = setImmediate(() => { timerFired = true; });
  const out = await withTimeout(p, 8000, 'real manage on busy main check');
  clearImmediate(immediate);
  assert.ok(timerFired, 'timers fired while manage awaited');
  assert.ok(syncMs < 100, `manageSessions JS call must return immediately (syncMs=${syncMs})`);
  assert.ok(out.events.length > 0);
  assert.equal(f.requests.length, requestsAfterSetup);
});
