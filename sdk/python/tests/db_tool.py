"""Inspect or prepare the session database in a separate process.

Inspection uses short read-only transactions. Write actions (``exec`` and
``install-trigger``) are test-only setup used strictly between close of one
session handle and open of the next, never against a live owned session.
"""

from __future__ import annotations

import json
import sqlite3
import sys


def main() -> int:
    action = sys.argv[1]
    path = sys.argv[2]
    if action == "query":
        try:
            db = sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=5)
            try:
                kinds = [
                    row[0]
                    for row in db.execute(
                        "SELECT kind FROM events ORDER BY sequence"
                    )
                ]
                rows = db.execute(
                    "SELECT payload_json FROM events WHERE kind='assistant_text' ORDER BY sequence"
                ).fetchall()
                heads = db.execute(
                    "SELECT id, head_sequence, archived FROM sessions"
                ).fetchall()
                max_seq = db.execute(
                    "SELECT COALESCE(MAX(sequence), 0) FROM events"
                ).fetchone()[0]
                pending = db.execute(
                    "SELECT count(*) FROM pending_inputs"
                ).fetchone()[0]
                binding = db.execute(
                    "SELECT count(*) FROM session_private_records WHERE owner='uat-ffi/2'"
                ).fetchone()[0]
                marker_rows = db.execute(
                    "SELECT payload_json FROM session_private_records "
                    "WHERE owner='uat-core/bound-root/cancelled-before-delivery'"
                ).fetchall()
                markers = len(marker_rows)
                marker_values = [row[0] for row in marker_rows]
            finally:
                db.close()
            texts = []
            for (payload,) in rows:
                value = json.loads(payload)
                if isinstance(value, dict) and isinstance(value.get("text"), str):
                    texts.append(value["text"])
            print(
                json.dumps(
                    {
                        "kinds": kinds,
                        "assistant_texts": texts,
                        "sessions": [
                            {"id": sid, "head": head, "archived": arch}
                            for sid, head, arch in heads
                        ],
                        "max_sequence": max_seq,
                        "pending": pending,
                        "binding": binding,
                        "markers": markers,
                        "marker_values": marker_values,
                        "turn_finished": kinds.count("turn_finished"),
                    }
                )
            )
            return 0
        except Exception as exc:
            print(json.dumps({"error": repr(exc)}))
            return 1
    if action == "exec":
        db = sqlite3.connect(path, timeout=5)
        try:
            db.execute(sys.argv[3])
            db.commit()
            result = db.execute("PRAGMA integrity_check").fetchall()
        finally:
            db.close()
        print(json.dumps({"integrity": result}))
        return 0
    if action == "check":
        db = sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=5)
        try:
            integrity = db.execute("PRAGMA integrity_check").fetchall()
            fk = db.execute("PRAGMA foreign_key_check").fetchall()
        finally:
            db.close()
        print(json.dumps({"integrity": integrity, "foreign_keys": fk}))
        return 0
    if action == "install-trigger":
        db = sqlite3.connect(path, timeout=5)
        try:
            db.execute(
                """CREATE TRIGGER IF NOT EXISTS no_finish BEFORE INSERT ON events
                   WHEN NEW.kind='turn_finished'
                   BEGIN SELECT RAISE(ABORT,'no finish'); END"""
            )
            db.commit()
        finally:
            db.close()
        print("ok")
        return 0
    print(f"unknown action {action!r}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
