#!/usr/bin/env python3
"""Verification and scoring harness for the Noev AI-agent eval suite (`evals/tasks.json`)."""

import argparse
import collections
import json
import os
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def parse_ndjson(text: str) -> list[dict]:
    out = []
    for line in text.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            out.append(json.loads(line))
        except json.JSONDecodeError:
            pass
    return out


def run_cmd(cmd: list[str]) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, capture_output=True, text=True)


def evaluate_task(noev_bin: str, task: dict, solution_code: str, try_fix: bool) -> dict:
    with tempfile.TemporaryDirectory(prefix=f"noev_eval_{task['id']}_") as tmp:
        src_path = Path(tmp) / f"{task['id']}.nv"
        combined = f"{solution_code.rstrip()}\n\n{task['test_harness'].rstrip()}\n"
        src_path.write_text(combined, encoding="utf-8")

        check = run_cmd([noev_bin, "check", "--message-format=json", str(src_path)])
        diags = parse_ndjson(check.stderr)
        codes = [d.get("code") or "SYNTAX/TYPE" for d in diags if d.get("severity") == "error"]

        if check.returncode == 0:
            test = run_cmd(
                [noev_bin, "test", "--message-format=json", "--seed", "42", str(src_path)]
            )
            passed = test.returncode == 0
            return {
                "id": task["id"],
                "category": task["category"],
                "pass_at_1": passed,
                "pass_after_fix": passed,
                "error_codes": [] if passed else ["TEST_FAIL"],
                "stderr": "" if passed else (test.stderr or test.stdout),
            }

        pass_after_fix = False
        if try_fix:
            fix_res = run_cmd([noev_bin, "check", "--fix", "--message-format=json", str(src_path)])
            if fix_res.returncode == 0:
                test = run_cmd(
                    [noev_bin, "test", "--message-format=json", "--seed", "42", str(src_path)]
                )
                pass_after_fix = test.returncode == 0

        return {
            "id": task["id"],
            "category": task["category"],
            "pass_at_1": False,
            "pass_after_fix": pass_after_fix,
            "error_codes": codes or ["COMPILE_ERR"],
            "stderr": check.stderr,
        }


def main() -> int:
    parser = argparse.ArgumentParser(description="Run the Noev agent eval suite")
    parser.add_argument(
        "--tasks",
        default=str(Path(__file__).with_name("tasks.json")),
        help="Path to tasks.json",
    )
    parser.add_argument(
        "--noev",
        default=str(Path(__file__).resolve().parent.parent / "target/debug/noev"),
        help="Path to the `noev` binary",
    )
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--reference", action="store_true", help="Verify reference solutions")
    group.add_argument("--solutions-dir", help="Directory containing <task_id>.nv solutions")
    parser.add_argument("--try-fix", action="store_true", help="Also score pass@1 after `noev check --fix`")
    parser.add_argument("--json", action="store_true", help="Print full JSON report")
    args = parser.parse_args()

    noev_bin = args.noev
    if not Path(noev_bin).is_file():
        found = shutil.which("noev")
        if found:
            noev_bin = found
        else:
            print(f"error: noev binary not found at {noev_bin}", file=sys.stderr)
            return 2

    tasks = json.loads(Path(args.tasks).read_text(encoding="utf-8"))
    results = []
    error_hist: collections.Counter = collections.Counter()

    for task in tasks:
        if args.reference:
            code = task["reference_solution"]
        else:
            sol_path = Path(args.solutions_dir) / f"{task['id']}.nv"
            if not sol_path.is_file():
                results.append(
                    {
                        "id": task["id"],
                        "category": task["category"],
                        "pass_at_1": False,
                        "pass_after_fix": False,
                        "error_codes": ["MISSING"],
                        "stderr": f"missing {sol_path}",
                    }
                )
                error_hist["MISSING"] += 1
                continue
            code = sol_path.read_text(encoding="utf-8")

        res = evaluate_task(noev_bin, task, code, args.try_fix)
        results.append(res)
        for c in res["error_codes"]:
            error_hist[c] += 1

    total = len(results)
    passed_1 = sum(1 for r in results if r["pass_at_1"])
    passed_fix = sum(1 for r in results if r["pass_after_fix"])

    summary = {
        "total": total,
        "pass_at_1": passed_1,
        "pass_at_1_rate": round(passed_1 / total, 4) if total else 0.0,
        "pass_after_fix": passed_fix,
        "pass_after_fix_rate": round(passed_fix / total, 4) if total else 0.0,
        "error_histogram": dict(error_hist),
        "results": results,
    }

    if args.json:
        print(json.dumps(summary, indent=2))
    else:
        for r in results:
            mark = "PASS" if r["pass_at_1"] else ("FIX " if r["pass_after_fix"] else "FAIL")
            extra = "" if r["pass_at_1"] else f" ({', '.join(r['error_codes'])})"
            print(f"[{mark}] {r['id']:<20} ({r['category']}){extra}")
            if not r["pass_at_1"] and args.reference and r["stderr"]:
                print(r["stderr"])
        print(
            f"\nSummary: pass@1 = {passed_1}/{total} ({summary['pass_at_1_rate']*100:.1f}%)"
            + (
                f", after --fix = {passed_fix}/{total} ({summary['pass_after_fix_rate']*100:.1f}%)"
                if args.try_fix
                else ""
            )
        )
        if error_hist:
            print("Errors:", dict(error_hist))

    return 0 if passed_1 == total else 1


if __name__ == "__main__":
    raise SystemExit(main())
