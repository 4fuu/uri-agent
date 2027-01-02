#!/usr/bin/env python3
"""Run the shared offline coding-agent fixture against an adapter command.

The adapter command receives one JSON RunSpec on stdin and prints a JSON
RunResult as the last non-empty line of stdout. The fixture itself uses only
Python's standard library and never imports any binding.
"""

from __future__ import annotations

import argparse
import json
import os
import shlex
import sys
from pathlib import Path
from typing import Any, Dict, List, Tuple

sys.path.insert(0, str(Path(__file__).resolve().parent))
from fixture import FixtureError, run_command_adapter, run_scenario  # noqa: E402


def default_core_runner() -> Path:
    here = Path(__file__).resolve().parent
    exe_name = "uat-agent-fixture-core-runner.exe" if os.name == "nt" else "uat-agent-fixture-core-runner"
    env_bin = os.environ.get("UAT_AGENT_FIXTURE_CORE_RUNNER")
    if env_bin:
        return Path(env_bin)
    target_dir = os.environ.get("CARGO_TARGET_DIR")
    candidates = []
    if target_dir:
        candidates.append(Path(target_dir) / "debug" / exe_name)
        candidates.append(Path(target_dir) / "release" / exe_name)
    candidates.append(here / "runners" / "core" / "target" / "debug" / exe_name)
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    return candidates[0]


def resolve_adapter(args: argparse.Namespace) -> str:
    if args.adapter:
        return args.adapter
    if args.core_runner is not None:
        path = default_core_runner() if args.core_runner == "auto" else Path(args.core_runner)
        if not path.is_file():
            raise FixtureError(
                f"core runner binary not found at {path}; build it with: "
                f"cargo build --manifest-path {Path(__file__).resolve().parent / 'runners' / 'core' / 'Cargo.toml'}"
            )
        return shlex.quote(str(path))
    raise FixtureError("pass --adapter '<command>' or --core-runner [PATH]")


def main(argv: List[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument(
        "--adapter",
        help="Shell command reading RunSpec JSON on stdin and writing RunResult JSON on stdout",
    )
    source.add_argument(
        "--core-runner",
        nargs="?",
        const="auto",
        metavar="PATH",
        help="Use the bundled uat-core reference runner (optional path to binary)",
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
    parser.add_argument("--keep-temp", action="store_true", help="Keep temporary repositories on success")
    parser.add_argument("--json", action="store_true", help="Print one summary JSON object on stdout")
    args = parser.parse_args(argv)

    try:
        adapter = run_command_adapter(resolve_adapter(args))
    except FixtureError as exc:
        print(f"FAIL: {exc}", file=sys.stderr)
        return 1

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
