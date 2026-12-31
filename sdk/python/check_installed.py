"""Offline installed-wheel smoke check. Run with a fresh venv's python -I.

Uses the checkout's loopback provider fixture, never its uat package or Cargo.
"""

from __future__ import annotations

import asyncio
from contextlib import closing
import os
from pathlib import Path
import sqlite3
import sys
import tempfile

import uat


async def main() -> None:
    package = Path(uat.__file__).resolve().parent
    if sys.prefix == sys.base_prefix or not package.is_relative_to(Path(sys.prefix).resolve()):
        raise RuntimeError(f"Expected uat installed inside an isolated venv, got {package}")
    if os.environ.get("UAT_FFI_LIBRARY"):
        raise RuntimeError("Unset UAT_FFI_LIBRARY to test installed library resolution")
    library = uat._ffi.load()
    assert Path(library._name).parent == package
    worker = package / ("uat-worker.exe" if os.name == "nt" else "uat-worker")
    assert worker.is_file() and os.access(worker, os.X_OK)
    sys.path.insert(0, str(Path(__file__).resolve().parent / "tests"))
    from fixture import FixtureServer, Scenario, worker_child_pids

    with tempfile.TemporaryDirectory(prefix="uat-installed-") as temp:
        root = Path(temp)
        cwd, data, home = (root / name for name in ("cwd", "data", "home"))
        for path in (cwd, data, home):
            path.mkdir()
        os.environ["HOME"] = str(home)
        proof = "installed-wheel-read-evidence"
        (cwd / "proof.txt").write_text(proof, encoding="utf-8")

        def planner(index, body, scenario):
            last = body["messages"][-1]
            if last["role"] == "tool":
                scenario.fail(proof in str(last["content"]), "missing read evidence")
                return {"kind": "text", "text": "installed-read-ok"}
            if last["content"] == "read proof":
                return {"kind": "read", "path": "proof.txt", "expect": proof, "then": "installed-read-ok"}
            return {"kind": "text", "text": f"reply:{last['content']}"}

        scenario = Scenario("multi", cwd=cwd, data=data, evidence=proof, planner=planner)
        server = FixtureServer(scenario)
        before = worker_child_pids()
        options = dict(
            model="fixture", endpoint=server.endpoint, key="offline-fixture",
            cwd=cwd, data=data, tools=uat.Tools.READ,
        )
        try:
            async with uat.Session.scope() as session:
                sid = await session.open(**options)
                result = await session.submit("read proof")
                assert (result.id, result.text) == (1, "installed-read-ok")
                result = await session.submit("follow-up")
                assert (result.id, result.text) == (2, "reply:follow-up")
            async with uat.Session.scope() as session:
                assert await session.open(**options, resume=sid) == sid
                result = await session.submit("resumed")
                assert (result.id, result.text) == (1, "reply:resumed")
            # Control: the unchanged v1 wrapper and tool-disabled mode.
            async with uat.Turn.scope() as turn:
                await turn.start(
                    **{**options, "data": root / "v1-data", "tools": uat.Tools.NONE},
                    prompt="legacy",
                )
                assert await turn.wait() == "reply:legacy"
            assert worker_child_pids() == before, "worker not reaped"
            scenario.check()
            assert len(scenario.requests) == 5
            with closing(sqlite3.connect((data / "sessions.db").as_uri() + "?mode=ro", uri=True)) as db:
                assert db.execute("PRAGMA integrity_check").fetchone() == ("ok",)
                finished = db.execute("SELECT count(*) FROM events WHERE kind='turn_finished'").fetchone()[0]
                assert finished == 3
            print(f"PASS installed={package} requests=5 v2_turns={finished} v1_turns=1 integrity=ok workers=reaped")
        finally:
            server.close()


if __name__ == "__main__":
    asyncio.run(asyncio.wait_for(main(), timeout=45))
