"""Minimal ctypes binding for the uat-ffi v1, v2 and v3 C ABIs."""

from __future__ import annotations

import ctypes
import os
import sys
import threading
from enum import IntEnum
from pathlib import Path
from typing import NamedTuple, Optional, Tuple


class Status(IntEnum):
    OK = 0
    INVALID = 1
    FAILED = 2
    CANCELLED = 3
    BUSY = 4
    UNKNOWN = 5
    INVALID_OUTPUT = 6
    INVALID_SCHEMA = 7
    BUDGET_EXCEEDED = 8
    HOOK_DENIED = 9
    HOOK_TIMEOUT = 10


AgentStatus = Status


class Tools(IntEnum):
    NONE = 0
    READ = 1


class FrameKind(IntEnum):
    FINAL = 0
    UPDATE = 1
    APPROVAL = 2
    CALLBACK = 3
    HOOK = 4
    ACCEPTED = 5
    RESULT = 6
    CLOSED = 7


class AgentFrame(NamedTuple):
    input_id: int
    kind: int
    status: int
    token: bytes
    data: bytes


class _Options(ctypes.Structure):
    _fields_ = [
        ("model", ctypes.c_char_p),
        ("endpoint", ctypes.c_char_p),
        ("key", ctypes.c_char_p),
        ("cwd", ctypes.c_char_p),
        ("data", ctypes.c_char_p),
        ("prompt", ctypes.c_char_p),
        ("tools", ctypes.c_uint32),
    ]


class _SessionOptions(ctypes.Structure):
    _fields_ = [
        ("model", ctypes.c_char_p),
        ("endpoint", ctypes.c_char_p),
        ("key", ctypes.c_char_p),
        ("cwd", ctypes.c_char_p),
        ("data", ctypes.c_char_p),
        ("resume", ctypes.c_char_p),
        ("tools", ctypes.c_uint32),
    ]


class _Frame(ctypes.Structure):
    _fields_ = [
        ("input_id", ctypes.c_uint64),
        ("kind", ctypes.c_uint32),
        ("status", ctypes.c_int32),
        ("token", ctypes.c_uint8 * 32),
        ("bytes", ctypes.POINTER(ctypes.c_uint8)),
        ("len", ctypes.c_size_t),
    ]


_LIB: Optional[ctypes.CDLL] = None
_LIB_LOCK = threading.Lock()


def load() -> ctypes.CDLL:
    """Load the C library once and keep it loaded for the process lifetime."""
    global _LIB
    if _LIB is not None:
        return _LIB
    with _LIB_LOCK:
        if _LIB is not None:
            return _LIB
        override = os.environ.get("UAT_FFI_LIBRARY")
        path = (
            Path(override).resolve()
            if override
            else Path(__file__).resolve().with_name(
                {"win32": "uat_ffi.dll", "darwin": "libuat_ffi.dylib"}.get(sys.platform, "libuat_ffi.so")
            )
        )
        lib = ctypes.CDLL(str(path))
        lib.uat_v1_start.argtypes = [
            ctypes.POINTER(_Options),
            ctypes.POINTER(ctypes.c_void_p),
        ]
        lib.uat_v1_start.restype = ctypes.c_int32
        lib.uat_v1_cancel.argtypes = [ctypes.c_void_p]
        lib.uat_v1_cancel.restype = ctypes.c_int32
        lib.uat_v1_wait.argtypes = [
            ctypes.c_void_p,
            ctypes.POINTER(ctypes.c_void_p),
            ctypes.POINTER(ctypes.c_size_t),
        ]
        lib.uat_v1_wait.restype = ctypes.c_int32
        lib.uat_v1_close.argtypes = [ctypes.c_void_p]
        lib.uat_v1_close.restype = ctypes.c_int32
        lib.uat_v2_open.argtypes = [
            ctypes.POINTER(_SessionOptions),
            ctypes.POINTER(ctypes.c_void_p),
            ctypes.POINTER(ctypes.c_char_p),
        ]
        lib.uat_v2_open.restype = ctypes.c_int32
        lib.uat_v2_submit.argtypes = [
            ctypes.c_void_p,
            ctypes.c_char_p,
            ctypes.POINTER(ctypes.c_uint64),
        ]
        lib.uat_v2_submit.restype = ctypes.c_int32
        lib.uat_v2_wait.argtypes = [
            ctypes.c_void_p,
            ctypes.c_uint64,
            ctypes.POINTER(ctypes.c_void_p),
            ctypes.POINTER(ctypes.c_size_t),
        ]
        lib.uat_v2_wait.restype = ctypes.c_int32
        lib.uat_v2_cancel.argtypes = [ctypes.c_void_p, ctypes.c_uint64]
        lib.uat_v2_cancel.restype = ctypes.c_int32
        lib.uat_v2_close.argtypes = [ctypes.c_void_p]
        lib.uat_v2_close.restype = ctypes.c_int32
        lib.uat_v2_free.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
        lib.uat_v2_free.restype = None
        lib.uat_v3_open.argtypes = [
            ctypes.c_char_p,
            ctypes.POINTER(ctypes.c_void_p),
            ctypes.POINTER(ctypes.c_char_p),
        ]
        lib.uat_v3_open.restype = ctypes.c_int32
        lib.uat_v3_submit.argtypes = [
            ctypes.c_void_p,
            ctypes.c_char_p,
            ctypes.POINTER(ctypes.c_uint64),
        ]
        lib.uat_v3_submit.restype = ctypes.c_int32
        lib.uat_v3_next.argtypes = [ctypes.c_void_p, ctypes.POINTER(_Frame)]
        lib.uat_v3_next.restype = ctypes.c_int32
        lib.uat_v3_next_ex.argtypes = [
            ctypes.c_void_p,
            ctypes.POINTER(_Frame),
            ctypes.POINTER(ctypes.c_uint64),
        ]
        lib.uat_v3_next_ex.restype = ctypes.c_int32
        lib.uat_v3_command.argtypes = [
            ctypes.c_void_p,
            ctypes.c_char_p,
            ctypes.POINTER(ctypes.c_uint64),
        ]
        lib.uat_v3_command.restype = ctypes.c_int32
        lib.uat_v3_shutdown.argtypes = [ctypes.c_void_p]
        lib.uat_v3_shutdown.restype = ctypes.c_int32
        lib.uat_v3_decide.argtypes = [
            ctypes.c_void_p,
            ctypes.c_uint64,
            ctypes.POINTER(ctypes.c_uint8),
            ctypes.c_uint32,
        ]
        lib.uat_v3_decide.restype = ctypes.c_int32
        lib.uat_v3_respond.argtypes = [
            ctypes.c_void_p,
            ctypes.c_uint64,
            ctypes.POINTER(ctypes.c_uint8),
            ctypes.c_char_p,
        ]
        lib.uat_v3_respond.restype = ctypes.c_int32
        lib.uat_v3_cancel.argtypes = [ctypes.c_void_p, ctypes.c_uint64]
        lib.uat_v3_cancel.restype = ctypes.c_int32
        lib.uat_v3_free.argtypes = [ctypes.c_void_p, ctypes.c_size_t]
        lib.uat_v3_free.restype = None
        lib.uat_v3_close.argtypes = [ctypes.c_void_p]
        lib.uat_v3_close.restype = ctypes.c_int32
        _LIB = lib
        return lib


def start(
    model: bytes,
    endpoint: bytes,
    key: bytes,
    cwd: bytes,
    data: bytes,
    prompt: bytes,
    tools: int,
) -> Tuple[int, Optional[int]]:
    lib = load()
    # Keep the C strings alive through the call; the ABI copies all inputs.
    strings = [
        ctypes.c_char_p(model),
        ctypes.c_char_p(endpoint),
        ctypes.c_char_p(key),
        ctypes.c_char_p(cwd),
        ctypes.c_char_p(data),
        ctypes.c_char_p(prompt),
    ]
    options = _Options(
        model=strings[0],
        endpoint=strings[1],
        key=strings[2],
        cwd=strings[3],
        data=strings[4],
        prompt=strings[5],
        tools=tools,
    )
    out = ctypes.c_void_p()
    status = int(lib.uat_v1_start(ctypes.byref(options), ctypes.byref(out)))
    return status, out.value


def cancel(handle: int) -> int:
    lib = load()
    return int(lib.uat_v1_cancel(ctypes.c_void_p(handle)))


def wait(handle: int) -> Tuple[int, Optional[bytes]]:
    lib = load()
    answer = ctypes.c_void_p()
    length = ctypes.c_size_t()
    status = int(
        lib.uat_v1_wait(
            ctypes.c_void_p(handle),
            ctypes.byref(answer),
            ctypes.byref(length),
        )
    )
    if status != Status.OK:
        return status, None
    if length.value == 0:
        return status, b""
    if not answer.value:
        raise RuntimeError("uat_v1_wait returned OK without answer bytes")
    # The ABI borrows these bytes until close; copy them before returning.
    return status, ctypes.string_at(answer.value, length.value)


def close(handle: int) -> int:
    lib = load()
    return int(lib.uat_v1_close(ctypes.c_void_p(handle)))


def session_open(
    model: bytes,
    endpoint: bytes,
    key: bytes,
    cwd: bytes,
    data: bytes,
    resume: Optional[bytes],
    tools: int,
) -> Tuple[int, Optional[int], Optional[bytes]]:
    lib = load()
    strings = [
        ctypes.c_char_p(model),
        ctypes.c_char_p(endpoint),
        ctypes.c_char_p(key),
        ctypes.c_char_p(cwd),
        ctypes.c_char_p(data),
        ctypes.c_char_p(resume) if resume is not None else None,
    ]
    options = _SessionOptions(
        model=strings[0],
        endpoint=strings[1],
        key=strings[2],
        cwd=strings[3],
        data=strings[4],
        resume=strings[5],
        tools=tools,
    )
    out = ctypes.c_void_p()
    session_id = ctypes.c_char_p()
    status = int(
        lib.uat_v2_open(ctypes.byref(options), ctypes.byref(out), ctypes.byref(session_id))
    )
    copied_id = session_id.value
    if status != Status.OK or not out.value or copied_id is None:
        return status if status != Status.OK else int(Status.FAILED), None, None
    return status, out.value, copied_id


def session_submit(handle: int, prompt: bytes) -> Tuple[int, int]:
    lib = load()
    turn_id = ctypes.c_uint64()
    status = int(
        lib.uat_v2_submit(
            ctypes.c_void_p(handle),
            ctypes.c_char_p(prompt),
            ctypes.byref(turn_id),
        )
    )
    return status, int(turn_id.value)


def session_cancel(handle: int, turn_id: int) -> int:
    lib = load()
    return int(lib.uat_v2_cancel(ctypes.c_void_p(handle), ctypes.c_uint64(turn_id)))


def session_wait(handle: int, turn_id: int) -> Tuple[int, Optional[bytes]]:
    lib = load()
    answer = ctypes.c_void_p()
    length = ctypes.c_size_t()
    status = int(
        lib.uat_v2_wait(
            ctypes.c_void_p(handle),
            ctypes.c_uint64(turn_id),
            ctypes.byref(answer),
            ctypes.byref(length),
        )
    )
    if status != Status.OK:
        return status, None
    try:
        if length.value == 0:
            return status, b""
        if not answer.value:
            raise RuntimeError("uat_v2_wait returned OK without answer bytes")
        return status, ctypes.string_at(answer.value, length.value)
    finally:
        if answer.value:
            lib.uat_v2_free(answer, length.value)


def session_close(handle: int) -> int:
    lib = load()
    return int(lib.uat_v2_close(ctypes.c_void_p(handle)))


def _free_frame(lib: ctypes.CDLL, frame: _Frame) -> None:
    if frame.bytes:
        lib.uat_v3_free(ctypes.cast(frame.bytes, ctypes.c_void_p), frame.len)


def _decode_frame(
    lib: ctypes.CDLL, status: int, frame: _Frame
) -> Tuple[int, Optional[AgentFrame]]:
    if status != Status.OK:
        _free_frame(lib, frame)
        return status, None
    try:
        if frame.len and frame.bytes:
            data = ctypes.string_at(ctypes.cast(frame.bytes, ctypes.c_void_p).value, frame.len)
        else:
            data = b""
        return status, AgentFrame(
            int(frame.input_id),
            int(frame.kind),
            int(frame.status),
            bytes(frame.token),
            data,
        )
    finally:
        _free_frame(lib, frame)


def _token_array(token: bytes) -> ctypes.Array:
    if not isinstance(token, (bytes, bytearray)) or len(token) != 32:
        raise ValueError("token must be 32 bytes")
    return (ctypes.c_uint8 * 32).from_buffer_copy(bytes(token))


def agent_open(options_json: bytes) -> Tuple[int, Optional[int], Optional[bytes]]:
    lib = load()
    out = ctypes.c_void_p()
    session_id = ctypes.c_char_p()
    status = int(
        lib.uat_v3_open(ctypes.c_char_p(options_json), ctypes.byref(out), ctypes.byref(session_id))
    )
    copied = session_id.value
    if status != Status.OK or not out.value or copied is None:
        return status if status != Status.OK else int(Status.FAILED), None, None
    return status, int(out.value), copied


def agent_submit(handle: int, input_json: bytes) -> Tuple[int, int]:
    lib = load()
    op_id = ctypes.c_uint64()
    status = int(
        lib.uat_v3_submit(
            ctypes.c_void_p(handle), ctypes.c_char_p(input_json), ctypes.byref(op_id)
        )
    )
    return status, int(op_id.value)


def agent_next(handle: int) -> Tuple[int, Optional[AgentFrame]]:
    lib = load()
    frame = _Frame()
    status = int(lib.uat_v3_next(ctypes.c_void_p(handle), ctypes.byref(frame)))
    return _decode_frame(lib, status, frame)


def agent_next_ex(handle: int) -> Tuple[int, Optional[AgentFrame], int]:
    lib = load()
    frame = _Frame()
    op_id = ctypes.c_uint64()
    status = int(
        lib.uat_v3_next_ex(
            ctypes.c_void_p(handle), ctypes.byref(frame), ctypes.byref(op_id)
        )
    )
    decoded_status, decoded = _decode_frame(lib, status, frame)
    return decoded_status, decoded, int(op_id.value)


def agent_command(handle: int, command_json: bytes) -> Tuple[int, int]:
    lib = load()
    op_id = ctypes.c_uint64()
    status = int(
        lib.uat_v3_command(
            ctypes.c_void_p(handle), ctypes.c_char_p(command_json), ctypes.byref(op_id)
        )
    )
    return status, int(op_id.value)


def agent_shutdown(handle: int) -> int:
    lib = load()
    return int(lib.uat_v3_shutdown(ctypes.c_void_p(handle)))


def agent_decide(handle: int, op_id: int, token: bytes, allow: bool) -> int:
    lib = load()
    return int(
        lib.uat_v3_decide(
            ctypes.c_void_p(handle),
            ctypes.c_uint64(op_id),
            _token_array(token),
            ctypes.c_uint32(1 if allow else 0),
        )
    )


def agent_respond(handle: int, op_id: int, token: bytes, response_json: bytes) -> int:
    lib = load()
    return int(
        lib.uat_v3_respond(
            ctypes.c_void_p(handle),
            ctypes.c_uint64(op_id),
            _token_array(token),
            ctypes.c_char_p(response_json),
        )
    )


def agent_cancel(handle: int, op_id: int) -> int:
    lib = load()
    return int(lib.uat_v3_cancel(ctypes.c_void_p(handle), ctypes.c_uint64(op_id)))


def agent_close(handle: int) -> int:
    lib = load()
    return int(lib.uat_v3_close(ctypes.c_void_p(handle)))
