#!/usr/bin/env python3
"""Shared offline fixture adapter for the Python v3 agent binding.

Reads one RunSpec JSON object on stdin and prints one RunResult JSON object as
its last stdout line, enabling the fixture's grep and bash search scenarios.
"""

from __future__ import annotations

import asyncio
import json
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]
sys.path.insert(0, str(ROOT / "sdk" / "python"))

import uat  # noqa: E402


async def run(spec: dict) -> dict:
    timeout_s = max(1.0, float(spec.get("timeout_ms", 90_000)) / 1000.0)
    async with await uat.open_agent_session(
        model=spec["model"],
        endpoint=spec["endpoint"],
        key=spec["key"],
        cwd=spec["cwd"],
        data=spec["data"],
        tools=list(spec.get("tools") or []),
        approve=lambda request: True,
    ) as session:
        result = await asyncio.wait_for(session.run(spec["prompt"]), timeout_s)
    if result.status == "completed":
        return {"status": "completed", "text": result.text}
    return {"status": result.status, "text": None, "error": result.status}


def main() -> int:
    spec = json.loads(sys.stdin.read())
    try:
        outcome = asyncio.run(run(spec))
    except BaseException as exc:
        outcome = {
            "status": "failed",
            "text": None,
            "error": f"{type(exc).__name__}: {exc}",
        }
    print(json.dumps(outcome))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
