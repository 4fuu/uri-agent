"""Minimal ctypes binding for the uat-ffi v1 and v2 C ABIs."""

from __future__ import annotations

import ctypes
import os
import sys
import threading
from enum import IntEnum
from pathlib import Path
from typing import Optional, Tuple


class Status(IntEnum):
    OK = 0
    INVALID = 1
    FAILED = 2
    CANCELLED = 3
    BUSY = 4
    UNKNOWN = 5


class Tools(IntEnum):
    NONE = 0
    READ = 1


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
