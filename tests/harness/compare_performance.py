"""Compare installed release bindings using identical head tests and fixture.

Compilation and installation happen before this process. Each variant gets a
fresh instance of the same fixture, with startup excluded from suite timings.
"""

from __future__ import annotations

import argparse
import json
import os
import platform
import subprocess
import sys
import time
import xml.etree.ElementTree as ET
from pathlib import Path

from tests.harness import launch


def _test_id(case: ET.Element) -> str:
    return f"{case.get('classname')}::{case.get('name')}"


def fixed_by_head(base: dict, head: dict) -> list[str] | None:
    """The baseline's failed tests, if every one of them passes on the head.

    Both variants run the head's tests, so a test for a bug the head fixes has
    to fail on the baseline. ``None`` when the baseline failed in any other
    way: a performance suite, an error, a crash, a suite that ran nothing, or
    a test the head did not pass.
    """
    passed = {test for suite in head["suites"] for test in suite["passed_tests"]}
    fixed = []
    for suite in base["suites"]:
        if suite["exit_code"] == 0 and suite["ran_tests"]:
            continue
        # pytest exits 1 when tests failed and the run itself was sound.
        sound = suite["exit_code"] == 1 and suite["ran_tests"] and not suite["errors"]
        failed = suite["failed_tests"]
        if suite["suite"] == "performance" or not sound or not failed:
            return None
        if not passed.issuperset(failed):
            return None
        fixed.extend(failed)
    return fixed


def run_variant(label: str, python: str, output: Path, app: str = "qt") -> dict:
    if app == "electron":
        proc, name, pid = launch._launch_app(app, large_tree=True)
    else:
        proc, name, pid = launch._launch_app(app)
    try:
        assert pid is not None, f"{app} fixture must report a PID"
        env = os.environ.copy()
        env.update(
            XA11Y_TEST_APP=app,
            XA11Y_TEST_APP_PID=str(pid),
            XA11Y_TEST_APP_NAME=name,
            XA11Y_REQUIRE_FRONTMOST="1",
            # Windows would write the log in its ANSI code page.
            PYTHONIOENCODING="utf-8",
        )
        summaries = []
        failed = False
        operations = output / f"{label}-operations.jsonl"
        operations.write_text("", encoding="utf-8")
        if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
            with open(summary, "a", encoding="utf-8") as stream:
                print(
                    f"\n### {platform.system()} {app} {label} operation samples\n",
                    file=stream,
                )
        # Keep the standard suite sequence, including the final mutating
        # window suite. Run targeted measurements first on pristine widgets.
        suites = {
            "qt": ["performance", "python", "python-window"],
            "wpf": ["python", "python-window"],
            "electron": ["performance"],
        }[app]
        for suite in suites:
            report = output / f"{label}-{suite}.xml"
            if suite == "performance":
                command = [
                    python,
                    "-m",
                    "pytest",
                    "tests/suites/python/test_performance.py",
                    "-v",
                    "-rxXs",
                    f"--junitxml={report}",
                ]
                if app == "electron":
                    command.extend(["-k", "large_tree"])
                env["XA11Y_PERF_JSONL"] = str(operations)
            else:
                command = launch._suite_command(suite, report)
                command[0] = python
                env.pop("XA11Y_PERF_JSONL", None)
            log = output / f"{label}-{suite}.log"
            print(f"{label}: {' '.join(command)}", flush=True)
            started = time.perf_counter()
            with log.open("w", encoding="utf-8") as stream:
                result = subprocess.run(
                    command,
                    env=env,
                    stdout=stream,
                    stderr=subprocess.STDOUT,
                    timeout=launch.SUITE_TIMEOUT_S,
                    check=False,
                )
            elapsed = time.perf_counter() - started
            log_text = log.read_text(encoding="utf-8", errors="replace")
            print(log_text, flush=True)
            executed = launch._check_suite_ran_tests(suite, report)
            cases = list(ET.parse(report).getroot().iter("testcase"))
            summary = {
                "suite": suite,
                "elapsed_seconds": round(elapsed, 3),
                "tests": len(cases),
                "skipped": sum(case.find("skipped") is not None for case in cases),
                "failures": sum(case.find("failure") is not None for case in cases),
                "errors": sum(case.find("error") is not None for case in cases),
                "exit_code": result.returncode,
                "ran_tests": not executed,
                "failed_tests": [
                    _test_id(case) for case in cases if case.find("failure") is not None
                ],
                "passed_tests": [
                    _test_id(case)
                    for case in cases
                    if all(
                        case.find(tag) is None
                        for tag in ("failure", "error", "skipped")
                    )
                ],
            }
            typing_reports = []
            for line in log_text.splitlines():
                _, marker, payload = line.partition("WINDOWS_TYPING_COMPARISON ")
                if marker:
                    typing_reports.append(json.loads(payload))
            if typing_reports:
                summary["typing_comparisons"] = typing_reports
            summaries.append(summary)
            # Write after each suite so failed comparisons retain evidence.
            (output / f"{label}-suites.json").write_text(
                json.dumps(summaries, indent=2) + "\n", encoding="utf-8"
            )
            if result.returncode or executed:
                failed = True
        return {
            "variant": label,
            "app": app,
            "python": python,
            "suites": summaries,
            "failed": failed,
        }
    finally:
        launch._kill_app(proc)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline-python", required=True)
    parser.add_argument("--head-python", required=True)
    parser.add_argument("--baseline-ref", required=True)
    parser.add_argument("--head-ref", required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--app", choices=["qt", "wpf", "electron"], default="qt")
    args = parser.parse_args()
    output = args.output.resolve()
    output.mkdir(parents=True, exist_ok=True)
    results = []
    failures = []
    for label, python in [("base", args.baseline_python), ("head", args.head_python)]:
        try:
            result = run_variant(label, python, output, args.app)
            results.append(result)
        except (
            RuntimeError,
            subprocess.TimeoutExpired,
            OSError,
            ET.ParseError,
            json.JSONDecodeError,
        ) as error:
            print(f"{label}: {error}", file=sys.stderr, flush=True)
            failures.append(str(error))
    variants = {result["variant"]: result for result in results}
    fixed = []
    for label, result in variants.items():
        if not result["failed"]:
            continue
        excused = None
        if label == "base" and "head" in variants:
            excused = fixed_by_head(result, variants["head"])
        if excused:
            fixed = excused
            print(f"base fails tests that head fixes: {', '.join(fixed)}", flush=True)
        else:
            failures.append(f"{label} has failing suites; see logs and JUnit reports")
    report = {
        "platform": platform.platform(),
        "app": args.app,
        "base": args.baseline_ref,
        "head": args.head_ref,
        "results": results,
        "failures": failures,
        "fixed_by_head": fixed,
    }
    (output / "comparison.json").write_text(
        json.dumps(report, indent=2) + "\n", encoding="utf-8"
    )
    if summary := os.environ.get("GITHUB_STEP_SUMMARY"):
        with open(summary, "a", encoding="utf-8") as stream:
            print(
                f"\n### {platform.system()} {args.app} release desktop comparison\n",
                file=stream,
            )
            print(
                f"Base `{args.baseline_ref}`; head `{args.head_ref}`. Same head {args.app} fixture/tests, fresh app per variant. Compilation/setup/startup excluded.\n",
                file=stream,
            )
            print(
                "| Variant | Suite | Seconds | Tests | Skipped | Failures | Errors |",
                file=stream,
            )
            print("| --- | --- | ---: | ---: | ---: | ---: | ---: |", file=stream)
            for result in results:
                for suite in result["suites"]:
                    print(
                        f"| {result['variant']} | {suite['suite']} | {suite['elapsed_seconds']} | {suite['tests']} | {suite['skipped']} | {suite['failures']} | {suite['errors']} |",
                        file=stream,
                    )
            if fixed:
                print(
                    f"\nFail on the base and pass on the head: {', '.join(fixed)}",
                    file=stream,
                )
    return int(bool(failures))


if __name__ == "__main__":
    # The suite logs it prints hold characters Windows' code page lacks.
    sys.stdout.reconfigure(encoding="utf-8")
    raise SystemExit(main())
