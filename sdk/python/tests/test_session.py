"""Offline tests for the experimental multi-turn Session wrapper (uat_v2 ABI)."""

from __future__ import annotations

import asyncio
import copy
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest import mock
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
SDK_DIR = ROOT / "sdk" / "python"
sys.path.insert(0, str(SDK_DIR))
os.environ.setdefault(
    "UAT_FFI_LIBRARY",
    str(ROOT / "sdk" / "uat-ffi" / "target" / "debug" / "libuat_ffi.so"),
)

import uat  # noqa: E402
from fixture import FixtureServer, Scenario  # noqa: E402


async def wait_until(predicate, timeout: float = 10.0) -> None:
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout
    while not predicate():
        if loop.time() >= deadline:
            raise AssertionError("timed out waiting for condition")
        await asyncio.sleep(0.01)


def echo_planner(req_index, body, scenario):
    last = body["messages"][-1]
    rules = getattr(scenario, "rules", {})
    is_tool = last.get("role") == "tool"
    if is_tool:
        users = [m for m in body["messages"] if m.get("role") == "user"]
        content = str(users[-1].get("content", "")) if users else ""
    else:
        content = str(last.get("content", ""))
    action = rules.get(content)
    if action is None:
        if is_tool:
            return {"kind": "text", "text": "tool-followup"}
        return {"kind": "text", "text": f"reply:{content}"}
    if isinstance(action, str):
        return {"kind": "text", "text": action}
    if callable(action):
        return action(req_index, body, scenario)
    return action


class SessionTestCase(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        super().setUp()
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.home = self.root / "home"
        self.cwd = self.root / "cwd"
        self.data = self.root / "data"
        self.home.mkdir()
        self.cwd.mkdir()
        self.data.mkdir()
        self.data.chmod(0o755)
        self.evidence = os.urandom(12).hex()
        (self.cwd / "proof.txt").write_text(self.evidence)
        env = {
            "HOME": str(self.home),
            "XDG_CONFIG_HOME": str(self.home),
            "XDG_DATA_HOME": str(self.home),
            "UAT_CONFIG_DIR": str(self.home),
            "HTTP_PROXY": "",
            "HTTPS_PROXY": "",
            "ALL_PROXY": "",
            "http_proxy": "",
            "https_proxy": "",
            "all_proxy": "",
        }
        patch = mock.patch.dict(os.environ, env, clear=False)
        patch.start()
        self.addCleanup(patch.stop)

    def data_dir(self, name: str) -> Path:
        path = self.root / name
        path.mkdir(parents=True, exist_ok=True)
        path.chmod(0o755)
        return path

    def make_planned_server(
        self,
        *,
        rules: dict | None = None,
        planner=None,
        model_name: str = "fixture",
        api_key: str = "offline-fixture",
        data: Path | None = None,
    ) -> FixtureServer:
        scenario = Scenario(
            "multi",
            cwd=self.cwd,
            data=data if data is not None else self.data,
            evidence=self.evidence,
            planner=planner or echo_planner,
            model_name=model_name,
            api_key=api_key,
        )
        scenario.rules = dict(rules or {})  # type: ignore[attr-defined]
        server = FixtureServer(scenario)
        self.addCleanup(scenario.check)
        self.addCleanup(server.close)
        return server

    def open_kwargs(
        self,
        server: FixtureServer,
        *,
        data: Path | None = None,
        **overrides,
    ) -> dict:
        options = {
            "model": "fixture",
            "endpoint": server.endpoint,
            "key": "offline-fixture",
            "cwd": self.cwd,
            "data": data if data is not None else self.data,
            "tools": uat.Tools.NONE,
            "resume": None,
        }
        options.update(overrides)
        return options

    async def open_session(
        self,
        server: FixtureServer,
        *,
        session: uat.Session | None = None,
        data: Path | None = None,
        **overrides,
    ) -> tuple[uat.Session, str]:
        scope = session if session is not None else uat.Session.scope()
        self.addAsyncCleanup(self.abandon, scope)
        sid = await asyncio.wait_for(
            scope.open(**self.open_kwargs(server, data=data, **overrides)),
            15,
        )
        self.assertFalse(scope.closed)
        self.assertEqual(scope.session_id, sid)
        return scope, sid

    async def abandon(self, session: uat.Session) -> None:
        if not session.closed:
            try:
                await asyncio.wait_for(session.close(), 10)
            except Exception:
                pass

    def db_tool(self, action: str, *args: str, db_path: Path | None = None) -> dict:
        result = subprocess.run(
            [
                sys.executable,
                str(Path(__file__).with_name("db_tool.py")),
                action,
                str(db_path if db_path is not None else self.data / "sessions.db"),
                *args,
            ],
            capture_output=True,
            text=True,
            timeout=20,
        )
        if result.returncode != 0:
            raise AssertionError(
                f"db_tool {action} failed: {result.stderr or result.stdout}"
            )
        last_line = result.stdout.strip().splitlines()[-1]
        try:
            return json.loads(last_line)
        except json.JSONDecodeError:
            return {"raw": last_line}

    def snapshot(self, db_path: Path | None = None) -> dict:
        return self.db_tool("query", db_path=db_path)

    def exec_sql(self, sql: str, db_path: Path | None = None) -> None:
        out = self.db_tool("exec", sql, db_path=db_path)
        self.assertEqual(out["integrity"], [["ok"]])

    def check_db(self, db_path: Path | None = None) -> None:
        out = self.db_tool("check", db_path=db_path)
        self.assertEqual(out["integrity"], [["ok"]])
        self.assertEqual(out["foreign_keys"], [])

    async def run_session_probe(self, mode: str) -> dict:
        env = dict(os.environ)
        result = await asyncio.to_thread(
            subprocess.run,
            [
                sys.executable,
                str(Path(__file__).with_name("process_probe.py")),
                mode,
            ],
            capture_output=True,
            text=True,
            timeout=120,
            env=env,
        )
        if result.returncode != 0:
            raise AssertionError(
                f"session probe {mode} failed: {result.stderr or result.stdout}"
            )
        lines = [line for line in result.stdout.splitlines() if line.strip()]
        return json.loads(lines[-1])

    async def test_pre_owned_scope_and_lifetime_guards(self) -> None:
        for args in ((), (123,)):
            with self.assertRaises(TypeError):
                uat.Session(*args)
        scope = uat.Session.scope()
        with self.assertRaises(TypeError):
            copy.copy(scope)
        with self.assertRaises(TypeError):
            copy.deepcopy(scope)
        self.assertFalse(scope.closed)
        self.assertIsNone(scope.session_id)
        with self.assertRaises(uat.UatInvalidError):
            scope.submit("x")
        with self.assertRaises(uat.UatInvalidError):
            await scope.wait(1)
        with self.assertRaises(uat.UatInvalidError):
            scope.cancel(1)
        with self.assertRaises(uat.UatInvalidError):
            scope.cancel()
        await scope.close()
        self.assertTrue(scope.closed)
        server = self.make_planned_server()
        with self.assertRaises(uat.UatInvalidError) as caught:
            await scope.open(**self.open_kwargs(server))
        self.assertEqual(caught.exception.operation, "uat_v2_open")

    async def test_open_without_submission_and_sequential_multi_turn(self) -> None:
        server = self.make_planned_server()
        async with uat.Session.scope() as session:
            sid = await session.open(**self.open_kwargs(server))
            self.assertIsInstance(sid, str)
            self.assertTrue(sid)
            self.assertEqual(session.session_id, sid)
            await asyncio.sleep(0.1)
            self.assertEqual(len(server.scenario.requests), 0)
            snap = self.snapshot()
            self.assertEqual([s["id"] for s in snap["sessions"]], [sid])
            self.assertEqual(snap["binding"], 1)
            self.assertEqual(snap["turn_finished"], 0)

            sub1 = session.submit("alpha")
            self.assertIsInstance(sub1, uat.Submission)
            self.assertEqual(sub1.id, 1)
            self.assertEqual(sub1.session_id, sid)
            res1 = await asyncio.wait_for(sub1, 15)
            self.assertEqual(res1, uat.TurnResult(1, uat.Status.OK, "reply:alpha"))

            sub2 = session.submit("beta")
            res2 = await asyncio.wait_for(session.wait(sub2.id), 15)
            self.assertEqual(res2.id, 2)
            self.assertEqual(res2.status, uat.Status.OK)
            self.assertEqual(res2.text, "reply:beta")

            sub3 = session.submit("gamma")
            res3 = await asyncio.wait_for(sub3.wait(), 15)
            self.assertEqual(res3.id, 3)
            self.assertEqual(res3.text, "reply:gamma")

            self.assertEqual(len(server.scenario.requests), 3)
            third_messages = server.scenario.requests[2]["messages"]
            rendered = json.dumps(third_messages, ensure_ascii=False)
            for expected in ("alpha", "reply:alpha", "beta", "reply:beta", "gamma"):
                self.assertIn(expected, rendered)
            snap = self.snapshot()
            self.assertEqual(snap["turn_finished"], 3)
            self.assertEqual(snap["pending"], 0)
            self.assertEqual(snap["sessions"][0]["head"], snap["max_sequence"])
        self.assertTrue(session.closed)
        self.assertEqual(session.session_id, sid)
        self.assertEqual(self.data.stat().st_mode & 0o777, 0o700)
        self.assertTrue((self.data / "sessions.key").is_file())
        self.assertTrue((self.data / "sessions.db").is_file())
        self.assertEqual(list(self.home.iterdir()), [])
        with self.assertRaises(uat.UatInvalidError):
            await session.close()
        with self.assertRaises(uat.UatInvalidError):
            session.submit("after close")
        with self.assertRaises(uat.UatInvalidError):
            session.cancel(1)
        with self.assertRaises(uat.UatInvalidError):
            await session.wait(1)
        self.assertFalse(
            any(
                t.name == "uat-ffi-session-owner" and t.is_alive()
                for t in threading.enumerate()
            )
        )

    async def test_strict_resume_history_and_handle_local_ids(self) -> None:
        server = self.make_planned_server()
        session, sid = await self.open_session(server)
        try:
            first = await session.submit("one").wait()
            second = await session.submit("two").wait()
            self.assertEqual((first.id, first.text), (1, "reply:one"))
            self.assertEqual((second.id, second.text), (2, "reply:two"))
        finally:
            await self.abandon(session)
        self.assertTrue(session.closed)
        self.assertEqual(len(server.scenario.requests), 2)

        resumed, resumed_id = await self.open_session(server, resume=sid)
        try:
            self.assertEqual(resumed_id, sid)
            await asyncio.sleep(0.05)
            self.assertEqual(len(server.scenario.requests), 2)
            sub = resumed.submit("three")
            self.assertEqual(sub.id, 1)
            result = await asyncio.wait_for(sub, 15)
            self.assertEqual(result, uat.TurnResult(1, uat.Status.OK, "reply:three"))
            self.assertEqual(result.id, 1)
            messages = json.dumps(
                server.scenario.requests[2]["messages"], ensure_ascii=False
            )
            for marker in ("one", "reply:one", "two", "reply:two", "three"):
                self.assertIn(marker, messages)
        finally:
            await self.abandon(resumed)
        self.assertEqual(self.snapshot()["turn_finished"], 3)
        self.check_db()

    async def test_strict_resume_rejections_make_no_provider_calls(self) -> None:
        server = self.make_planned_server()
        session, sid = await self.open_session(server)
        try:
            self.assertEqual((await session.submit("seed")).text, "reply:seed")
        finally:
            await self.abandon(session)
        base_count = len(server.scenario.requests)
        self.assertEqual(base_count, 1)

        native_failed = [
            {"resume": "00000000-0000-0000-0000-000000000000"},
            {"resume": "latest"},
            {"resume": sid, "model": "other-model"},
            {"resume": sid, "endpoint": server.endpoint + "/other"},
            {"resume": sid, "endpoint": server.endpoint + "/"},
            {"resume": sid, "cwd": self.root},
            {"resume": sid, "tools": uat.Tools.READ},
        ]
        for overrides in native_failed:
            with self.subTest(overrides=overrides):
                async with uat.Session.scope() as scope:
                    with self.assertRaises(uat.UatFailedError) as caught:
                        await asyncio.wait_for(
                            scope.open(
                                **self.open_kwargs(
                                    server, **{**overrides, "resume": overrides.get("resume", sid)}
                                )
                            ),
                            15,
                        )
                    self.assertEqual(caught.exception.status, uat.Status.FAILED)
                    self.assertEqual(caught.exception.operation, "uat_v2_open")
                    self.assertFalse(scope.closed)
                self.assertTrue(scope.closed)

        missing_data = self.data_dir("missing-store-data")
        async with uat.Session.scope() as scope:
            with self.assertRaises(uat.UatFailedError):
                await scope.open(
                    **self.open_kwargs(server, data=missing_data, resume=sid)
                )
        self.assertEqual(list(missing_data.iterdir()), [])

        for bad in ("", "   "):
            async with uat.Session.scope() as scope:
                with self.assertRaises(uat.UatInvalidError) as caught:
                    await scope.open(**self.open_kwargs(server, resume=bad))
                self.assertEqual(caught.exception.status, uat.Status.INVALID)

        for bad, exc_type in (("bad\0id", ValueError), (123, TypeError)):
            async with uat.Session.scope() as scope:
                with self.assertRaises(exc_type):
                    await scope.open(**self.open_kwargs(server, resume=bad))

        self.assertEqual(len(server.scenario.requests), base_count)
        resumed, _ = await self.open_session(server, resume=sid)
        try:
            self.assertEqual((await resumed.submit("post-rejects")).id, 1)
        finally:
            await self.abandon(resumed)
        self.assertEqual(len(server.scenario.requests), base_count + 1)

    async def test_resume_allows_credential_rotation(self) -> None:
        server = self.make_planned_server()
        first, sid = await self.open_session(server)
        await first.close()
        self.assertTrue(first.closed)
        server.scenario.api_key = "rotated-secret"  # type: ignore[attr-defined]
        resumed, _ = await self.open_session(
            server, resume=sid, key="rotated-secret"
        )
        try:
            self.assertEqual((await resumed.submit("rotated")).text, "reply:rotated")
        finally:
            await self.abandon(resumed)

    async def test_resume_rejects_archived_pending_and_concurrent_owner(self) -> None:
        server = self.make_planned_server()
        session, sid = await self.open_session(server)
        try:
            await session.submit("first").wait()
        finally:
            await self.abandon(session)

        self.exec_sql("UPDATE sessions SET archived=1")
        with self.assertRaises(uat.UatFailedError):
            async with uat.Session.scope() as scope:
                await scope.open(**self.open_kwargs(server, resume=sid))
        self.exec_sql("UPDATE sessions SET archived=0")

        self.exec_sql(
            "INSERT INTO pending_inputs "
            "SELECT NULL,id,'prompt','unexpected','[]',1,created_at FROM sessions"
        )
        with self.assertRaises(uat.UatFailedError):
            async with uat.Session.scope() as scope:
                await scope.open(**self.open_kwargs(server, resume=sid))
        self.assertEqual(self.snapshot()["pending"], 1)
        self.exec_sql("DELETE FROM pending_inputs")

        first_owner, _ = await self.open_session(server, resume=sid)
        try:
            with self.assertRaises(uat.UatFailedError):
                async with uat.Session.scope() as other:
                    await other.open(**self.open_kwargs(server, resume=sid))
            with self.assertRaises(uat.UatFailedError):
                async with uat.Session.scope() as other_fresh:
                    await other_fresh.open(**self.open_kwargs(server, resume=None))
            self.assertEqual((await first_owner.submit("alive")).text, "reply:alive")
        finally:
            await self.abandon(first_owner)

        after_close, _ = await self.open_session(server, resume=sid)
        try:
            self.assertEqual(after_close.session_id, sid)
        finally:
            await self.abandon(after_close)
        self.check_db()

    async def test_clean_cancellation_marker_and_missing_marker_rejection(self) -> None:
        data1 = self.data_dir("cancel-data-1")
        rules = {"stall-first": {"kind": "stall"}}
        server = self.make_planned_server(rules=rules, data=data1)
        session, sid = await self.open_session(server, data=data1)
        try:
            sub = session.submit("stall-first")
            self.assertEqual(sub.id, 1)
            sub.cancel()
            with self.assertRaises(uat.UatCancelledError) as caught:
                await asyncio.wait_for(sub, 15)
            self.assertEqual(caught.exception.status, uat.Status.CANCELLED)
            self.assertEqual(caught.exception.turn_id, 1)
            self.assertEqual(caught.exception.operation, "uat_v2_wait")
        finally:
            server.scenario.release.set()
        await session.close()
        self.assertTrue(session.closed)
        snap = self.snapshot(data1 / "sessions.db")
        self.assertEqual(snap["turn_finished"], 0)
        self.assertEqual(snap["pending"], 0)
        self.assertEqual(snap["markers"], 1)
        self.assertEqual(snap["binding"], 1)
        self.assertEqual(len(snap["marker_values"]), 1)
        self.assertEqual(
            json.loads(snap["marker_values"][0]), snap["max_sequence"]
        )
        self.assertEqual(snap["sessions"][0]["head"], snap["max_sequence"])

        resumed, _ = await self.open_session(server, data=data1, resume=sid)
        try:
            result = await resumed.submit("after-clean-cancel").wait()
            self.assertEqual(result.id, 1)
            self.assertEqual(result.text, "reply:after-clean-cancel")
        finally:
            await self.abandon(resumed)

        data2 = self.data_dir("cancel-data-2")
        server2 = self.make_planned_server(
            rules={"stall-x": {"kind": "stall"}}, data=data2
        )
        s2, sid2 = await self.open_session(server2, data=data2)
        try:
            sub2 = s2.submit("stall-x")
            s2.cancel()
            with self.assertRaises(uat.UatCancelledError):
                await asyncio.wait_for(sub2, 15)
        finally:
            server2.scenario.release.set()
        await s2.close()
        db2 = data2 / "sessions.db"
        snap2 = self.snapshot(db2)
        self.assertEqual(snap2["markers"], 1)
        self.exec_sql(
            "DELETE FROM session_private_records "
            "WHERE owner='uat-core/bound-root/cancelled-before-delivery'",
            db2,
        )
        with self.assertRaises(uat.UatFailedError):
            async with uat.Session.scope() as scope:
                await scope.open(**self.open_kwargs(server2, data=data2, resume=sid2))
        self.check_db(db2)

    async def test_concurrent_submit_busy_and_admission_race(self) -> None:
        server = self.make_planned_server(
            rules={"first-busy": {"kind": "stall"}}
        )
        session, _ = await self.open_session(server)
        try:
            sub1 = session.submit("first-busy")
            self.assertEqual(sub1.id, 1)
            with self.assertRaises(uat.UatBusyError) as busy1:
                session.submit("competing-before-wait")
            self.assertEqual(busy1.exception.status, uat.Status.BUSY)
            self.assertEqual(busy1.exception.operation, "uat_v2_submit")

            waiter = asyncio.create_task(session.wait(sub1))
            await asyncio.sleep(0.05)
            self.assertFalse(waiter.done())
            with self.assertRaises(uat.UatBusyError):
                session.submit("competing-during-native-wait")
            with self.assertRaises(uat.UatBusyError):
                await self._submit_in_thread(session, "from-other-thread")

            session.cancel(sub1)
            with self.assertRaises(uat.UatCancelledError):
                await asyncio.wait_for(waiter, 15)
            server.scenario.release.set()
            server.scenario.release.clear()

            barrier = threading.Barrier(2)

            def race_submit(label: str):
                barrier.wait(timeout=5)
                try:
                    sub = session.submit(label)
                    return ("ok", sub.id, sub)
                except uat.UatError as exc:
                    return ("err", exc.status, exc)

            session_data_before = session.closed
            self.assertFalse(session_data_before)
            loop = asyncio.get_running_loop()
            results = await asyncio.gather(
                loop.run_in_executor(None, race_submit, "stall-a"),
                loop.run_in_executor(None, race_submit, "stall-b"),
            )
            oks = [r for r in results if r[0] == "ok"]
            errs = [r for r in results if r[0] == "err"]
            self.assertEqual(len(oks), 1, results)
            self.assertEqual(len(errs), 1, results)
            self.assertEqual(errs[0][1], uat.Status.BUSY)
            winner = oks[0][2]
            self.assertEqual(oks[0][1], 2)
            session.cancel(winner)
            with self.assertRaises(uat.UatCancelledError):
                await asyncio.wait_for(winner, 15)
            server.scenario.release.set()
        finally:
            server.scenario.release.set()
            await self.abandon(session)
        self.assertTrue(session.closed)

    async def _submit_in_thread(self, session: uat.Session, prompt: str):
        return await asyncio.to_thread(session.submit, prompt)

    async def test_no_threads_launched_after_open_for_turn_ops(self) -> None:
        server = self.make_planned_server(
            rules={"turn-b": {"kind": "stall"}}
        )
        session, _ = await self.open_session(server)
        orig_start = threading.Thread.start

        def guarded_start(thread):
            if thread.name.startswith("uat-"):
                raise RuntimeError(f"no new SDK threads allowed: {thread.name}")
            return orig_start(thread)

        try:
            with mock.patch.object(
                threading.Thread,
                "start",
                new=guarded_start,
            ):
                sub1 = session.submit("turn-a")
                self.assertEqual(sub1.id, 1)
                res1 = await asyncio.wait_for(session.wait(sub1), 15)
                self.assertEqual(res1.text, "reply:turn-a")
                sub2 = session.submit("turn-b")
                self.assertEqual(sub2.id, 2)
                session.cancel(sub2)
                with self.assertRaises(uat.UatCancelledError):
                    await asyncio.wait_for(session.wait(sub2), 15)
                await asyncio.wait_for(session.close(), 15)
        finally:
            server.scenario.release.set()
            await self.abandon(session)
        self.assertTrue(session.closed)
        server.scenario.check()

    async def test_stale_ids_wrong_ids_and_duplicate_wait_rejected(self) -> None:
        server_a = self.make_planned_server(
            rules={"stay": {"kind": "stall"}}, data=self.data_dir("da")
        )
        server_b = self.make_planned_server(
            rules={"other-stay": {"kind": "stall"}}, data=self.data_dir("db")
        )
        a, _ = await self.open_session(server_a, data=server_a.scenario.data)
        b, _ = await self.open_session(server_b, data=server_b.scenario.data)
        try:
            sub_a = a.submit("stay")
            sub_b = b.submit("other-stay")
            with self.assertRaises(uat.UatInvalidError) as c1:
                a.cancel(sub_a.id - 1)
            self.assertEqual(c1.exception.turn_id, 0)
            with self.assertRaises(uat.UatInvalidError) as c2:
                a.cancel(sub_a.id + 1)
            self.assertEqual(c2.exception.turn_id, sub_a.id + 1)
            self.assertEqual(c2.exception.operation, "uat_v2_cancel")
            with self.assertRaises(uat.UatInvalidError):
                await a.wait(sub_a.id + 1)
            with self.assertRaises(uat.UatInvalidError):
                await a.wait(sub_b)
            with self.assertRaises(uat.UatInvalidError):
                a.cancel(sub_b)

            t1 = asyncio.create_task(a.wait(sub_a))
            await asyncio.sleep(0.02)
            with self.assertRaises(uat.UatInvalidError):
                await a.wait(sub_a)
            self.assertFalse(t1.done())
            a.cancel(sub_a)
            with self.assertRaises(uat.UatCancelledError):
                await asyncio.wait_for(t1, 15)
            with self.assertRaises(uat.UatInvalidError):
                await a.wait(sub_a.id)
            with self.assertRaises(TypeError):
                await a.wait("x")  # type: ignore[arg-type]
            with self.assertRaises(ValueError):
                await a.wait(-1)

            b.cancel(sub_b)
            with self.assertRaises(uat.UatCancelledError):
                await asyncio.wait_for(sub_b, 15)
        finally:
            server_a.scenario.release.set()
            server_b.scenario.release.set()
            await self.abandon(a)
            await self.abandon(b)

    async def test_cancel_continuation_after_prior_success_and_close_variants(self) -> None:
        server = self.make_planned_server(
            rules={
                "s1": {"kind": "stall"},
                "s2": {"kind": "stall"},
            }
        )
        session, sid = await self.open_session(server)
        try:
            pre = await session.submit("before-cancel").wait()
            self.assertEqual(pre.id, 1)

            sub = session.submit("s1")
            self.assertEqual(sub.id, 2)
            session.cancel(sub)
            session.cancel(sub.id)
            with self.assertRaises(uat.UatCancelledError):
                await asyncio.wait_for(sub, 15)
            server.scenario.release.set()
            server.scenario.release.clear()

            after = await session.submit("continued").wait()
            self.assertEqual(after.id, 3)
            self.assertEqual(after.text, "reply:continued")
        finally:
            server.scenario.release.set()
            await self.abandon(session)
        resumed, _ = await self.open_session(server, resume=sid)
        try:
            self.assertEqual((await resumed.submit("resumed")).text, "reply:resumed")
        finally:
            await self.abandon(resumed)

        close_session, sid_close = await self.open_session(server)
        try:
            sub_c = close_session.submit("s2")
            waiter = asyncio.create_task(sub_c.wait())
            await asyncio.sleep(0.1)
            self.assertFalse(waiter.done())
            await asyncio.wait_for(close_session.close(), 15)
            self.assertTrue(close_session.closed)
            with self.assertRaises(uat.UatCancelledError):
                await asyncio.wait_for(waiter, 15)
        finally:
            server.scenario.release.set()
            await self.abandon(close_session)
        resumed2, _ = await self.open_session(server, resume=sid_close)
        await self.abandon(resumed2)
        server.scenario.release.set()
        server.scenario.release.clear()

        unwaited, sid_unwaited = await self.open_session(server)
        try:
            before_unwaited = len(server.scenario.requests)
            unwaited.submit("s1")
            await wait_until(
                lambda: len(server.scenario.requests) > before_unwaited
            )
            await asyncio.wait_for(unwaited.close(), 15)
            self.assertTrue(unwaited.closed)
        finally:
            server.scenario.release.set()
            await self.abandon(unwaited)
        resumed3, _ = await self.open_session(server, resume=sid_unwaited)
        await self.abandon(resumed3)

    async def test_asyncio_waiter_cancellation_leaves_turn_and_session_usable(self) -> None:
        server = self.make_planned_server(
            rules={
                "dropped": {"kind": "gated", "text": "dropped-answer\0tail"},
            }
        )
        session, sid = await self.open_session(server)
        try:
            sub = session.submit("dropped")
            waiter = asyncio.create_task(sub.wait())
            await asyncio.sleep(0.1)
            self.assertFalse(waiter.done())
            waiter.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await waiter
            self.assertFalse(session.closed)
            with self.assertRaises(uat.UatInvalidError):
                await session.wait(sub)
            server.scenario.release.set()
            await wait_until(lambda: self.snapshot()["turn_finished"] == 1)
            next_sub = session.submit("next-after-drop")
            self.assertEqual(next_sub.id, 2)
            result = await asyncio.wait_for(next_sub, 15)
            self.assertEqual(result.text, "reply:next-after-drop")
        finally:
            server.scenario.release.set()
            await self.abandon(session)
        resumed, _ = await self.open_session(server, resume=sid)
        try:
            self.assertIn("dropped-answer\0tail", self.snapshot()["assistant_texts"])
        finally:
            await self.abandon(resumed)

    async def test_failed_turn_status_and_continuation(self) -> None:
        server = self.make_planned_server(
            rules={
                "boom": {
                    "kind": "error",
                    "status": 400,
                    "message": "the turn was cancelled",
                }
            }
        )
        session, sid = await self.open_session(server)
        try:
            sub1 = session.submit("boom")
            with self.assertRaises(uat.UatFailedError) as caught:
                await asyncio.wait_for(sub1, 15)
            self.assertEqual(caught.exception.status, uat.Status.FAILED)
            self.assertEqual(caught.exception.turn_id, 1)
            self.assertFalse(isinstance(caught.exception, uat.UatCancelledError))
            sub2 = session.submit("fine")
            self.assertEqual(sub2.id, 2)
            self.assertEqual((await sub2.wait()).text, "reply:fine")
            snap = self.snapshot()
            self.assertEqual(snap["pending"], 0)
            self.assertEqual(snap["sessions"][0]["head"], snap["max_sequence"])
        finally:
            await self.abandon(session)
        resumed, _ = await self.open_session(server, resume=sid)
        await self.abandon(resumed)

    async def test_unwaited_failure_close_reports_failed_once(self) -> None:
        for explicit in (True, False):
            with self.subTest(explicit=explicit):
                data = self.data_dir(f"unwaited-fail-{explicit}")
                sdata_server = self.make_planned_server(
                    planner=lambda req, body, sc: {
                        "kind": "error",
                        "status": 400,
                        "message": "the turn was cancelled",
                    },
                    data=data,
                )
                session = uat.Session.scope()
                self.addAsyncCleanup(self.abandon, session)
                closes = []
                orig_close = uat._ffi.session_close

                def observed_close(handle):
                    closes.append(handle)
                    return orig_close(handle)

                with mock.patch.object(
                    uat._ffi, "session_close", side_effect=observed_close
                ):
                    if explicit:
                        await session.open(
                            **self.open_kwargs(sdata_server, data=data)
                        )
                        try:
                            session.submit("unwaited")
                            await wait_until(
                                lambda: self.snapshot(
                                    data / "sessions.db"
                                )["turn_finished"] >= 1
                            )
                            with self.assertRaises(uat.UatFailedError) as caught:
                                await asyncio.wait_for(session.close(), 15)
                            self.assertEqual(
                                caught.exception.operation, "uat_v2_close"
                            )
                            self.assertEqual(
                                caught.exception.status, uat.Status.FAILED
                            )
                        finally:
                            await self.abandon(session)
                    else:
                        with self.assertRaises(uat.UatFailedError) as caught:
                            async with session:
                                await session.open(
                                    **self.open_kwargs(sdata_server, data=data)
                                )
                                session.submit("unwaited-scope")
                                await wait_until(
                                    lambda: self.snapshot(
                                        data / "sessions.db"
                                    )["turn_finished"] >= 1
                                )
                        self.assertEqual(caught.exception.status, uat.Status.FAILED)
                self.assertTrue(session.closed)
                self.assertEqual(len(closes), 1)
                with self.assertRaises(uat.UatInvalidError):
                    await session.close()
                self.check_db(data / "sessions.db")

    async def test_unknown_poisons_session_close_and_resume(self) -> None:
        server = self.make_planned_server()
        session, sid = await self.open_session(server)
        await session.close()
        self.exec_sql(
            "CREATE TRIGGER no_finish BEFORE INSERT ON events "
            "WHEN NEW.kind='turn_finished' "
            "BEGIN SELECT RAISE(ABORT,'no finish'); END"
        )
        before = self.snapshot()

        reopened, _ = await self.open_session(server, resume=sid)
        sub = reopened.submit("fault-injected")
        with self.assertRaises(uat.UatUnknownError) as caught:
            await asyncio.wait_for(sub, 15)
        self.assertEqual(caught.exception.status, uat.Status.UNKNOWN)
        self.assertEqual(caught.exception.operation, "uat_v2_wait")
        self.assertEqual(caught.exception.turn_id, 1)
        requests_before_retry = len(server.scenario.requests)
        with self.assertRaises(uat.UatUnknownError) as retry_err:
            reopened.submit("must-not-retry")
        self.assertEqual(retry_err.exception.operation, "uat_v2_submit")
        self.assertEqual(len(server.scenario.requests), requests_before_retry)
        with self.assertRaises(uat.UatUnknownError) as close_err:
            await asyncio.wait_for(reopened.close(), 15)
        self.assertEqual(close_err.exception.operation, "uat_v2_close")
        self.assertTrue(reopened.closed)
        self.check_db()
        after = self.snapshot()
        self.assertEqual(after["turn_finished"], 0)
        self.assertEqual(after["pending"], 0)
        self.assertEqual(after["sessions"][0]["head"], after["max_sequence"])
        self.assertGreater(after["max_sequence"], before["max_sequence"])
        with self.assertRaises(uat.UatFailedError):
            async with uat.Session.scope() as scope:
                await scope.open(**self.open_kwargs(server, resume=sid))

    async def test_worker_death_reports_unknown_and_keeps_database_intact(self) -> None:
        server = self.make_planned_server(
            rules={"die-now": {"kind": "kill"}}
        )
        session, sid = await self.open_session(server)
        try:
            first = await session.submit("before-crash").wait()
            self.assertEqual(first.text, "reply:before-crash")
            sub2 = session.submit("die-now")
            self.assertEqual(sub2.id, 2)
            with self.assertRaises(uat.UatUnknownError) as caught:
                await asyncio.wait_for(sub2, 15)
            self.assertEqual(caught.exception.status, uat.Status.UNKNOWN)
            self.assertEqual(caught.exception.turn_id, 2)
            with self.assertRaises(uat.UatUnknownError):
                session.submit("after-crash")
            with self.assertRaises(uat.UatUnknownError):
                await asyncio.wait_for(session.close(), 15)
            self.assertTrue(session.closed)
        finally:
            await self.abandon(session)
        self.check_db()
        self.assertEqual(self.snapshot()["turn_finished"], 1)
        with self.assertRaises(uat.UatFailedError):
            async with uat.Session.scope() as scope:
                await scope.open(**self.open_kwargs(server, resume=sid))

    async def test_in_process_readonly_sqlite_and_private_read_guard(self) -> None:
        server = self.make_planned_server()
        session, _ = await self.open_session(server, tools=uat.Tools.NONE)
        try:
            await session.submit("s-one").wait()
            await session.submit("s-two").wait()
            ro = sqlite3.connect(
                f"file:{self.data}/sessions.db?mode=ro", uri=True, timeout=5
            )
            try:
                ro.execute("PRAGMA query_only = ON")
                count = ro.execute(
                    "SELECT count(*) FROM events WHERE kind='turn_finished'"
                ).fetchone()[0]
                self.assertEqual(count, 2)
            finally:
                ro.close()
            await session.submit("s-three").wait()
        finally:
            await self.abandon(session)
        self.check_db()

        read_data = self.data_dir("read-guard-data")
        db_target = read_data / "sessions.db"
        os.symlink(db_target, self.cwd / "db-link")
        rules = {
            "read-proof": {
                "kind": "read",
                "path": "proof.txt",
                "expect": self.evidence,
                "then": "proof-read-ok",
            },
            "read-db-link": {
                "kind": "read",
                "path": "db-link",
                "then": "db-link-refused",
                "private_blocked": True,
            },
            "read-db-abs": {
                "kind": "read",
                "path": str(db_target),
                "then": "db-abs-refused",
                "private_blocked": True,
            },
            "read-key": {
                "kind": "read",
                "path": "key-link",
                "then": "key-refused",
                "private_blocked": True,
            },
        }
        server_read = self.make_planned_server(rules=rules, data=read_data)
        rs, rsid = await self.open_session(
            server_read, data=read_data, tools=uat.Tools.READ
        )
        try:
            r1 = await rs.submit("read-proof").wait()
            self.assertEqual(r1.text, "proof-read-ok")
            os.symlink(read_data / "sessions.key", self.cwd / "key-link")
            r2 = await rs.submit("read-db-link").wait()
            self.assertEqual((r2.id, r2.text), (2, "db-link-refused"))
            r3 = await rs.submit("read-db-abs").wait()
            self.assertEqual((r3.id, r3.text), (3, "db-abs-refused"))
            r4 = await rs.submit("read-key").wait()
            self.assertEqual((r4.id, r4.text), (4, "key-refused"))
        finally:
            await self.abandon(rs)
        self.check_db(read_data / "sessions.db")
        self.assertEqual(self.snapshot(read_data / "sessions.db")["turn_finished"], 4)
        resumed, _ = await self.open_session(
            server_read, data=read_data, tools=uat.Tools.READ, resume=rsid
        )
        await self.abandon(resumed)

    async def test_submit_frame_limits_and_invalid_options(self) -> None:
        server = self.make_planned_server()
        session, _ = await self.open_session(server)
        try:
            for bad in ("", "   ", "x" * (4 * 1024 * 1024)):
                with self.subTest(bad_len=len(bad)):
                    with self.assertRaises(uat.UatInvalidError) as caught:
                        session.submit(bad)
                    self.assertEqual(caught.exception.status, uat.Status.INVALID)
                    self.assertEqual(caught.exception.operation, "uat_v2_submit")
            with self.assertRaises(ValueError):
                session.submit("a\0b")
            with self.assertRaises(TypeError):
                session.submit(123)  # type: ignore[arg-type]
            self.assertEqual(len(server.scenario.requests), 0)

            overhead = len(
                json.dumps(
                    {"Submit": {"id": 1, "prompt": ""}}, separators=(",", ":")
                )
            )
            max_prompt = "x" * (4 * 1024 * 1024 - overhead)

            def big_rule(req, body, sc):
                return {"kind": "stall"}

            server.scenario.rules[max_prompt] = big_rule  # type: ignore[attr-defined]
            sub = session.submit(max_prompt)
            self.assertEqual(sub.id, 1)
            session.cancel(sub)
            try:
                raced = await asyncio.wait_for(sub.wait(), 20)
                self.assertEqual(raced.status, uat.Status.OK)
                self.assertEqual(raced.id, 1)
            except uat.UatCancelledError as exc:
                self.assertEqual(exc.turn_id, 1)
            server.scenario.release.set()
            server.scenario.release.clear()

            with self.assertRaises(uat.UatInvalidError) as over:
                session.submit("x" * (len(max_prompt) + 1))
            self.assertEqual(over.exception.status, uat.Status.INVALID)
            after = await session.submit("after-max").wait()
            self.assertEqual(after.id, 2)
            self.assertEqual(after.text, "reply:after-max")
        finally:
            await self.abandon(session)

    async def test_invalid_open_statuses_and_python_validation(self) -> None:
        server = self.make_planned_server()
        base = self.open_kwargs(server)
        for override in (
            {"cwd": "relative/cwd"},
            {"data": "relative/data"},
            {"tools": 2},
            {"model": ""},
            {"model": "   "},
        ):
            with self.subTest(override=override):
                async with uat.Session.scope() as scope:
                    with self.assertRaises(uat.UatInvalidError) as caught:
                        await scope.open(**{**base, **override})
                    self.assertEqual(caught.exception.status, uat.Status.INVALID)
                    self.assertEqual(caught.exception.operation, "uat_v2_open")
                self.assertTrue(scope.closed)
        for kwargs, exc_type in (
            ({"model": 123}, TypeError),
            ({"model": "a\0b"}, ValueError),
            ({"tools": -1}, ValueError),
            ({"tools": True}, TypeError),
            ({"tools": 2**32}, ValueError),
        ):
            async with uat.Session.scope() as scope:
                with self.assertRaises(exc_type):
                    await scope.open(**{**base, **kwargs})
        self.assertEqual(list(self.data.iterdir()), [])
        server.scenario.check()

    async def test_construction_rollbacks_and_close_cancel_retryability(self) -> None:
        server = self.make_planned_server(
            rules={"stall-c": {"kind": "stall"}}
        )
        loop = asyncio.get_running_loop()

        scope = uat.Session.scope()
        with mock.patch.object(
            threading, "Thread", side_effect=MemoryError("no thread")
        ):
            with self.assertRaises(MemoryError):
                await scope.open(**self.open_kwargs(server))
        with mock.patch.object(
            loop, "create_future", side_effect=MemoryError("no future")
        ):
            with self.assertRaises(MemoryError):
                await scope.open(**self.open_kwargs(server))
        with mock.patch.object(
            threading.Thread,
            "start",
            side_effect=RuntimeError("cannot launch"),
        ):
            with self.assertRaises(RuntimeError):
                await scope.open(**self.open_kwargs(server))
        self.assertEqual(list(self.data.iterdir()), [])
        await scope.open(**self.open_kwargs(server))
        try:
            sub = scope.submit("stall-c")
            with mock.patch.object(
                loop, "create_future", side_effect=MemoryError("no future")
            ):
                with self.assertRaises(MemoryError):
                    await scope.wait(sub)
            scope.cancel(sub)
            with self.assertRaises(uat.UatCancelledError):
                await asyncio.wait_for(scope.wait(sub), 15)
            server.scenario.release.set()
            server.scenario.release.clear()

            with mock.patch.object(
                loop, "create_future", side_effect=MemoryError("no future")
            ):
                with self.assertRaises(MemoryError):
                    await scope.close()
            self.assertFalse(scope.closed)
        finally:
            server.scenario.release.set()
            await self.abandon(scope)
        self.assertTrue(scope.closed)

        for failure_kind, expected_exc in (
            (uat.Status.FAILED, uat.UatFailedError),
            (uat.Status.UNKNOWN, uat.UatUnknownError),
            ("raise", RuntimeError),
        ):
            data = self.data_dir(f"cancel-fail-{failure_kind}")
            s2, _ = await self.open_session(server, data=data)
            try:
                sub2 = s2.submit("stall-c")
                server.scenario.request_seen.clear()
                wait_task = asyncio.create_task(sub2.wait())
                await asyncio.sleep(0.1)
                self.assertFalse(wait_task.done())
                calls = [0]
                orig_cancel = uat._ffi.session_cancel

                def flaky_cancel(handle, turn_id):
                    calls[0] += 1
                    if calls[0] == 1:
                        if failure_kind == "raise":
                            raise RuntimeError("cancel failed")
                        return int(failure_kind)
                    return orig_cancel(handle, turn_id)

                with mock.patch.object(
                    uat._ffi, "session_cancel", side_effect=flaky_cancel
                ):
                    with self.assertRaises(expected_exc):
                        await s2.close()
                self.assertFalse(s2.closed)
                await asyncio.wait_for(s2.close(), 15)
                self.assertTrue(s2.closed)
                try:
                    await asyncio.wait_for(wait_task, 15)
                except uat.UatCancelledError:
                    pass
            finally:
                server.scenario.release.set()
                await self.abandon(s2)
            server.scenario.release.clear()
        server.scenario.check()

    async def test_close_admission_benign_invalid_cancel_race_succeeds(self) -> None:
        server = self.make_planned_server(
            rules={"quick-finish": {"kind": "gated", "text": "done-quick"}}
        )
        session, _ = await self.open_session(server)
        try:
            sub = session.submit("quick-finish")
            wait_task = asyncio.create_task(sub.wait())
            await asyncio.sleep(0.05)
            orig_cancel = uat._ffi.session_cancel
            calls = [0]

            def invalid_once(handle, turn_id):
                calls[0] += 1
                if calls[0] == 1:
                    return int(uat.Status.INVALID)
                return orig_cancel(handle, turn_id)

            with mock.patch.object(
                uat._ffi, "session_cancel", side_effect=invalid_once
            ):
                close_task = asyncio.create_task(session.close())
                await asyncio.sleep(0.05)
                server.scenario.release.set()
                await asyncio.wait_for(close_task, 15)
            self.assertTrue(session.closed)
            self.assertTrue(wait_task.done())
            try:
                await wait_task
            except uat.UatCancelledError:
                pass
        finally:
            server.scenario.release.set()
            await self.abandon(session)

    async def test_copy_block_delays_close_and_buffer_freed_on_copy_error(self) -> None:
        server = self.make_planned_server()
        session, _ = await self.open_session(server)
        try:
            copy_started = threading.Event()
            copy_gate = threading.Event()
            string_at = uat._ffi.ctypes.string_at
            closes = []
            close_original = uat._ffi.session_close

            def blocking_string_at(ptr, size):
                copy_started.set()
                copy_gate.wait(10)
                return string_at(ptr, size)

            def observed_close(handle):
                closes.append(handle)
                return close_original(handle)

            sub = session.submit("copy-test")
            with mock.patch.object(
                uat._ffi.ctypes, "string_at", side_effect=blocking_string_at
            ), mock.patch.object(
                uat._ffi, "session_close", side_effect=observed_close
            ):
                wait_task = asyncio.create_task(sub.wait())
                await asyncio.to_thread(copy_started.wait, 5)
                close_task = asyncio.create_task(session.close())
                await asyncio.sleep(0.15)
                self.assertEqual(closes, [])
                self.assertFalse(session.closed)
                copy_gate.set()
                result = await asyncio.wait_for(wait_task, 15)
                self.assertEqual(result.text, "reply:copy-test")
                await asyncio.wait_for(close_task, 15)
            self.assertTrue(session.closed)
            self.assertEqual(len(closes), 1)
        finally:
            await self.abandon(session)

        session2, _ = await self.open_session(server)
        try:
            lib = uat._ffi.load()
            frees = []
            orig_free = lib.uat_v2_free

            def tracking_free(ptr, length):
                frees.append((ptr, length))
                return orig_free(ptr, length)

            sub2 = session2.submit("free-check")
            with mock.patch.object(
                lib, "uat_v2_free", side_effect=tracking_free
            ), mock.patch.object(
                uat._ffi.ctypes,
                "string_at",
                side_effect=RuntimeError("copy exploded"),
            ):
                with self.assertRaisesRegex(RuntimeError, "copy exploded"):
                    await asyncio.wait_for(sub2, 15)
            self.assertEqual(len(frees), 1)
            self.assertGreater(frees[0][1], 0)
            follow = await session2.submit("after-copy-error").wait()
            self.assertEqual(follow.text, "reply:after-copy-error")
        finally:
            await self.abandon(session2)

    async def test_explicit_close_then_scope_exit_and_double_close(self) -> None:
        server = self.make_planned_server()
        closes = []
        orig_close = uat._ffi.session_close

        def observed_close(handle):
            closes.append(handle)
            return orig_close(handle)

        with mock.patch.object(
            uat._ffi, "session_close", side_effect=observed_close
        ):
            session = uat.Session.scope()
            self.addAsyncCleanup(self.abandon, session)
            async with session:
                await session.open(**self.open_kwargs(server))
                self.assertEqual((await session.submit("hi")).text, "reply:hi")
                await session.close()
                self.assertTrue(session.closed)
            self.assertTrue(session.closed)
        self.assertEqual(len(closes), 1)
        with self.assertRaises(uat.UatInvalidError):
            await session.close()

    async def test_cancel_completion_race_typed_outcome_and_reusable_session(self) -> None:
        server = self.make_planned_server()
        session, sid = await self.open_session(server)
        try:
            cancelled_count = 0
            ok_count = 0
            for i in range(8):
                text = f"race-answer-{i}"
                prompt = f"race-prompt-{i}"
                server.scenario.rules[prompt] = {  # type: ignore[attr-defined]
                    "kind": "race",
                    "text": text,
                }
                before = len(server.scenario.requests)
                sub = session.submit(prompt)
                self.assertEqual(sub.id, i + 1)
                waiter = asyncio.create_task(sub.wait())
                await wait_until(
                    lambda b=before: len(server.scenario.requests) > b, 10
                )
                try:
                    session.cancel(sub)
                except uat.UatInvalidError:
                    pass
                try:
                    res = await asyncio.wait_for(waiter, 15)
                    self.assertEqual(res.id, sub.id)
                    self.assertEqual(res.status, uat.Status.OK)
                    self.assertEqual(res.text, text)
                    ok_count += 1
                except uat.UatCancelledError as exc:
                    self.assertEqual(exc.status, uat.Status.CANCELLED)
                    self.assertEqual(exc.turn_id, sub.id)
                    self.assertEqual(exc.operation, "uat_v2_wait")
                    cancelled_count += 1
                self.assertFalse(session.closed)
            await session.close()
            self.assertTrue(session.closed)
        finally:
            await self.abandon(session)
        self.assertTrue(session.closed)
        self.check_db()
        resumed, _ = await self.open_session(server, resume=sid)
        await self.abandon(resumed)

    async def test_overlap_submit_and_wait_between_native_and_python_cleanup(self) -> None:
        server = self.make_planned_server()
        session, _ = await self.open_session(server)
        native_wait_done = threading.Event()
        release_cleanup = threading.Event()
        orig_wait = uat._ffi.session_wait
        calls = [0]

        def paused_cleanup_wait(handle, turn_id):
            result = orig_wait(handle, turn_id)
            calls[0] += 1
            if calls[0] == 1:
                native_wait_done.set()
                release_cleanup.wait(10)
            return result

        try:
            sub1 = session.submit("overlap-first")
            self.assertEqual(sub1.id, 1)
            with mock.patch.object(
                uat._ffi, "session_wait", side_effect=paused_cleanup_wait
            ):
                wait1_task = asyncio.create_task(session.wait(sub1))
                await asyncio.to_thread(native_wait_done.wait, 10)
                sub2 = session.submit("overlap-second")
                self.assertEqual(sub2.id, 2)
                wait2_task = asyncio.create_task(session.wait(sub2))
                await asyncio.sleep(0.05)
                self.assertFalse(wait2_task.done())
                release_cleanup.set()
            res1 = await asyncio.wait_for(wait1_task, 15)
            res2 = await asyncio.wait_for(wait2_task, 15)
            self.assertEqual(res1, uat.TurnResult(1, uat.Status.OK, "reply:overlap-first"))
            self.assertEqual(res2, uat.TurnResult(2, uat.Status.OK, "reply:overlap-second"))
        finally:
            release_cleanup.set()
            await self.abandon(session)
        self.assertTrue(session.closed)

    async def _run_unclaimed_close_barrier(
        self,
        failure_kind,
        *,
        explicit: bool,
    ) -> dict:
        tag = "invalid" if failure_kind is None else str(failure_kind)
        data = self.data_dir(f"unclaimed-{explicit}-{tag}")
        server = self.make_planned_server(
            rules={
                "gated-turn": {
                    "kind": "gated",
                    "text": "late-ok",
                    "tolerant": True,
                }
            },
            data=data,
        )
        session = uat.Session.scope()
        self.addAsyncCleanup(self.abandon, session)

        owner_barrier = threading.Barrier(2)
        orig_resolve = uat._resolve_thread_safe
        orig_cancel = uat._ffi.session_cancel
        orig_close = uat._ffi.session_close
        orig_wait = uat._ffi.session_wait
        native_waits = []
        native_closes = []
        cancel_calls = []
        fault_used = [False]
        holder = {}

        def resolve_then_pause_owner(loop, future, outcome):
            delivered = orig_resolve(loop, future, outcome)
            if isinstance(outcome, uat._OpenOutcome):
                try:
                    owner_barrier.wait(timeout=5)
                except threading.BrokenBarrierError:
                    pass
            return delivered

        def injected_cancel(handle, turn_id):
            cancel_calls.append(turn_id)
            if not fault_used[0]:
                fault_used[0] = True
                if failure_kind == "raise":
                    raise RuntimeError("injected cancel exception")
                if failure_kind is None:
                    return int(uat.Status.INVALID)
                return int(failure_kind)
            return orig_cancel(handle, turn_id)

        def tracked_wait(handle, turn_id):
            native_waits.append(turn_id)
            return orig_wait(handle, turn_id)

        def tracked_close(handle):
            native_closes.append(handle)
            return orig_close(handle)

        first_error = None
        retry_error = None
        waiter_outcome = None

        with mock.patch.object(
            uat, "_resolve_thread_safe", side_effect=resolve_then_pause_owner
        ), mock.patch.object(
            uat._ffi, "session_cancel", side_effect=injected_cancel
        ), mock.patch.object(
            uat._ffi, "session_wait", side_effect=tracked_wait
        ), mock.patch.object(
            uat._ffi, "session_close", side_effect=tracked_close
        ):
            try:
                if explicit:
                    await session.open(**self.open_kwargs(server, data=data))
                    sub = session.submit("gated-turn")
                    self.assertEqual(sub.id, 1)
                    holder["sub"] = sub
                    holder["wait_task"] = asyncio.create_task(sub.wait())
                    await wait_until(lambda: len(session._waits) == 1, 5)
                    self.assertIsNone(session._active_wait)
                    self.assertEqual(native_waits, [])
                    close_task = asyncio.create_task(session.close())
                else:

                    async def scope_body():
                        async with session:
                            await session.open(
                                **self.open_kwargs(server, data=data)
                            )
                            sub = session.submit("gated-turn")
                            holder["sub"] = sub
                            holder["wait_task"] = asyncio.create_task(sub.wait())
                            await wait_until(
                                lambda: len(session._waits) == 1, 5
                            )
                            self.assertIsNone(session._active_wait)
                            self.assertEqual(native_waits, [])

                    close_task = asyncio.create_task(scope_body())

                await wait_until(
                    lambda: close_task.done() or session._close_record is not None,
                    5,
                )
                await asyncio.to_thread(owner_barrier.wait, 5)
                if not close_task.done():
                    server.scenario.release.set()
                    await asyncio.wait_for(close_task, 10)
                try:
                    await close_task
                except BaseException as exc:
                    first_error = exc
                closed_after_first = session.closed
                closes_after_first = list(native_closes)

                if not session.closed:
                    try:
                        await asyncio.wait_for(session.close(), 10)
                    except BaseException as exc:
                        retry_error = exc

                wait_task = holder.get("wait_task")
                if wait_task is not None:
                    try:
                        waiter_outcome = await asyncio.wait_for(wait_task, 10)
                    except BaseException as exc:
                        waiter_outcome = exc
            finally:
                try:
                    owner_barrier.abort()
                except Exception:
                    pass
                server.scenario.release.set()
                await self.abandon(session)

        expected_exc = {
            int(uat.Status.FAILED): uat.UatFailedError,
            int(uat.Status.UNKNOWN): uat.UatUnknownError,
            "raise": RuntimeError,
            None: None,
        }[failure_kind]
        return {
            "expected_exc": expected_exc,
            "expected_status": (
                None if failure_kind in (None, "raise") else int(failure_kind)
            ),
            "first_error": first_error,
            "closed_after_first": closed_after_first,
            "closes_after_first": closes_after_first,
            "retry_error": retry_error,
            "closed_final": session.closed,
            "native_close_count": len(native_closes),
            "cancel_calls": list(cancel_calls),
            "native_waits": list(native_waits),
            "waiter_outcome": waiter_outcome,
        }

    async def test_unclaimed_wait_close_cancel_failure_is_retryable(self) -> None:
        for explicit in (True, False):
            for failure_kind in (int(uat.Status.FAILED), int(uat.Status.UNKNOWN), "raise"):
                with self.subTest(explicit=explicit, failure_kind=failure_kind):
                    out = await self._run_unclaimed_close_barrier(
                        failure_kind, explicit=explicit
                    )
                    first_error = out["first_error"]
                    self.assertIsInstance(first_error, out["expected_exc"])
                    if out["expected_status"] is not None:
                        self.assertEqual(first_error.status, out["expected_status"])
                        self.assertEqual(first_error.operation, "uat_v2_cancel")
                        self.assertEqual(first_error.turn_id, 1)
                    else:
                        self.assertEqual(str(first_error), "injected cancel exception")
                    self.assertFalse(out["closed_after_first"])
                    self.assertEqual(out["closes_after_first"], [])
                    self.assertIsNone(out["retry_error"])
                    self.assertTrue(out["closed_final"])
                    self.assertEqual(out["native_close_count"], 1)
                    self.assertGreaterEqual(len(out["cancel_calls"]), 2)
                    self.assertEqual(len(out["native_waits"]), 1)
                    self.assertIsInstance(out["waiter_outcome"], uat.UatCancelledError)
                    self.assertEqual(out["waiter_outcome"].turn_id, 1)

    async def test_unclaimed_wait_close_invalid_cancel_proceeds(self) -> None:
        out = await self._run_unclaimed_close_barrier(None, explicit=True)
        self.assertIsNone(out["first_error"])
        self.assertTrue(out["closed_after_first"])
        self.assertIsNone(out["retry_error"])
        self.assertTrue(out["closed_final"])
        self.assertEqual(out["native_close_count"], 1)
        self.assertEqual(len(out["native_waits"]), 1)
        self.assertEqual(
            out["waiter_outcome"],
            uat.TurnResult(1, uat.Status.OK, "late-ok"),
        )

    async def test_turn_id_preserved_on_lifetime_guard_errors(self) -> None:
        server = self.make_planned_server(
            rules={"active-two": {"kind": "stall"}}
        )

        session, _ = await self.open_session(server)
        sub1 = session.submit("first-known")
        self.assertEqual(sub1.id, 1)
        r1 = await asyncio.wait_for(sub1, 15)
        self.assertEqual(r1.text, "reply:first-known")
        with self.assertRaises(uat.UatInvalidError) as idle_cancel:
            session.cancel()
        self.assertIsNone(idle_cancel.exception.turn_id)
        await session.close()
        self.assertTrue(session.closed)

        for coro_or_fn in (
            lambda: session.wait(sub1),
            lambda: sub1.wait(),
            lambda: session.wait(sub1.id),
        ):
            with self.assertRaises(uat.UatInvalidError) as caught:
                await coro_or_fn()
            self.assertEqual(caught.exception.turn_id, sub1.id)
            self.assertEqual(caught.exception.status, uat.Status.INVALID)
            self.assertEqual(caught.exception.operation, "uat_v2_wait")

        for fn in (
            lambda: session.cancel(sub1),
            lambda: sub1.cancel(),
            lambda: session.cancel(sub1.id),
        ):
            with self.assertRaises(uat.UatInvalidError) as caught:
                fn()
            self.assertEqual(caught.exception.turn_id, sub1.id)
            self.assertEqual(caught.exception.status, uat.Status.INVALID)
            self.assertEqual(caught.exception.operation, "uat_v2_cancel")

        with self.assertRaises(uat.UatInvalidError) as no_id:
            session.cancel()
        self.assertIsNone(no_id.exception.turn_id)

        other_data = self.data_dir("other-for-turn-id")
        other_server = self.make_planned_server(data=other_data)
        other_session, _ = await self.open_session(
            other_server, data=other_data
        )
        other_sub = other_session.submit("foreign")
        await self.abandon(other_session)
        with self.assertRaises(uat.UatInvalidError) as foreign:
            await session.wait(other_sub)
        self.assertIsNone(foreign.exception.turn_id)

        fresh = uat.Session.scope()
        with self.assertRaises(uat.UatInvalidError) as pre_wait:
            await fresh.wait(5)
        self.assertEqual(pre_wait.exception.turn_id, 5)
        self.assertEqual(pre_wait.exception.operation, "uat_v2_wait")
        with self.assertRaises(uat.UatInvalidError) as pre_cancel:
            fresh.cancel(7)
        self.assertEqual(pre_cancel.exception.turn_id, 7)
        with self.assertRaises(uat.UatInvalidError) as pre_default:
            fresh.cancel()
        self.assertIsNone(pre_default.exception.turn_id)

        close_entered = threading.Event()
        close_gate = threading.Event()
        orig_close = uat._ffi.session_close

        def gated_close(handle):
            close_entered.set()
            close_gate.wait(10)
            return orig_close(handle)

        closing_session, _ = await self.open_session(
            server, data=self.data_dir("closing-turn-id")
        )
        self.addAsyncCleanup(self.abandon, closing_session)
        server.scenario.release.set()
        server.scenario.release.clear()
        try:
            sub2 = closing_session.submit("active-two")
            self.assertEqual(sub2.id, 1)
            with mock.patch.object(
                uat._ffi, "session_close", side_effect=gated_close
            ):
                close_task = asyncio.create_task(closing_session.close())
                await asyncio.to_thread(close_entered.wait, 5)
                self.assertFalse(closing_session.closed)
                with self.assertRaises(uat.UatInvalidError) as mid_wait:
                    await closing_session.wait(sub2)
                self.assertEqual(mid_wait.exception.turn_id, sub2.id)
                with self.assertRaises(uat.UatInvalidError) as mid_cancel:
                    closing_session.cancel(sub2)
                self.assertEqual(mid_cancel.exception.turn_id, sub2.id)
                with self.assertRaises(uat.UatInvalidError) as mid_cancel_method:
                    sub2.cancel()
                self.assertEqual(mid_cancel_method.exception.turn_id, sub2.id)
                close_gate.set()
                await asyncio.wait_for(close_task, 15)
            self.assertTrue(closing_session.closed)
            with self.assertRaises(uat.UatInvalidError) as after_sub2:
                await closing_session.wait(sub2)
            self.assertEqual(after_sub2.exception.turn_id, sub2.id)
        finally:
            close_gate.set()
            server.scenario.release.set()
            await self.abandon(closing_session)
        server.scenario.check()

    async def test_session_sigint_open_retry_probe(self) -> None:
        data = await self.run_session_probe("session-sigint-open-retry")
        self.assertTrue(data["interrupted"])
        self.assertTrue(data["ident_none"])
        self.assertTrue(data["alive_false"])
        self.assertEqual(data["calls_before_retry"], [])
        self.assertEqual(data["calls_after_retry"], ["open"])
        self.assertEqual(data["calls_after_delayed"], ["open"])
        self.assertEqual(data["calls_final"], ["open", "close"])
        self.assertEqual(data["closes"], [777])
        self.assertTrue(data["joined"])
        self.assertTrue(data["closed_after_retry"])

    async def test_session_seven_open_interruptions_probe(self) -> None:
        data = await self.run_session_probe("session-seven-open-interruptions")
        self.assertEqual(len(data["cases"]), 7)
        for case in data["cases"]:
            with self.subTest(case=case["name"]):
                self.assertIn(
                    case["exception"], ("KeyboardInterrupt", "CancelledError")
                )
                self.assertTrue(case["closed_after"])
                self.assertEqual(case["closes"], [[True, 0]])
                self.assertTrue(case["owner_worker"])

    async def test_session_loop_close_probes(self) -> None:
        opened = await self.run_session_probe("session-loop-close-open")
        self.assertTrue(opened["queued"])
        self.assertFalse(opened["closed_before"])
        self.assertTrue(opened["disposed"])
        self.assertEqual(opened["closes"], [777])
        self.assertTrue(opened["loop_closed"])
        self.assertTrue(opened["joined"])

        waiting = await self.run_session_probe("session-loop-close-wait")
        self.assertTrue(waiting["wait_entered"])
        self.assertEqual(waiting["closes_before_release"], [])
        self.assertEqual(waiting["closes_while_waiting"], [])
        self.assertTrue(waiting["disposed_after_wait"])
        self.assertEqual(waiting["closes"], [777])
        self.assertTrue(waiting["joined"])

    async def test_session_close_interruption_matrix_probe(self) -> None:
        data = await self.run_session_probe(
            "session-close-interruption-matrix"
        )
        self.assertEqual(len(data["cases"]), 16)
        for case in data["cases"]:
            with self.subTest(
                runner=case["runner"],
                explicit=case["explicit"],
                position=case["position"],
            ):
                self.assertTrue(case["injected"])
                expected = (
                    "KeyboardInterrupt"
                    if case["runner"] == "raw"
                    else "CancelledError"
                )
                self.assertEqual(case["exception"], expected)
                self.assertTrue(case["closed_after"])
                self.assertEqual(case["closes"], [[True, 0]])
                self.assertTrue(case["owner_worker"])

    async def test_session_close_cancel_failures_probe(self) -> None:
        data = await self.run_session_probe("session-close-cancel-failures")
        self.assertEqual(len(data["cases"]), 6)
        expected = {
            "non_ok_failed": ("UatFailedError", 2),
            "non_ok_unknown": ("UatUnknownError", 5),
            "exception": ("RuntimeError", None),
        }
        for case in data["cases"]:
            with self.subTest(
                explicit=case["explicit"], failure=case["failure"]
            ):
                exception_name, status = expected[case["failure"]]
                self.assertEqual(case["first_exception"], exception_name)
                self.assertEqual(case["first_status"], status)
                self.assertGreaterEqual(case["cancel_calls"], 2)
                self.assertFalse(case["closed_after_failure"])
                self.assertTrue(case["retry_closed"])
                self.assertTrue(case["closed_final"])
                self.assertEqual(case["closes"], [[True, 0]])

    async def test_session_close_failure_race_probe(self) -> None:
        data = await self.run_session_probe("session-close-failure-race")
        self.assertEqual(len(data["cases"]), 4)
        for case in data["cases"]:
            with self.subTest(
                explicit=case["explicit"], delayed=case["delayed"]
            ):
                self.assertEqual(case["exception"], "UatUnknownError")
                self.assertEqual(case["status"], int(uat.Status.UNKNOWN))
                self.assertTrue(case["closed"])
                self.assertTrue(case["reported"])
                self.assertEqual(
                    case["closes"], [[True, int(uat.Status.UNKNOWN)]]
                )

    async def test_session_heartbeat_probes(self) -> None:
        for mode in ("session-heartbeat-before", "session-heartbeat-after"):
            with self.subTest(mode=mode):
                data = await self.run_session_probe(mode)
                self.assertEqual(data["mode"], mode)
                self.assertTrue(data["cancelled"])
                self.assertTrue(data["task_cancelled"])
                self.assertEqual(data["closes"], [4242])
                self.assertTrue(data["same_worker"])
                self.assertEqual(data["thread_launches"], 1)
                self.assertLess(data["max_gap"], 0.1)
                self.assertGreater(data["ticks"], 5)

        waited = await self.run_session_probe("session-wait-heartbeat")
        self.assertTrue(waited["waiter_cancelled"])
        self.assertTrue(waited["close_cancelled"])
        self.assertTrue(waited["closed_after"])
        self.assertEqual(waited["closes"], [4242])
        self.assertIn(1, waited["cancels"])
        self.assertTrue(waited["same_worker"])
        self.assertEqual(waited["thread_launches"], 1)
        self.assertLess(waited["max_gap"], 0.1)
        self.assertGreater(waited["ticks"], 5)


if __name__ == "__main__":
    unittest.main()
