"""Streaming agent v3 wrapper over the ``uat_v3_*`` C ABI.

An ``AgentSession`` owns one native v3 handle and one non-daemon owner thread
that performs ``uat_v3_open``, blocking ``uat_v3_next`` reads and exclusive
``uat_v3_close``. Frames are dispatched in order on the asyncio loop that
opened the session. Host approvals, host tool callbacks and lifecycle hooks run
as independent tasks; cancelling a submission voids its pending host work so
late completions never reach native memory.
"""

from __future__ import annotations

import asyncio
import base64
import copy
import inspect
import json
import math
import os
import re
import threading
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any, Callable, Dict, List, NamedTuple, Optional, Tuple, Union

from . import _ffi
from ._ffi import AgentFrame, AgentStatus, FrameKind, Status
from . import (
    UatBusyError,
    UatCancelledError,
    UatError,
    UatFailedError,
    UatInvalidError,
    UatUnknownError,
)

__all__ = [
    "AgentSession",
    "AgentSubmission",
    "AgentStream",
    "AgentTurnResult",
    "AgentUpdate",
    "UpdateEvent",
    "ApprovalEvent",
    "CallbackEvent",
    "FinalEvent",
    "ToolApprovalRequest",
    "CustomTool",
    "custom_tool",
    "CustomToolContext",
    "BeforeInputHookEvent",
    "BeforeModelHookEvent",
    "HookContext",
    "BudgetReport",
    "BudgetUsage",
    "open_agent_session",
    "image_block",
    "text_block",
]

_AGENT_TOOLS = ("read", "write", "edit", "bash", "grep", "apply_patch")
_RESERVED_HOST_NAMES = ("write_binary", "code_exec", "mcp")
_APIS = (
    "openai-completions",
    "openai-responses",
    "anthropic-messages",
    "google-generative-ai",
)
_THINKING = ("off", "minimal", "low", "medium", "high", "xhigh", "max")
_HOST_IMAGE_MIMES = ("image/png", "image/jpeg", "image/gif", "image/webp")
_CANONICAL_BASE64 = re.compile(
    r"^(?:[A-Za-z0-9+/]{4})*(?:[A-Za-z0-9+/]{2}==|[A-Za-z0-9+/]{3}=)?$"
)
_MAX_HOST_RESPONSE_JSON = 4 * 1024 * 1024 - 4096
_HOST_TOOL_EXCEPTION_JSON = b'{"ok":false,"message":"Host tool execution failed"}'
_HOST_TOOL_INVALID_JSON = b'{"ok":false,"message":"Invalid host tool result"}'
_HOST_TOOL_REQUEST_INVALID_JSON = b'{"ok":false,"message":"Invalid host tool request"}'
_HOST_TOOL_TOO_LARGE_JSON = b'{"ok":false,"message":"Host tool result exceeds size limit"}'
_HOST_TOOL_IMAGE_DISABLED_JSON = (
    b'{"ok":false,"message":"Host tool images require imageInput"}'
)


def text_block(text: str) -> Dict[str, Any]:
    if not isinstance(text, str):
        raise TypeError("text must be a str")
    return {"type": "text", "text": text}


def image_block(
    data: Union[bytes, bytearray, memoryview, str], mime_type: str
) -> Dict[str, Any]:
    if not isinstance(mime_type, str):
        raise TypeError("mime_type must be a str")
    if isinstance(data, str):
        encoded = data
    elif isinstance(data, (bytes, bytearray, memoryview)):
        encoded = base64.b64encode(bytes(data)).decode("ascii")
    else:
        raise TypeError("image data must be bytes or a base64 str")
    return {"type": "image", "mimeType": mime_type, "data": encoded}


@dataclass
class ToolApprovalRequest:
    input_id: int
    name: str
    arguments: Dict[str, Any]


@dataclass
class CustomToolContext:
    input_id: int
    cancel_event: asyncio.Event

    @property
    def cancelled(self) -> bool:
        return self.cancel_event.is_set()


@dataclass
class CustomTool:
    name: str
    description: str
    parameters: Dict[str, Any]
    execute: Callable[..., Any]


def custom_tool(
    *, name: str, description: str, parameters: Dict[str, Any]
) -> Callable[[Callable[..., Any]], CustomTool]:
    def decorator(function: Callable[..., Any]) -> CustomTool:
        return CustomTool(name, description, parameters, function)

    return decorator


@dataclass
class BeforeInputHookEvent:
    hook: str
    input_id: int
    text_blocks: int
    image_blocks: int


@dataclass
class BeforeModelHookEvent:
    hook: str
    input_id: int
    attempt: int
    estimated_context: int


@dataclass
class HookContext:
    input_id: int
    cancel_event: asyncio.Event

    @property
    def cancelled(self) -> bool:
        return self.cancel_event.is_set()


@dataclass
class BudgetUsage:
    model_calls: int = 0
    input_tokens: int = 0
    output_tokens: int = 0
    reasoning_tokens: int = 0
    cache_read_tokens: int = 0
    cache_write_tokens: int = 0
    total_tokens: int = 0
    cost_usd: float = 0.0
    usage_reports: int = 0
    unpriced_reports: int = 0
    unreported_calls: int = 0


@dataclass
class BudgetReport:
    usage: BudgetUsage
    exceeded: Optional[str] = None


@dataclass
class AgentUpdate:
    kind: str
    event: Optional[Dict[str, Any]] = None
    after: Optional[int] = None
    budget: Optional[BudgetReport] = None


@dataclass
class UpdateEvent:
    input_id: int
    update: AgentUpdate
    type: str = field(default="update", init=False)


@dataclass
class ApprovalEvent:
    input_id: int
    request: ToolApprovalRequest
    type: str = field(default="approval", init=False)


@dataclass
class CallbackEvent:
    input_id: int
    name: str
    arguments: Dict[str, Any]
    type: str = field(default="callback", init=False)


@dataclass
class AgentTurnResult:
    id: Optional[int]
    status: str
    text: Optional[str] = None
    value: Any = None
    has_value: bool = False
    budget: Optional[BudgetReport] = None


@dataclass
class FinalEvent:
    input_id: int
    result: AgentTurnResult
    type: str = field(default="final", init=False)


AgentEvent = Union[UpdateEvent, ApprovalEvent, CallbackEvent, FinalEvent]


def _call_status_error(
    operation: str, status: int, op_id: Optional[int] = None
) -> Optional[UatError]:
    if status == Status.OK:
        return None
    if status == Status.INVALID:
        return UatInvalidError(operation, op_id)
    if status == Status.FAILED:
        return UatFailedError(operation, op_id)
    if status == Status.CANCELLED:
        return UatCancelledError(operation, op_id)
    if status == Status.BUSY:
        return UatBusyError(operation, op_id)
    if status == Status.UNKNOWN:
        return UatUnknownError(operation, op_id)
    return UatError(operation, status, op_id)


def _raise_status(operation: str, status: int, op_id: Optional[int] = None) -> None:
    error = _call_status_error(operation, status, op_id)
    if error is not None:
        raise error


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
        return False


async def _await_shielded(future: asyncio.Future[Any]) -> Tuple[Any, bool]:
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


def _text_option(name: str, value: Any, *, path: bool = False) -> str:
    if path and isinstance(value, os.PathLike):
        value = os.fspath(value)
    if not isinstance(value, str):
        raise TypeError(f"{name} must be a str")
    if "\0" in value:
        raise ValueError(f"{name} must not contain NUL")
    return value


def _prepare_custom_tools(
    custom_tools: Optional[Sequence[Union[CustomTool, Mapping[str, Any]]]],
) -> Tuple[List[Dict[str, Any]], Dict[str, Callable[..., Any]]]:
    declarations: List[Dict[str, Any]] = []
    handlers: Dict[str, Callable[..., Any]] = {}
    if custom_tools is None:
        return declarations, handlers
    if isinstance(custom_tools, (str, bytes, bytearray)) or not isinstance(
        custom_tools, Sequence
    ):
        raise TypeError("custom_tools must be a sequence")
    for item in custom_tools:
        if isinstance(item, CustomTool):
            name = item.name
            description = item.description
            parameters = item.parameters
            execute = item.execute
        elif isinstance(item, Mapping):
            if set(item.keys()) != {"name", "description", "parameters", "execute"}:
                raise TypeError(
                    "custom tool mappings require name, description, parameters and execute"
                )
            name = item["name"]
            description = item["description"]
            parameters = item["parameters"]
            execute = item["execute"]
        else:
            raise TypeError("custom_tools entries must be CustomTool or mapping")
        if not isinstance(name, str) or not re.fullmatch(r"[A-Za-z0-9_]+", name):
            raise TypeError("custom tool names must be ASCII letters, digits and underscores")
        if (
            name.startswith("context_")
            or name.startswith("session_")
            or name in _AGENT_TOOLS
            or name in _RESERVED_HOST_NAMES
            or name in handlers
        ):
            raise TypeError(
                "custom tool names must be unique without built-in or reserved collisions"
            )
        if not isinstance(description, str) or not description.strip():
            raise TypeError("custom tool descriptions must be nonblank strings")
        if not isinstance(parameters, Mapping):
            raise TypeError("custom tool parameters must be an object JSON Schema")
        if not callable(execute):
            raise TypeError("custom tool execute must be callable")
        try:
            encoded = json.dumps(parameters, allow_nan=False)
        except (TypeError, ValueError) as exc:
            raise TypeError("custom tool parameters must be JSON-serializable") from exc
        clean_parameters = json.loads(encoded)
        if not isinstance(clean_parameters, dict):
            raise TypeError("custom tool parameters must be an object JSON Schema")
        handlers[name] = execute
        declarations.append(
            {"name": name, "description": description, "parameters": clean_parameters}
        )
    return declarations, handlers


def _prepare_tools(
    tools: Optional[Sequence[str]], custom_names: Mapping[str, Any]
) -> List[str]:
    if tools is None:
        return []
    if isinstance(tools, (str, bytes, bytearray)) or not isinstance(tools, Sequence):
        raise TypeError("tools must be a sequence of tool names")
    selected: List[str] = []
    seen = set()
    for name in tools:
        if (
            not isinstance(name, str)
            or (name not in _AGENT_TOOLS and name not in custom_names)
            or name in seen
        ):
            raise TypeError(
                "tools must contain distinct built-in or declared custom tool names"
            )
        seen.add(name)
        selected.append(name)
    return selected


def _prepare_system_prompt(system_prompt: Optional[Mapping[str, Any]]) -> Optional[Dict[str, Any]]:
    if system_prompt is None:
        return None
    if not isinstance(system_prompt, Mapping):
        raise TypeError("system_prompt must be a mapping")
    mode = system_prompt.get("mode")
    if mode == "inherit":
        if set(system_prompt.keys()) != {"mode"}:
            raise TypeError("system_prompt inherit takes no content")
        return {"mode": "inherit"}
    if mode in ("append", "replace"):
        if set(system_prompt.keys()) != {"mode", "content"}:
            raise TypeError("system_prompt append/replace require mode and content")
        content = system_prompt["content"]
        if not isinstance(content, str):
            raise TypeError("system_prompt content must be a str")
        return {"mode": mode, "content": content}
    raise TypeError("system_prompt mode must be inherit, append or replace")


def _prepare_headers(headers: Optional[Mapping[str, str]]) -> Optional[Dict[str, str]]:
    if headers is None:
        return None
    if not isinstance(headers, Mapping):
        raise TypeError("headers must be a mapping of strings")
    clean: Dict[str, str] = {}
    for name, value in headers.items():
        if not isinstance(name, str) or not name:
            raise TypeError("header names must be nonempty strings")
        if not isinstance(value, str):
            raise TypeError("header values must be strings")
        clean[name] = value
    return clean


def _prepare_hooks(
    hooks: Optional[Mapping[str, Any]],
) -> Tuple[Optional[Callable[..., Any]], Optional[Callable[..., Any]], int, Optional[Dict[str, Any]]]:
    if hooks is None:
        return None, None, 30000, None
    if not isinstance(hooks, Mapping):
        raise TypeError("hooks must be a mapping")
    unknown = set(hooks.keys()) - {"before_input", "before_model", "timeout_ms"}
    if unknown:
        raise TypeError(f"Unknown hooks option: {sorted(unknown)[0]}")
    before_input = hooks.get("before_input")
    before_model = hooks.get("before_model")
    timeout_ms = hooks.get("timeout_ms", 30000)
    if before_input is not None and not callable(before_input):
        raise TypeError("hooks.before_input must be callable")
    if before_model is not None and not callable(before_model):
        raise TypeError("hooks.before_model must be callable")
    if (
        isinstance(timeout_ms, bool)
        or not isinstance(timeout_ms, int)
        or not (1 <= timeout_ms <= 600000)
    ):
        raise TypeError("hooks.timeout_ms must be an integer from 1 through 600000")
    native = {
        "before_input": before_input is not None,
        "before_model": before_model is not None,
        "timeout_ms": timeout_ms,
    }
    return before_input, before_model, timeout_ms, native


def _prepare_budget(budget: Any) -> Optional[Dict[str, Any]]:
    if budget is None:
        return None
    if not isinstance(budget, Mapping):
        raise UatInvalidError("uat_v3_submit")
    allowed = {"max_model_calls", "max_tokens", "max_cost_usd", "pricing"}
    if not set(budget.keys()).issubset(allowed):
        raise UatInvalidError("uat_v3_submit")
    out: Dict[str, Any] = {}
    for key in ("max_model_calls", "max_tokens"):
        if key in budget:
            value = budget[key]
            if (
                isinstance(value, bool)
                or not isinstance(value, int)
                or value < 0
                or value >= (1 << 64)
            ):
                raise UatInvalidError("uat_v3_submit")
            out[key] = value
    if "max_cost_usd" in budget:
        value = budget["max_cost_usd"]
        if (
            isinstance(value, bool)
            or not isinstance(value, (int, float))
            or not math.isfinite(float(value))
            or float(value) < 0
        ):
            raise UatInvalidError("uat_v3_submit")
        out["max_cost_usd"] = float(value)
    if "pricing" in budget:
        pricing = budget["pricing"]
        if isinstance(pricing, str):
            if pricing not in ("auto", "unknown"):
                raise UatInvalidError("uat_v3_submit")
            out["pricing"] = pricing
        elif isinstance(pricing, Mapping):
            rate_keys = ("input", "output", "cache_read", "cache_write")
            if set(pricing.keys()) != set(rate_keys):
                raise UatInvalidError("uat_v3_submit")
            rates: Dict[str, float] = {}
            for key in rate_keys:
                value = pricing[key]
                if (
                    isinstance(value, bool)
                    or not isinstance(value, (int, float))
                    or not math.isfinite(float(value))
                    or float(value) < 0
                ):
                    raise UatInvalidError("uat_v3_submit")
                rates[key] = float(value)
            out["pricing"] = rates
        else:
            raise UatInvalidError("uat_v3_submit")
    return out


def _normalize_content(value: Any) -> List[Dict[str, Any]]:
    if isinstance(value, str):
        return [{"type": "text", "text": value}]
    if isinstance(value, Mapping):
        if "content" not in value:
            raise TypeError("input mapping must contain content")
        value = value["content"]
    if isinstance(value, (str, bytes, bytearray)) or not isinstance(value, Sequence):
        raise TypeError("input must be a string, content block sequence or {content: [...]}")
    blocks: List[Dict[str, Any]] = []
    for block in value:
        if not isinstance(block, Mapping):
            raise TypeError("content blocks must be mappings")
        kind = block.get("type")
        if kind == "text":
            text = block.get("text")
            if not isinstance(text, str):
                raise TypeError("text blocks require a string text")
            blocks.append({"type": "text", "text": text})
        elif kind == "image":
            mime = block.get("mimeType", block.get("mime_type"))
            data = block.get("data")
            if not isinstance(mime, str) or not isinstance(data, str):
                raise TypeError("image blocks require string mimeType and data")
            blocks.append({"type": "image", "mimeType": mime, "data": data})
        else:
            raise TypeError("content block type must be text or image")
    return blocks


def _build_input_json(
    input: Any, output_schema: Any, budget: Any
) -> bytes:
    payload: Dict[str, Any] = {"content": _normalize_content(input)}
    if output_schema is not None:
        if not isinstance(output_schema, Mapping):
            raise UatInvalidError("uat_v3_submit")
        payload["output_schema"] = dict(output_schema)
    budget_json = _prepare_budget(budget)
    if budget_json is not None:
        payload["budget"] = budget_json
    try:
        return json.dumps(
            payload, ensure_ascii=False, separators=(",", ":"), allow_nan=False
        ).encode("utf-8")
    except (TypeError, ValueError) as exc:
        raise UatInvalidError("uat_v3_submit") from exc


def _serialize_options(
    *,
    model: str,
    endpoint: str,
    key: str,
    cwd: str,
    data: str,
    resume: Optional[str],
    tools: List[str],
    declarations: List[Dict[str, Any]],
    system_prompt: Optional[Dict[str, Any]],
    api: Optional[str],
    provider: Optional[str],
    thinking: Optional[str],
    context_window: Optional[int],
    max_output_tokens: Optional[int],
    headers: Optional[Dict[str, str]],
    image_input: bool,
    hooks_native: Optional[Dict[str, Any]],
) -> bytes:
    payload: Dict[str, Any] = {
        "model": model,
        "endpoint": endpoint,
        "key": key,
        "cwd": cwd,
        "data": data,
    }
    if resume is not None:
        payload["resume"] = resume
    if tools:
        payload["tools"] = list(tools)
    if declarations:
        payload["custom_tools"] = declarations
    if system_prompt is not None:
        payload["system_prompt"] = system_prompt
    if api is not None:
        if not isinstance(api, str) or api not in _APIS:
            raise TypeError("Invalid api")
        payload["api"] = api
    if provider is not None:
        if not isinstance(provider, str):
            raise TypeError("provider must be a str")
        payload["provider"] = provider
    if thinking is not None:
        if not isinstance(thinking, str) or thinking not in _THINKING:
            raise TypeError("Invalid thinking level")
        payload["thinking"] = thinking
    if context_window is not None:
        if (
            isinstance(context_window, bool)
            or not isinstance(context_window, int)
            or context_window <= 0
        ):
            raise TypeError("context_window must be a positive integer")
        payload["context_window"] = context_window
    if max_output_tokens is not None:
        if (
            isinstance(max_output_tokens, bool)
            or not isinstance(max_output_tokens, int)
            or max_output_tokens <= 0
        ):
            raise TypeError("max_output_tokens must be a positive integer")
        payload["max_output_tokens"] = max_output_tokens
    if headers is not None:
        payload["headers"] = headers
    if image_input:
        payload["image_input"] = True
    if hooks_native is not None:
        payload["hooks"] = hooks_native
    try:
        return json.dumps(
            payload, ensure_ascii=False, separators=(",", ":"), allow_nan=False
        ).encode("utf-8")
    except (TypeError, ValueError) as exc:
        raise TypeError("Agent session options must be JSON-serializable") from exc


def _parse_budget_report(parsed: Mapping[str, Any]) -> BudgetReport:
    usage = parsed.get("usage")
    if not isinstance(usage, dict):
        raise ValueError("budget usage")

    def as_int(key: str) -> int:
        value = usage.get(key, 0)
        if isinstance(value, bool) or not isinstance(value, int) or value < 0:
            raise ValueError(key)
        return value

    cost = usage.get("cost_usd", 0.0)
    if (
        isinstance(cost, bool)
        or not isinstance(cost, (int, float))
        or not math.isfinite(float(cost))
        or float(cost) < 0
    ):
        raise ValueError("cost_usd")
    exceeded = parsed.get("exceeded")
    if exceeded is not None and not isinstance(exceeded, str):
        raise ValueError("exceeded")
    return BudgetReport(
        usage=BudgetUsage(
            model_calls=as_int("model_calls"),
            input_tokens=as_int("input_tokens"),
            output_tokens=as_int("output_tokens"),
            reasoning_tokens=as_int("reasoning_tokens"),
            cache_read_tokens=as_int("cache_read_tokens"),
            cache_write_tokens=as_int("cache_write_tokens"),
            total_tokens=as_int("total_tokens"),
            cost_usd=float(cost),
            usage_reports=as_int("usage_reports"),
            unpriced_reports=as_int("unpriced_reports"),
            unreported_calls=as_int("unreported_calls"),
        ),
        exceeded=exceeded,
    )


def _normalize_host_result(value: Any, image_input: bool) -> bytes:
    try:
        if not isinstance(value, Mapping):
            return _HOST_TOOL_INVALID_JSON
        if (
            value.get("ok") is True
            and isinstance(value.get("content"), str)
            and "message" not in value
        ):
            images_out: Optional[List[Dict[str, str]]] = None
            if "images" in value:
                images = value["images"]
                if not isinstance(images, list):
                    return _HOST_TOOL_INVALID_JSON
                if images:
                    if not image_input:
                        return _HOST_TOOL_IMAGE_DISABLED_JSON
                    images_out = []
                    for image in images:
                        if not isinstance(image, Mapping):
                            return _HOST_TOOL_INVALID_JSON
                        mime = image.get("mimeType")
                        if not isinstance(mime, str) or mime not in _HOST_IMAGE_MIMES:
                            return _HOST_TOOL_INVALID_JSON
                        data = image.get("data")
                        if isinstance(data, (bytes, bytearray, memoryview)):
                            encoded = base64.b64encode(bytes(data)).decode("ascii")
                        elif isinstance(data, str):
                            encoded = data
                        else:
                            return _HOST_TOOL_INVALID_JSON
                        if len(encoded) < 4 or not _CANONICAL_BASE64.fullmatch(encoded):
                            return _HOST_TOOL_INVALID_JSON
                        padding = (
                            2
                            if encoded.endswith("==")
                            else (1 if encoded.endswith("=") else 0)
                        )
                        if (len(encoded) * 3 // 4) - padding <= 0:
                            return _HOST_TOOL_INVALID_JSON
                        images_out.append({"mimeType": mime, "data": encoded})
            out: Dict[str, Any] = {"ok": True, "content": value["content"]}
            if images_out:
                out["images"] = images_out
            payload = json.dumps(
                out, ensure_ascii=False, separators=(",", ":")
            ).encode("utf-8")
            return (
                payload if len(payload) <= _MAX_HOST_RESPONSE_JSON else _HOST_TOOL_TOO_LARGE_JSON
            )
        if (
            value.get("ok") is False
            and isinstance(value.get("message"), str)
            and bool(value["message"].strip())
            and "content" not in value
            and "images" not in value
        ):
            payload = json.dumps(
                {"ok": False, "message": value["message"]},
                ensure_ascii=False,
                separators=(",", ":"),
            ).encode("utf-8")
            return (
                payload if len(payload) <= _MAX_HOST_RESPONSE_JSON else _HOST_TOOL_TOO_LARGE_JSON
            )
        return _HOST_TOOL_INVALID_JSON
    except Exception:
        return _HOST_TOOL_INVALID_JSON


class _OpenOutcome(NamedTuple):
    status: int
    handle: Optional[int]
    session_id: Optional[str]
    error: Optional[BaseException]


class _CloseOutcome(NamedTuple):
    status: int
    error: Optional[BaseException]


class _PendingEntry:
    __slots__ = (
        "kind",
        "input_id",
        "op_id",
        "token",
        "state",
        "cancel_event",
        "timer",
        "turn",
        "task",
    )

    def __init__(
        self,
        kind: str,
        input_id: int,
        op_id: int,
        token: bytes,
        turn: Optional["_TurnState"] = None,
    ) -> None:
        self.kind = kind
        self.input_id = input_id
        self.op_id = op_id
        self.token = token
        self.state = "pending"
        self.cancel_event: Optional[asyncio.Event] = None
        self.timer: Optional[asyncio.TimerHandle] = None
        self.turn = turn
        self.task: Optional[asyncio.Task[Any]] = None


class _TurnState:
    __slots__ = (
        "input_id",
        "future",
        "approver",
        "on_event",
        "stream_queue",
        "structured",
        "budget",
        "settled",
        "cancelled",
        "last_persisted_seq",
        "approvals",
        "callbacks",
        "hooks",
    )

    def __init__(
        self,
        input_id: int,
        future: asyncio.Future[AgentTurnResult],
        approver: Optional[Callable[..., Any]],
        on_event: Optional[Callable[..., Any]],
        stream_queue: Optional[asyncio.Queue[Optional[AgentEvent]]],
        structured: bool,
    ) -> None:
        self.input_id = input_id
        self.future = future
        self.approver = approver
        self.on_event = on_event
        self.stream_queue = stream_queue
        self.structured = structured
        self.budget: Optional[BudgetReport] = None
        self.settled = False
        self.cancelled = False
        self.last_persisted_seq = 0
        self.approvals: set[_PendingEntry] = set()
        self.callbacks: set[_PendingEntry] = set()
        self.hooks: set[_PendingEntry] = set()


class AgentSubmission:
    __slots__ = ("_session", "_turn")

    def __init__(self, session: "AgentSession", turn: _TurnState) -> None:
        self._session = session
        self._turn = turn

    @property
    def id(self) -> int:
        return self._turn.input_id

    @property
    def session_id(self) -> Optional[str]:
        return self._session.session_id

    def cancel(self) -> None:
        self._session._cancel_turn(self._turn, raise_errors=False)

    async def wait(self) -> AgentTurnResult:
        return await asyncio.shield(self._turn.future)

    def __await__(self):
        return self.wait().__await__()


class AgentStream:
    __slots__ = ("_session", "_turn")

    def __init__(self, session: "AgentSession", turn: _TurnState) -> None:
        self._session = session
        self._turn = turn

    @property
    def id(self) -> int:
        return self._turn.input_id

    @property
    def result(self) -> asyncio.Future[AgentTurnResult]:
        return self._turn.future

    def cancel(self) -> None:
        self._session._cancel_turn(self._turn, raise_errors=False)

    async def wait(self) -> AgentTurnResult:
        return await asyncio.shield(self._turn.future)

    def __await__(self):
        return self.wait().__await__()

    def __aiter__(self) -> "AgentStream":
        return self

    async def __anext__(self) -> AgentEvent:
        queue = self._turn.stream_queue
        if queue is None:
            raise StopAsyncIteration
        item = await queue.get()
        if item is None:
            raise StopAsyncIteration
        return item


def _call_optional_context(fn: Callable[..., Any], first: Any, second: Any) -> Any:
    try:
        signature = inspect.signature(fn)
    except (TypeError, ValueError):
        return fn(first, second)
    positional = 0
    for parameter in signature.parameters.values():
        if parameter.kind in (
            inspect.Parameter.POSITIONAL_ONLY,
            inspect.Parameter.POSITIONAL_OR_KEYWORD,
        ):
            positional += 1
        elif parameter.kind == inspect.Parameter.VAR_POSITIONAL:
            return fn(first, second)
    if positional >= 2:
        return fn(first, second)
    if positional == 1:
        return fn(first)
    return fn()


class _AgentCloseRecord:
    __slots__ = ("loop", "future")

    def __init__(
        self, loop: asyncio.AbstractEventLoop, future: asyncio.Future[_CloseOutcome]
    ) -> None:
        self.loop = loop
        self.future = future


_AGENT_CONSTRUCT_TOKEN = object()


class AgentSession:
    """Streaming agent v3 session over the ``uat_v3_*`` C ABI.

    Use :func:`open_agent_session` to create a session. One non-daemon reader
    thread performs blocking ``uat_v3_next`` reads and the exclusive
    ``uat_v3_close`` call. Callbacks run on the asyncio loop that opened the
    session.
    """

    def __new__(cls, _token: Any = None):
        if _token is not _AGENT_CONSTRUCT_TOKEN:
            raise TypeError(
                "AgentSession cannot be constructed directly; use open_agent_session()"
            )
        return super().__new__(cls)

    def __init__(self, _token: Any = None):
        if _token is not _AGENT_CONSTRUCT_TOKEN:
            raise TypeError(
                "AgentSession cannot be constructed directly; use open_agent_session()"
            )
        self._handle: Optional[int] = None
        self._session_id: Optional[str] = None
        self._lock = threading.Lock()
        self._cond = threading.Condition(self._lock)
        self._closed = False
        self._closing = False
        self._owner_stopping = False
        self._owner_exited = False
        self._poisoned = False
        self._exit_status = int(Status.OK)
        self._exit_error: Optional[BaseException] = None
        self._close_reported = False
        self._active_turn: Optional[_TurnState] = None
        self._turns: Dict[int, _TurnState] = {}
        self._pending: set[_PendingEntry] = set()
        self._close_record: Optional[_AgentCloseRecord] = None
        self._approve: Optional[Callable[[ToolApprovalRequest], Any]] = None
        self._on_event: Optional[Callable[[AgentEvent], Any]] = None
        self._before_input: Optional[Callable[..., Any]] = None
        self._before_model: Optional[Callable[..., Any]] = None
        self._hooks_timeout_ms = 30000
        self._custom_handlers: Dict[str, Callable[..., Any]] = {}
        self._image_input = False
        self._loop: Optional[asyncio.AbstractEventLoop] = None

    def __copy__(self):
        raise TypeError("AgentSession handles cannot be copied")

    def __deepcopy__(self, memo: Any):
        raise TypeError("AgentSession handles cannot be copied")

    @classmethod
    async def open(cls, **options: Any) -> "AgentSession":
        """Open a session through :func:`open_agent_session`."""
        return await open_agent_session(**options)

    def _start(
        self,
        loop: asyncio.AbstractEventLoop,
        options_json: bytes,
        *,
        approve: Optional[Callable[[ToolApprovalRequest], Any]],
        on_event: Optional[Callable[[AgentEvent], Any]],
        custom_handlers: Dict[str, Callable[..., Any]],
        before_input: Optional[Callable[..., Any]],
        before_model: Optional[Callable[..., Any]],
        timeout_ms: int,
        image_input: bool,
    ) -> asyncio.Future[_OpenOutcome]:
        self._loop = loop
        self._approve = approve
        self._on_event = on_event
        self._custom_handlers = custom_handlers
        self._before_input = before_input
        self._before_model = before_model
        self._hooks_timeout_ms = timeout_ms
        self._image_input = image_input
        future: asyncio.Future[_OpenOutcome] = loop.create_future()
        thread = threading.Thread(
            target=self._owner_worker,
            args=(loop, future, options_json),
            name="uat-ffi-agent-owner",
            daemon=False,
        )
        thread.start()
        return future

    def _owner_worker(
        self,
        loop: asyncio.AbstractEventLoop,
        open_future: asyncio.Future[_OpenOutcome],
        options_json: bytes,
    ) -> None:
        status = int(Status.FAILED)
        handle: Optional[int] = None
        sid_bytes: Optional[bytes] = None
        error: Optional[BaseException] = None
        try:
            status, handle, sid_bytes = _ffi.agent_open(options_json)
        except BaseException as exc:
            error = exc
        session_id: Optional[str] = None
        if status == Status.OK and handle is not None and sid_bytes is not None:
            try:
                session_id = sid_bytes.decode("utf-8")
            except UnicodeDecodeError as exc:
                error = error or exc
        opened = (
            status == Status.OK
            and handle is not None
            and session_id is not None
            and error is None
        )
        outcome = _OpenOutcome(
            status,
            handle if opened else None,
            session_id if opened else None,
            error,
        )
        if opened:
            with self._lock:
                self._handle = handle
                self._session_id = session_id
        _resolve_thread_safe(loop, open_future, outcome)
        if not opened:
            close_status = int(Status.OK)
            close_error: Optional[BaseException] = None
            if handle is not None:
                try:
                    close_status = _ffi.agent_close(handle)
                except BaseException as exc:
                    close_error = exc
            with self._lock:
                self._handle = None
                self._closed = True
                self._closing = False
                self._owner_exited = True
                self._exit_status = close_status
                self._exit_error = close_error
                close_record = self._close_record
                self._cond.notify_all()
            if close_record is not None:
                _resolve_thread_safe(
                    close_record.loop,
                    close_record.future,
                    _CloseOutcome(close_status, close_error),
                )
            return
        assert handle is not None
        while True:
            with self._lock:
                close_now = False
                while self._active_turn is None:
                    if self._closing or self._closed:
                        close_now = True
                        break
                    if loop.is_closed():
                        self._closing = True
                        close_now = True
                        break
                    self._cond.wait(0.01)
                if close_now:
                    break
                turn = self._active_turn
            assert turn is not None
            try:
                next_status, frame = _ffi.agent_next(handle)
            except BaseException:
                next_status, frame = int(Status.UNKNOWN), None
            if next_status != Status.OK or frame is None:
                with self._lock:
                    self._poisoned = True
                    self._owner_stopping = True
                    if self._active_turn is turn:
                        self._active_turn = None
                    self._cond.notify_all()
                self._schedule(loop, self._settle_unknown, turn)
                break
            if frame.kind == FrameKind.FINAL:
                with self._lock:
                    if self._active_turn is turn:
                        self._active_turn = None
                    self._cond.notify_all()
            self._schedule(loop, self._dispatch_frame, frame)
        # Wait for any in-flight host decision/cancel call (they hold the lock)
        # and block new ones before the exclusive native close runs.
        with self._lock:
            self._owner_stopping = True
            self._cond.notify_all()
        close_status = int(Status.FAILED)
        close_error = None
        try:
            close_status = _ffi.agent_close(handle)
        except BaseException as exc:
            close_error = exc
        with self._lock:
            self._handle = None
            self._closed = True
            self._closing = False
            self._owner_exited = True
            self._exit_status = close_status
            self._exit_error = close_error
            close_record = self._close_record
            self._cond.notify_all()
        if close_record is not None:
            _resolve_thread_safe(
                close_record.loop,
                close_record.future,
                _CloseOutcome(close_status, close_error),
            )

    @staticmethod
    def _schedule(loop: asyncio.AbstractEventLoop, fn: Callable[..., Any], *args: Any) -> None:
        try:
            loop.call_soon_threadsafe(fn, *args)
        except RuntimeError:
            pass

    @property
    def closed(self) -> bool:
        with self._lock:
            return self._closed

    @property
    def session_id(self) -> Optional[str]:
        with self._lock:
            return self._session_id

    async def __aenter__(self) -> "AgentSession":
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> bool:
        if self._closed and not self._closing:
            return False
        if exc_type is None:
            await self.close()
        else:
            try:
                await self.close()
            except BaseException:
                pass
        return False

    def submit(
        self,
        input: Any,
        *,
        output_schema: Optional[Mapping[str, Any]] = None,
        budget: Optional[Mapping[str, Any]] = None,
        approve: Optional[Callable[[ToolApprovalRequest], Any]] = None,
        on_event: Optional[Callable[[AgentEvent], Any]] = None,
    ) -> AgentSubmission:
        if approve is not None and not callable(approve):
            raise TypeError("approve must be callable")
        if on_event is not None and not callable(on_event):
            raise TypeError("on_event must be callable")
        input_json = _build_input_json(input, output_schema, budget)
        loop = asyncio.get_running_loop()
        with self._lock:
            if self._closing or self._closed or self._handle is None:
                raise UatInvalidError("uat_v3_submit")
            if self._poisoned:
                raise UatUnknownError("uat_v3_submit")
            if self._owner_stopping:
                raise UatInvalidError("uat_v3_submit")
            if self._active_turn is not None or self._turns:
                raise UatBusyError("uat_v3_submit")
            handle = self._handle
            try:
                status, input_id = _ffi.agent_submit(handle, input_json)
            except BaseException:
                self._poisoned = True
                raise UatUnknownError("uat_v3_submit") from None
            if status != Status.OK:
                if status == Status.UNKNOWN:
                    self._poisoned = True
                _raise_status("uat_v3_submit", status)
            if not input_id:
                raise UatFailedError("uat_v3_submit")
            future: asyncio.Future[AgentTurnResult] = loop.create_future()
            turn = _TurnState(
                input_id,
                future,
                approve if approve is not None else self._approve,
                on_event,
                None,
                output_schema is not None,
            )
            self._turns[input_id] = turn
            self._active_turn = turn
            self._cond.notify_all()
            return AgentSubmission(self, turn)

    async def run(
        self,
        input: Any,
        *,
        output_schema: Optional[Mapping[str, Any]] = None,
        budget: Optional[Mapping[str, Any]] = None,
        approve: Optional[Callable[[ToolApprovalRequest], Any]] = None,
        on_event: Optional[Callable[[AgentEvent], Any]] = None,
    ) -> AgentTurnResult:
        submission = self.submit(
            input,
            output_schema=output_schema,
            budget=budget,
            approve=approve,
            on_event=on_event,
        )
        return await submission

    def stream(
        self,
        input: Any,
        *,
        output_schema: Optional[Mapping[str, Any]] = None,
        budget: Optional[Mapping[str, Any]] = None,
        approve: Optional[Callable[[ToolApprovalRequest], Any]] = None,
        on_event: Optional[Callable[[AgentEvent], Any]] = None,
    ) -> AgentStream:
        submission = self.submit(
            input,
            output_schema=output_schema,
            budget=budget,
            approve=approve,
            on_event=on_event,
        )
        turn = submission._turn
        queue: asyncio.Queue[Optional[AgentEvent]] = asyncio.Queue()
        turn.stream_queue = queue
        return AgentStream(self, turn)

    def cancel(self, turn: Union[AgentSubmission, AgentStream, int]) -> None:
        if isinstance(turn, (AgentSubmission, AgentStream)):
            if turn._session is not self:
                raise UatInvalidError("uat_v3_cancel")
            state = turn._turn
        elif isinstance(turn, int) and not isinstance(turn, bool):
            state = self._turns.get(turn)
            if state is None:
                raise UatInvalidError("uat_v3_cancel", turn)
        else:
            raise TypeError("turn must be a submission, stream or input ID")
        self._cancel_turn(state, raise_errors=True)

    def _cancel_turn(self, turn: _TurnState, *, raise_errors: bool = False) -> None:
        with self._lock:
            if (
                self._closing
                or self._closed
                or self._owner_stopping
                or self._handle is None
            ):
                if raise_errors:
                    raise UatInvalidError("uat_v3_cancel", turn.input_id)
                return
            if self._poisoned:
                if raise_errors:
                    raise UatUnknownError("uat_v3_cancel", turn.input_id)
                return
            if turn.settled or turn.cancelled:
                return
            turn.cancelled = True
            handle = self._handle
            self._void_turn_pending(turn)
            try:
                status = _ffi.agent_cancel(handle, turn.input_id)
            except BaseException:
                status = int(Status.UNKNOWN)
            if status == int(Status.UNKNOWN):
                self._poisoned = True
            elif raise_errors and status not in (Status.OK, Status.INVALID):
                _raise_status("uat_v3_cancel", status, turn.input_id)

    async def close(self) -> None:
        loop = asyncio.get_running_loop()
        future: Optional[asyncio.Future[_CloseOutcome]] = None
        active: Optional[_TurnState] = None
        with self._lock:
            if self._closing or self._close_record is not None:
                raise UatInvalidError("uat_v3_close")
            if self._owner_exited and self._handle is None:
                if self._close_reported:
                    raise UatInvalidError("uat_v3_close")
                self._close_reported = True
                error = self._exit_error
                status = self._exit_status
            else:
                self._closing = True
                active = self._active_turn
                if active is not None:
                    active.cancelled = True
                handle = self._handle
                if (
                    handle is not None
                    and active is not None
                    and not self._owner_stopping
                ):
                    try:
                        _ffi.agent_cancel(handle, active.input_id)
                    except BaseException:
                        pass
                future = loop.create_future()
                record = _AgentCloseRecord(loop, future)
                self._close_record = record
                self._cond.notify_all()
                error = None
                status = int(Status.OK)
        if future is None:
            if error is not None:
                raise error
            error = _call_status_error("uat_v3_close", status)
            if error is not None:
                raise error
            return
        self._void_all_pending()
        if active is not None:
            self._void_turn_pending(active)
        outcome, cancelled = await _await_shielded(future)
        with self._lock:
            self._close_reported = True
        if outcome.error is not None:
            raise outcome.error
        error = _call_status_error("uat_v3_close", outcome.status)
        if error is not None:
            raise error
        if cancelled:
            raise asyncio.CancelledError()

    # -- pending host request bookkeeping ---------------------------------

    def _register_pending(self, entry: _PendingEntry, collection: set[_PendingEntry]) -> None:
        collection.add(entry)
        self._pending.add(entry)

    def _unregister_entry(self, entry: _PendingEntry) -> None:
        self._pending.discard(entry)
        turn = entry.turn
        if turn is not None:
            turn.approvals.discard(entry)
            turn.callbacks.discard(entry)
            turn.hooks.discard(entry)

    def _void_entry(self, entry: _PendingEntry) -> None:
        if entry.state == "pending":
            entry.state = "void"
        self._unregister_entry(entry)
        if entry.cancel_event is not None:
            try:
                entry.cancel_event.set()
            except BaseException:
                pass
        if entry.timer is not None:
            entry.timer.cancel()
            entry.timer = None
        task = entry.task
        if task is not None and not task.done():
            try:
                task.cancel()
            except BaseException:
                pass

    def _void_turn_pending(self, turn: _TurnState) -> None:
        entries = list(turn.approvals | turn.callbacks | turn.hooks)
        for entry in entries:
            self._void_entry(entry)
        turn.approvals.clear()
        turn.callbacks.clear()
        turn.hooks.clear()

    def _void_all_pending(self) -> None:
        for entry in list(self._pending):
            self._void_entry(entry)
        self._pending.clear()
        for turn in list(self._turns.values()):
            turn.approvals.clear()
            turn.callbacks.clear()
            turn.hooks.clear()

    def _finish_pending(self, entry: _PendingEntry, deliver: Callable[[], None]) -> None:
        if entry.state != "pending":
            return
        turn = entry.turn
        if (
            self._closing
            or self._closed
            or (turn is not None and (turn.settled or turn.cancelled))
        ):
            entry.state = "void"
            self._unregister_entry(entry)
            return
        entry.state = "sent"
        if entry.timer is not None:
            entry.timer.cancel()
            entry.timer = None
        self._unregister_entry(entry)
        try:
            deliver()
        except BaseException:
            pass

    def _send_decision(self, input_id: int, token: bytes, allow: bool) -> None:
        with self._lock:
            handle = self._handle
            if (
                handle is None
                or self._closing
                or self._closed
                or self._owner_stopping
            ):
                return
            try:
                status = _ffi.agent_decide(handle, input_id, token, allow)
            except BaseException:
                status = int(Status.UNKNOWN)
            if status == int(Status.UNKNOWN):
                self._poisoned = True

    def _send_response(self, input_id: int, token: bytes, response: bytes) -> None:
        with self._lock:
            handle = self._handle
            if (
                handle is None
                or self._closing
                or self._closed
                or self._owner_stopping
            ):
                return
            try:
                status = _ffi.agent_respond(handle, input_id, token, response)
            except BaseException:
                status = int(Status.UNKNOWN)
            if status == int(Status.UNKNOWN):
                self._poisoned = True

    # -- frame dispatch (asyncio loop thread) ------------------------------

    def _emit_isolated(self, fn: Optional[Callable[[Any], Any]], event: Any) -> None:
        if fn is None:
            return
        try:
            outcome = fn(event)
        except BaseException:
            return
        if inspect.isawaitable(outcome):
            async def _drain(awaitable: Any) -> None:
                try:
                    await awaitable
                except BaseException:
                    pass

            try:
                asyncio.ensure_future(_drain(outcome))
            except BaseException:
                pass

    def _emit_turn_event(self, turn: _TurnState, event: AgentEvent) -> None:
        if turn.stream_queue is not None:
            turn.stream_queue.put_nowait(copy.deepcopy(event))
        self._emit_isolated(self._on_event, copy.deepcopy(event))
        self._emit_isolated(turn.on_event, copy.deepcopy(event))

    def _dispatch_frame(self, frame: AgentFrame) -> None:
        try:
            self._handle_frame(frame)
        except BaseException:
            self._poisoned = True
            turn = self._turns.get(frame.input_id)
            if turn is not None:
                self._settle_unknown(turn)

    def _handle_frame(self, frame: AgentFrame) -> None:
        turn = self._turns.get(frame.input_id)
        if frame.kind == FrameKind.FINAL:
            self._handle_final(frame, turn)
            return
        if turn is None or turn.settled or self._closed or self._closing:
            return
        if frame.kind == FrameKind.UPDATE:
            self._handle_update(frame, turn)
        elif frame.kind == FrameKind.APPROVAL:
            self._handle_approval(frame, turn)
        elif frame.kind == FrameKind.CALLBACK:
            self._handle_callback(frame, turn)
        elif frame.kind == FrameKind.HOOK:
            self._handle_hook(frame, turn)
        else:
            self._poison_turn(turn)

    def _handle_final(self, frame: AgentFrame, turn: Optional[_TurnState]) -> None:
        if turn is None:
            if frame.status not in (
                Status.OK,
                Status.FAILED,
                Status.CANCELLED,
                Status.INVALID_OUTPUT,
                Status.INVALID_SCHEMA,
                Status.BUDGET_EXCEEDED,
                Status.HOOK_DENIED,
                Status.HOOK_TIMEOUT,
                Status.INVALID,
            ):
                self._poisoned = True
            return
        self._void_turn_pending(turn)
        result = self._build_result(frame, turn)
        if result.status == "unknown":
            self._poisoned = True
        self._emit_turn_event(turn, FinalEvent(frame.input_id, copy.deepcopy(result)))
        self._settle_turn(turn, result)

    def _build_result(self, frame: AgentFrame, turn: _TurnState) -> AgentTurnResult:
        status_code = frame.status
        if status_code == Status.OK:
            try:
                text = frame.data.decode("utf-8")
            except UnicodeDecodeError:
                return AgentTurnResult(frame.input_id, "unknown", budget=turn.budget)
            if turn.structured:
                try:
                    value = json.loads(text)
                except (TypeError, ValueError):
                    return AgentTurnResult(
                        frame.input_id, "invalid_output", budget=turn.budget
                    )
                return AgentTurnResult(
                    frame.input_id,
                    "completed",
                    text=text,
                    value=value,
                    has_value=True,
                    budget=turn.budget,
                )
            return AgentTurnResult(frame.input_id, "completed", text=text, budget=turn.budget)
        mapping = {
            Status.FAILED: "failed",
            Status.CANCELLED: "cancelled",
            Status.INVALID_OUTPUT: "invalid_output",
            Status.INVALID_SCHEMA: "invalid_schema",
            Status.BUDGET_EXCEEDED: "budget_exceeded",
            Status.HOOK_DENIED: "hook_denied",
            Status.HOOK_TIMEOUT: "hook_timeout",
            Status.INVALID: "invalid",
        }
        return AgentTurnResult(
            frame.input_id, mapping.get(status_code, "unknown"), budget=turn.budget
        )

    def _settle_turn(self, turn: _TurnState, result: AgentTurnResult) -> None:
        if turn.settled:
            return
        turn.settled = True
        self._void_turn_pending(turn)
        self._turns.pop(turn.input_id, None)
        if turn.stream_queue is not None:
            turn.stream_queue.put_nowait(None)
        if not turn.future.done():
            turn.future.set_result(result)
        with self._lock:
            if self._active_turn is turn:
                self._active_turn = None
            self._cond.notify_all()

    def _settle_unknown(self, turn: _TurnState) -> None:
        self._poisoned = True
        self._void_turn_pending(turn)
        self._settle_turn(turn, AgentTurnResult(turn.input_id, "unknown"))

    def _poison_turn(self, turn: _TurnState) -> None:
        with self._lock:
            self._poisoned = True
            handle = self._handle
            if (
                handle is not None
                and not self._closing
                and not self._closed
                and not self._owner_stopping
            ):
                try:
                    _ffi.agent_cancel(handle, turn.input_id)
                except BaseException:
                    pass
        self._settle_unknown(turn)

    def _handle_update(self, frame: AgentFrame, turn: _TurnState) -> None:
        try:
            parsed = json.loads(frame.data.decode("utf-8"))
        except (UnicodeDecodeError, ValueError):
            self._poison_turn(turn)
            return
        if not isinstance(parsed, dict) or not isinstance(parsed.get("update"), str):
            self._poison_turn(turn)
            return
        kind = parsed["update"]
        update = AgentUpdate(kind=kind)
        if kind == "persisted":
            event = parsed.get("event")
            if not isinstance(event, dict):
                self._poison_turn(turn)
                return
            sequence = event.get("sequence")
            if isinstance(sequence, int) and not isinstance(sequence, bool):
                turn.last_persisted_seq = sequence
            update.event = event
        elif kind == "transient":
            event = parsed.get("event")
            if not isinstance(event, dict):
                self._poison_turn(turn)
                return
            update.event = event
        elif kind == "gap":
            after = parsed.get("after")
            if not isinstance(after, int) or isinstance(after, bool):
                self._poison_turn(turn)
                return
            update.after = after
        elif kind == "budget":
            try:
                report = _parse_budget_report(parsed)
            except ValueError:
                self._poison_turn(turn)
                return
            turn.budget = report
            update.budget = report
        else:
            update.event = parsed
        self._emit_turn_event(turn, UpdateEvent(frame.input_id, update))

    @staticmethod
    def _parse_request(frame: AgentFrame) -> Optional[Tuple[str, Dict[str, Any]]]:
        try:
            parsed = json.loads(frame.data.decode("utf-8"))
        except (UnicodeDecodeError, ValueError):
            return None
        if not isinstance(parsed, dict):
            return None
        name = parsed.get("name")
        arguments = parsed.get("arguments")
        if not isinstance(name, str) or not name or not isinstance(arguments, dict):
            return None
        return name, arguments

    def _handle_approval(self, frame: AgentFrame, turn: _TurnState) -> None:
        parsed = self._parse_request(frame)
        if parsed is None:
            if not (self._closing or self._closed or turn.settled or turn.cancelled):
                self._send_decision(frame.input_id, frame.token, False)
            return
        name, args = parsed
        for recipient in (self._on_event, turn.on_event):
            self._emit_isolated(
                recipient,
                ApprovalEvent(
                    frame.input_id,
                    ToolApprovalRequest(frame.input_id, name, copy.deepcopy(args)),
                ),
            )
        if turn.stream_queue is not None:
            turn.stream_queue.put_nowait(
                ApprovalEvent(
                    frame.input_id,
                    ToolApprovalRequest(frame.input_id, name, copy.deepcopy(args)),
                )
            )
        if self._closing or self._closed or turn.settled or turn.cancelled:
            return
        entry = _PendingEntry("approval", frame.input_id, frame.input_id, frame.token, turn)
        self._register_pending(entry, turn.approvals)
        request = ToolApprovalRequest(frame.input_id, name, copy.deepcopy(args))
        approver = turn.approver if turn.approver is not None else self._approve

        async def run() -> None:
            allow = False
            if approver is not None:
                try:
                    value = approver(request)
                    if inspect.isawaitable(value):
                        value = await value
                    allow = value is True
                except BaseException:
                    allow = False
            self._finish_pending(
                entry, lambda: self._send_decision(frame.input_id, frame.token, allow)
            )

        entry.task = asyncio.ensure_future(run())

    def _handle_callback(self, frame: AgentFrame, turn: _TurnState) -> None:
        parsed = self._parse_request(frame)
        if parsed is None or parsed[0] not in self._custom_handlers:
            if not (self._closing or self._closed or turn.settled or turn.cancelled):
                self._send_response(
                    frame.input_id, frame.token, _HOST_TOOL_REQUEST_INVALID_JSON
                )
            return
        name, args = parsed
        for recipient in (self._on_event, turn.on_event):
            self._emit_isolated(
                recipient,
                CallbackEvent(frame.input_id, name, copy.deepcopy(args)),
            )
        if turn.stream_queue is not None:
            turn.stream_queue.put_nowait(
                CallbackEvent(frame.input_id, name, copy.deepcopy(args))
            )
        if self._closing or self._closed or turn.settled or turn.cancelled:
            return
        handler = self._custom_handlers[name]
        entry = _PendingEntry("callback", frame.input_id, frame.input_id, frame.token, turn)
        self._register_pending(entry, turn.callbacks)
        cancel_event = asyncio.Event()
        entry.cancel_event = cancel_event
        host_args = copy.deepcopy(args)
        context = CustomToolContext(frame.input_id, cancel_event)

        async def run() -> None:
            try:
                value = _call_optional_context(handler, host_args, context)
                if inspect.isawaitable(value):
                    value = await value
                response = _normalize_host_result(value, self._image_input)
            except BaseException:
                response = _HOST_TOOL_EXCEPTION_JSON
            self._finish_pending(
                entry, lambda: self._send_response(frame.input_id, frame.token, response)
            )

        entry.task = asyncio.ensure_future(run())

    def _handle_hook(self, frame: AgentFrame, turn: _TurnState) -> None:
        def deny() -> None:
            if not (self._closing or self._closed or turn.settled or turn.cancelled):
                self._send_decision(frame.input_id, frame.token, False)

        try:
            parsed = json.loads(frame.data.decode("utf-8"))
        except (UnicodeDecodeError, ValueError):
            deny()
            return
        if not isinstance(parsed, dict):
            deny()
            return
        kind = parsed.get("hook")
        if kind == "before_input":
            text_blocks = parsed.get("text_blocks")
            image_blocks = parsed.get("image_blocks")
            if (
                isinstance(text_blocks, bool)
                or not isinstance(text_blocks, int)
                or text_blocks < 0
                or isinstance(image_blocks, bool)
                or not isinstance(image_blocks, int)
                or image_blocks < 0
            ):
                deny()
                return
            event: Any = BeforeInputHookEvent(
                "before_input", frame.input_id, text_blocks, image_blocks
            )
            hook_fn = self._before_input
        elif kind == "before_model":
            attempt = parsed.get("attempt")
            estimated = parsed.get("estimated_context")
            if (
                isinstance(attempt, bool)
                or not isinstance(attempt, int)
                or attempt < 1
                or isinstance(estimated, bool)
                or not isinstance(estimated, int)
                or estimated < 0
            ):
                deny()
                return
            event = BeforeModelHookEvent(
                "before_model", frame.input_id, attempt, estimated
            )
            hook_fn = self._before_model
        else:
            deny()
            return
        if hook_fn is None:
            deny()
            return
        entry = _PendingEntry("hook", frame.input_id, frame.input_id, frame.token, turn)
        self._register_pending(entry, turn.hooks)
        cancel_event = asyncio.Event()
        entry.cancel_event = cancel_event
        context = HookContext(frame.input_id, cancel_event)
        loop = asyncio.get_running_loop()

        def on_timeout() -> None:
            if entry.state == "pending":
                entry.state = "void"
                self._unregister_entry(entry)
                cancel_event.set()
                task = entry.task
                if task is not None and not task.done():
                    task.cancel()

        entry.timer = loop.call_later(self._hooks_timeout_ms / 1000.0, on_timeout)

        async def run() -> None:
            allow = False
            try:
                value = _call_optional_context(hook_fn, event, context)
                if inspect.isawaitable(value):
                    value = await value
                allow = value is True
            except BaseException:
                allow = False
            self._finish_pending(
                entry, lambda: self._send_decision(frame.input_id, frame.token, allow)
            )

        entry.task = asyncio.ensure_future(run())


async def open_agent_session(
    *,
    model: str,
    endpoint: str,
    key: str,
    cwd: Union[str, os.PathLike[str]],
    data: Union[str, os.PathLike[str]],
    resume: Optional[str] = None,
    tools: Optional[Sequence[str]] = None,
    custom_tools: Optional[Sequence[Union[CustomTool, Mapping[str, Any]]]] = None,
    system_prompt: Optional[Mapping[str, Any]] = None,
    api: Optional[str] = None,
    provider: Optional[str] = None,
    thinking: Optional[str] = None,
    context_window: Optional[int] = None,
    max_output_tokens: Optional[int] = None,
    headers: Optional[Mapping[str, str]] = None,
    image_input: bool = False,
    hooks: Optional[Mapping[str, Any]] = None,
    approve: Optional[Callable[[ToolApprovalRequest], Any]] = None,
    on_event: Optional[Callable[[AgentEvent], Any]] = None,
) -> AgentSession:
    """Open a streaming v3 agent session.

    ``cwd`` and ``data`` must be absolute paths; keep ``data`` private and
    outside ``cwd``. ``resume`` must be an exact idle v3 session ID with the
    same frozen configuration. Never log the options: they carry ``key``.
    """
    model_s = _text_option("model", model)
    endpoint_s = _text_option("endpoint", endpoint)
    key_s = _text_option("key", key)
    cwd_s = _text_option("cwd", cwd, path=True)
    data_s = _text_option("data", data, path=True)
    resume_s = None if resume is None else _text_option("resume", resume)
    if not isinstance(image_input, bool):
        raise TypeError("image_input must be a bool")
    declarations, handlers = _prepare_custom_tools(custom_tools)
    selected_tools = _prepare_tools(tools, handlers)
    system_prompt_json = _prepare_system_prompt(system_prompt)
    headers_json = _prepare_headers(headers)
    before_input, before_model, timeout_ms, hooks_native = _prepare_hooks(hooks)
    if hooks_native is not None and not (
        hooks_native["before_input"] or hooks_native["before_model"]
    ):
        hooks_native = None
    if approve is not None and not callable(approve):
        raise TypeError("approve must be callable")
    if on_event is not None and not callable(on_event):
        raise TypeError("on_event must be callable")
    options_json = _serialize_options(
        model=model_s,
        endpoint=endpoint_s,
        key=key_s,
        cwd=cwd_s,
        data=data_s,
        resume=resume_s,
        tools=selected_tools,
        declarations=declarations,
        system_prompt=system_prompt_json,
        api=api,
        provider=provider,
        thinking=thinking,
        context_window=context_window,
        max_output_tokens=max_output_tokens,
        headers=headers_json,
        image_input=image_input,
        hooks_native=hooks_native,
    )
    session = AgentSession(_token=_AGENT_CONSTRUCT_TOKEN)
    loop = asyncio.get_running_loop()
    future = session._start(
        loop,
        options_json,
        approve=approve,
        on_event=on_event,
        custom_handlers=handlers,
        before_input=before_input,
        before_model=before_model,
        timeout_ms=timeout_ms,
        image_input=image_input,
    )
    try:
        outcome = await future
    except asyncio.CancelledError:
        try:
            await session.close()
        except BaseException:
            pass
        raise
    if outcome.error is not None:
        raise outcome.error
    _raise_status("uat_v3_open", outcome.status)
    if outcome.handle is None or outcome.session_id is None:
        raise UatFailedError("uat_v3_open")
    return session
