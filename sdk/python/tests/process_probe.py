"""Isolated subprocess probes for pre-owned scope ownership and interruption."""

from __future__ import annotations

import asyncio
import inspect
import json
import os
import signal
import sys
import tempfile
import threading
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdk" / "python"))

import uat  # noqa: E402
from fixture import FixtureServer, Scenario  # noqa: E402


def _options(root: Path) -> dict:
    cwd = root / "cwd"
    data = root / "data"
    cwd.mkdir()
    data.mkdir()
    return {
        "model": "fixture",
        "endpoint": "http://127.0.0.1:9/v1",
        "key": "offline-fixture",
        "cwd": cwd,
        "data": data,
        "prompt": "probe",
        "tools": uat.Tools.NONE,
    }


def _start_line(fragment: str) -> int:
    source, first = inspect.getsourcelines(uat.Turn.start)
    for index, line in enumerate(source):
        if fragment in line:
            return first + index
    raise RuntimeError(f"missing start line: {fragment}")


def _line_in(func, fragment: str) -> int:
    source, first = inspect.getsourcelines(func)
    for index, line in enumerate(source):
        if fragment in line:
            return first + index
    raise RuntimeError(f"missing line in {func}: {fragment}")


async def _wait_thread_event(event: threading.Event, timeout: float = 5.0) -> None:
    loop = asyncio.get_running_loop()
    deadline = loop.time() + timeout
    while not event.is_set():
        if loop.time() >= deadline:
            raise AssertionError("timed out waiting for probe event")
        await asyncio.sleep(0.005)


def _sigint_start_retry() -> dict:
    signal.signal(signal.SIGINT, signal.default_int_handler)
    original_bootstrap = threading.Thread._bootstrap
    original_start = threading.Thread.start
    release = threading.Event()
    first_finished = threading.Event()
    first = [True]
    first_lock = threading.Lock()
    threads = []

    def bootstrap(thread):
        trigger = False
        with first_lock:
            if first[0]:
                first[0] = False
                trigger = True
        if trigger:
            os.kill(os.getpid(), signal.SIGINT)
            release.wait(5)
        try:
            return original_bootstrap(thread)
        finally:
            if trigger:
                first_finished.set()

    def capture_start(thread):
        threads.append(thread)
        return original_start(thread)

    calls = []
    closes = []

    def fake_start(*args):
        calls.append("start")
        return int(uat.Status.OK), 777

    def fake_close(handle):
        calls.append("close")
        closes.append(handle)
        return int(uat.Status.OK)

    threading.Thread._bootstrap = bootstrap
    threading.Thread.start = capture_start
    uat._ffi.start = fake_start
    uat._ffi.close = fake_close

    with tempfile.TemporaryDirectory() as tmp:
        options = _options(Path(tmp))
        result = {
            "interrupted": False,
            "ident_none": False,
            "alive_false": False,
            "joined": False,
        }

        async def body():
            async with uat.Turn.scope() as turn:
                try:
                    await turn.start(**options)
                    raise AssertionError("SIGINT injection missed")
                except KeyboardInterrupt:
                    result["interrupted"] = True
                    result["ident_none"] = threads[0].ident is None
                    result["alive_false"] = not threads[0].is_alive()
                result["calls_before_retry"] = list(calls)
                await turn.start(**options)
                result["calls_after_retry"] = list(calls)
                release.set()
                finished = first_finished.wait(3)
                try:
                    threads[0].join(3)
                except RuntimeError:
                    pass
                result["joined"] = finished and not threads[0].is_alive()
                result["calls_after_delayed"] = list(calls)
            result["closed_after_retry"] = turn.closed

        loop = asyncio.new_event_loop()
        try:
            loop.run_until_complete(body())
        finally:
            loop.close()
        result["calls_final"] = list(calls)
        result["closes"] = closes
        return result


async def _case_coro(options: dict, target_line: int, child: bool):
    start_code = uat.Turn.start.__code__

    def trace(frame, event, arg):
        if (
            event == "line"
            and frame.f_code is start_code
            and frame.f_lineno == target_line
        ):
            sys.settrace(None)
            signal.raise_signal(signal.SIGINT)
        return trace

    try:
        async with uat.Turn.scope() as turn:
            sys.settrace(trace)
            try:
                if child:
                    await asyncio.create_task(turn.start(**options))
                else:
                    await turn.start(**options)
            finally:
                sys.settrace(None)
            raise AssertionError("SIGINT injection missed")
    except (KeyboardInterrupt, asyncio.CancelledError) as exc:
        return type(exc).__name__
    finally:
        sys.settrace(None)


def _run_parent_case(options: dict, target_line: int) -> str:
    signal.signal(signal.SIGINT, signal.default_int_handler)
    loop = asyncio.new_event_loop()
    try:
        return loop.run_until_complete(_case_coro(options, target_line, False))
    finally:
        loop.close()


def _run_child_case(options: dict, target_line: int) -> str:
    return asyncio.run(_case_coro(options, target_line, True))


def _seven_interruptions() -> dict:
    cases = [
        (
            "after_publication",
            "outcome = await asyncio.shield(future)",
            False,
        ),
        ("after_readiness", "if outcome.error is not None:", False),
        (
            "during_construction",
            '_raise_for_status("uat_v1_start", outcome.status)',
            False,
        ),
        ("before_checkpoint", "await asyncio.sleep(0)", False),
        ("before_return", "return None", False),
        (
            "child_during_construction",
            '_raise_for_status("uat_v1_start", outcome.status)',
            True,
        ),
        ("child_before_return", "return None", True),
    ]
    results = []
    for name, fragment, child in cases:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cwd = root / "cwd"
            data = root / "data"
            cwd.mkdir()
            data.mkdir()
            scenario = Scenario(
                "stall",
                cwd=cwd,
                data=data,
                evidence="probe",
            )
            server = FixtureServer(scenario)
            original_start = uat._ffi.start
            original_close = uat._ffi.close
            ids = []
            closes = []

            def wrapped_start(*args):
                ids.append(threading.get_native_id())
                return original_start(*args)

            def wrapped_close(handle):
                status = original_close(handle)
                closes.append(
                    [
                        bool(ids) and threading.get_native_id() == ids[0],
                        status,
                    ]
                )
                return status

            options = {
                "model": "fixture",
                "endpoint": server.endpoint,
                "key": "offline-fixture",
                "cwd": cwd,
                "data": data,
                "prompt": "probe",
                "tools": uat.Tools.NONE,
            }
            target_line = _start_line(fragment)
            uat._ffi.start = wrapped_start
            uat._ffi.close = wrapped_close
            try:
                if child:
                    exception = _run_child_case(options, target_line)
                else:
                    exception = _run_parent_case(options, target_line)
            finally:
                uat._ffi.start = original_start
                uat._ffi.close = original_close
                server.close()
                scenario.check()
            results.append(
                {
                    "name": name,
                    "exception": exception,
                    "closes": closes,
                    "owner_worker": bool(closes)
                    and all(item[0] for item in closes),
                }
            )
    return {"cases": results}


def _loop_close_probe() -> dict:
    start_entered = threading.Event()
    release = threading.Event()
    closed_event = threading.Event()
    closes = []
    original_start = threading.Thread.start
    threads = []

    def capture_start(thread):
        threads.append(thread)
        return original_start(thread)

    def fake_start(*args):
        start_entered.set()
        release.wait(5)
        return int(uat.Status.OK), 777

    def fake_close(handle):
        closes.append(handle)
        closed_event.set()
        return int(uat.Status.OK)

    threading.Thread.start = capture_start
    uat._ffi.start = fake_start
    uat._ffi.close = fake_close

    with tempfile.TemporaryDirectory() as tmp:
        options = _options(Path(tmp))
        loop = asyncio.new_event_loop()
        original_call = loop.call_soon_threadsafe
        queued = threading.Event()

        def call_soon(fn, *args, **kwargs):
            result = original_call(fn, *args, **kwargs)
            if fn is uat._resolve_future and args and isinstance(
                args[1], uat._StartOutcome
            ):
                queued.set()
            return result

        loop.call_soon_threadsafe = call_soon

        async def body():
            async with uat.Turn.scope() as turn:
                await turn.start(**options)
                await asyncio.Event().wait()

        task = loop.create_task(body())
        try:
            loop.run_until_complete(asyncio.sleep(0.02))
            start_entered.wait(2)
            release.set()
            was_queued = queued.wait(2)
            closed_before = loop.is_closed()
            loop.close()
            disposed = closed_event.wait(2)
            if threads:
                threads[0].join(2)
            joined = bool(threads) and not threads[0].is_alive()
            try:
                task._log_destroy_pending = False
            except AttributeError:
                pass
            return {
                "queued": was_queued,
                "closed_before": closed_before,
                "disposed": disposed,
                "closes": closes,
                "loop_closed": loop.is_closed(),
                "joined": joined,
            }
        finally:
            release.set()
            if not loop.is_closed():
                loop.close()


def _loop_close_wait_probe() -> dict:
    wait_entered = threading.Event()
    wait_release = threading.Event()
    closed_event = threading.Event()
    closes = []
    original_start = threading.Thread.start
    threads = []

    def capture_start(thread):
        threads.append(thread)
        return original_start(thread)

    def fake_start(*args):
        return int(uat.Status.OK), 777

    def fake_wait(handle):
        wait_entered.set()
        wait_release.wait(5)
        return int(uat.Status.OK), b"ok"

    def fake_close(handle):
        closes.append(handle)
        closed_event.set()
        return int(uat.Status.OK)

    threading.Thread.start = capture_start
    uat._ffi.start = fake_start
    uat._ffi.wait = fake_wait
    uat._ffi.close = fake_close

    with tempfile.TemporaryDirectory() as tmp:
        options = _options(Path(tmp))
        loop = asyncio.new_event_loop()

        async def body():
            async with uat.Turn.scope() as turn:
                await turn.start(**options)
                await turn.wait()

        task = loop.create_task(body())
        try:
            loop.run_until_complete(asyncio.sleep(0.05))
            entered = wait_entered.wait(2)
            closes_before = list(closes)
            loop.close()
            time.sleep(0.05)
            closes_while_waiting = list(closes)
            wait_release.set()
            disposed = closed_event.wait(2)
            if threads:
                threads[0].join(2)
            joined = bool(threads) and not threads[0].is_alive()
            try:
                task._log_destroy_pending = False
            except AttributeError:
                pass
            return {
                "wait_entered": entered,
                "closes_before_release": closes_before,
                "closes_while_waiting": closes_while_waiting,
                "disposed_after_wait": disposed,
                "closes": closes,
                "joined": joined,
            }
        finally:
            wait_release.set()
            if not loop.is_closed():
                loop.close()


async def _close_case_coro(
    options: dict,
    scenario: Scenario,
    explicit: bool,
    target_code,
    target_line: int,
    wait_entered: threading.Event,
) -> dict:
    injected = [False]

    def trace(frame, event, arg):
        if (
            event == "line"
            and frame.f_code is target_code
            and frame.f_lineno == target_line
        ):
            sys.settrace(None)
            injected[0] = True
            signal.raise_signal(signal.SIGINT)
        return trace

    waiters = []
    exception = None
    turn = None
    try:
        async with uat.Turn.scope() as turn:
            await turn.start(**options)
            await _wait_thread_event(scenario.request_seen)
            waiters.append(asyncio.create_task(turn.wait()))
            await _wait_thread_event(wait_entered)
            sys.settrace(trace)
            if explicit:
                await turn.close()
    except (KeyboardInterrupt, asyncio.CancelledError) as exc:
        exception = type(exc).__name__
    finally:
        sys.settrace(None)
        for waiter in waiters:
            if not waiter.done():
                waiter.cancel()
            await asyncio.gather(waiter, return_exceptions=True)
    if not injected[0]:
        raise AssertionError("SIGINT injection missed")
    return {
        "exception": exception,
        "injected": injected[0],
        "closed_after": bool(turn is not None and turn.closed),
    }


def _close_interruption_matrix() -> dict:
    begin_code = uat.Turn._begin_dispose_locked.__code__
    drain_code = uat._await_close.__code__
    positions = [
        (
            "before_cancel",
            begin_code,
            _line_in(
                uat.Turn._begin_dispose_locked,
                "status = _ffi.cancel(self._handle)",
            ),
        ),
        (
            "after_cancel_before_publish",
            begin_code,
            _line_in(uat.Turn._begin_dispose_locked, "self._close_record = record"),
        ),
        (
            "after_publication",
            begin_code,
            _line_in(uat.Turn._begin_dispose_locked, "self._cond.notify_all()"),
        ),
        (
            "during_drain",
            drain_code,
            _line_in(uat._await_close, "outcome = await asyncio.shield(future)"),
        ),
    ]
    results = []
    for runner in ("raw", "runner"):
        for explicit in (True, False):
            for position, code, target in positions:
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    cwd = root / "cwd"
                    data = root / "data"
                    cwd.mkdir()
                    data.mkdir()
                    scenario = Scenario(
                        "stall",
                        cwd=cwd,
                        data=data,
                        evidence="probe",
                    )
                    server = FixtureServer(scenario)
                    original_start = uat._ffi.start
                    original_wait = uat._ffi.wait
                    original_close = uat._ffi.close
                    wait_entered = threading.Event()
                    ids = []
                    closes = []

                    def wrapped_start(*args):
                        ids.append(threading.get_native_id())
                        return original_start(*args)

                    def wrapped_wait(handle):
                        wait_entered.set()
                        return original_wait(handle)

                    def wrapped_close(handle):
                        status = original_close(handle)
                        closes.append(
                            [
                                bool(ids)
                                and threading.get_native_id() == ids[0],
                                status,
                            ]
                        )
                        return status

                    options = {
                        "model": "fixture",
                        "endpoint": server.endpoint,
                        "key": "offline-fixture",
                        "cwd": cwd,
                        "data": data,
                        "prompt": "probe",
                        "tools": uat.Tools.NONE,
                    }
                    uat._ffi.start = wrapped_start
                    uat._ffi.wait = wrapped_wait
                    uat._ffi.close = wrapped_close
                    try:
                        if runner == "raw":
                            signal.signal(signal.SIGINT, signal.default_int_handler)
                            loop = asyncio.new_event_loop()
                            try:
                                outcome = loop.run_until_complete(
                                    _close_case_coro(
                                        options,
                                        scenario,
                                        explicit,
                                        code,
                                        target,
                                        wait_entered,
                                    )
                                )
                            finally:
                                loop.close()
                        else:
                            outcome = asyncio.run(
                                _close_case_coro(
                                    options,
                                    scenario,
                                    explicit,
                                    code,
                                    target,
                                    wait_entered,
                                )
                            )
                    finally:
                        uat._ffi.start = original_start
                        uat._ffi.wait = original_wait
                        uat._ffi.close = original_close
                        server.close()
                        scenario.check()
                    results.append(
                        {
                            "runner": runner,
                            "explicit": explicit,
                            "position": position,
                            "exception": outcome["exception"],
                            "injected": outcome["injected"],
                            "closed_after": outcome["closed_after"],
                            "closes": closes,
                            "owner_worker": bool(closes)
                            and all(item[0] for item in closes),
                        }
                    )
    return {"cases": results}


def _close_cancel_failures() -> dict:
    results = []
    failures = [
        ("non_ok_invalid", int(uat.Status.INVALID), None),
        ("non_ok_failed", int(uat.Status.FAILED), None),
        ("exception", None, RuntimeError("cancel failed before dispatch")),
    ]
    for explicit in (True, False):
        for name, status, error in failures:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                cwd = root / "cwd"
                data = root / "data"
                cwd.mkdir()
                data.mkdir()
                scenario = Scenario(
                    "stall",
                    cwd=cwd,
                    data=data,
                    evidence="probe",
                )
                server = FixtureServer(scenario)
                original_start = uat._ffi.start
                original_wait = uat._ffi.wait
                original_close = uat._ffi.close
                original_cancel = uat._ffi.cancel
                wait_entered = threading.Event()
                ids = []
                closes = []
                cancel_calls = [0]

                def wrapped_start(*args):
                    ids.append(threading.get_native_id())
                    return original_start(*args)

                def wrapped_wait(handle):
                    wait_entered.set()
                    return original_wait(handle)

                def wrapped_close(handle):
                    close_status = original_close(handle)
                    closes.append(
                        [
                            bool(ids) and threading.get_native_id() == ids[0],
                            close_status,
                        ]
                    )
                    return close_status

                def wrapped_cancel(handle):
                    cancel_calls[0] += 1
                    if cancel_calls[0] == 1:
                        if error is not None:
                            raise error
                        return status
                    return original_cancel(handle)

                options = {
                    "model": "fixture",
                    "endpoint": server.endpoint,
                    "key": "offline-fixture",
                    "cwd": cwd,
                    "data": data,
                    "prompt": "probe",
                    "tools": uat.Tools.NONE,
                }
                uat._ffi.start = wrapped_start
                uat._ffi.wait = wrapped_wait
                uat._ffi.close = wrapped_close
                uat._ffi.cancel = wrapped_cancel

                async def case():
                    waiters = []
                    turn = uat.Turn.scope()
                    first_error = None
                    closed_after_failure = None
                    retry_closed = None
                    if explicit:
                        async with turn:
                            await turn.start(**options)
                            await _wait_thread_event(scenario.request_seen)
                            waiters.append(asyncio.create_task(turn.wait()))
                            await _wait_thread_event(wait_entered)
                            try:
                                await turn.close()
                            except BaseException as exc:
                                first_error = exc
                                closed_after_failure = turn.closed
                                await turn.close()
                                retry_closed = turn.closed
                    else:
                        try:
                            async with turn:
                                await turn.start(**options)
                                await _wait_thread_event(scenario.request_seen)
                                waiters.append(asyncio.create_task(turn.wait()))
                                await _wait_thread_event(wait_entered)
                        except BaseException as exc:
                            first_error = exc
                            closed_after_failure = turn.closed
                            await turn.close()
                            retry_closed = turn.closed
                    for waiter in waiters:
                        if not waiter.done():
                            waiter.cancel()
                        await asyncio.gather(waiter, return_exceptions=True)
                    return {
                        "first_exception": (
                            type(first_error).__name__
                            if first_error is not None
                            else None
                        ),
                        "first_status": (
                            int(first_error.status)
                            if getattr(first_error, "status", None) is not None
                            else None
                        ),
                        "closed_after_failure": closed_after_failure,
                        "retry_closed": retry_closed,
                        "closed_final": turn.closed,
                    }

                try:
                    outcome = asyncio.run(case())
                finally:
                    uat._ffi.start = original_start
                    uat._ffi.wait = original_wait
                    uat._ffi.close = original_close
                    uat._ffi.cancel = original_cancel
                    server.close()
                    scenario.check()
                results.append(
                    {
                        "explicit": explicit,
                        "failure": name,
                        "cancel_calls": cancel_calls[0],
                        "closes": closes,
                        **outcome,
                    }
                )
    return {"cases": results}


def _close_failure_race() -> dict:
    drain_code = uat._await_close.__code__
    drain_line = _line_in(
        uat._await_close, "outcome = await asyncio.shield(future)"
    )
    scope_code = uat.Turn._dispose_for_scope.__code__
    scope_line = _line_in(uat.Turn._dispose_for_scope, "if record is None:")
    results = []
    for explicit in (True, False):
        for delayed in (False, True):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                cwd = root / "cwd"
                data = root / "data"
                cwd.mkdir()
                data.mkdir()
                scenario = Scenario(
                    "fault_close",
                    cwd=cwd,
                    data=data,
                    evidence="probe",
                )
                server = FixtureServer(scenario)
                original_start = uat._ffi.start
                original_close = uat._ffi.close
                ids = []
                closes = []

                def wrapped_start(*args):
                    ids.append(threading.get_native_id())
                    return original_start(*args)

                def wrapped_close(handle):
                    if delayed:
                        time.sleep(0.1)
                    status = original_close(handle)
                    closes.append(
                        [
                            bool(ids) and threading.get_native_id() == ids[0],
                            status,
                        ]
                    )
                    return status

                options = {
                    "model": "fixture",
                    "endpoint": server.endpoint,
                    "key": "offline-fixture",
                    "cwd": cwd,
                    "data": data,
                    "prompt": "probe",
                    "tools": uat.Tools.NONE,
                }
                uat._ffi.start = wrapped_start
                uat._ffi.close = wrapped_close

                async def case():
                    injected = [False]
                    turn_holder = []

                    def trace(frame, event, arg):
                        if (
                            event == "line"
                            and frame.f_code is target_code
                            and frame.f_lineno == target_line
                        ):
                            sys.settrace(None)
                            injected[0] = True
                            if not delayed and turn_holder:
                                turn_holder[0]._start_record.thread.join(2)
                            signal.raise_signal(signal.SIGINT)
                        return trace

                    target_code = drain_code if explicit else scope_code
                    target_line = drain_line if explicit else scope_line
                    error = None
                    turn = None
                    try:
                        async with uat.Turn.scope() as turn:
                            turn_holder.append(turn)
                            await turn.start(**options)
                            await _wait_thread_event(scenario.request_seen)
                            sys.settrace(trace)
                            if explicit:
                                await turn.close()
                    except BaseException as exc:
                        error = exc
                    finally:
                        sys.settrace(None)
                    if not injected[0]:
                        raise AssertionError("SIGINT injection missed")
                    return {
                        "exception": type(error).__name__ if error is not None else None,
                        "status": (
                            int(error.status)
                            if getattr(error, "status", None) is not None
                            else None
                        ),
                        "closed": bool(turn is not None and turn.closed),
                        "reported": bool(
                            turn is not None and turn._close_outcome_reported
                        ),
                    }

                try:
                    signal.signal(signal.SIGINT, signal.default_int_handler)
                    loop = asyncio.new_event_loop()
                    try:
                        outcome = loop.run_until_complete(case())
                    finally:
                        loop.close()
                finally:
                    uat._ffi.start = original_start
                    uat._ffi.close = original_close
                    server.close()
                    scenario.check()
                results.append(
                    {
                        "explicit": explicit,
                        "delayed": delayed,
                        "closes": closes,
                        **outcome,
                    }
                )
    return {"cases": results}


def _heartbeat_probe(mode: str) -> dict:
    release = threading.Event()
    start_called = threading.Event()
    start_ids = []
    close_ids = []
    closes = []
    launches = [0]
    original_start = threading.Thread.start

    def guarded_start(thread):
        launches[0] += 1
        if launches[0] > 1:
            raise RuntimeError("further thread launches forbidden")
        return original_start(thread)

    def fake_start(*args):
        start_ids.append(threading.get_native_id())
        start_called.set()
        release.wait(5)
        return int(uat.Status.OK), 4242

    def fake_close(handle):
        close_ids.append(threading.get_native_id())
        closes.append(handle)
        time.sleep(0.15)
        return int(uat.Status.OK)

    threading.Thread.start = guarded_start
    uat._ffi.start = fake_start
    uat._ffi.close = fake_close

    async def main(root: Path) -> dict:
        loop = asyncio.get_running_loop()
        ticks = []
        stop = asyncio.Event()

        async def heartbeat():
            while not stop.is_set():
                ticks.append(loop.time())
                await asyncio.sleep(0.005)

        options = _options(root)
        target_line = _start_line("if outcome.error is not None:")
        start_code = uat.Turn.start.__code__

        async def body():
            async with uat.Turn.scope() as turn:
                await turn.start(**options)

        if mode == "heartbeat-after":

            def trace(frame, event, arg):
                if (
                    event == "line"
                    and frame.f_code is start_code
                    and frame.f_lineno == target_line
                ):
                    sys.settrace(None)
                    current = asyncio.current_task()
                    if current is not None:
                        current.cancel()
                return trace

            sys.settrace(trace)
        beat = asyncio.create_task(heartbeat())
        task = asyncio.create_task(body())
        cancelled = False
        try:
            while not start_called.is_set():
                await asyncio.sleep(0.001)
            if mode == "heartbeat-before":
                task.cancel()
                await asyncio.sleep(0)
                task.cancel()
                await asyncio.sleep(0)
            release.set()
            try:
                await asyncio.wait_for(task, 5)
            except asyncio.CancelledError:
                cancelled = True
        finally:
            sys.settrace(None)
            stop.set()
            await beat
            release.set()
        gaps = [b - a for a, b in zip(ticks, ticks[1:])]
        return {
            "mode": mode,
            "cancelled": cancelled,
            "task_cancelled": task.cancelled(),
            "closes": closes,
            "same_worker": bool(start_ids and close_ids and start_ids == close_ids),
            "max_gap": max(gaps) if gaps else 0.0,
            "ticks": len(ticks),
            "thread_launches": launches[0],
        }

    with tempfile.TemporaryDirectory() as tmp:
        return asyncio.run(main(Path(tmp)))


def _session_open_options(root: Path, endpoint: str = "http://127.0.0.1:9/v1") -> dict:
    cwd = root / "cwd"
    data = root / "data"
    cwd.mkdir(exist_ok=True)
    data.mkdir(exist_ok=True)
    return {
        "model": "fixture",
        "endpoint": endpoint,
        "key": "offline-fixture",
        "cwd": cwd,
        "data": data,
        "tools": uat.Tools.NONE,
        "resume": None,
    }


def _session_open_line(fragment: str) -> int:
    return _line_in(uat.Session.open, fragment)


def _sigint_session_open_retry() -> dict:
    signal.signal(signal.SIGINT, signal.default_int_handler)
    original_bootstrap = threading.Thread._bootstrap
    original_start = threading.Thread.start
    release = threading.Event()
    first_finished = threading.Event()
    first = [True]
    first_lock = threading.Lock()
    threads = []

    def bootstrap(thread):
        trigger = False
        with first_lock:
            if first[0]:
                first[0] = False
                trigger = True
        if trigger:
            os.kill(os.getpid(), signal.SIGINT)
            release.wait(5)
        try:
            return original_bootstrap(thread)
        finally:
            if trigger:
                first_finished.set()

    def capture_start(thread):
        threads.append(thread)
        return original_start(thread)

    calls = []
    closes = []

    def fake_open(*args):
        calls.append("open")
        return int(uat.Status.OK), 777, b"session-777"

    def fake_close(handle):
        calls.append("close")
        closes.append(handle)
        return int(uat.Status.OK)

    threading.Thread._bootstrap = bootstrap
    threading.Thread.start = capture_start
    uat._ffi.session_open = fake_open
    uat._ffi.session_close = fake_close

    with tempfile.TemporaryDirectory() as tmp:
        options = _session_open_options(Path(tmp))
        result = {
            "interrupted": False,
            "ident_none": False,
            "alive_false": False,
            "joined": False,
        }

        async def body():
            async with uat.Session.scope() as session:
                try:
                    await session.open(**options)
                    raise AssertionError("SIGINT injection missed")
                except KeyboardInterrupt:
                    result["interrupted"] = True
                    result["ident_none"] = threads[0].ident is None
                    result["alive_false"] = not threads[0].is_alive()
                result["calls_before_retry"] = list(calls)
                await session.open(**options)
                result["calls_after_retry"] = list(calls)
                release.set()
                finished = first_finished.wait(3)
                try:
                    threads[0].join(3)
                except RuntimeError:
                    pass
                result["joined"] = finished and not threads[0].is_alive()
                result["calls_after_delayed"] = list(calls)
            result["closed_after_retry"] = session.closed

        loop = asyncio.new_event_loop()
        try:
            loop.run_until_complete(body())
        finally:
            loop.close()
        result["calls_final"] = list(calls)
        result["closes"] = closes
        return result


async def _session_open_case_coro(options: dict, target_line: int, child: bool):
    open_code = uat.Session.open.__code__

    def trace(frame, event, arg):
        if (
            event == "line"
            and frame.f_code is open_code
            and frame.f_lineno == target_line
        ):
            sys.settrace(None)
            signal.raise_signal(signal.SIGINT)
        return trace

    session = None
    try:
        async with uat.Session.scope() as session:
            sys.settrace(trace)
            try:
                if child:
                    await asyncio.create_task(session.open(**options))
                else:
                    await session.open(**options)
            finally:
                sys.settrace(None)
            raise AssertionError("SIGINT injection missed")
    except (KeyboardInterrupt, asyncio.CancelledError) as exc:
        return {
            "exception": type(exc).__name__,
            "closed_after": bool(session is not None and session.closed),
        }
    finally:
        sys.settrace(None)


def _seven_session_open_interruptions() -> dict:
    cases = [
        ("after_publication", "outcome = await asyncio.shield(future)", False),
        ("after_readiness", "if outcome.error is not None:", False),
        (
            "during_construction",
            '_raise_for_status("uat_v2_open", outcome.status)',
            False,
        ),
        ("before_checkpoint", "await asyncio.sleep(0)", False),
        ("before_return", "return outcome.session_id", False),
        (
            "child_during_construction",
            '_raise_for_status("uat_v2_open", outcome.status)',
            True,
        ),
        ("child_before_return", "return outcome.session_id", True),
    ]
    results = []
    for name, fragment, child in cases:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            cwd = root / "cwd"
            data = root / "data"
            cwd.mkdir()
            data.mkdir()
            scenario = Scenario(
                "multi",
                cwd=cwd,
                data=data,
                evidence="probe",
                planner=lambda req, body, sc: {"kind": "text", "text": "unused"},
            )
            server = FixtureServer(scenario)
            original_open = uat._ffi.session_open
            original_close = uat._ffi.session_close
            ids = []
            closes = []

            def wrapped_open(*args):
                ids.append(threading.get_native_id())
                return original_open(*args)

            def wrapped_close(handle):
                status = original_close(handle)
                closes.append(
                    [
                        bool(ids) and threading.get_native_id() == ids[0],
                        status,
                    ]
                )
                return status

            options = {
                "model": "fixture",
                "endpoint": server.endpoint,
                "key": "offline-fixture",
                "cwd": cwd,
                "data": data,
                "tools": uat.Tools.NONE,
                "resume": None,
            }
            target_line = _session_open_line(fragment)
            uat._ffi.session_open = wrapped_open
            uat._ffi.session_close = wrapped_close
            try:
                signal.signal(signal.SIGINT, signal.default_int_handler)
                if child:
                    outcome = asyncio.run(
                        _session_open_case_coro(options, target_line, True)
                    )
                else:
                    loop = asyncio.new_event_loop()
                    try:
                        outcome = loop.run_until_complete(
                            _session_open_case_coro(options, target_line, False)
                        )
                    finally:
                        loop.close()
            finally:
                uat._ffi.session_open = original_open
                uat._ffi.session_close = original_close
                server.close()
                scenario.check()
            results.append(
                {
                    "name": name,
                    "exception": outcome["exception"],
                    "closed_after": outcome["closed_after"],
                    "closes": closes,
                    "owner_worker": bool(closes)
                    and all(item[0] for item in closes),
                }
            )
    return {"cases": results}


def _session_loop_close_open_probe() -> dict:
    open_entered = threading.Event()
    release = threading.Event()
    closed_event = threading.Event()
    closes = []
    original_start = threading.Thread.start
    threads = []

    def capture_start(thread):
        threads.append(thread)
        return original_start(thread)

    def fake_open(*args):
        open_entered.set()
        release.wait(5)
        return int(uat.Status.OK), 777, b"session-777"

    def fake_close(handle):
        closes.append(handle)
        closed_event.set()
        return int(uat.Status.OK)

    threading.Thread.start = capture_start
    uat._ffi.session_open = fake_open
    uat._ffi.session_close = fake_close

    with tempfile.TemporaryDirectory() as tmp:
        options = _session_open_options(Path(tmp))
        loop = asyncio.new_event_loop()
        original_call = loop.call_soon_threadsafe
        queued = threading.Event()

        def call_soon(fn, *args, **kwargs):
            result = original_call(fn, *args, **kwargs)
            if fn is uat._resolve_future and args and isinstance(
                args[1], uat._OpenOutcome
            ):
                queued.set()
            return result

        loop.call_soon_threadsafe = call_soon

        async def body():
            async with uat.Session.scope() as session:
                await session.open(**options)
                await asyncio.Event().wait()

        task = loop.create_task(body())
        try:
            loop.run_until_complete(asyncio.sleep(0.02))
            open_entered.wait(2)
            release.set()
            was_queued = queued.wait(2)
            closed_before = loop.is_closed()
            loop.close()
            disposed = closed_event.wait(2)
            if threads:
                threads[0].join(2)
            joined = bool(threads) and not threads[0].is_alive()
            try:
                task._log_destroy_pending = False
            except AttributeError:
                pass
            return {
                "queued": was_queued,
                "closed_before": closed_before,
                "disposed": disposed,
                "closes": closes,
                "loop_closed": loop.is_closed(),
                "joined": joined,
            }
        finally:
            release.set()
            if not loop.is_closed():
                loop.close()


def _session_loop_close_wait_probe() -> dict:
    wait_entered = threading.Event()
    wait_release = threading.Event()
    closed_event = threading.Event()
    closes = []
    original_start = threading.Thread.start
    threads = []

    def capture_start(thread):
        threads.append(thread)
        return original_start(thread)

    def fake_open(*args):
        return int(uat.Status.OK), 777, b"session-777"

    def fake_submit(handle, prompt):
        return int(uat.Status.OK), 1

    def fake_wait(handle, turn_id):
        wait_entered.set()
        wait_release.wait(5)
        return int(uat.Status.OK), b"ok"

    def fake_close(handle):
        closes.append(handle)
        closed_event.set()
        return int(uat.Status.OK)

    threading.Thread.start = capture_start
    uat._ffi.session_open = fake_open
    uat._ffi.session_submit = fake_submit
    uat._ffi.session_wait = fake_wait
    uat._ffi.session_close = fake_close

    with tempfile.TemporaryDirectory() as tmp:
        options = _session_open_options(Path(tmp))
        loop = asyncio.new_event_loop()

        async def body():
            async with uat.Session.scope() as session:
                await session.open(**options)
                sub = session.submit("probe")
                await session.wait(sub)

        task = loop.create_task(body())
        try:
            loop.run_until_complete(asyncio.sleep(0.05))
            entered = wait_entered.wait(2)
            closes_before = list(closes)
            loop.close()
            time.sleep(0.05)
            closes_while_waiting = list(closes)
            wait_release.set()
            disposed = closed_event.wait(2)
            if threads:
                threads[0].join(2)
            joined = bool(threads) and not threads[0].is_alive()
            try:
                task._log_destroy_pending = False
            except AttributeError:
                pass
            return {
                "wait_entered": entered,
                "closes_before_release": closes_before,
                "closes_while_waiting": closes_while_waiting,
                "disposed_after_wait": disposed,
                "closes": closes,
                "joined": joined,
            }
        finally:
            wait_release.set()
            if not loop.is_closed():
                loop.close()


async def _session_close_case_coro(
    options: dict,
    scenario: Scenario,
    explicit: bool,
    target_code,
    target_line: int,
    wait_entered: threading.Event,
) -> dict:
    injected = [False]

    def trace(frame, event, arg):
        if (
            event == "line"
            and frame.f_code is target_code
            and frame.f_lineno == target_line
        ):
            sys.settrace(None)
            injected[0] = True
            signal.raise_signal(signal.SIGINT)
        return trace

    waiters = []
    exception = None
    session = None
    try:
        async with uat.Session.scope() as session:
            await session.open(**options)
            sub = session.submit("stall-probe")
            waiters.append(asyncio.create_task(session.wait(sub)))
            await _wait_thread_event(wait_entered)
            sys.settrace(trace)
            if explicit:
                await session.close()
    except (KeyboardInterrupt, asyncio.CancelledError) as exc:
        exception = type(exc).__name__
    finally:
        sys.settrace(None)
        scenario.release.set()
        for waiter in waiters:
            if not waiter.done():
                waiter.cancel()
            await asyncio.gather(waiter, return_exceptions=True)
    if not injected[0]:
        raise AssertionError("SIGINT injection missed")
    return {
        "exception": exception,
        "injected": injected[0],
        "closed_after": bool(session is not None and session.closed),
    }


def _session_close_interruption_matrix() -> dict:
    begin_code = uat.Session._begin_dispose_locked.__code__
    drain_code = uat._await_close.__code__
    positions = [
        (
            "before_cancel",
            begin_code,
            _line_in(
                uat.Session._begin_dispose_locked,
                "status = _ffi.session_cancel(self._handle, turn_id)",
            ),
        ),
        (
            "after_cancel_before_publish",
            begin_code,
            _line_in(uat.Session._begin_dispose_locked, "self._close_record = record"),
        ),
        (
            "after_publication",
            begin_code,
            _line_in(uat.Session._begin_dispose_locked, "self._cond.notify_all()"),
        ),
        (
            "during_drain",
            drain_code,
            _line_in(uat._await_close, "outcome = await asyncio.shield(future)"),
        ),
    ]
    results = []
    for runner in ("raw", "runner"):
        for explicit in (True, False):
            for position, code, target in positions:
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    cwd = root / "cwd"
                    data = root / "data"
                    cwd.mkdir()
                    data.mkdir()
                    scenario = Scenario(
                        "multi",
                        cwd=cwd,
                        data=data,
                        evidence="probe",
                        planner=lambda req, body, sc: {"kind": "stall"},
                    )
                    server = FixtureServer(scenario)
                    original_open = uat._ffi.session_open
                    original_wait = uat._ffi.session_wait
                    original_close = uat._ffi.session_close
                    wait_entered = threading.Event()
                    ids = []
                    closes = []

                    def wrapped_open(*args):
                        ids.append(threading.get_native_id())
                        return original_open(*args)

                    def wrapped_wait(handle, turn_id):
                        wait_entered.set()
                        return original_wait(handle, turn_id)

                    def wrapped_close(handle):
                        status = original_close(handle)
                        closes.append(
                            [
                                bool(ids)
                                and threading.get_native_id() == ids[0],
                                status,
                            ]
                        )
                        return status

                    options = {
                        "model": "fixture",
                        "endpoint": server.endpoint,
                        "key": "offline-fixture",
                        "cwd": cwd,
                        "data": data,
                        "tools": uat.Tools.NONE,
                        "resume": None,
                    }
                    uat._ffi.session_open = wrapped_open
                    uat._ffi.session_wait = wrapped_wait
                    uat._ffi.session_close = wrapped_close
                    try:
                        if runner == "raw":
                            signal.signal(signal.SIGINT, signal.default_int_handler)
                            loop = asyncio.new_event_loop()
                            try:
                                outcome = loop.run_until_complete(
                                    _session_close_case_coro(
                                        options,
                                        scenario,
                                        explicit,
                                        code,
                                        target,
                                        wait_entered,
                                    )
                                )
                            finally:
                                loop.close()
                        else:
                            outcome = asyncio.run(
                                _session_close_case_coro(
                                    options,
                                    scenario,
                                    explicit,
                                    code,
                                    target,
                                    wait_entered,
                                )
                            )
                    finally:
                        scenario.release.set()
                        uat._ffi.session_open = original_open
                        uat._ffi.session_wait = original_wait
                        uat._ffi.session_close = original_close
                        server.close()
                        scenario.check()
                    results.append(
                        {
                            "runner": runner,
                            "explicit": explicit,
                            "position": position,
                            "exception": outcome["exception"],
                            "injected": outcome["injected"],
                            "closed_after": outcome["closed_after"],
                            "closes": closes,
                            "owner_worker": bool(closes)
                            and all(item[0] for item in closes),
                        }
                    )
    return {"cases": results}


def _session_close_cancel_failures() -> dict:
    results = []
    failures = [
        ("non_ok_failed", int(uat.Status.FAILED), None),
        ("non_ok_unknown", int(uat.Status.UNKNOWN), None),
        ("exception", None, RuntimeError("cancel failed before dispatch")),
    ]
    for explicit in (True, False):
        for name, status, error in failures:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                cwd = root / "cwd"
                data = root / "data"
                cwd.mkdir()
                data.mkdir()
                scenario = Scenario(
                    "multi",
                    cwd=cwd,
                    data=data,
                    evidence="probe",
                    planner=lambda req, body, sc: {"kind": "stall"},
                )
                server = FixtureServer(scenario)
                original_open = uat._ffi.session_open
                original_wait = uat._ffi.session_wait
                original_close = uat._ffi.session_close
                original_cancel = uat._ffi.session_cancel
                wait_entered = threading.Event()
                ids = []
                closes = []
                cancel_calls = [0]

                def wrapped_open(*args):
                    ids.append(threading.get_native_id())
                    return original_open(*args)

                def wrapped_wait(handle, turn_id):
                    wait_entered.set()
                    return original_wait(handle, turn_id)

                def wrapped_close(handle):
                    close_status = original_close(handle)
                    closes.append(
                        [
                            bool(ids) and threading.get_native_id() == ids[0],
                            close_status,
                        ]
                    )
                    return close_status

                def wrapped_cancel(handle, turn_id):
                    cancel_calls[0] += 1
                    if cancel_calls[0] == 1:
                        if error is not None:
                            raise error
                        return status
                    return original_cancel(handle, turn_id)

                options = {
                    "model": "fixture",
                    "endpoint": server.endpoint,
                    "key": "offline-fixture",
                    "cwd": cwd,
                    "data": data,
                    "tools": uat.Tools.NONE,
                    "resume": None,
                }
                uat._ffi.session_open = wrapped_open
                uat._ffi.session_wait = wrapped_wait
                uat._ffi.session_close = wrapped_close
                uat._ffi.session_cancel = wrapped_cancel

                async def case():
                    waiters = []
                    session = uat.Session.scope()
                    first_error = None
                    closed_after_failure = None
                    retry_closed = None
                    if explicit:
                        async with session:
                            await session.open(**options)
                            sub = session.submit("stall")
                            waiters.append(asyncio.create_task(session.wait(sub)))
                            await _wait_thread_event(wait_entered)
                            try:
                                await session.close()
                            except BaseException as exc:
                                first_error = exc
                                closed_after_failure = session.closed
                                await session.close()
                                retry_closed = session.closed
                    else:
                        try:
                            async with session:
                                await session.open(**options)
                                sub = session.submit("stall")
                                waiters.append(asyncio.create_task(session.wait(sub)))
                                await _wait_thread_event(wait_entered)
                        except BaseException as exc:
                            first_error = exc
                            closed_after_failure = session.closed
                            await session.close()
                            retry_closed = session.closed
                    scenario.release.set()
                    for waiter in waiters:
                        if not waiter.done():
                            waiter.cancel()
                        await asyncio.gather(waiter, return_exceptions=True)
                    return {
                        "first_exception": (
                            type(first_error).__name__
                            if first_error is not None
                            else None
                        ),
                        "first_status": (
                            int(first_error.status)
                            if getattr(first_error, "status", None) is not None
                            else None
                        ),
                        "closed_after_failure": closed_after_failure,
                        "retry_closed": retry_closed,
                        "closed_final": session.closed,
                    }

                try:
                    outcome = asyncio.run(case())
                finally:
                    scenario.release.set()
                    uat._ffi.session_open = original_open
                    uat._ffi.session_wait = original_wait
                    uat._ffi.session_close = original_close
                    uat._ffi.session_cancel = original_cancel
                    server.close()
                    scenario.check()
                results.append(
                    {
                        "explicit": explicit,
                        "failure": name,
                        "cancel_calls": cancel_calls[0],
                        "closes": closes,
                        **outcome,
                    }
                )
    return {"cases": results}


def _session_close_failure_race() -> dict:
    from fixture import worker_child_pids

    drain_code = uat._await_close.__code__
    drain_line = _line_in(
        uat._await_close, "outcome = await asyncio.shield(future)"
    )
    scope_code = uat.Session._dispose_for_scope.__code__
    scope_line = _line_in(uat.Session._dispose_for_scope, "if record is None:")
    results = []
    for explicit in (True, False):
        for delayed in (False, True):
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                cwd = root / "cwd"
                data = root / "data"
                cwd.mkdir()
                data.mkdir()
                scenario = Scenario(
                    "multi",
                    cwd=cwd,
                    data=data,
                    evidence="probe",
                    planner=lambda req, body, sc: {"kind": "text", "text": "unused"},
                )
                server = FixtureServer(scenario)
                original_open = uat._ffi.session_open
                original_close = uat._ffi.session_close
                ids = []
                closes = []

                def recording_open(*args):
                    ids.append(threading.get_native_id())
                    return original_open(*args)

                def wrapped_close(handle):
                    if delayed:
                        time.sleep(0.1)
                    status = original_close(handle)
                    closes.append(
                        [
                            bool(ids)
                            and threading.get_native_id() == ids[0],
                            status,
                        ]
                    )
                    return status

                options = {
                    "model": "fixture",
                    "endpoint": server.endpoint,
                    "key": "offline-fixture",
                    "cwd": cwd,
                    "data": data,
                    "tools": uat.Tools.NONE,
                    "resume": None,
                }
                uat._ffi.session_open = recording_open
                uat._ffi.session_close = wrapped_close

                async def case():
                    injected = [False]
                    holder = []

                    def trace(frame, event, arg):
                        if (
                            event == "line"
                            and frame.f_code is target_code
                            and frame.f_lineno == target_line
                        ):
                            sys.settrace(None)
                            injected[0] = True
                            if not delayed and holder:
                                holder[0]._open_record.thread.join(2)
                            signal.raise_signal(signal.SIGINT)
                        return trace

                    target_code = drain_code if explicit else scope_code
                    target_line = drain_line if explicit else scope_line
                    error = None
                    session = None
                    try:
                        async with uat.Session.scope() as session:
                            holder.append(session)
                            await session.open(**options)
                            targets = worker_child_pids()
                            if len(targets) != 1:
                                raise AssertionError(
                                    f"expected 1 worker child, got {targets}"
                                )
                            os.kill(targets[0], signal.SIGKILL)
                            await asyncio.sleep(0.1)
                            sys.settrace(trace)
                            if explicit:
                                await session.close()
                    except BaseException as exc:
                        if not injected[0]:
                            raise
                        error = exc
                    finally:
                        sys.settrace(None)
                    return {
                        "exception": type(error).__name__ if error is not None else None,
                        "status": (
                            int(error.status)
                            if getattr(error, "status", None) is not None
                            else None
                        ),
                        "closed": bool(session is not None and session.closed),
                        "reported": bool(
                            session is not None and session._close_outcome_reported
                        ),
                    }

                try:
                    signal.signal(signal.SIGINT, signal.default_int_handler)
                    loop = asyncio.new_event_loop()
                    try:
                        outcome = loop.run_until_complete(case())
                    finally:
                        loop.close()
                finally:
                    uat._ffi.session_open = original_open
                    uat._ffi.session_close = original_close
                    server.close()
                    scenario.check()
                results.append(
                    {
                        "explicit": explicit,
                        "delayed": delayed,
                        "closes": closes,
                        **outcome,
                    }
                )
    return {"cases": results}


def _session_open_heartbeat_probe(mode: str) -> dict:
    release = threading.Event()
    open_called = threading.Event()
    open_ids = []
    close_ids = []
    closes = []
    launches = [0]
    original_start = threading.Thread.start

    def guarded_start(thread):
        launches[0] += 1
        if launches[0] > 1:
            raise RuntimeError("further thread launches forbidden")
        return original_start(thread)

    def fake_open(*args):
        open_ids.append(threading.get_native_id())
        open_called.set()
        release.wait(5)
        return int(uat.Status.OK), 4242, b"session-4242"

    def fake_close(handle):
        close_ids.append(threading.get_native_id())
        closes.append(handle)
        time.sleep(0.15)
        return int(uat.Status.OK)

    threading.Thread.start = guarded_start
    uat._ffi.session_open = fake_open
    uat._ffi.session_close = fake_close

    async def main(root: Path) -> dict:
        loop = asyncio.get_running_loop()
        ticks = []
        stop = asyncio.Event()

        async def heartbeat():
            while not stop.is_set():
                ticks.append(loop.time())
                await asyncio.sleep(0.005)

        options = _session_open_options(root)
        target_line = _session_open_line("if outcome.error is not None:")
        open_code = uat.Session.open.__code__

        async def body():
            async with uat.Session.scope() as session:
                await session.open(**options)

        if mode == "session-heartbeat-after":

            def trace(frame, event, arg):
                if (
                    event == "line"
                    and frame.f_code is open_code
                    and frame.f_lineno == target_line
                ):
                    sys.settrace(None)
                    current = asyncio.current_task()
                    if current is not None:
                        current.cancel()
                return trace

            sys.settrace(trace)
        beat = asyncio.create_task(heartbeat())
        task = asyncio.create_task(body())
        cancelled = False
        try:
            while not open_called.is_set():
                await asyncio.sleep(0.001)
            if mode == "session-heartbeat-before":
                task.cancel()
                await asyncio.sleep(0)
                task.cancel()
                await asyncio.sleep(0)
            release.set()
            try:
                await asyncio.wait_for(task, 5)
            except asyncio.CancelledError:
                cancelled = True
        finally:
            sys.settrace(None)
            stop.set()
            await beat
            release.set()
        gaps = [b - a for a, b in zip(ticks, ticks[1:])]
        return {
            "mode": mode,
            "cancelled": cancelled,
            "task_cancelled": task.cancelled(),
            "closes": closes,
            "same_worker": bool(open_ids and close_ids and open_ids == close_ids),
            "max_gap": max(gaps) if gaps else 0.0,
            "ticks": len(ticks),
            "thread_launches": launches[0],
        }

    with tempfile.TemporaryDirectory() as tmp:
        return asyncio.run(main(Path(tmp)))


def _session_wait_heartbeat_probe() -> dict:
    release_wait = threading.Event()
    wait_called = threading.Event()
    open_ids = []
    wait_ids = []
    close_ids = []
    closes = []
    cancels = []
    launches = [0]
    original_start = threading.Thread.start

    def guarded_start(thread):
        launches[0] += 1
        if launches[0] > 1:
            raise RuntimeError("further thread launches forbidden")
        return original_start(thread)

    def fake_open(*args):
        open_ids.append(threading.get_native_id())
        return int(uat.Status.OK), 4242, b"session-4242"

    def fake_submit(handle, prompt):
        return int(uat.Status.OK), 1

    def fake_cancel(handle, turn_id):
        cancels.append(turn_id)
        release_wait.set()
        return int(uat.Status.OK)

    def fake_wait(handle, turn_id):
        wait_ids.append(threading.get_native_id())
        wait_called.set()
        release_wait.wait(5)
        return int(uat.Status.CANCELLED), None

    def fake_close(handle):
        close_ids.append(threading.get_native_id())
        closes.append(handle)
        time.sleep(0.15)
        return int(uat.Status.OK)

    threading.Thread.start = guarded_start
    uat._ffi.session_open = fake_open
    uat._ffi.session_submit = fake_submit
    uat._ffi.session_cancel = fake_cancel
    uat._ffi.session_wait = fake_wait
    uat._ffi.session_close = fake_close

    async def main(root: Path) -> dict:
        loop = asyncio.get_running_loop()
        ticks = []
        stop = asyncio.Event()

        async def heartbeat():
            while not stop.is_set():
                ticks.append(loop.time())
                await asyncio.sleep(0.005)

        beat = asyncio.create_task(heartbeat())
        close_task = None
        waiter_cancelled = False
        close_cancelled = False
        closed_after = False
        options = _session_open_options(root)
        try:
            async with uat.Session.scope() as session:
                await session.open(**options)
                sub = session.submit("probe")
                waiter = asyncio.create_task(session.wait(sub))
                while not wait_called.is_set():
                    await asyncio.sleep(0.001)
                waiter.cancel()
                waiter.cancel()
                try:
                    await waiter
                except asyncio.CancelledError:
                    waiter_cancelled = True
                close_task = asyncio.create_task(session.close())
                await asyncio.sleep(0.02)
                close_task.cancel()
                await asyncio.sleep(0.02)
                close_task.cancel()
                try:
                    await asyncio.wait_for(close_task, 5)
                except asyncio.CancelledError:
                    close_cancelled = True
                closed_after = session.closed
        finally:
            stop.set()
            await beat
            release_wait.set()

        gaps = [b - a for a, b in zip(ticks, ticks[1:])]
        owner_ids = open_ids + wait_ids + close_ids
        return {
            "waiter_cancelled": waiter_cancelled,
            "close_cancelled": close_cancelled,
            "closed_after": closed_after,
            "closes": closes,
            "cancels": cancels,
            "same_worker": bool(owner_ids)
            and all(i == owner_ids[0] for i in owner_ids),
            "max_gap": max(gaps) if gaps else 0.0,
            "ticks": len(ticks),
            "thread_launches": launches[0],
        }

    with tempfile.TemporaryDirectory() as tmp:
        return asyncio.run(main(Path(tmp)))


def main() -> int:
    mode = sys.argv[1]
    if mode == "sigint-start-retry":
        result = _sigint_start_retry()
    elif mode == "seven-interruptions":
        result = _seven_interruptions()
    elif mode == "loop-close-start":
        result = _loop_close_probe()
    elif mode == "loop-close-wait":
        result = _loop_close_wait_probe()
    elif mode == "close-interruption-matrix":
        result = _close_interruption_matrix()
    elif mode == "close-cancel-failures":
        result = _close_cancel_failures()
    elif mode == "close-failure-race":
        result = _close_failure_race()
    elif mode in ("heartbeat-before", "heartbeat-after"):
        result = _heartbeat_probe(mode)
    elif mode == "session-sigint-open-retry":
        result = _sigint_session_open_retry()
    elif mode == "session-seven-open-interruptions":
        result = _seven_session_open_interruptions()
    elif mode == "session-loop-close-open":
        result = _session_loop_close_open_probe()
    elif mode == "session-loop-close-wait":
        result = _session_loop_close_wait_probe()
    elif mode == "session-close-interruption-matrix":
        result = _session_close_interruption_matrix()
    elif mode == "session-close-cancel-failures":
        result = _session_close_cancel_failures()
    elif mode == "session-close-failure-race":
        result = _session_close_failure_race()
    elif mode in ("session-heartbeat-before", "session-heartbeat-after"):
        result = _session_open_heartbeat_probe(mode)
    elif mode == "session-wait-heartbeat":
        result = _session_wait_heartbeat_probe()
    else:
        print(f"unknown probe mode {mode!r}", file=sys.stderr)
        return 2
    print(json.dumps(result), flush=True)
    return 0


if __name__ == "__main__":
    sys.exit(main())
