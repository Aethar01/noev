//! Doc-test extraction and execution (`noev test --doc`, `spec/testing.md` §4).

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use noev::package;
use noev_syntax::ast::{ItemKind, TestKind};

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
    /// Names of the test functions generated/declared by this doc-test (so only they run).
    pub entry_tests: Vec<String>,
    /// Parse errors in the host file that prevented clean extraction.
    pub host_parse_errors: Vec<String>,
}

/// Extracts non-test top-level `use` lines and item definitions from `text` so doc-tests in a
/// file can call functions, structs, enums, and traits defined in that same file.
struct HostContext {
    uses: Vec<String>,
    items_with_main: Vec<String>,
    items_without_main: Vec<String>,
    parse_errors: Vec<String>,
}

fn extract_host_context(file: &Path, text: &str) -> HostContext {
    let parsed = noev_syntax::parse(text);
    let mut uses = Vec::new();
    let mut items_with_main = Vec::new();
    let mut items_without_main = Vec::new();
    let mut parse_errors = Vec::new();
    let mut error_spans = Vec::new();

    for d in &parsed.diagnostics {
        if d.severity == noev_syntax::Severity::Error {
            let line = text[..d.span.start.min(text.len() as u32) as usize]
                .bytes()
                .filter(|&b| b == b'\n')
                .count()
                + 1;
            parse_errors.push(format!("{}:{line}: {}", file.display(), d.message));
            error_spans.push(d.span);
        }
    }

    let ast = &parsed.ast;
    for &item_id in ast.list(ast.root) {
        let item = ast.item(item_id);
        let start = item.span.start as usize;
        let end = item.span.end as usize;
        if end > text.len() || start >= end {
            continue;
        }
        if error_spans
            .iter()
            .any(|e| (e.start as usize) < end && (e.end as usize) >= start)
        {
            continue;
        }
        let slice = text[start..end].trim();
        match item.kind {
            ItemKind::Use { .. } => {
                uses.push(slice.to_string());
            }
            ItemKind::Fn(f) => {
                let decl = ast.function(f);
                if decl.test != TestKind::None {
                    continue;
                }
                let is_main = ast.name(decl.name) == "main";
                items_with_main.push(slice.to_string());
                if !is_main {
                    items_without_main.push(slice.to_string());
                }
            }
            _ => {
                items_with_main.push(slice.to_string());
                items_without_main.push(slice.to_string());
            }
        }
    }

    HostContext {
        uses,
        items_with_main,
        items_without_main,
        parse_errors,
    }
}

/// Extracts all fenced Noev doc-tests from `///` comment blocks in `text`.
pub fn extract_from_source(file: &Path, text: &str) -> Vec<DocTest> {
    let host = extract_host_context(file, text);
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
                    let (source, entry_tests) = wrap_snippet(&host, &raw);
                    out.push(DocTest {
                        name: format!("{stem}::doc_line_{line_no}_{block_index}"),
                        file: file.to_path_buf(),
                        line: line_no,
                        mode,
                        source,
                        entry_tests,
                        host_parse_errors: host.parse_errors.clone(),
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

fn starts_top_level_item(trimmed: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "fn ",
        "pub fn ",
        "rev fn ",
        "pub rev fn ",
        "circuit fn ",
        "pub circuit fn ",
        "unsafe fn ",
        "unsafe rev fn ",
        "pub unsafe ",
        "struct ",
        "pub struct ",
        "enum ",
        "pub enum ",
        "trait ",
        "pub trait ",
        "impl ",
        "impl<",
        "type ",
        "pub type ",
        "const ",
        "pub const ",
        "extern ",
    ];
    PREFIXES.iter().any(|p| trimmed.starts_with(p))
}

fn brace_delta(line: &str) -> i32 {
    let mut delta = 0i32;
    let mut in_str = false;
    let mut prev = '\0';
    for ch in line.chars() {
        if !in_str && ch == '/' && prev == '/' {
            break;
        }
        if ch == '"' && prev != '\\' {
            in_str = !in_str;
        } else if !in_str {
            if ch == '{' {
                delta += 1;
            } else if ch == '}' {
                delta -= 1;
            }
        }
        prev = ch;
    }
    delta
}

/// Wraps a doc-test snippet together with the host file's non-test items so doc-tests can call
/// items declared in the same file, hoist helper `fn`/`struct` definitions to top level, and
/// wrap bare statements into `test fn __doctest()`.
fn wrap_snippet(host: &HostContext, raw: &str) -> (String, Vec<String>) {
    let mut seen_uses = HashSet::new();
    let mut merged_uses = Vec::new();
    for u in &host.uses {
        if seen_uses.insert(u.trim().to_string()) {
            merged_uses.push(u.as_str());
        }
    }

    let mut snippet_uses = Vec::new();
    let mut rest_lines = Vec::new();
    for line in raw.lines() {
        let t = line.trim();
        if t.starts_with("use ") {
            if seen_uses.insert(t.to_string()) {
                snippet_uses.push(t);
            }
        } else {
            rest_lines.push(line);
        }
    }
    let rest = rest_lines.join("\n");

    let has_test_fn = rest.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("test fn ") || t.starts_with("test(")
    });
    let has_main = rest.lines().any(|l| {
        let t = l.trim_start();
        t.starts_with("fn main(") || t.starts_with("pub fn main(")
    });

    let mut out = String::new();
    for u in merged_uses.iter().chain(&snippet_uses) {
        out.push_str(u);
        out.push('\n');
    }
    let host_items = if has_main {
        &host.items_without_main
    } else {
        &host.items_with_main
    };
    for item in host_items {
        out.push_str(item);
        out.push_str("\n\n");
    }

    if has_test_fn {
        out.push_str(&rest);
        out.push('\n');
        // Extract test fn names declared in the snippet.
        let mut names = Vec::new();
        for line in rest.lines() {
            let t = line.trim_start();
            if let Some(after) = t.strip_prefix("test fn ")
                && let Some(name) = after.split('(').next()
            {
                names.push(name.trim().to_string());
            } else if t.starts_with("test(")
                && let Some((_, after)) = t.split_once("fn ")
                && let Some(name) = after.split('(').next()
            {
                names.push(name.trim().to_string());
            }
        }
        return (out, names);
    }

    if has_main {
        out.push_str(&rest);
        out.push_str("\n\ntest fn __doctest_main() {\n    main()\n}\n");
        return (out, vec!["__doctest_main".into()]);
    }

    // Separate top-level item declarations (`fn`, `rev fn`, `struct`, `enum`, ...) from
    // bare statements so helper definitions stay at module scope.
    let mut item_lines = Vec::new();
    let mut body_lines = Vec::new();
    let mut in_item = false;
    let mut depth = 0i32;

    for line in rest.lines() {
        let t = line.trim_start();
        if in_item {
            item_lines.push(line);
            depth += brace_delta(line);
            if depth <= 0 {
                in_item = false;
                depth = 0;
            }
        } else if starts_top_level_item(t) {
            item_lines.push(line);
            depth = brace_delta(line);
            if depth > 0 || !t.contains('{') && !t.starts_with("type ") && !t.starts_with("const ")
            {
                in_item = true;
            }
        } else {
            body_lines.push(line);
        }
    }

    for line in item_lines {
        out.push_str(line);
        out.push('\n');
    }
    out.push_str("test fn __doctest() {\n");
    for line in body_lines {
        out.push_str("    ");
        out.push_str(line);
        out.push('\n');
    }
    out.push_str("}\n");
    (out, vec!["__doctest".into()])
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

/// Runs doc-tests and returns a structured JSON summary (used by `noev mcp`).
pub fn run_doctests_json(
    path: &Path,
    filter: Option<&str>,
    seed: u64,
    backend_spec: Option<&str>,
    circuit_opt: u8,
) -> Result<serde_json::Value, String> {
    let files = collect_nv_files(path)?;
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
    let chosen = backend_spec.unwrap_or("ketrs");
    let backend = crate::simulator(chosen, circuit_opt)?;
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut ignored = 0usize;
    let mut results = Vec::new();

    for dt in &tests {
        match run_one_doctest(dt, seed, &*backend) {
            DocTestOutcome::Ignored => {
                ignored += 1;
                results.push(serde_json::json!({
                    "name": dt.name,
                    "status": "ignored",
                    "file": dt.file.display().to_string(),
                    "line": dt.line,
                }));
            }
            DocTestOutcome::Passed => {
                passed += 1;
                results.push(serde_json::json!({
                    "name": dt.name,
                    "status": "ok",
                    "file": dt.file.display().to_string(),
                    "line": dt.line,
                }));
            }
            DocTestOutcome::Failed { message, diagnostics } => {
                failed += 1;
                results.push(serde_json::json!({
                    "name": dt.name,
                    "status": "failed",
                    "file": dt.file.display().to_string(),
                    "line": dt.line,
                    "message": message,
                    "diagnostics": diagnostics,
                }));
            }
        }
    }

    Ok(serde_json::json!({
        "ok": failed == 0,
        "seed": seed,
        "passed": passed,
        "failed": failed,
        "ignored": ignored,
        "tests": results,
    }))
}

enum DocTestOutcome {
    Ignored,
    Passed,
    Failed {
        message: Option<String>,
        diagnostics: Option<Vec<serde_json::Value>>,
    },
}

fn run_one_doctest(
    dt: &DocTest,
    seed: u64,
    backend: &dyn noev_runtime::Backend,
) -> DocTestOutcome {
    if dt.mode == DocTestMode::Ignore {
        return DocTestOutcome::Ignored;
    }
    if !dt.host_parse_errors.is_empty() {
        return DocTestOutcome::Failed {
            message: Some(format!(
                "host file has syntax errors:\n  {}",
                dt.host_parse_errors.join("\n  ")
            )),
            diagnostics: None,
        };
    }
    let virtual_name = format!("{} (doc line {})", dt.file.display(), dt.line);
    let loaded = match package::load_inline(&virtual_name, dt.source.clone()) {
        Ok(l) => l,
        Err(e) => {
            return DocTestOutcome::Failed {
                message: Some(e.to_string()),
                diagnostics: None,
            };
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
        return if compile_failed {
            DocTestOutcome::Passed
        } else {
            DocTestOutcome::Failed {
                message: Some("doc-test marked `compile_fail` compiled without errors".into()),
                diagnostics: None,
            }
        };
    }

    if compile_failed {
        return DocTestOutcome::Failed {
            message: None,
            diagnostics: Some(report::to_json_values(&loaded.sources, &diags)),
        };
    }

    let (circuits, _) = noev_sema::check_circuits(&loaded.ast, &typed);
    let program = noev_ir::lower(&loaded.ast, &typed, &circuits, &loaded.sources);
    for t in &program.tests {
        if !dt.entry_tests.is_empty() && !dt.entry_tests.contains(&t.name) {
            continue;
        }
        let test_seed = noev_runtime::cabi_compiled::derive_test_seed(seed, &dt.name);
        let output = noev_runtime::Output {
            stdout: Box::new(std::io::sink()),
            stderr: Box::new(std::io::sink()),
        };
        let res = noev_runtime::run_func(&program, t.func, backend, test_seed, output);
        match (dt.mode, res) {
            (DocTestMode::Run, Ok(())) => {}
            (DocTestMode::Run, Err(e)) => {
                return DocTestOutcome::Failed {
                    message: Some(e.message),
                    diagnostics: None,
                };
            }
            (DocTestMode::ShouldFail, Err(_)) => {}
            (DocTestMode::ShouldFail, Ok(())) => {
                return DocTestOutcome::Failed {
                    message: Some("doc-test was expected to fail, but passed".into()),
                    diagnostics: None,
                };
            }
            _ => {}
        }
    }
    DocTestOutcome::Passed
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
        match run_one_doctest(dt, seed, backend) {
            DocTestOutcome::Ignored => {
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
            }
            DocTestOutcome::Passed => {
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
            DocTestOutcome::Failed {
                message,
                diagnostics,
            } => {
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
                            "message": message,
                            "diagnostics": diagnostics,
                            "seed": seed,
                        })
                    );
                } else if let Some(msg) = message {
                    println!("test {} ... FAILED ({msg})", dt.name);
                } else {
                    println!("test {} ... FAILED", dt.name);
                    if let Some(diags) = diagnostics {
                        for d in diags {
                            let m = d["message"].as_str().unwrap_or("error");
                            anstream::eprintln!("error: {m}");
                        }
                    }
                }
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
