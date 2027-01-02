#!/usr/bin/env python3
"""Run the shared offline coding-agent fixture against an adapter command.

The adapter command receives one JSON RunSpec on stdin and prints a JSON
RunResult as the last non-empty line of stdout. The fixture itself uses only
Python's standard library and never imports any binding.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any, Dict, List, Tuple

sys.path.insert(0, str(Path(__file__).resolve().parent))
from fixture import run_command_adapter, run_scenario  # noqa: E402


def main(argv: List[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--adapter",
        required=True,
        help="Shell command reading RunSpec JSON on stdin and writing RunResult JSON on stdout",
    )
    parser.add_argument(
        "--scenario",
        choices=("all", "fix", "refuse_write"),
        default="all",
        help="Scenario to run (default: all)",
    )
    parser.add_argument(
        "--search",
        choices=("grep", "bash", "both"),
        default="grep",
        help="Search tool variant for the fix scenario (default: grep)",
    )
    parser.add_argument("--keep-temp", action="store_true", help="Keep temporary repositories after runs")
    parser.add_argument("--json", action="store_true", help="Print one summary JSON object on stdout")
    args = parser.parse_args(argv)

    adapter = run_command_adapter(args.adapter)

    runs: List[Tuple[str, str]] = []
    if args.scenario in ("all", "fix"):
        searches = ("grep", "bash") if args.search == "both" else (args.search,)
        for mode in searches:
            runs.append(("fix", mode))
    if args.scenario in ("all", "refuse_write"):
        runs.append(("refuse_write", "none"))

    summaries: List[Dict[str, Any]] = []
    failed = False
    for scenario, search in runs:
        label = f"{scenario} (search={search})" if scenario == "fix" else scenario
        try:
            outcome = run_scenario(
                scenario,
                adapter,
                search=search if scenario == "fix" else "none",
                keep_temp=args.keep_temp,
            )
            summaries.append(outcome)
            if not args.json:
                calls = " -> ".join(c["name"] for c in outcome["tool_calls"]) + " -> text"
                print(
                    f"PASS {label}: {calls}; exit={outcome['details']['post_test_exit_code']}; "
                    f"changed={outcome['details']['changed_files']}"
                )
        except Exception as exc:
            failed = True
            print(f"FAIL {label}: {exc}", file=sys.stderr)
            summaries.append({"scenario": scenario, "search": search, "ok": False, "error": str(exc)})

    if args.json:
        print(json.dumps({"ok": not failed, "runs": summaries}, indent=2))
    return 1 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
