import { DatabaseSync } from 'node:sqlite';

const [path, action] = process.argv.slice(2);
const readOnly = action === 'events' || action === 'summary';
const db = new DatabaseSync(path, { readOnly });
try {
  if (action === 'events') {
    console.log(JSON.stringify(db.prepare('SELECT kind FROM events ORDER BY sequence').all().map(row => row.kind)));
  } else if (action === 'summary') {
    const integrity = Object.values(db.prepare('PRAGMA integrity_check').get())[0];
    const sessions = db.prepare('SELECT id, archived FROM sessions ORDER BY created_at').all();
    const finished = db.prepare("SELECT count(*) AS n FROM events WHERE kind='turn_finished'").get().n;
    const last = db.prepare('SELECT sequence, kind FROM events ORDER BY sequence DESC LIMIT 1').get() ?? null;
    const head = db.prepare('SELECT head_sequence FROM sessions').get()?.head_sequence ?? null;
    const pending = db.prepare('SELECT text FROM pending_inputs').all().map(row => row.text);
    console.log(JSON.stringify({ integrity, sessions, finished, last, head, pending }));
  } else if (action === 'reject-finish') {
    db.exec(`CREATE TRIGGER no_finish BEFORE INSERT ON events
      WHEN NEW.kind='turn_finished' BEGIN SELECT RAISE(ABORT,'no finish'); END`);
    console.log('null');
  } else if (action === 'ignore-finish') {
    db.exec(`CREATE TRIGGER ignore_finish BEFORE INSERT ON events
      WHEN NEW.kind='turn_finished' BEGIN SELECT RAISE(IGNORE); END`);
    console.log('null');
  } else if (action === 'insert-pending') {
    db.exec("INSERT INTO pending_inputs SELECT NULL,id,'prompt','unexpected','[]',1,created_at FROM sessions");
    console.log('null');
  } else if (action === 'delete-pending') {
    db.exec('DELETE FROM pending_inputs');
    console.log('null');
  } else if (action === 'archive') {
    db.exec('UPDATE sessions SET archived=1');
    console.log('null');
  } else if (action === 'unarchive') {
    db.exec('UPDATE sessions SET archived=0');
    console.log('null');
  } else {
    throw new Error('unknown database action');
  }
} finally {
  db.close();
}
