#!/usr/bin/env python3
"""Stdio adapter for the unmodified Python v1 binding (uat.Turn).

Supports today's tool options only: [] -> uat.Tools.NONE and ['read'] ->
uat.Tools.READ. Use it directly with the refuse_write scenario:

  UAT_FFI_LIBRARY=/path/to/libuat_ffi.so python3 sdk/tests/agent/run_fixture.py \
    --adapter "python3 /abs/path/to/adapters/python_sdk_v1.py" --scenario refuse_write

For the fix scenario, map spec["tools"] to the agent-capable entry point added by
your binding integration and return its {"status", "text"} result.
"""

from __future__ import annotations

import asyncio
import json
import os
import sys
from pathlib import Path


async def run_turn(spec: dict) -> dict:
    sdk_dir = os.environ.get("UAT_PYTHON_SDK_DIR")
    if sdk_dir:
        sys.path.insert(0, sdk_dir)
    else:
        sys.path.insert(0, str(Path(__file__).resolve().parents[3] / "python"))

    os.environ["HOME"] = spec["home"]

    import uat

    tools_requested = list(spec.get("tools", []))
    if tools_requested == ["read"]:
        tools = uat.Tools.READ
    elif tools_requested == []:
        tools = uat.Tools.NONE
    else:
        raise RuntimeError(
            f"unmodified Python v1 binding supports only none/read, got {tools_requested}; "
            "map spec['tools'] to your agent-capable binding entry point"
        )

    turn = uat.Turn.scope()
    await turn.start(
        model=spec["model"],
        endpoint=spec["endpoint"],
        key=spec["key"],
        cwd=spec["cwd"],
        data=spec["data"],
        prompt=spec["prompt"],
        tools=tools,
    )
    try:
        text = await turn.wait()
        return {"status": "completed", "text": text}
    except uat.UatCancelledError:
        return {"status": "cancelled"}
    except uat.UatFailedError as exc:
        return {"status": "failed", "error": str(exc)}
    except uat.UatInvalidError as exc:
        return {"status": "invalid", "error": str(exc)}
    finally:
        await turn.close()


def main() -> int:
    spec = json.loads(sys.stdin.read())
    result = asyncio.run(run_turn(spec))
    print(json.dumps(result, separators=(",", ":")))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
