//! Thin stdio MCP (Model Context Protocol) server (`noev mcp`).
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdin/stdout, exposing Noev's compiler,
//! fixer, test runner, interpreter, expander, error explainer, and symbol inspector
//! directly to AI agents without requiring an LSP client.

use std::io::{BufRead, Write};
use std::path::Path;

use noev::package;
use serde_json::{Value, json};

use crate::{explain, fix, report};

/// Runs the stdio MCP server until EOF on stdin.
pub fn serve() -> Result<(), String> {
    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let line = line.map_err(|e| format!("stdin read error: {e}"))?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                writeln!(out, "{err}").map_err(|e| e.to_string())?;
                out.flush().map_err(|e| e.to_string())?;
                continue;
            }
        };

        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Value::as_str).unwrap_or("");
        let params = req.get("params").cloned().unwrap_or_else(|| json!({}));

        // Notifications have no `id` and expect no reply.
        let Some(id) = id else {
            continue;
        };

        let response = match method {
            "initialize" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "noev",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }
            }),
            "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
            "tools/list" => json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": { "tools": tool_definitions() }
            }),
            "tools/call" => handle_tool_call(id, &params),
            _ => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {
                    "code": -32601,
                    "message": format!("method not found: {method}")
                }
            }),
        };

        writeln!(out, "{response}").map_err(|e| e.to_string())?;
        out.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "noev_check",
            "description": "Type-, ownership-, and target-check a Noev file, package directory, or inline code snippet. Returns structured diagnostics and machine-applicable fix suggestions. Set `fix: true` to auto-apply unambiguous fixes.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to a `.nv` file or package directory" },
                    "code": { "type": "string", "description": "Inline `.nv` source code (alternative to `path`)" },
                    "backend": { "type": "string", "description": "Optional target backend name (default: ketrs)" },
                    "fix": { "type": "boolean", "description": "Auto-apply MachineApplicable fixes (returns updated code for inline snippets or writes to disk for `path`)" }
                }
            }
        },
        {
            "name": "noev_run",
            "description": "Execute a Noev file, package, or inline code snippet (statements without `fn main` are wrapped automatically). Returns captured stdout, stderr, and the PRNG seed.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Path to a `.nv` file or package directory" },
                    "code": { "type": "string", "description": "Inline `.nv` source code or statements" },
                    "seed": { "type": "integer", "description": "PRNG seed for reproducible execution" },
                    "backend": { "type": "string", "description": "Backend name (default: ketrs)" }
                }
            }
        },
        {
            "name": "noev_test",
            "description": "Run `test fn` tests (or `///` doc-tests with `doc: true`) in a `.nv` file, package, or directory and return structured JSON results.",
            "inputSchema": {
                "type": "object",
                "required": ["path"],
                "properties": {
                    "path": { "type": "string", "description": "Path to a `.nv` file, package directory, or test directory" },
                    "filter": { "type": "string", "description": "Optional test name substring filter" },
                    "seed": { "type": "integer", "description": "Deterministic PRNG seed" },
                    "doc": { "type": "boolean", "description": "Extract and run fenced ```noev doc-tests from /// doc comments" }
                }
            }
        },
        {
            "name": "noev_expand",
            "description": "Return Noev source with inferred `rev` modifiers and implicit `ref`/`mut` lends made explicit.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "code": { "type": "string" }
                }
            }
        },
        {
            "name": "noev_symbols",
            "description": "Inspect top-level functions, structs, enums, traits, signatures, reversibility, and circuit-extraction status of a Noev file or snippet.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string" },
                    "code": { "type": "string" }
                }
            }
        },
        {
            "name": "noev_explain",
            "description": "Explain a Noev ownership error code (`N001`–`N024`) or topic (`ownership`, `borrowing`, `reversibility`, `circuits`, `kets`, `where`, `testing`, `rust-diff`, `list`).",
            "inputSchema": {
                "type": "object",
                "required": ["topic"],
                "properties": {
                    "topic": { "type": "string" }
                }
            }
        },
        {
            "name": "noev_guide",
            "description": "Return the concise Noev syntax, stdlib, and error quick-reference guide (`spec/syntax.md`).",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }
    ])
}

fn handle_tool_call(id: Value, params: &Value) -> Value {
    let name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let result = match name {
        "noev_check" => tool_check(&args),
        "noev_run" => tool_run(&args),
        "noev_test" => tool_test(&args),
        "noev_expand" => tool_expand(&args),
        "noev_symbols" => tool_symbols(&args),
        "noev_explain" => tool_explain(&args),
        "noev_guide" => Ok(json!({ "guide": explain::GUIDE_MD })),
        _ => Err(format!("unknown tool `{name}`")),
    };

    match result {
        Ok(payload) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{
                    "type": "text",
                    "text": serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
                }],
                "structuredContent": payload,
                "isError": false
            }
        }),
        Err(msg) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": msg }],
                "isError": true
            }
        }),
    }
}

fn load_input(args: &Value, auto_wrap_main: bool) -> Result<(package::Loaded, bool), String> {
    if let Some(code) = args.get("code").and_then(Value::as_str) {
        let source = if auto_wrap_main {
            crate::wrap_inline_main(code)
        } else {
            code.to_string()
        };
        let loaded = package::load_inline("<inline>.nv", source).map_err(|e| e.to_string())?;
        Ok((loaded, true))
    } else if let Some(path) = args.get("path").and_then(Value::as_str) {
        let loaded = package::load(Path::new(path)).map_err(|e| e.to_string())?;
        Ok((loaded, false))
    } else {
        Err("expected either `path` or `code`".into())
    }
}

fn analyze(
    loaded: package::Loaded,
    backend_arg: Option<&str>,
) -> Result<
    (
        noev_syntax::SourceMap,
        noev_syntax::Ast,
        noev_sema::Typed,
        noev_sema::Circuits,
        Vec<noev_syntax::Diagnostic>,
    ),
    String,
> {
    let package::Loaded {
        sources,
        ast,
        mut diagnostics,
        default_backend,
    } = loaded;
    let effective = backend_arg.map(str::to_string).or(default_backend);
    let target_spec = match effective.as_deref() {
        Some("export") => None,
        other => Some(
            noev_runtime::plugin::resolve_target_spec(other.unwrap_or("ketrs"))
                .map_err(|e| e.to_string())?,
        ),
    };
    let (typed, type_errors) = noev_sema::check(&ast);
    let mut circuits = noev_sema::Circuits::default();
    let has_err = |d: &[noev_syntax::Diagnostic]| {
        d.iter().any(|d| d.severity == noev_syntax::Severity::Error)
    };
    if !has_err(&diagnostics) {
        diagnostics.extend(noev_sema::check_ownership_ignoring(
            &ast,
            &typed,
            &type_errors,
        ));
        if !has_err(&diagnostics) && !has_err(&type_errors) {
            let (found, warnings) = noev_sema::check_circuits(&ast, &typed);
            circuits = found;
            diagnostics.extend(warnings);
            if let Some(target) = &target_spec {
                diagnostics.extend(noev_sema::check_target(&ast, &typed, &circuits, target));
            }
        }
    }
    diagnostics.extend(type_errors);
    diagnostics.sort_by_key(|d| d.span.start);
    Ok((sources, ast, typed, circuits, diagnostics))
}

fn tool_check(args: &Value) -> Result<Value, String> {
    let backend = args.get("backend").and_then(Value::as_str);
    let do_fix = args.get("fix").and_then(Value::as_bool).unwrap_or(false);

    if do_fix {
        if let Some(code) = args.get("code").and_then(Value::as_str) {
            let mut current = code.to_string();
            let mut total_edits = 0usize;
            for _ in 0..4 {
                let loaded =
                    package::load_inline("<inline>.nv", current.clone()).map_err(|e| e.to_string())?;
                let (sources, _, _, _, diags) = analyze(loaded, backend)?;
                let (updated, rep) = fix::apply_in_memory(&sources, &diags);
                if rep.edits_applied == 0 {
                    let ok = !diags
                        .iter()
                        .any(|d| d.severity == noev_syntax::Severity::Error);
                    return Ok(json!({
                        "ok": ok,
                        "edits_applied": total_edits,
                        "fixed_code": current,
                        "diagnostics": report::to_json_values(&sources, &diags),
                    }));
                }
                total_edits += rep.edits_applied;
                if let Some((_, next)) = updated.into_iter().next() {
                    current = next;
                }
            }
            let loaded =
                package::load_inline("<inline>.nv", current.clone()).map_err(|e| e.to_string())?;
            let (sources, _, _, _, diags) = analyze(loaded, backend)?;
            let ok = !diags
                .iter()
                .any(|d| d.severity == noev_syntax::Severity::Error);
            return Ok(json!({
                "ok": ok,
                "edits_applied": total_edits,
                "fixed_code": current,
                "diagnostics": report::to_json_values(&sources, &diags),
            }));
        } else if let Some(path) = args.get("path").and_then(Value::as_str) {
            let mut total_edits = 0usize;
            let mut files_modified = Vec::new();
            for _ in 0..4 {
                let loaded = package::load(Path::new(path)).map_err(|e| e.to_string())?;
                let (sources, _, _, _, diags) = analyze(loaded, backend)?;
                let rep = fix::apply_to_disk(&sources, &diags)?;
                if rep.edits_applied == 0 {
                    let ok = !diags
                        .iter()
                        .any(|d| d.severity == noev_syntax::Severity::Error);
                    return Ok(json!({
                        "ok": ok,
                        "edits_applied": total_edits,
                        "files_modified": files_modified,
                        "diagnostics": report::to_json_values(&sources, &diags),
                    }));
                }
                total_edits += rep.edits_applied;
                for f in rep.files_modified {
                    if !files_modified.contains(&f) {
                        files_modified.push(f);
                    }
                }
            }
            let loaded = package::load(Path::new(path)).map_err(|e| e.to_string())?;
            let (sources, _, _, _, diags) = analyze(loaded, backend)?;
            let ok = !diags
                .iter()
                .any(|d| d.severity == noev_syntax::Severity::Error);
            return Ok(json!({
                "ok": ok,
                "edits_applied": total_edits,
                "files_modified": files_modified,
                "diagnostics": report::to_json_values(&sources, &diags),
            }));
        }
    }

    let (loaded, _) = load_input(args, false)?;
    let (sources, _, _, _, diags) = analyze(loaded, backend)?;
    let ok = !diags
        .iter()
        .any(|d| d.severity == noev_syntax::Severity::Error);
    Ok(json!({
        "ok": ok,
        "diagnostics": report::to_json_values(&sources, &diags),
    }))
}

fn tool_run(args: &Value) -> Result<Value, String> {
    let backend_name = args
        .get("backend")
        .and_then(Value::as_str)
        .unwrap_or("ketrs");
    let seed = args.get("seed").and_then(Value::as_u64).unwrap_or(0);
    let (loaded, _) = load_input(args, true)?;
    let (sources, ast, typed, circuits, diags) = analyze(loaded, Some(backend_name))?;
    if diags
        .iter()
        .any(|d| d.severity == noev_syntax::Severity::Error)
    {
        return Ok(json!({
            "ok": false,
            "diagnostics": report::to_json_values(&sources, &diags),
        }));
    }
    let program = noev_ir::lower(&ast, &typed, &circuits, &sources);
    let sim = crate::simulator(backend_name, 2)?;
    let out_buf = std::rc::Rc::new(std::cell::RefCell::new(Vec::<u8>::new()));
    let err_buf = std::rc::Rc::new(std::cell::RefCell::new(Vec::<u8>::new()));
    let output = noev_runtime::Output {
        stdout: Box::new(crate::CaptureWriter(out_buf.clone())),
        stderr: Box::new(crate::CaptureWriter(err_buf.clone())),
    };
    let result = noev_runtime::run_main(&program, &*sim, seed, output);
    let stdout = String::from_utf8_lossy(&out_buf.borrow()).into_owned();
    let stderr = String::from_utf8_lossy(&err_buf.borrow()).into_owned();
    match result {
        Ok(()) => Ok(json!({
            "ok": true,
            "seed": seed,
            "stdout": stdout,
            "stderr": stderr,
        })),
        Err(err) => Ok(json!({
            "ok": false,
            "seed": seed,
            "stdout": stdout,
            "stderr": stderr,
            "error": err.message,
        })),
    }
}

fn tool_test(args: &Value) -> Result<Value, String> {
    let path_str = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing `path`".to_string())?;
    let filter = args.get("filter").and_then(Value::as_str);
    let seed = args.get("seed").and_then(Value::as_u64).unwrap_or(0);
    if args.get("doc").and_then(Value::as_bool).unwrap_or(false) {
        return crate::doctest::run_doctests_json(Path::new(path_str), filter, seed, None, 2);
    }
    let loaded = package::load(Path::new(path_str)).map_err(|e| e.to_string())?;
    let (sources, ast, typed, circuits, diags) = analyze(loaded, None)?;
    if diags
        .iter()
        .any(|d| d.severity == noev_syntax::Severity::Error)
    {
        return Ok(json!({
            "ok": false,
            "diagnostics": report::to_json_values(&sources, &diags),
        }));
    }
    let program = noev_ir::lower(&ast, &typed, &circuits, &sources);
    let sim = crate::simulator("ketrs", 2)?;
    let mut results = Vec::new();
    let mut passed = 0usize;
    let mut failed = 0usize;
    for t in &program.tests {
        if !filter.is_none_or(|f| t.name.contains(f)) {
            continue;
        }
        let test_seed = noev_runtime::cabi_compiled::derive_test_seed(seed, &t.name);
        let captured = std::rc::Rc::new(std::cell::RefCell::new(Vec::<u8>::new()));
        let output = noev_runtime::Output {
            stdout: Box::new(crate::CaptureWriter(captured.clone())),
            stderr: Box::new(crate::CaptureWriter(captured.clone())),
        };
        let res = noev_runtime::run_func(&program, t.func, &*sim, test_seed, output);
        let out_text = String::from_utf8_lossy(&captured.borrow()).into_owned();
        if let Some((msg, _)) = crate::check_test_outcome(t.expect_fail.as_ref(), res) {
            failed += 1;
            results.push(json!({
                "name": t.name,
                "status": "failed",
                "message": msg,
                "output": out_text,
            }));
        } else {
            passed += 1;
            results.push(json!({
                "name": t.name,
                "status": "ok",
                "output": out_text,
            }));
        }
    }
    Ok(json!({
        "ok": failed == 0,
        "seed": seed,
        "passed": passed,
        "failed": failed,
        "tests": results,
    }))
}

fn tool_expand(args: &Value) -> Result<Value, String> {
    let (loaded, _) = load_input(args, false)?;
    let (sources, ast, typed, circuits, diags) = analyze(loaded, None)?;
    if diags
        .iter()
        .any(|d| d.severity == noev_syntax::Severity::Error)
    {
        return Ok(json!({
            "ok": false,
            "diagnostics": report::to_json_values(&sources, &diags),
        }));
    }
    let checked = crate::Checked {
        sources,
        ast,
        typed,
        circuits,
        backend: None,
    };
    Ok(json!({
        "ok": true,
        "expanded": crate::expand_source_to_string(&checked),
    }))
}

fn tool_symbols(args: &Value) -> Result<Value, String> {
    let (loaded, _) = load_input(args, false)?;
    let (sources, ast, typed, circuits, diags) = analyze(loaded, None)?;
    let rev_info = noev_sema::ownership::reversibility(&ast, &typed);
    let mut fns = Vec::new();
    for (idx, decl) in ast.all_fns().iter().enumerate() {
        let module = typed.fn_modules[idx];
        if ast.module(module).package.index() != 0 {
            continue;
        }
        let info = &typed.fns[idx];
        let name = ast.name(decl.name).to_string();
        let params: Vec<String> = ast
            .list(decl.params)
            .iter()
            .zip(&info.sig.params)
            .map(|(p, &ty)| format!("{}: {}", ast.name(p.name), typed.types.display(ty, &ast)))
            .collect();
        let ret = typed.types.display(info.sig.ret, &ast);
        let reversible = rev_info.get(idx).is_some_and(|r| r.is_none());
        let circuit_info = circuits.fns.get(idx);
        let file_id = sources.find(decl.span.start);
        let file = sources.file(file_id);
        let line = report::Lines::new(file).line_col(decl.span.start).0;
        fns.push(json!({
            "name": name,
            "file": file.name,
            "line": line,
            "params": params,
            "return_type": ret,
            "reversible": reversible,
            "quantum": circuit_info.is_some_and(|c| c.quantum),
            "is_circuit": circuit_info.is_some_and(|c| c.quantum && c.not_circuit.is_none()),
        }));
    }
    Ok(json!({
        "ok": !diags.iter().any(|d| d.severity == noev_syntax::Severity::Error),
        "functions": fns,
        "diagnostics": report::to_json_values(&sources, &diags),
    }))
}

fn tool_explain(args: &Value) -> Result<Value, String> {
    let topic = args
        .get("topic")
        .and_then(Value::as_str)
        .ok_or_else(|| "missing `topic`".to_string())?;
    match explain::explain(topic) {
        Some(text) => Ok(json!({ "topic": topic, "explanation": text })),
        None => Err(format!(
            "unknown error code or topic `{topic}`; call with `topic: \"list\"` to see all options"
        )),
    }
}
