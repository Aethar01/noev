# Noev Agent Eval Suite

A 20-task benchmark measuring how well AI coding agents write valid, idiomatic Noev
programs given `noev guide` (`spec/syntax.md`) and the `noev` CLI/MCP toolchain.

## Metrics Tracked

- **pass@1**: percentage of tasks whose candidate solution compiles and passes the hidden
  `test fn` harness on the first check.
- **pass@1 + `--fix`**: percentage that passes after a single automated `noev check --fix`
  pass (measuring how well structured compiler fixes absorb mechanical mistakes).
- **Error-code histogram**: breakdown of parse, type, and ownership (`N001`–`N024`) failures
  to guide future diagnostic and guide improvements.
- **Average compile-fix turns**: optional per-task turn counts when supplied via
  `<solutions_dir>/turns.json`.

## Usage

Verify all built-in reference solutions (CI sanity check):

```bash
python3 evals/verify.py --reference
```

Evaluate an agent's generated `.nv` files (`<dir>/<task_id>.nv`):

```bash
python3 evals/verify.py --solutions-dir path/to/solutions --noev target/debug/noev
```

Add `--try-fix` to also measure recovery rate after `noev check --fix`.
