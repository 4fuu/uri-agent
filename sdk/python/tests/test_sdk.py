"""Offline tests for the experimental Python wrapper over uat-ffi."""

from __future__ import annotations

import asyncio
import copy
import json
import os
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


async def wait_event(event, timeout: float = 10.0) -> None:
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout
    while not event.is_set():
        if loop.time() >= deadline:
            raise AssertionError("timed out waiting for fixture event")
        await asyncio.sleep(0.01)


class SdkTestCase(unittest.IsolatedAsyncioTestCase):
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
        }
        patch = mock.patch.dict(os.environ, env, clear=False)
        patch.start()
        self.addCleanup(patch.stop)

    def make_server(self, mode: str) -> FixtureServer:
        scenario = Scenario(
            mode,
            cwd=self.cwd,
            data=self.data,
            evidence=self.evidence,
        )
        server = FixtureServer(scenario)
        self.addCleanup(scenario.check)
        self.addCleanup(server.close)
        return server

    def turn_options(
        self,
        server: FixtureServer,
        *,
        tools: uat.Tools = uat.Tools.NONE,
        prompt: str = "hello",
        **overrides,
    ) -> dict:
        options = {
            "model": "fixture",
            "endpoint": server.endpoint,
            "key": "offline-fixture",
            "cwd": self.cwd,
            "data": self.data,
            "prompt": prompt,
            "tools": tools,
        }
        options.update(overrides)
        return options

    async def start_turn(
        self,
        server: FixtureServer,
        *,
        tools: uat.Tools = uat.Tools.NONE,
        prompt: str = "hello",
        **overrides,
    ) -> uat.Turn:
        turn = uat.Turn.scope()
        await turn.start(
            **self.turn_options(
                server, tools=tools, prompt=prompt, **overrides
            )
        )
        return turn

    async def abandon(self, turn: uat.Turn) -> None:
        if not turn.closed:
            try:
                await turn.close()
            except Exception:
                pass

    async def run_probe(self, mode: str) -> dict:
        result = await asyncio.to_thread(
            subprocess.run,
            [
                sys.executable,
                str(Path(__file__).with_name("process_probe.py")),
                mode,
            ],
            capture_output=True,
            text=True,
            timeout=60,
        )
        if result.returncode != 0:
            raise AssertionError(
                f"probe {mode} failed: {result.stderr or result.stdout}"
            )
        lines = [line for line in result.stdout.splitlines() if line.strip()]
        return json.loads(lines[-1])

    def db_snapshot(self) -> dict:
        result = subprocess.run(
            [
                sys.executable,
                str(Path(__file__).with_name("db_tool.py")),
                "query",
                str(self.data / "sessions.db"),
            ],
            capture_output=True,
            text=True,
        )
        if result.returncode != 0:
            raise AssertionError(
                f"database query failed: {result.stderr or result.stdout}"
            )
        return json.loads(result.stdout)

    def event_kinds(self) -> list[str]:
        return self.db_snapshot()["kinds"]

    async def wait_for_completed_snapshot(
        self, text: str, timeout: float = 10.0
    ) -> dict:
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        while True:
            snapshot = self.db_snapshot()
            if (
                "turn_finished" in snapshot["kinds"]
                and text in snapshot["assistant_texts"]
            ):
                return snapshot
            if loop.time() >= deadline:
                raise AssertionError(
                    "timed out waiting for completed assistant text"
                )
            await asyncio.sleep(0.02)

    async def test_tool_turn_returns_answer_and_persists(self) -> None:
        server = self.make_server("tool")
        async with uat.Turn.scope() as turn:
            await turn.start(
                **self.turn_options(
                    server,
                    tools=uat.Tools.READ,
                    prompt="tool run please",
                )
            )
            answer = await asyncio.wait_for(turn.wait(), 10)
            self.assertEqual(answer, "done\0ok")
            snapshot = self.db_snapshot()
            kinds = snapshot["kinds"]
            texts = snapshot["assistant_texts"]
            self.assertEqual(kinds.count("tool_call"), 1)
            self.assertEqual(kinds.count("tool_result"), 1)
            self.assertEqual(kinds.count("turn_finished"), 1)
            self.assertEqual(kinds[-1], "turn_finished")
            self.assertIn("done\0ok", texts)
            with self.assertRaises(uat.UatInvalidError):
                await turn.wait()
        self.assertEqual(len(server.scenario.requests), 2)
        self.assertTrue(turn.closed)
        self.assertEqual(self.data.stat().st_mode & 0o777, 0o700)
        self.assertTrue((self.data / "sessions.key").is_file())
        self.assertTrue((self.data / "sessions.db").is_file())
        self.assertFalse((self.data / "config").exists())
        self.assertEqual(list(self.home.iterdir()), [])
        server.scenario.check()

    async def test_read_tool_is_hidden_when_not_selected(self) -> None:
        server = self.make_server("tool_disabled")
        turn = await self.start_turn(
            server,
            tools=uat.Tools.NONE,
            prompt="tool run please",
        )
        try:
            answer = await asyncio.wait_for(turn, 10)
            self.assertEqual(answer, "done\0ok")
            kinds = self.event_kinds()
            self.assertEqual(kinds.count("tool_call"), 1)
            self.assertEqual(kinds.count("tool_result"), 1)
            self.assertEqual(kinds.count("turn_finished"), 1)
            await turn.close()
        finally:
            await self.abandon(turn)
        server.scenario.check()

    async def test_immediate_cancel_is_typed_and_close_succeeds(self) -> None:
        server = self.make_server("stall")
        turn = await self.start_turn(server, prompt="cancel immediately")
        try:
            turn.cancel()
            turn.cancel()
            with self.assertRaises(uat.UatCancelledError) as caught:
                await asyncio.wait_for(turn.wait(), 10)
            self.assertEqual(caught.exception.status, uat.Status.CANCELLED)
            await turn.close()
        finally:
            await self.abandon(turn)
        self.assertTrue(turn.closed)
        server.scenario.check()

    async def test_in_flight_cancel_is_typed_and_close_succeeds(self) -> None:
        server = self.make_server("stall")
        turn = await self.start_turn(server, prompt="cancel in flight")
        try:
            await wait_event(server.scenario.request_seen)
            waiter = asyncio.create_task(turn.wait())
            await asyncio.sleep(0.05)
            turn.cancel()
            with self.assertRaises(uat.UatCancelledError) as caught:
                await asyncio.wait_for(waiter, 10)
            self.assertEqual(caught.exception.status, uat.Status.CANCELLED)
            kinds = self.event_kinds()
            self.assertEqual(kinds.count("turn_finished"), 1)
            self.assertEqual(kinds[-1], "turn_finished")
            await turn.close()
        finally:
            await self.abandon(turn)
        self.assertTrue(turn.closed)
        server.scenario.check()

    async def test_failed_wait_preserves_native_failed_status(self) -> None:
        server = self.make_server("failure")
        turn = await self.start_turn(server, prompt="fail please")
        try:
            with self.assertRaises(uat.UatFailedError) as caught:
                await asyncio.wait_for(turn.wait(), 10)
            self.assertEqual(caught.exception.status, uat.Status.FAILED)
            self.assertNotIsInstance(caught.exception, uat.UatCancelledError)
            kinds = self.event_kinds()
            self.assertEqual(kinds.count("turn_finished"), 1)
            self.assertEqual(kinds[-1], "turn_finished")
            await turn.close()
        finally:
            await self.abandon(turn)
        self.assertTrue(turn.closed)
        server.scenario.check()

    async def test_cancelled_asyncio_waiter_does_not_cancel_turn(self) -> None:
        server = self.make_server("gated_simple")
        turn = await self.start_turn(server, prompt="finish after waiter drop")
        try:
            await wait_event(server.scenario.request_seen)
            waiter = asyncio.create_task(turn.wait())
            await asyncio.sleep(0.05)
            waiter.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await waiter
            self.assertFalse(turn.closed)
            with self.assertRaises(uat.UatInvalidError):
                await turn.wait()
            server.scenario.release.set()
            snapshot = await self.wait_for_completed_snapshot("dropped-waiter\0ok")
            self.assertIn("dropped-waiter\0ok", snapshot["assistant_texts"])
            await turn.close()
        finally:
            await self.abandon(turn)
        self.assertTrue(turn.closed)
        server.scenario.check()

    async def test_close_while_wait_in_flight_cancels_and_joins(self) -> None:
        server = self.make_server("stall")
        turn = await self.start_turn(server, prompt="close during wait")
        try:
            await wait_event(server.scenario.request_seen)
            waiter = asyncio.create_task(turn.wait())
            await asyncio.sleep(0.05)
            await asyncio.wait_for(turn.close(), 10)
            with self.assertRaises(uat.UatCancelledError) as caught:
                await asyncio.wait_for(waiter, 10)
            self.assertEqual(caught.exception.status, uat.Status.CANCELLED)
        finally:
            await self.abandon(turn)
        self.assertTrue(turn.closed)
        self.assertFalse(
            any(t.name == "uat-ffi-wait" and t.is_alive() for t in threading.enumerate())
        )
        with self.assertRaises(uat.UatInvalidError):
            await turn.close()
        server.scenario.check()

    async def test_turn_cannot_be_constructed_or_copied(self) -> None:
        with self.assertRaises(TypeError):
            uat.Turn(123)
        with self.assertRaises(TypeError):
            uat.Turn()
        server = self.make_server("stall")
        turn = await self.start_turn(server, prompt="ownership check")
        try:
            with self.assertRaises(TypeError):
                copy.copy(turn)
            with self.assertRaises(TypeError):
                copy.deepcopy(turn)
            await turn.close()
        finally:
            await self.abandon(turn)
        self.assertTrue(turn.closed)
        server.scenario.check()

    async def test_wait_and_close_do_not_launch_new_threads(self) -> None:
        server = self.make_server("stall")
        turn = await self.start_turn(server, prompt="owner worker only")
        try:
            await wait_event(server.scenario.request_seen)
            with mock.patch.object(
                threading.Thread,
                "start",
                side_effect=RuntimeError("no new worker thread"),
            ):
                turn.cancel()
                with self.assertRaises(uat.UatCancelledError):
                    await asyncio.wait_for(turn.wait(), 10)
                await asyncio.wait_for(turn.close(), 10)
        finally:
            await self.abandon(turn)
        self.assertTrue(turn.closed)
        server.scenario.check()

    async def test_failed_start_launch_creates_no_handle_or_session(self) -> None:
        server = self.make_server("stall")
        turn = uat.Turn.scope()
        with mock.patch.object(
            threading.Thread,
            "start",
            side_effect=RuntimeError("cannot start worker"),
        ):
            with self.assertRaises(RuntimeError):
                await turn.start(
                    **self.turn_options(server, prompt="failed start launch")
                )
        self.assertEqual(list(self.data.iterdir()), [])
        self.assertEqual(len(server.scenario.requests), 0)
        await turn.start(**self.turn_options(server, prompt="retry start launch"))
        try:
            await asyncio.wait_for(turn.close(), 10)
        finally:
            await self.abandon(turn)
        self.assertTrue(turn.closed)
        server.scenario.check()

    async def test_cancelled_start_disposes_handle_without_new_thread(self) -> None:
        server = self.make_server("stall")
        start_original = uat._ffi.start
        close_original = uat._ffi.close
        entered = threading.Event()
        gate = threading.Event()
        handles = []
        closes = []

        def delayed_start(*args):
            result = start_original(*args)
            handles.append(result[1])
            entered.set()
            gate.wait(10)
            return result

        def observed_close(handle):
            closes.append(handle)
            return close_original(handle)

        async def scope_body():
            async with uat.Turn.scope() as turn:
                await turn.start(
                    **self.turn_options(server, prompt="cancel start disposal")
                )

        with mock.patch.object(
            uat._ffi, "start", side_effect=delayed_start
        ), mock.patch.object(uat._ffi, "close", side_effect=observed_close):
            task = asyncio.create_task(scope_body())
            try:
                await wait_event(entered)
                await wait_event(server.scenario.request_seen)
                task.cancel()
                await asyncio.sleep(0)
                task.cancel()
                await asyncio.sleep(0)
                with mock.patch.object(
                    threading.Thread,
                    "start",
                    side_effect=RuntimeError("cannot start worker"),
                ):
                    gate.set()
                    with self.assertRaises(asyncio.CancelledError):
                        await asyncio.wait_for(task, 10)
            finally:
                gate.set()
                if not task.done():
                    await asyncio.gather(task, return_exceptions=True)
        self.assertEqual(len(handles), 1)
        self.assertEqual(closes, handles)
        self.assertTrue(task.cancelled())
        server.scenario.check()

    async def test_cancelled_close_drains_disposal_and_reraises_cancel(self) -> None:
        server = self.make_server("stall")
        turn = await self.start_turn(server, prompt="cancel close success")
        close_original = uat._ffi.close
        entered = threading.Event()
        gate = threading.Event()
        closes = []

        def slow_close(handle):
            entered.set()
            gate.wait(10)
            closes.append(handle)
            return close_original(handle)

        close_task = None
        try:
            with mock.patch.object(uat._ffi, "close", side_effect=slow_close):
                close_task = asyncio.create_task(turn.close())
                await wait_event(entered)
                close_task.cancel()
                await asyncio.sleep(0.01)
                close_task.cancel()
                await asyncio.sleep(0.01)
                self.assertFalse(close_task.done())
                self.assertFalse(turn.closed)
                with self.assertRaises(uat.UatInvalidError):
                    turn.cancel()
                with self.assertRaises(uat.UatInvalidError):
                    await turn.close()
                gate.set()
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(close_task, 10)
                self.assertTrue(close_task.cancelled())
                self.assertTrue(turn.closed)
            self.assertEqual(len(closes), 1)
        finally:
            gate.set()
            if close_task is not None and not close_task.done():
                await asyncio.gather(close_task, return_exceptions=True)
            await self.abandon(turn)
        with self.assertRaises(uat.UatInvalidError):
            await turn.close()
        server.scenario.check()

    async def test_cancelled_close_preserves_native_close_failure(self) -> None:
        server = self.make_server("fault_close")
        turn = await self.start_turn(server, prompt="cancel close failure")
        close_original = uat._ffi.close
        entered = threading.Event()
        gate = threading.Event()
        closes = []

        def slow_close(handle):
            entered.set()
            gate.wait(10)
            closes.append(handle)
            return close_original(handle)

        close_task = None
        try:
            await wait_event(server.scenario.request_seen)
            with mock.patch.object(uat._ffi, "close", side_effect=slow_close):
                close_task = asyncio.create_task(turn.close())
                await wait_event(entered)
                close_task.cancel()
                await asyncio.sleep(0.01)
                self.assertFalse(close_task.done())
                self.assertFalse(turn.closed)
                gate.set()
                with self.assertRaises(uat.UatFailedError) as caught:
                    await asyncio.wait_for(close_task, 10)
                self.assertEqual(caught.exception.status, uat.Status.FAILED)
                self.assertFalse(close_task.cancelled())
                self.assertTrue(turn.closed)
            self.assertEqual(len(closes), 1)
        finally:
            gate.set()
            if close_task is not None and not close_task.done():
                await asyncio.gather(close_task, return_exceptions=True)
            await self.abandon(turn)
        with self.assertRaises(uat.UatInvalidError):
            await turn.close()
        server.scenario.check()

    async def test_construction_failure_rolls_back_start(self) -> None:
        server = self.make_server("stall")
        turn = uat.Turn.scope()
        loop = asyncio.get_running_loop()
        options = self.turn_options(server, prompt="start construction failure")
        for target in ("thread", "future"):
            with self.subTest(target=target):
                if target == "thread":
                    patcher = mock.patch.object(
                        threading, "Thread", side_effect=MemoryError("no thread")
                    )
                else:
                    patcher = mock.patch.object(
                        loop, "create_future", side_effect=MemoryError("no future")
                    )
                with patcher:
                    with self.assertRaises(MemoryError):
                        await turn.start(**options)
                self.assertEqual(list(self.data.iterdir()), [])
        await turn.start(**self.turn_options(server, prompt="start retry"))
        try:
            await asyncio.wait_for(turn.close(), 10)
        finally:
            await self.abandon(turn)
        self.assertTrue(turn.closed)
        server.scenario.check()

    async def test_construction_failure_rolls_back_wait(self) -> None:
        server = self.make_server("stall")
        turn = await self.start_turn(server, prompt="wait construction failure")
        loop = asyncio.get_running_loop()
        try:
            await wait_event(server.scenario.request_seen)
            with mock.patch.object(
                loop, "create_future", side_effect=MemoryError("no future")
            ):
                with self.assertRaises(MemoryError):
                    await turn.wait()
            self.assertFalse(turn.closed)
            turn.cancel()
            with self.assertRaises(uat.UatCancelledError):
                await asyncio.wait_for(turn.wait(), 10)
            await asyncio.wait_for(turn.close(), 10)
        finally:
            await self.abandon(turn)
        self.assertTrue(turn.closed)
        server.scenario.check()

    async def test_construction_failure_rolls_back_close(self) -> None:
        server = self.make_server("stall")
        turn = await self.start_turn(server, prompt="close construction failure")
        loop = asyncio.get_running_loop()
        close_original = uat._ffi.close
        closes = []

        def observed_close(handle):
            closes.append(handle)
            return close_original(handle)

        try:
            await wait_event(server.scenario.request_seen)
            with mock.patch.object(uat._ffi, "close", side_effect=observed_close):
                with mock.patch.object(
                    loop, "create_future", side_effect=MemoryError("no future")
                ):
                    with self.assertRaises(MemoryError):
                        await turn.close()
                self.assertFalse(turn.closed)
                self.assertEqual(closes, [])
                await asyncio.wait_for(turn.close(), 10)
                self.assertEqual(len(closes), 1)
        finally:
            await self.abandon(turn)
        self.assertTrue(turn.closed)
        with self.assertRaises(uat.UatInvalidError):
            await turn.close()
        server.scenario.check()

    async def test_wait_copy_block_and_join_failure_delay_native_close(self) -> None:
        server = self.make_server("tool_disabled")
        turn = await self.start_turn(server, prompt="copy block")
        string_at = uat._ffi.ctypes.string_at
        close_original = uat._ffi.close
        copy_started = threading.Event()
        copy_gate = threading.Event()
        closes = []

        def blocking_string_at(ptr, size):
            copy_started.set()
            copy_gate.wait(10)
            return string_at(ptr, size)

        def observed_close(handle):
            closes.append(handle)
            return close_original(handle)

        def failing_join(self, *args, **kwargs):
            raise RuntimeError("join failed")

        wait_task = asyncio.create_task(turn.wait())
        close_task = None
        try:
            with mock.patch.object(
                uat._ffi.ctypes, "string_at", side_effect=blocking_string_at
            ), mock.patch.object(
                uat._ffi, "close", side_effect=observed_close
            ), mock.patch.object(
                threading.Thread, "join", new=failing_join
            ):
                await wait_event(copy_started)
                close_task = asyncio.create_task(turn.close())
                await asyncio.sleep(0.1)
                self.assertEqual(closes, [])
                self.assertFalse(turn.closed)
                copy_gate.set()
                answer = await asyncio.wait_for(wait_task, 10)
                self.assertEqual(answer, "done\0ok")
                await asyncio.wait_for(close_task, 10)
                self.assertTrue(turn.closed)
                self.assertEqual(len(closes), 1)
        finally:
            copy_gate.set()
            if close_task is not None and not close_task.done():
                await asyncio.gather(close_task, return_exceptions=True)
            if not wait_task.done():
                await asyncio.gather(wait_task, return_exceptions=True)
            await self.abandon(turn)
        server.scenario.check()

    async def test_scope_exit_and_explicit_close_dispatch_once(self) -> None:
        server = self.make_server("stall")
        close_original = uat._ffi.close
        closes = []

        def observed_close(handle):
            closes.append(handle)
            return close_original(handle)

        with mock.patch.object(uat._ffi, "close", side_effect=observed_close):
            async with uat.Turn.scope() as turn:
                await turn.start(
                    **self.turn_options(server, prompt="explicit close and exit")
                )
                await wait_event(server.scenario.request_seen)
                await asyncio.wait_for(turn.close(), 10)
                self.assertTrue(turn.closed)
        self.assertTrue(turn.closed)
        self.assertEqual(len(closes), 1)
        server.scenario.check()

    async def test_pre_ident_sigint_start_retry_and_delayed_worker(self) -> None:
        data = await self.run_probe("sigint-start-retry")
        self.assertTrue(data["interrupted"])
        self.assertTrue(data["ident_none"])
        self.assertTrue(data["alive_false"])
        self.assertEqual(data["calls_before_retry"], [])
        self.assertEqual(data["calls_after_retry"], ["start"])
        self.assertEqual(data["calls_after_delayed"], ["start"])
        self.assertEqual(data["calls_final"], ["start", "close"])
        self.assertEqual(data["closes"], [777])
        self.assertTrue(data["joined"])
        self.assertTrue(data["closed_after_retry"])

    async def test_seven_scope_interruption_cases_close_once_on_worker(self) -> None:
        data = await self.run_probe("seven-interruptions")
        self.assertEqual(len(data["cases"]), 7)
        for case in data["cases"]:
            with self.subTest(case=case["name"]):
                self.assertIn(case["exception"], ("KeyboardInterrupt", "CancelledError"))
                self.assertEqual(case["closes"], [[True, 0]])
                self.assertTrue(case["owner_worker"])

    async def test_loop_close_without_wait_disposes_idle_owner_handle(self) -> None:
        data = await self.run_probe("loop-close-start")
        self.assertTrue(data["queued"])
        self.assertFalse(data["closed_before"])
        self.assertTrue(data["disposed"])
        self.assertEqual(data["closes"], [777])
        self.assertTrue(data["loop_closed"])
        self.assertTrue(data["joined"])

    async def test_loop_close_while_wait_active_waits_for_copy_before_dispose(self) -> None:
        data = await self.run_probe("loop-close-wait")
        self.assertTrue(data["wait_entered"])
        self.assertEqual(data["closes_before_release"], [])
        self.assertEqual(data["closes_while_waiting"], [])
        self.assertTrue(data["disposed_after_wait"])
        self.assertEqual(data["closes"], [777])
        self.assertTrue(data["joined"])

    async def test_close_interruption_matrix_explicit_and_implicit_drain(self) -> None:
        data = await self.run_probe("close-interruption-matrix")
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

    async def test_close_cancel_failure_is_retryable_explicit_and_implicit(self) -> None:
        data = await self.run_probe("close-cancel-failures")
        self.assertEqual(len(data["cases"]), 6)
        expected = {
            "non_ok_invalid": ("UatInvalidError", 1),
            "non_ok_failed": ("UatFailedError", 2),
            "exception": ("RuntimeError", None),
        }
        for case in data["cases"]:
            with self.subTest(explicit=case["explicit"], failure=case["failure"]):
                exception_name, status = expected[case["failure"]]
                self.assertEqual(case["first_exception"], exception_name)
                self.assertEqual(case["first_status"], status)
                self.assertEqual(case["cancel_calls"], 2)
                self.assertFalse(case["closed_after_failure"])
                self.assertTrue(case["retry_closed"])
                self.assertTrue(case["closed_final"])
                self.assertEqual(case["closes"], [[True, 0]])

    async def test_close_failure_race_fast_and_delayed_explicit_implicit(self) -> None:
        data = await self.run_probe("close-failure-race")
        self.assertEqual(len(data["cases"]), 4)
        for case in data["cases"]:
            with self.subTest(explicit=case["explicit"], delayed=case["delayed"]):
                self.assertEqual(case["exception"], "UatFailedError")
                self.assertEqual(case["status"], 2)
                self.assertTrue(case["closed"])
                self.assertTrue(case["reported"])
                self.assertEqual(case["closes"], [[True, 2]])

    async def test_explicit_close_failure_then_scope_exit_dispatches_once(self) -> None:
        server = self.make_server("fault_close")
        close_original = uat._ffi.close
        closes = []

        def observed_close(handle):
            closes.append(handle)
            return close_original(handle)

        turn = uat.Turn.scope()
        with mock.patch.object(uat._ffi, "close", side_effect=observed_close):
            async with turn:
                await turn.start(**self.turn_options(server, prompt="close fail once"))
                await wait_event(server.scenario.request_seen)
                with self.assertRaises(uat.UatFailedError):
                    await asyncio.wait_for(turn.close(), 10)
                self.assertTrue(turn.closed)
        self.assertTrue(turn.closed)
        self.assertEqual(len(closes), 1)
        with self.assertRaises(uat.UatInvalidError):
            await turn.close()
        server.scenario.check()

    async def test_scope_cancellation_keeps_loop_ticking_without_new_threads(self) -> None:
        for mode in ("heartbeat-before", "heartbeat-after"):
            with self.subTest(mode=mode):
                data = await self.run_probe(mode)
                self.assertEqual(data["mode"], mode)
                self.assertTrue(data["cancelled"])
                self.assertTrue(data["task_cancelled"])
                self.assertEqual(data["closes"], [4242])
                self.assertTrue(data["same_worker"])
                self.assertEqual(data["thread_launches"], 1)
                self.assertLess(data["max_gap"], 0.1)
                self.assertGreater(data["ticks"], 5)

    async def test_close_without_wait_cancels_and_lifetime_guards_hold(self) -> None:
        server = self.make_server("stall")
        turn = await self.start_turn(server, prompt="close unwaited")
        try:
            await wait_event(server.scenario.request_seen)
            await turn.close()
        finally:
            await self.abandon(turn)
        self.assertTrue(turn.closed)
        with self.assertRaises(uat.UatInvalidError):
            turn.cancel()
        with self.assertRaises(uat.UatInvalidError):
            await turn.wait()
        with self.assertRaises(uat.UatInvalidError):
            await turn.close()
        server.scenario.check()

    async def test_close_reports_unobserved_terminal_write_failure(self) -> None:
        server = self.make_server("fault_close")
        turn = uat.Turn.scope()
        with self.assertRaises(uat.UatFailedError) as caught:
            async with turn:
                await turn.start(**self.turn_options(server, prompt="fault please"))
                await wait_event(server.scenario.request_seen)
                kinds = self.event_kinds()
                self.assertIn("user", kinds)
                self.assertNotIn("turn_finished", kinds)
        self.assertEqual(caught.exception.status, uat.Status.FAILED)
        self.assertTrue(turn.closed)
        with self.assertRaises(uat.UatInvalidError):
            await turn.close()
        server.scenario.check()

    async def test_async_context_manager_closes(self) -> None:
        server = self.make_server("stall")
        turn = uat.Turn.scope()
        async with turn:
            await turn.start(**self.turn_options(server, prompt="context close"))
            await wait_event(server.scenario.request_seen)
        self.assertTrue(turn.closed)
        server.scenario.check()

    async def test_invalid_start_uses_native_invalid_status(self) -> None:
        server = self.make_server("stall")
        base = {
            "model": "fixture",
            "endpoint": server.endpoint,
            "key": "offline-fixture",
            "cwd": self.cwd,
            "data": self.data,
            "prompt": "hello",
            "tools": uat.Tools.NONE,
        }
        cases = [
            {"cwd": "relative/cwd"},
            {"data": "relative/data"},
            {"tools": 2},
            {"prompt": "   "},
            {"prompt": ""},
        ]
        for override in cases:
            options = dict(base)
            options.update(override)
            with self.subTest(override=list(override)):
                async with uat.Turn.scope() as turn:
                    with self.assertRaises(uat.UatInvalidError) as caught:
                        await turn.start(**options)
                    self.assertEqual(caught.exception.status, uat.Status.INVALID)
        for kwargs, error_type in (
            ({"prompt": "bad\0prompt"}, ValueError),
            ({"model": 123}, TypeError),
            ({"tools": -1}, ValueError),
        ):
            with self.subTest(kwargs=list(kwargs)):
                async with uat.Turn.scope() as turn:
                    with self.assertRaises(error_type):
                        await turn.start(**{**base, **kwargs})
        self.assertEqual(list(self.data.iterdir()), [])
        server.scenario.check()


if __name__ == "__main__":
    unittest.main()
