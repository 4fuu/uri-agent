#!/usr/bin/env python3
"""Streaming v3 example: host tools, ask_user, images, approval and JSON output.

Replace the placeholder model, endpoint, key and paths before running. The
session approves tools with an explicit predicate, registers Python host tools
(including an async ask_user and an image-returning chart tool), and requests a
validated JSON answer via output_schema.
"""

from __future__ import annotations

import asyncio
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import uat  # noqa: E402


async def ask_user(question: str, context: uat.CustomToolContext) -> dict:
    if context.cancelled:
        return {"ok": False, "message": "Cancelled"}
    # Replace with a real UI or terminal prompt.
    answer = await asyncio.to_thread(input, f"{question} ")
    return {"ok": True, "content": answer.strip() or "(no answer)"}


def lookup_ticket(ticket_id: int) -> dict:
    tickets = {42: "Open: billing sync fails on retry"}
    if ticket_id not in tickets:
        return {"ok": False, "message": f"Ticket {ticket_id} not found"}
    return {"ok": True, "content": tickets[ticket_id]}


async def render_chart(name: str) -> dict:
    # Inline base64 PNG; requires image_input=True on the session.
    return {
        "ok": True,
        "content": f"chart {name}",
        "images": [{"mimeType": "image/png", "data": "iVBORw0KGgo="}],
    }


async def main() -> None:
    tools = [
        uat.custom_tool(
            name="lookup_ticket",
            description="Look up a support ticket by ID",
            parameters={
                "type": "object",
                "properties": {"id": {"type": "integer", "minimum": 1}},
                "required": ["id"],
                "additionalProperties": False,
            },
        )(lookup_ticket),
        uat.custom_tool(
            name="ask_user",
            description="Ask the operator a question and wait for the answer",
            parameters={
                "type": "object",
                "properties": {"question": {"type": "string"}},
                "required": ["question"],
                "additionalProperties": False,
            },
        )(ask_user),
        uat.custom_tool(
            name="chart",
            description="Render a named chart as an inline PNG",
            parameters={
                "type": "object",
                "properties": {"name": {"type": "string"}},
                "required": ["name"],
                "additionalProperties": False,
            },
        )(render_chart),
    ]

    async with await uat.open_agent_session(
        model="your-model",
        endpoint="https://trusted.example/v1",
        key="your-key",
        cwd="/abs/working-directory",
        data="/abs/private-agent-data",
        tools=["lookup_ticket", "ask_user", "chart"],
        custom_tools=tools,
        image_input=True,
        hooks={
            "before_input": lambda event: event.image_blocks <= 2,
            "before_model": lambda event: True,
            "timeout_ms": 30_000,
        },
        # Only literal True permits a tool call; omitted or raised denies.
        approve=lambda request: request.name in {"lookup_ticket", "ask_user", "chart"},
        on_event=lambda event: print(f"event: {type(event).__name__}"),
    ) as session:
        result = await session.run(
            "Check ticket 42, ask the operator which environment to deploy to, "
            "render a chart, and answer as JSON.",
            output_schema={
                "type": "object",
                "properties": {
                    "open": {"type": "boolean"},
                    "environment": {"type": "string"},
                },
                "required": ["open", "environment"],
                "additionalProperties": False,
            },
            budget={"max_model_calls": 8, "max_tokens": 50_000},
        )
        if result.status == "completed":
            print("text:", result.text)
            print("value:", result.value)
        else:
            print("status:", result.status, "budget:", result.budget)


if __name__ == "__main__":
    asyncio.run(main())
