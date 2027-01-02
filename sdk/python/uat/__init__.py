"""Asyncio wrapper over the uat-ffi C ABI.

Two pre-owned async scopes are provided:
- ``Session.scope()`` wraps the multi-turn ``uat_v2_*`` ABI: open once (fresh or
  strict resume by exact session ID), submit sequential turns, cancel by turn
  ID, and close exclusively. Submissions are admitted synchronously under the
  scope lock and return a ``Submission`` carrying its handle-local turn ID;
  awaiting it (or ``Session.wait``) returns a ``TurnResult`` with ID, status,
  and text, or raises a typed ``UatError`` with ``status`` and ``turn_id``.
- ``Turn.scope()`` wraps the single-turn ``uat_v1_*`` ABI unchanged:
  ``async with Turn.scope() as turn: await turn.start(...)``.

Both use one pre-owned non-daemon owner worker thread per opened native handle
that performs native open/wait/close sequentially and dispatches no extra
threads for wait, cancel, or close. Both share one lock-gated admission and
drained disposal model; waiter cancellation never closes the native handle by
itself and never performs a second native wait. Close consumes the native
handle exactly once even when native close fails. Cancellation support is
cooperative asyncio only and installs no signal handlers.

The Linux ABI may change between releases. Keep ``libuat_ffi.so`` and the matching
adjacent executable ``uat-worker`` built from the same checkout, loaded via
absolute ``UAT_FFI_LIBRARY`` path and never unloaded. Close every scope
explicitly because the non-daemon owner worker can block interpreter shutdown.
"""

from __future__ import annotations

import asyncio
import os
import threading
from typing import Any, NamedTuple, Optional, Union

from . import _ffi
from ._ffi import Status, Tools

__all__ = [
    "Status",
    "Tools",
    "Turn",
    "Session",
    "Submission",
    "TurnResult",
    "UatError",
    "UatInvalidError",
    "UatFailedError",
    "UatCancelledError",
    "UatBusyError",
    "UatUnknownError",
]


class UatError(Exception):
    """Base error carrying the operation, native status, and optional turn ID."""

    def __init__(
        self,
        operation: str,
        status: Union[Status, int],
        turn_id: Optional[int] = None,
    ):
        try:
            status_value: Union[Status, int] = Status(status)
        except ValueError:
            status_value = status
        self.operation = operation
        self.status = status_value
        self.turn_id = turn_id
        if isinstance(status_value, Status):
            label = f"{status_value.name} ({status_value.value})"
        else:
            label = str(status_value)
        super().__init__(f"{operation} returned {label}")


class UatInvalidError(UatError):
    def __init__(self, operation: str, turn_id: Optional[int] = None):
        super().__init__(operation, Status.INVALID, turn_id)


class UatFailedError(UatError):
    def __init__(self, operation: str, turn_id: Optional[int] = None):
        super().__init__(operation, Status.FAILED, turn_id)


class UatCancelledError(UatError):
    def __init__(self, operation: str, turn_id: Optional[int] = None):
        super().__init__(operation, Status.CANCELLED, turn_id)


class UatBusyError(UatError):
    def __init__(self, operation: str, turn_id: Optional[int] = None):
        super().__init__(operation, Status.BUSY, turn_id)


class UatUnknownError(UatError):
    def __init__(self, operation: str, turn_id: Optional[int] = None):
        super().__init__(operation, Status.UNKNOWN, turn_id)


def _raise_for_status(
    operation: str, status: int, turn_id: Optional[int] = None
) -> None:
    if status == Status.OK:
        return
    if status == Status.INVALID:
        raise UatInvalidError(operation, turn_id)
    if status == Status.FAILED:
        raise UatFailedError(operation, turn_id)
    if status == Status.CANCELLED:
        raise UatCancelledError(operation, turn_id)
    if status == Status.BUSY:
        raise UatBusyError(operation, turn_id)
    if status == Status.UNKNOWN:
        raise UatUnknownError(operation, turn_id)
    raise UatError(operation, status, turn_id)


def _option_text(name: str, value: Any, *, path: bool = False) -> bytes:
    if path and isinstance(value, os.PathLike):
        value = os.fspath(value)
    if not isinstance(value, str):
        raise TypeError(f"{name} must be a str")
    encoded = value.encode("utf-8")
    if b"\0" in encoded:
        raise ValueError(f"{name} must not contain NUL")
    return encoded


class _WaitOutcome(NamedTuple):
    status: int
    data: Optional[bytes]
    error: Optional[BaseException]


class _CloseOutcome(NamedTuple):
    status: int
    error: Optional[BaseException]


class _StartOutcome(NamedTuple):
    status: int
    handle: Optional[int]
    error: Optional[BaseException]


def _resolve_future(future: asyncio.Future[Any], outcome: Any) -> None:
    if not future.done():
        future.set_result(outcome)


def _resolve_thread_safe(
    loop: asyncio.AbstractEventLoop, future: asyncio.Future[Any], outcome: Any
) -> bool:
    try:
        loop.call_soon_threadsafe(_resolve_future, future, outcome)
        return True
    except RuntimeError:
        # The loop closed before completion; the native call has still settled.
        return False


async def _await_close(
    future: asyncio.Future[_CloseOutcome],
) -> tuple[_CloseOutcome, bool]:
    cancelled = False
    while True:
        try:
            outcome = await asyncio.shield(future)
            break
        except asyncio.CancelledError:
            cancelled = True
            if future.done():
                outcome = future.result()
                break
            continue
    return outcome, cancelled


def _status_error(
    operation: str, status: int, turn_id: Optional[int] = None
) -> Optional[UatError]:
    if status == Status.OK:
        return None
    if status == Status.INVALID:
        return UatInvalidError(operation, turn_id)
    if status == Status.FAILED:
        return UatFailedError(operation, turn_id)
    if status == Status.CANCELLED:
        return UatCancelledError(operation, turn_id)
    if status == Status.BUSY:
        return UatBusyError(operation, turn_id)
    if status == Status.UNKNOWN:
        return UatUnknownError(operation, turn_id)
    return UatError(operation, status, turn_id)


class _StartRecord:
    __slots__ = ("loop", "future", "thread")

    def __init__(
        self,
        loop: asyncio.AbstractEventLoop,
        future: asyncio.Future[_StartOutcome],
    ) -> None:
        self.loop = loop
        self.future = future
        self.thread: Optional[threading.Thread] = None


class _WaitRecord:
    __slots__ = ("handle", "loop", "future", "done")

    def __init__(
        self,
        handle: int,
        loop: asyncio.AbstractEventLoop,
        future: asyncio.Future[_WaitOutcome],
    ) -> None:
        self.handle = handle
        self.loop = loop
        self.future = future
        self.done = threading.Event()


class _CloseRecord:
    __slots__ = ("loop", "future")

    def __init__(
        self,
        loop: asyncio.AbstractEventLoop,
        future: asyncio.Future[_CloseOutcome],
    ) -> None:
        self.loop = loop
        self.future = future


_CONSTRUCT_TOKEN = object()


class Turn:
    """One pre-owned async scope for one fresh UAT session and submission."""

    def __new__(cls, handle: Any = None, *, _token: Any = None):
        if _token is not _CONSTRUCT_TOKEN:
            raise TypeError("Turn cannot be constructed directly; use Turn.scope()")
        return super().__new__(cls)

    def __init__(self, handle: int = 0, *, _token: Any = None):
        if _token is not _CONSTRUCT_TOKEN:
            raise TypeError("Turn cannot be constructed directly; use Turn.scope()")
        self._handle: Optional[int] = None
        self._lock = threading.Lock()
        self._cond = threading.Condition(self._lock)
        self._closed = False
        self._closing = False
        self._owner_exited = False
        self._start_record: Optional[_StartRecord] = None
        self._wait_record: Optional[_WaitRecord] = None
        self._close_record: Optional[_CloseRecord] = None
        self._close_outcome_reported = False

    def __copy__(self):
        raise TypeError("Turn handles cannot be copied; use Turn.scope()")

    def __deepcopy__(self, memo: Any):
        raise TypeError("Turn handles cannot be copied; use Turn.scope()")

    @classmethod
    def scope(cls) -> "Turn":
        """Create a pre-owned scope before any native resource is started."""
        return cls(_token=_CONSTRUCT_TOKEN)

    async def __aenter__(self) -> "Turn":
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> bool:
        error, cancelled = await self._dispose_for_scope()
        if error is not None:
            raise error
        if exc_type is None and cancelled:
            raise asyncio.CancelledError()
        return False

    async def start(
        self,
        *,
        model: str,
        endpoint: str,
        key: str,
        cwd: Union[str, os.PathLike[str]],
        data: Union[str, os.PathLike[str]],
        prompt: str,
        tools: Union[Tools, int] = Tools.NONE,
    ) -> None:
        """Start the single submission inside this pre-owned scope."""
        encoded = (
            _option_text("model", model),
            _option_text("endpoint", endpoint),
            _option_text("key", key),
            _option_text("cwd", cwd, path=True),
            _option_text("data", data, path=True),
            _option_text("prompt", prompt),
        )
        if isinstance(tools, bool) or not isinstance(tools, int):
            raise TypeError("tools must be Tools.NONE or Tools.READ")
        if not 0 <= int(tools) <= 0xFFFFFFFF:
            raise ValueError("tools must be a uint32")
        loop = asyncio.get_running_loop()
        with self._lock:
            if (
                self._closed
                or self._closing
                or self._close_record is not None
                or self._start_record is not None
                or self._handle is not None
            ):
                raise UatInvalidError("uat_v1_start")
            future: asyncio.Future[_StartOutcome] = loop.create_future()
            record = _StartRecord(loop, future)
            thread = threading.Thread(
                target=self._owner_worker,
                args=(record, encoded, int(tools)),
                name="uat-ffi-owner",
                daemon=False,
            )
            record.thread = thread
            try:
                thread.start()
            except BaseException:
                future.cancel()
                raise
            self._start_record = record
        outcome = await asyncio.shield(future)
        if outcome.error is not None:
            raise outcome.error
        _raise_for_status("uat_v1_start", outcome.status)
        if outcome.handle is None:
            raise UatFailedError("uat_v1_start")
        await asyncio.sleep(0)
        return None

    def _owner_worker(
        self,
        start_record: _StartRecord,
        encoded: tuple[bytes, ...],
        tools: int,
    ) -> None:
        with self._lock:
            if self._start_record is not start_record:
                return
        status = int(Status.FAILED)
        handle: Optional[int] = None
        error: Optional[BaseException] = None
        try:
            status, handle = _ffi.start(*encoded, tools)
        except BaseException as exc:
            error = exc
        outcome = _StartOutcome(status, handle, error)
        with self._lock:
            if handle is not None:
                self._handle = handle
        _resolve_thread_safe(start_record.loop, start_record.future, outcome)
        if handle is None:
            close_record = None
            with self._lock:
                close_record = self._close_record
                self._owner_exited = True
                if close_record is not None:
                    self._closed = True
                self._cond.notify_all()
            if close_record is not None:
                _resolve_thread_safe(
                    close_record.loop,
                    close_record.future,
                    _CloseOutcome(int(Status.OK), None),
                )
            return
        loop = start_record.loop
        executed_wait = False
        close_record = None
        while True:
            with self._lock:
                close_rec = self._close_record
                wait_rec = None if executed_wait else self._wait_record
                if close_rec is not None and wait_rec is None:
                    close_record = close_rec
                    break
                if wait_rec is None:
                    if loop.is_closed():
                        self._closing = True
                        break
                    self._cond.wait(0.01)
                    continue
            if close_rec is not None:
                try:
                    _ffi.cancel(handle)
                except BaseException:
                    pass
            wait_status = int(Status.FAILED)
            wait_data: Optional[bytes] = None
            wait_error: Optional[BaseException] = None
            try:
                wait_status, wait_data = _ffi.wait(wait_rec.handle)
            except BaseException as exc:
                wait_error = exc
            wait_rec.done.set()
            _resolve_thread_safe(
                wait_rec.loop,
                wait_rec.future,
                _WaitOutcome(wait_status, wait_data, wait_error),
            )
            executed_wait = True
        close_status = int(Status.FAILED)
        close_error: Optional[BaseException] = None
        native_attempted = False
        try:
            native_attempted = True
            close_status = _ffi.close(handle)
        except BaseException as exc:
            close_error = close_error or exc
        finally:
            with self._lock:
                if native_attempted:
                    self._handle = None
                    self._closed = True
                self._closing = False
                self._owner_exited = True
                self._cond.notify_all()
            if close_record is not None:
                _resolve_thread_safe(
                    close_record.loop,
                    close_record.future,
                    _CloseOutcome(close_status, close_error),
                )

    @property
    def closed(self) -> bool:
        with self._lock:
            return self._closed

    def cancel(self) -> None:
        """Latch an idempotent cancellation request; it may race the HTTP request."""
        with self._lock:
            if (
                self._closing
                or self._close_record is not None
                or self._closed
                or self._handle is None
            ):
                raise UatInvalidError("uat_v1_cancel")
            # Keep the handle alive and exclusive against close during this quick call.
            status = _ffi.cancel(self._handle)
        _raise_for_status("uat_v1_cancel", status)

    async def wait(self) -> str:
        """Await the one allowed native wait and return the UTF-8 answer text."""
        loop = asyncio.get_running_loop()
        with self._lock:
            if (
                self._closing
                or self._close_record is not None
                or self._closed
                or self._owner_exited
                or self._wait_record is not None
                or self._handle is None
            ):
                raise UatInvalidError("uat_v1_wait")
            future: asyncio.Future[_WaitOutcome] = loop.create_future()
            record = _WaitRecord(self._handle, loop, future)
            self._wait_record = record
            self._cond.notify_all()
        outcome = await asyncio.shield(future)
        if outcome.error is not None:
            raise outcome.error
        _raise_for_status("uat_v1_wait", outcome.status)
        if outcome.data is None:
            raise UatFailedError("uat_v1_wait")
        return outcome.data.decode("utf-8")

    def __await__(self):
        return self.wait().__await__()

    def _begin_dispose_locked(
        self, loop: asyncio.AbstractEventLoop
    ) -> tuple[Optional[_CloseRecord], bool]:
        if self._start_record is None or self._owner_exited:
            self._closed = True
            return None, True
        future: asyncio.Future[_CloseOutcome] = loop.create_future()
        record = _CloseRecord(loop, future)
        if (
            self._handle is not None
            and self._wait_record is not None
            and not self._wait_record.done.is_set()
        ):
            status = _ffi.cancel(self._handle)
            if status != Status.OK:
                _raise_for_status("uat_v1_cancel", status)
        self._close_record = record
        self._cond.notify_all()
        return record, False

    async def close(self) -> None:
        """Close exactly once, confirming any active wait/copy finished first."""
        loop = asyncio.get_running_loop()
        with self._lock:
            if self._closing or self._close_record is not None or self._closed:
                raise UatInvalidError("uat_v1_close")
            record, immediate = self._begin_dispose_locked(loop)
            if immediate:
                self._close_outcome_reported = True
                return
        outcome, cancelled = await _await_close(record.future)
        with self._lock:
            self._close_outcome_reported = True
        if outcome.error is not None:
            raise outcome.error
        error = _status_error("uat_v1_close", outcome.status)
        if error is not None:
            raise error
        if cancelled:
            raise asyncio.CancelledError()

    def _prepare_scope_disposal(
        self, loop: asyncio.AbstractEventLoop
    ) -> tuple[Optional[_CloseRecord], bool]:
        with self._lock:
            if self._close_record is not None:
                if self._closed and self._close_outcome_reported:
                    return None, False
                return self._close_record, False
            if self._closed or self._closing:
                return None, False
            return self._begin_dispose_locked(loop)

    async def _dispose_for_scope(self) -> tuple[Optional[UatError], bool]:
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            return None, False
        pending_interrupt: Optional[KeyboardInterrupt] = None
        record: Optional[_CloseRecord] = None
        immediate = False
        try:
            record, immediate = self._prepare_scope_disposal(loop)
            if record is None:
                if immediate:
                    with self._lock:
                        self._close_outcome_reported = True
                return None, False
        except KeyboardInterrupt as exc:
            pending_interrupt = exc
            record, immediate = self._prepare_scope_disposal(loop)
            if record is None:
                if immediate:
                    with self._lock:
                        self._close_outcome_reported = True
                raise pending_interrupt
        assert record is not None
        try:
            outcome, cancelled = await _await_close(record.future)
        except KeyboardInterrupt as exc:
            if pending_interrupt is not None:
                raise
            pending_interrupt = exc
            outcome, cancelled = await _await_close(record.future)
        with self._lock:
            already = self._close_outcome_reported
            self._close_outcome_reported = True
        error = outcome.error
        if error is None:
            error = _status_error("uat_v1_close", outcome.status)
        if error is not None and not already:
            raise error
        if pending_interrupt is not None:
            raise pending_interrupt
        return None, cancelled


class TurnResult(NamedTuple):
    """Authoritative settled result of one ``uat_v2`` submission."""

    id: int
    status: Status
    text: str


class _OpenOutcome(NamedTuple):
    status: int
    handle: Optional[int]
    session_id: Optional[str]
    error: Optional[BaseException]


class _OpenRecord:
    __slots__ = ("loop", "future", "thread")

    def __init__(
        self,
        loop: asyncio.AbstractEventLoop,
        future: asyncio.Future[_OpenOutcome],
    ) -> None:
        self.loop = loop
        self.future = future
        self.thread: Optional[threading.Thread] = None


class _SessionWaitOutcome(NamedTuple):
    status: int
    data: Optional[bytes]
    error: Optional[BaseException]


class _SessionWaitRecord:
    __slots__ = ("handle", "turn_id", "loop", "future", "done", "claimed")

    def __init__(
        self,
        handle: int,
        turn_id: int,
        loop: asyncio.AbstractEventLoop,
        future: asyncio.Future[_SessionWaitOutcome],
    ) -> None:
        self.handle = handle
        self.turn_id = turn_id
        self.loop = loop
        self.future = future
        self.done = threading.Event()
        self.claimed = False


class Submission:
    """One outstanding turn on a ``Session``, identified by its handle-local ID."""

    __slots__ = ("_session", "id")

    def __init__(self, session: "Session", turn_id: int) -> None:
        self._session = session
        self.id = turn_id

    @property
    def session_id(self) -> Optional[str]:
        return self._session.session_id

    def cancel(self) -> None:
        """Latch cancellation for this turn ID only."""
        self._session.cancel(self.id)

    async def wait(self) -> TurnResult:
        """Consume this turn's single native result."""
        return await self._session.wait(self.id)

    def __await__(self):
        return self.wait().__await__()


_SESSION_SCOPE_TOKEN = object()


class Session:
    """Pre-owned async scope over the multi-turn ``uat_v2_*`` C ABI.

    One native worker process and one non-daemon owner thread serve sequential
    turns until exclusive close. Only ``Session.scope()`` creates instances.
    """

    def __new__(cls, _token: Any = None):
        if _token is not _SESSION_SCOPE_TOKEN:
            raise TypeError("Session cannot be constructed directly; use Session.scope()")
        return super().__new__(cls)

    def __init__(self, _token: Any = None):
        if _token is not _SESSION_SCOPE_TOKEN:
            raise TypeError("Session cannot be constructed directly; use Session.scope()")
        self._handle: Optional[int] = None
        self._session_id: Optional[str] = None
        self._outstanding_id: Optional[int] = None
        self._lock = threading.Lock()
        self._cond = threading.Condition(self._lock)
        self._closed = False
        self._closing = False
        self._owner_exited = False
        self._open_record: Optional[_OpenRecord] = None
        self._waits: dict[int, _SessionWaitRecord] = {}
        self._active_wait: Optional[_SessionWaitRecord] = None
        self._close_record: Optional[_CloseRecord] = None
        self._close_outcome_reported = False

    def __copy__(self):
        raise TypeError("Session handles cannot be copied; use Session.scope()")

    def __deepcopy__(self, memo: Any):
        raise TypeError("Session handles cannot be copied; use Session.scope()")

    @classmethod
    def scope(cls) -> "Session":
        """Create a pre-owned session scope before any native resource exists."""
        return cls(_token=_SESSION_SCOPE_TOKEN)

    async def __aenter__(self) -> "Session":
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> bool:
        error, cancelled = await self._dispose_for_scope()
        if error is not None:
            raise error
        if exc_type is None and cancelled:
            raise asyncio.CancelledError()
        return False

    @property
    def closed(self) -> bool:
        with self._lock:
            return self._closed

    @property
    def session_id(self) -> Optional[str]:
        """Owned copy of the persisted session ID, valid even after close."""
        with self._lock:
            return self._session_id

    async def open(
        self,
        *,
        model: str,
        endpoint: str,
        key: str,
        cwd: Union[str, os.PathLike[str]],
        data: Union[str, os.PathLike[str]],
        tools: Union[Tools, int] = Tools.NONE,
        resume: Optional[str] = None,
    ) -> str:
        """Open a fresh persistent session or strictly resume an exact idle ID."""
        encoded = (
            _option_text("model", model),
            _option_text("endpoint", endpoint),
            _option_text("key", key),
            _option_text("cwd", cwd, path=True),
            _option_text("data", data, path=True),
        )
        resume_bytes = None if resume is None else _option_text("resume", resume)
        if isinstance(tools, bool) or not isinstance(tools, int):
            raise TypeError("tools must be Tools.NONE or Tools.READ")
        if not 0 <= int(tools) <= 0xFFFFFFFF:
            raise ValueError("tools must be a uint32")
        loop = asyncio.get_running_loop()
        with self._lock:
            if (
                self._closed
                or self._closing
                or self._close_record is not None
                or self._open_record is not None
                or self._handle is not None
            ):
                raise UatInvalidError("uat_v2_open")
            future: asyncio.Future[_OpenOutcome] = loop.create_future()
            record = _OpenRecord(loop, future)
            thread = threading.Thread(
                target=self._owner_worker,
                args=(record, encoded, resume_bytes, int(tools)),
                name="uat-ffi-session-owner",
                daemon=False,
            )
            record.thread = thread
            try:
                thread.start()
            except BaseException:
                future.cancel()
                raise
            self._open_record = record
        outcome = await asyncio.shield(future)
        if outcome.error is not None:
            raise outcome.error
        _raise_for_status("uat_v2_open", outcome.status)
        if outcome.handle is None or outcome.session_id is None:
            raise UatFailedError("uat_v2_open")
        await asyncio.sleep(0)
        return outcome.session_id

    def _owner_worker(
        self,
        open_record: _OpenRecord,
        encoded: tuple[bytes, ...],
        resume: Optional[bytes],
        tools: int,
    ) -> None:
        with self._lock:
            if self._open_record is not open_record:
                return
        status = int(Status.FAILED)
        handle: Optional[int] = None
        session_id_bytes: Optional[bytes] = None
        error: Optional[BaseException] = None
        try:
            status, handle, session_id_bytes = _ffi.session_open(
                *encoded, resume, tools
            )
        except BaseException as exc:
            error = exc
        session_id_text: Optional[str] = None
        if status == Status.OK and handle is not None and session_id_bytes is not None:
            try:
                session_id_text = session_id_bytes.decode("utf-8")
            except UnicodeDecodeError as exc:
                error = error or exc
        opened = (
            status == Status.OK
            and handle is not None
            and session_id_text is not None
            and error is None
        )
        outcome = _OpenOutcome(
            status,
            handle if opened else None,
            session_id_text if opened else None,
            error,
        )
        with self._lock:
            if opened:
                self._handle = handle
                self._session_id = session_id_text
        _resolve_thread_safe(open_record.loop, open_record.future, outcome)
        if not opened:
            close_error: Optional[BaseException] = None
            close_status = int(Status.OK)
            if handle is not None:
                try:
                    close_status = _ffi.session_close(handle)
                except BaseException as exc:
                    close_error = exc
            close_record = None
            with self._lock:
                close_record = self._close_record
                self._owner_exited = True
                if close_record is not None or handle is not None:
                    self._closed = True
                self._cond.notify_all()
            if close_record is not None:
                _resolve_thread_safe(
                    close_record.loop,
                    close_record.future,
                    _CloseOutcome(close_status if handle is not None else int(Status.OK), close_error),
                )
            return
        assert handle is not None
        loop = open_record.loop
        close_record = None
        while True:
            with self._lock:
                close_rec = self._close_record
                wait_rec = next(
                    (
                        rec
                        for rec in self._waits.values()
                        if not rec.claimed
                    ),
                    None,
                )
                if wait_rec is None:
                    if close_rec is not None:
                        close_record = close_rec
                        break
                    if loop.is_closed():
                        self._closing = True
                        break
                    self._cond.wait(0.01)
                    continue
                wait_rec.claimed = True
                self._active_wait = wait_rec
            wait_status = int(Status.FAILED)
            wait_data: Optional[bytes] = None
            wait_error: Optional[BaseException] = None
            try:
                wait_status, wait_data = _ffi.session_wait(
                    wait_rec.handle, wait_rec.turn_id
                )
            except BaseException as exc:
                wait_error = exc
            with self._lock:
                self._active_wait = None
                if self._outstanding_id == wait_rec.turn_id:
                    self._outstanding_id = None
                if self._waits.get(wait_rec.turn_id) is wait_rec:
                    self._waits.pop(wait_rec.turn_id, None)
                wait_rec.done.set()
            _resolve_thread_safe(
                wait_rec.loop,
                wait_rec.future,
                _SessionWaitOutcome(wait_status, wait_data, wait_error),
            )
        close_status = int(Status.FAILED)
        close_error: Optional[BaseException] = None
        native_attempted = False
        try:
            native_attempted = True
            close_status = _ffi.session_close(handle)
        except BaseException as exc:
            close_error = close_error or exc
        finally:
            with self._lock:
                if native_attempted:
                    self._handle = None
                    self._closed = True
                self._closing = False
                self._owner_exited = True
                self._cond.notify_all()
            if close_record is not None:
                _resolve_thread_safe(
                    close_record.loop,
                    close_record.future,
                    _CloseOutcome(close_status, close_error),
                )

    def _turn_id_or_none(
        self,
        turn: Optional[Union[Submission, int]],
        *,
        allow_default: bool = False,
    ) -> Optional[int]:
        if turn is None:
            if allow_default and self._outstanding_id is not None:
                return self._outstanding_id
            return None
        if isinstance(turn, Submission):
            if turn._session is not self:
                return None
            turn_id = turn.id
        elif isinstance(turn, bool) or not isinstance(turn, int):
            return None
        else:
            turn_id = turn
        return turn_id if 0 <= turn_id < (1 << 64) else None

    def _resolve_turn_id(
        self,
        turn: Optional[Union[Submission, int]],
        operation: str,
        *,
        allow_default: bool = False,
    ) -> int:
        if turn is None:
            if allow_default and self._outstanding_id is not None:
                return self._outstanding_id
            raise UatInvalidError(operation)
        if isinstance(turn, Submission):
            if turn._session is not self:
                raise UatInvalidError(operation)
            turn_id = turn.id
        elif isinstance(turn, bool) or not isinstance(turn, int):
            raise TypeError("turn must be a uint64 ID or Submission")
        else:
            turn_id = turn
        if not 0 <= turn_id < (1 << 64):
            raise ValueError("turn ID must be a uint64")
        return turn_id

    def submit(self, prompt: str) -> Submission:
        """Submit one prompt and return its handle; concurrent turns raise UatBusyError."""
        prompt_bytes = _option_text("prompt", prompt)
        with self._lock:
            if (
                self._closing
                or self._close_record is not None
                or self._closed
                or self._owner_exited
                or self._handle is None
            ):
                raise UatInvalidError("uat_v2_submit")
            status, turn_id = _ffi.session_submit(self._handle, prompt_bytes)
            if status != Status.OK:
                _raise_for_status("uat_v2_submit", status)
            self._outstanding_id = turn_id
            return Submission(self, turn_id)

    def cancel(self, turn: Optional[Union[Submission, int]] = None) -> None:
        """Latch cancellation for ``turn`` (or the outstanding turn if omitted)."""
        with self._lock:
            if (
                self._closing
                or self._close_record is not None
                or self._closed
                or self._handle is None
            ):
                raise UatInvalidError(
                    "uat_v2_cancel",
                    self._turn_id_or_none(turn, allow_default=True),
                )
            turn_id = self._resolve_turn_id(turn, "uat_v2_cancel", allow_default=True)
            status = _ffi.session_cancel(self._handle, turn_id)
        _raise_for_status("uat_v2_cancel", status, turn_id=turn_id)

    async def wait(self, turn: Union[Submission, int]) -> TurnResult:
        """Await the single native wait for ``turn`` and free its native buffer."""
        loop = asyncio.get_running_loop()
        with self._lock:
            if (
                self._closing
                or self._close_record is not None
                or self._closed
                or self._owner_exited
                or self._handle is None
            ):
                raise UatInvalidError(
                    "uat_v2_wait", self._turn_id_or_none(turn)
                )
            turn_id = self._resolve_turn_id(turn, "uat_v2_wait")
            if turn_id != self._outstanding_id or turn_id in self._waits:
                raise UatInvalidError("uat_v2_wait", turn_id)
            future: asyncio.Future[_SessionWaitOutcome] = loop.create_future()
            record = _SessionWaitRecord(self._handle, turn_id, loop, future)
            self._waits[turn_id] = record
            self._cond.notify_all()
        outcome = await asyncio.shield(future)
        if outcome.error is not None:
            raise outcome.error
        _raise_for_status("uat_v2_wait", outcome.status, turn_id=turn_id)
        if outcome.data is None:
            raise UatFailedError("uat_v2_wait", turn_id)
        return TurnResult(turn_id, Status.OK, outcome.data.decode("utf-8"))

    def _begin_dispose_locked(
        self, loop: asyncio.AbstractEventLoop
    ) -> tuple[Optional[_CloseRecord], bool]:
        if self._open_record is None or self._owner_exited:
            self._closed = True
            return None, True
        future: asyncio.Future[_CloseOutcome] = loop.create_future()
        record = _CloseRecord(loop, future)
        for turn_id, wait_rec in list(self._waits.items()):
            if self._handle is None:
                break
            if wait_rec.done.is_set():
                continue
            status = _ffi.session_cancel(self._handle, turn_id)
            if status not in (Status.OK, Status.INVALID):
                _raise_for_status("uat_v2_cancel", status, turn_id=turn_id)
        self._close_record = record
        self._cond.notify_all()
        return record, False

    async def close(self) -> None:
        """Close the session exclusively once after all native work has drained."""
        loop = asyncio.get_running_loop()
        with self._lock:
            if self._closing or self._close_record is not None or self._closed:
                raise UatInvalidError("uat_v2_close")
            record, immediate = self._begin_dispose_locked(loop)
            if immediate:
                self._close_outcome_reported = True
                return
        outcome, cancelled = await _await_close(record.future)
        with self._lock:
            self._close_outcome_reported = True
        if outcome.error is not None:
            raise outcome.error
        error = _status_error("uat_v2_close", outcome.status)
        if error is not None:
            raise error
        if cancelled:
            raise asyncio.CancelledError()

    def _prepare_scope_disposal(
        self, loop: asyncio.AbstractEventLoop
    ) -> tuple[Optional[_CloseRecord], bool]:
        with self._lock:
            if self._close_record is not None:
                if self._closed and self._close_outcome_reported:
                    return None, False
                return self._close_record, False
            if self._closed or self._closing:
                return None, False
            return self._begin_dispose_locked(loop)

    async def _dispose_for_scope(self) -> tuple[Optional[UatError], bool]:
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            return None, False
        pending_interrupt: Optional[KeyboardInterrupt] = None
        record: Optional[_CloseRecord] = None
        immediate = False
        try:
            record, immediate = self._prepare_scope_disposal(loop)
            if record is None:
                if immediate:
                    with self._lock:
                        self._close_outcome_reported = True
                return None, False
        except KeyboardInterrupt as exc:
            pending_interrupt = exc
            record, immediate = self._prepare_scope_disposal(loop)
            if record is None:
                if immediate:
                    with self._lock:
                        self._close_outcome_reported = True
                raise pending_interrupt
        assert record is not None
        try:
            outcome, cancelled = await _await_close(record.future)
        except KeyboardInterrupt as exc:
            if pending_interrupt is not None:
                raise
            pending_interrupt = exc
            outcome, cancelled = await _await_close(record.future)
        with self._lock:
            already = self._close_outcome_reported
            self._close_outcome_reported = True
        error = outcome.error
        if error is None:
            error = _status_error("uat_v2_close", outcome.status)
        if error is not None and not already:
            raise error
        if pending_interrupt is not None:
            raise pending_interrupt
        return None, cancelled


from .agent import (  # noqa: E402
    AgentSession,
    AgentStream,
    AgentSubmission,
    AgentTurnResult,
    AgentUpdate,
    ApprovalEvent,
    BeforeInputHookEvent,
    BeforeModelHookEvent,
    BudgetReport,
    BudgetUsage,
    CallbackEvent,
    CustomTool,
    CustomToolContext,
    FinalEvent,
    HookContext,
    ToolApprovalRequest,
    UpdateEvent,
    custom_tool,
    image_block,
    open_agent_session,
    text_block,
)

__all__ += [
    "AgentSession",
    "AgentStream",
    "AgentSubmission",
    "AgentTurnResult",
    "AgentUpdate",
    "ApprovalEvent",
    "BeforeInputHookEvent",
    "BeforeModelHookEvent",
    "BudgetReport",
    "BudgetUsage",
    "CallbackEvent",
    "CustomTool",
    "CustomToolContext",
    "FinalEvent",
    "HookContext",
    "ToolApprovalRequest",
    "UpdateEvent",
    "custom_tool",
    "image_block",
    "open_agent_session",
    "text_block",
]
