//! Doc-test extraction and execution (`noev test --doc`, `spec/testing.md` §4).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use noev::package;

use crate::{MessageFormat, report};

/// Mode of a single fenced code block found in `///` doc comments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DocTestMode {
    Run,
    CompileFail,
    ShouldFail,
    Ignore,
}

/// One extracted doc-test snippet.
#[derive(Clone, Debug)]
pub struct DocTest {
    pub name: String,
    pub file: PathBuf,
    pub line: usize,
    pub mode: DocTestMode,
    pub source: String,
}

/// Extracts all fenced Noev doc-tests from `///` comment blocks in `text`.
pub fn extract_from_source(file: &Path, text: &str) -> Vec<DocTest> {
    let mut out = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let stem = file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("doctest");
    let mut i = 0;
    let mut block_index = 0usize;

    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        if !trimmed.starts_with("///") {
            i += 1;
            continue;
        }
        // Collect a contiguous `///` doc block.
        let mut doc_lines: Vec<(usize, &str)> = Vec::new();
        while i < lines.len() {
            let t = lines[i].trim_start();
            if let Some(rest) = t.strip_prefix("///") {
                let body = rest.strip_prefix(' ').unwrap_or(rest);
                doc_lines.push((i + 1, body));
                i += 1;
            } else {
                break;
            }
        }
        // Scan fenced blocks inside this doc comment.
        let mut j = 0;
        while j < doc_lines.len() {
            let (line_no, line_text) = doc_lines[j];
            let fence = line_text.trim();
            if let Some(info) = fence.strip_prefix("```") {
                let info = info.trim();
                let mode = parse_fence_mode(info);
                j += 1;
                let mut code_lines = Vec::new();
                while j < doc_lines.len() && !doc_lines[j].1.trim().starts_with("```") {
                    code_lines.push(doc_lines[j].1);
                    j += 1;
                }
                if j < doc_lines.len() {
                    j += 1; // closing ```
                }
                if let Some(mode) = mode {
                    block_index += 1;
                    let raw = code_lines.join("\n");
                    out.push(DocTest {
                        name: format!("{stem}::doc_line_{line_no}_{block_index}"),
                        file: file.to_path_buf(),
                        line: line_no,
                        mode,
                        source: wrap_snippet(&raw),
                    });
                }
            } else {
                j += 1;
            }
        }
    }
    out
}

fn parse_fence_mode(info: &str) -> Option<DocTestMode> {
    if info.is_empty() {
        return Some(DocTestMode::Run);
    }
    let parts: Vec<&str> = info
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .collect();
    if parts.is_empty() {
        return Some(DocTestMode::Run);
    }
    let mut is_noev = false;
    let mut mode = DocTestMode::Run;
    for part in &parts {
        match *part {
            "noev" | "nv" => is_noev = true,
            "ignore" => {
                is_noev = true;
                mode = DocTestMode::Ignore;
            }
            "compile_fail" | "compile-fail" => {
                is_noev = true;
                mode = DocTestMode::CompileFail;
            }
            "fail" | "should_fail" | "should_panic" => {
                is_noev = true;
                mode = DocTestMode::ShouldFail;
            }
            _ => {}
        }
    }
    if is_noev { Some(mode) } else { None }
}

/// Wraps a bare snippet into a runnable `test fn` if it doesn't already declare `test fn` or `main`.
fn wrap_snippet(raw: &str) -> String {
    let has_test_fn = raw.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("test fn ") || t.starts_with("test(")
    });
    if has_test_fn {
        return raw.to_string();
    }
    let has_main = raw
        .lines()
        .any(|l| l.trim_start().starts_with("fn main(") || l.trim_start().starts_with("pub fn main("));
    if has_main {
        return format!("{raw}\n\ntest fn __doctest_main() {{\n    main()\n}}\n");
    }
    let mut imports = Vec::new();
    let mut body = Vec::new();
    let mut in_header = true;
    for line in raw.lines() {
        let trimmed = line.trim();
        if in_header && (trimmed.is_empty() || trimmed.starts_with("use ") || trimmed.starts_with("//")) {
            imports.push(line);
        } else {
            in_header = false;
            body.push(line);
        }
    }
    let mut wrapped = String::new();
    for line in imports {
        wrapped.push_str(line);
        wrapped.push('\n');
    }
    wrapped.push_str("test fn __doctest() {\n");
    for line in body {
        wrapped.push_str("    ");
        wrapped.push_str(line);
        wrapped.push('\n');
    }
    wrapped.push_str("}\n");
    wrapped
}

/// Collects `.nv` files under `path` (single file, package `src/`, or directory).
fn collect_nv_files(path: &Path) -> Result<Vec<PathBuf>, String> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if !path.is_dir() {
        return Err(format!("cannot read `{}`", path.display()));
    }
    let root = if path.join("noev.toml").is_file() && path.join("src").is_dir() {
        path.join("src")
    } else {
        path.to_path_buf()
    };
    let mut files = Vec::new();
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
        let entries =
            std::fs::read_dir(dir).map_err(|e| format!("cannot read `{}`: {e}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|e| format!("cannot read `{}`: {e}", dir.display()))?;
            let p = entry.path();
            if p.is_dir() {
                walk(&p, out)?;
            } else if p.extension().is_some_and(|e| e == "nv") {
                out.push(p);
            }
        }
        Ok(())
    }
    walk(&root, &mut files)?;
    files.sort();
    Ok(files)
}

/// Runs `noev test --doc`.
#[allow(clippy::too_many_arguments)]
pub fn run_doctests(
    path: &Path,
    filter: Option<&str>,
    list: bool,
    seed: u64,
    backend_spec: Option<&str>,
    circuit_opt: u8,
    format: MessageFormat,
) -> ExitCode {
    let files = match collect_nv_files(path) {
        Ok(f) => f,
        Err(e) => {
            anstream::eprintln!("error: {e}");
            return ExitCode::from(2);
        }
    };
    let mut tests = Vec::new();
    for file in &files {
        let Ok(text) = std::fs::read_to_string(file) else {
            continue;
        };
        for dt in extract_from_source(file, &text) {
            if filter.is_none_or(|f| dt.name.contains(f)) {
                tests.push(dt);
            }
        }
    }

    if list {
        for dt in &tests {
            println!("{}", dt.name);
        }
        return ExitCode::SUCCESS;
    }

    let is_json = matches!(format, MessageFormat::Json);
    let chosen = backend_spec.unwrap_or("ketrs");
    let sim_holder;
    let plugin_holder;
    let backend: &dyn noev_runtime::Backend = if chosen == "ketrs" || chosen.starts_with("ketrs:") {
        match crate::simulator(chosen, circuit_opt) {
            Ok(sim) => {
                sim_holder = sim;
                &*sim_holder
            }
            Err(msg) => {
                anstream::eprintln!("error: {msg}");
                return ExitCode::from(2);
            }
        }
    } else {
        match noev_runtime::plugin::load_plugin_spec(chosen) {
            Ok(p) => {
                plugin_holder = p;
                &plugin_holder
            }
            Err(err) => {
                anstream::eprintln!("error: {}", err.0);
                return ExitCode::from(2);
            }
        }
    };

    let start = std::time::Instant::now();
    if !is_json {
        println!(
            "running {} doc {}",
            tests.len(),
            if tests.len() == 1 { "test" } else { "tests" }
        );
    }

    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut ignored = 0usize;

    for dt in &tests {
        if dt.mode == DocTestMode::Ignore {
            ignored += 1;
            if is_json {
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "test",
                        "name": dt.name,
                        "status": "ignored",
                        "file": dt.file.display().to_string(),
                        "line": dt.line,
                    })
                );
            } else {
                println!("test {} ... ignored", dt.name);
            }
            continue;
        }

        let virtual_name = format!("{}:{}", dt.file.display(), dt.line);
        let loaded = match package::load_inline(&virtual_name, dt.source.clone()) {
            Ok(l) => l,
            Err(e) => {
                failed += 1;
                if is_json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "event": "test",
                            "name": dt.name,
                            "status": "failed",
                            "message": e.to_string(),
                        })
                    );
                } else {
                    println!("test {} ... FAILED ({e})", dt.name);
                }
                continue;
            }
        };

        let (typed, type_errors) = noev_sema::check(&loaded.ast);
        let mut diags = loaded.diagnostics;
        let has_err = |d: &[noev_syntax::Diagnostic]| {
            d.iter().any(|d| d.severity == noev_syntax::Severity::Error)
        };
        if !has_err(&diags) {
            diags.extend(noev_sema::check_ownership_ignoring(
                &loaded.ast,
                &typed,
                &type_errors,
            ));
        }
        diags.extend(type_errors);
        let compile_failed = has_err(&diags);

        if dt.mode == DocTestMode::CompileFail {
            if compile_failed {
                passed += 1;
                if is_json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "event": "test",
                            "name": dt.name,
                            "status": "ok",
                            "file": dt.file.display().to_string(),
                            "line": dt.line,
                        })
                    );
                } else {
                    println!("test {} ... ok", dt.name);
                }
            } else {
                failed += 1;
                let msg = "doc-test marked `compile_fail` compiled without errors";
                if is_json {
                    println!(
                        "{}",
                        serde_json::json!({
                            "event": "test",
                            "name": dt.name,
                            "status": "failed",
                            "message": msg,
                        })
                    );
                } else {
                    println!("test {} ... FAILED ({msg})", dt.name);
                }
            }
            continue;
        }

        if compile_failed {
            failed += 1;
            if is_json {
                let diag_json = report::to_json_values(&loaded.sources, &diags);
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "test",
                        "name": dt.name,
                        "status": "failed",
                        "file": dt.file.display().to_string(),
                        "line": dt.line,
                        "diagnostics": diag_json,
                    })
                );
            } else {
                println!("test {} ... FAILED", dt.name);
                report::print(&loaded.sources, &diags, format);
            }
            continue;
        }

        let (circuits, _) = noev_sema::check_circuits(&loaded.ast, &typed);
        let program = noev_ir::lower(&loaded.ast, &typed, &circuits, &loaded.sources);
        let mut test_error: Option<String> = None;
        for t in &program.tests {
            let test_seed = noev_runtime::cabi_compiled::derive_test_seed(seed, &dt.name);
            let output = noev_runtime::Output {
                stdout: Box::new(std::io::sink()),
                stderr: Box::new(std::io::sink()),
            };
            let res = noev_runtime::run_func(&program, t.func, backend, test_seed, output);
            match (dt.mode, res) {
                (DocTestMode::Run, Ok(())) => {}
                (DocTestMode::Run, Err(e)) => {
                    test_error = Some(e.message);
                    break;
                }
                (DocTestMode::ShouldFail, Err(_)) => {}
                (DocTestMode::ShouldFail, Ok(())) => {
                    test_error = Some("doc-test was expected to fail, but passed".into());
                    break;
                }
                _ => {}
            }
        }

        if let Some(msg) = test_error {
            failed += 1;
            if is_json {
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "test",
                        "name": dt.name,
                        "status": "failed",
                        "file": dt.file.display().to_string(),
                        "line": dt.line,
                        "message": msg,
                        "seed": seed,
                    })
                );
            } else {
                println!("test {} ... FAILED ({msg})", dt.name);
            }
        } else {
            passed += 1;
            if is_json {
                println!(
                    "{}",
                    serde_json::json!({
                        "event": "test",
                        "name": dt.name,
                        "status": "ok",
                        "file": dt.file.display().to_string(),
                        "line": dt.line,
                    })
                );
            } else {
                println!("test {} ... ok", dt.name);
            }
        }
    }

    let elapsed = start.elapsed().as_secs_f64();
    if is_json {
        println!(
            "{}",
            serde_json::json!({
                "event": "summary",
                "status": if failed == 0 { "ok" } else { "failed" },
                "passed": passed,
                "failed": failed,
                "ignored": ignored,
                "seed": seed,
                "elapsed_secs": elapsed,
            })
        );
    } else {
        let status = if failed == 0 { "ok" } else { "FAILED" };
        println!(
            "\ntest result: {status}. {passed} passed; {failed} failed; {ignored} ignored; finished in {elapsed:.2}s"
        );
    }

    if failed == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
