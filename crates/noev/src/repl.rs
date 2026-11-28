//! Interactive Read-Eval-Print Loop (`noev repl`).

use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use noev_runtime::{Backend, Output};
use noev_syntax::SourceMap;
use noev_syntax::ast::{ItemKind, StmtKind};

/// Runs the interactive Noev REPL over stdin/stdout.
pub fn run(seed: Option<u64>, backend_spec: Option<&str>) -> ExitCode {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();
    let interactive = std::io::IsTerminal::is_terminal(&stdin);

    if interactive {
        let _ = writeln!(
            stdout,
            "Noev {} REPL — type expressions, `let` bindings, or items (`:help` for commands, `:quit` to exit)",
            env!("CARGO_PKG_VERSION")
        );
    }

    let mut uses: Vec<String> = Vec::new();
    let mut items: Vec<String> = Vec::new();
    let mut stmts: Vec<String> = Vec::new();
    let mut prev_out = String::new();
    let mut prev_err = String::new();

    let mut lines = stdin.lock().lines();
    loop {
        if interactive {
            let _ = write!(stdout, "noev> ");
            let _ = stdout.flush();
        }
        let Some(Ok(raw)) = lines.next() else {
            break;
        };
        let mut buf = raw;
        while brace_balance(&buf) > 0 {
            if interactive {
                let _ = write!(stdout, "....> ");
                let _ = stdout.flush();
            }
            match lines.next() {
                Some(Ok(more)) => {
                    buf.push('\n');
                    buf.push_str(&more);
                }
                _ => break,
            }
        }
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            continue;
        }
        match trimmed {
            ":quit" | ":exit" | ":q" => break,
            ":help" | ":h" => {
                let _ = writeln!(
                    stdout,
                    "Commands:\n  :help   Show this help\n  :items  Show persisted definitions and statements\n  :clear  Reset session state\n  :quit   Exit the REPL"
                );
                continue;
            }
            ":clear" => {
                uses.clear();
                items.clear();
                stmts.clear();
                prev_out.clear();
                prev_err.clear();
                let _ = writeln!(stdout, "Session cleared.");
                continue;
            }
            ":items" => {
                for u in &uses {
                    let _ = writeln!(stdout, "{u}");
                }
                for it in &items {
                    let _ = writeln!(stdout, "{it}");
                }
                for st in &stmts {
                    let _ = writeln!(stdout, "{st}");
                }
                continue;
            }
            _ => {}
        }

        // Classify input: `use` import, top-level item, persisted statement, or expression.
        if trimmed.starts_with("use ") {
            uses.push(trimmed.to_string());
            let src = build_program(&uses, &items, &stmts, None);
            if let Err(err) = check_only(&src) {
                uses.pop();
                let _ = writeln!(stderr, "{err}");
            }
            continue;
        }

        if looks_like_item(trimmed) {
            items.push(trimmed.to_string());
            let src = build_program(&uses, &items, &stmts, None);
            if let Err(err) = check_only(&src) {
                items.pop();
                let _ = writeln!(stderr, "{err}");
            }
            continue;
        }

        if should_persist_stmt(trimmed) {
            let mut next_stmts = stmts.clone();
            next_stmts.push(trimmed.to_string());
            let src = build_program(&uses, &items, &next_stmts, None);
            match eval_program(&src, seed, backend_spec) {
                Ok((out, err_out)) => {
                    let delta_out = out.strip_prefix(&prev_out).unwrap_or(&out);
                    let delta_err = err_out.strip_prefix(&prev_err).unwrap_or(&err_out);
                    if !delta_out.is_empty() {
                        let _ = write!(stdout, "{delta_out}");
                        let _ = stdout.flush();
                    }
                    if !delta_err.is_empty() {
                        let _ = write!(stderr, "{delta_err}");
                        let _ = stderr.flush();
                    }
                    stmts = next_stmts;
                    prev_out = out;
                    prev_err = err_out;
                }
                Err(err) => {
                    let _ = writeln!(stderr, "{err}");
                }
            }
            continue;
        }

        // Evaluate as a value expression if it produces a non-`()` value; otherwise run as a
        // statement (persisting mutating void calls like `v.push(1)` or `q.h()`, but not `print`).
        let probe_src = build_program(
            &uses,
            &items,
            &stmts,
            Some(&format!("let __repl_val = {{\n{trimmed}\n}}")),
        );
        let is_unit = probe_value_is_unit(&probe_src);
        if is_unit == Some(false) {
            let expr_probe = format!("let __repl_val = {{\n{trimmed}\n}}\nprint(__repl_val)");
            let src_expr = build_program(&uses, &items, &stmts, Some(&expr_probe));
            match eval_program(&src_expr, seed, backend_spec) {
                Ok((out, err_out)) => {
                    let delta_out = out.strip_prefix(&prev_out).unwrap_or(&out);
                    let delta_err = err_out.strip_prefix(&prev_err).unwrap_or(&err_out);
                    if !delta_out.is_empty() {
                        let _ = write!(stdout, "{delta_out}");
                        let _ = stdout.flush();
                    }
                    if !delta_err.is_empty() {
                        let _ = write!(stderr, "{delta_err}");
                        let _ = stderr.flush();
                    }
                    continue;
                }
                Err(err) => {
                    let _ = writeln!(stderr, "{err}");
                    continue;
                }
            }
        }

        // Void expression or statement (e.g. `print(...)`, `v.push(1)`, `q.h()`, `for ...`).
        let src_stmt = build_program(&uses, &items, &stmts, Some(trimmed));
        match eval_program(&src_stmt, seed, backend_spec) {
            Ok((out, err_out)) => {
                let delta_out = out.strip_prefix(&prev_out).unwrap_or(&out);
                let delta_err = err_out.strip_prefix(&prev_err).unwrap_or(&err_out);
                if !delta_out.is_empty() {
                    let _ = write!(stdout, "{delta_out}");
                    let _ = stdout.flush();
                }
                if !delta_err.is_empty() {
                    let _ = write!(stderr, "{delta_err}");
                    let _ = stderr.flush();
                }
                // Persist void statements that don't print, so mutations (`v.push(1)`, `q.h()`,
                // `ctrl a { b.x() }`, loops) carry over to later lines.
                if delta_out.is_empty() && delta_err.is_empty() {
                    stmts.push(trimmed.to_string());
                    prev_out = out;
                    prev_err = err_out;
                }
            }
            Err(err) => {
                let _ = writeln!(stderr, "{err}");
            }
        }
    }

    ExitCode::SUCCESS
}

fn brace_balance(s: &str) -> i32 {
    let bytes = s.as_bytes();
    let mut bal = 0i32;
    let mut i = 0usize;
    let mut in_str = false;
    let mut escape = false;
    let mut block_comment = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if block_comment > 0 {
            if i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'*' {
                block_comment += 1;
                i += 2;
            } else if i + 1 < bytes.len() && b == b'*' && bytes[i + 1] == b'/' {
                block_comment -= 1;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_str {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && b == b'/' && bytes[i + 1] == b'*' {
            block_comment = 1;
            i += 2;
            continue;
        }
        match b {
            b'"' => in_str = true,
            b'{' => bal += 1,
            b'}' => bal -= 1,
            _ => {}
        }
        i += 1;
    }
    bal
}

fn looks_like_item(s: &str) -> bool {
    let prefixes = [
        "fn ",
        "pub fn ",
        "rev fn ",
        "pub rev fn ",
        "unsafe fn ",
        "unsafe rev fn ",
        "circuit fn ",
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
    ];
    prefixes.iter().any(|p| s.starts_with(p))
}

/// Returns true for `let`, assignments (`x = 2`, `x += 1`), and `assert` statements that
/// should be persisted in the REPL session history.
fn should_persist_stmt(s: &str) -> bool {
    if s.starts_with("let ") || s.starts_with("assert ") {
        return true;
    }
    let wrapped = format!("fn main() {{\n{s}\n}}\n");
    let parsed = noev_syntax::parse(&wrapped);
    if !parsed.diagnostics.is_empty() {
        return false;
    }
    for item in parsed.ast.all_items() {
        if let ItemKind::Fn(f) = item.kind
            && let Some(body) = parsed.ast.function(f).body
        {
            let stmts = parsed.ast.list(parsed.ast.block(body).stmts);
            if stmts.len() == 1 {
                return matches!(
                    parsed.ast.stmt(stmts[0]).kind,
                    StmtKind::Let { .. } | StmtKind::Assign { .. } | StmtKind::Assert { .. }
                );
            }
        }
    }
    false
}

/// Checks whether the trailing `let __repl_val = { ... }` binding has type `()`.
/// Returns `Some(true)` if `()`, `Some(false)` if printable non-`()`, `None` if it failed to typecheck.
fn probe_value_is_unit(source: &str) -> Option<bool> {
    let parsed = noev_syntax::parse(source);
    if parsed
        .diagnostics
        .iter()
        .any(|d| d.severity == noev_syntax::Severity::Error)
    {
        return None;
    }
    let (typed, type_diags) = noev_sema::check(&parsed.ast);
    if type_diags
        .iter()
        .any(|d| d.severity == noev_syntax::Severity::Error)
    {
        return None;
    }
    let val_local = typed
        .locals
        .iter()
        .rev()
        .find(|l| parsed.ast.name(l.name) == "__repl_val")?;
    Some(val_local.ty == noev_sema::Ty::UNIT)
}

fn build_program(
    uses: &[String],
    items: &[String],
    stmts: &[String],
    tail: Option<&str>,
) -> String {
    let mut src = String::new();
    for u in uses {
        src.push_str(u);
        src.push('\n');
    }
    for it in items {
        src.push_str(it);
        src.push('\n');
    }
    src.push_str("fn main() {\n");
    for st in stmts {
        for line in st.lines() {
            src.push_str("    ");
            src.push_str(line);
            src.push('\n');
        }
    }
    if let Some(t) = tail {
        for line in t.lines() {
            src.push_str("    ");
            src.push_str(line);
            src.push('\n');
        }
    }
    src.push_str("}\n");
    src
}

struct SharedBuf(Arc<Mutex<Vec<u8>>>);

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn compile_source(source: &str) -> Result<noev_ir::Program, String> {
    let sources = SourceMap::single("<repl>", source);
    let parsed = noev_syntax::parse(source);
    let mut diags = parsed.diagnostics;
    let ast = parsed.ast;
    let (typed, type_diags) = noev_sema::check(&ast);
    diags.extend(type_diags);
    let has_err = |ds: &[noev_syntax::Diagnostic]| {
        ds.iter()
            .any(|d| d.severity == noev_syntax::Severity::Error)
    };
    if !has_err(&diags) {
        diags.extend(noev_sema::check_ownership(&ast, &typed));
    }
    if has_err(&diags) {
        let mut msg = String::new();
        for d in &diags {
            if d.severity == noev_syntax::Severity::Error {
                if !msg.is_empty() {
                    msg.push('\n');
                }
                if let Some(code) = d.code {
                    msg.push_str(&format!("error[{code}]: {}", d.message));
                } else {
                    msg.push_str(&format!("error: {}", d.message));
                }
            }
        }
        return Err(msg);
    }
    let (circuits, _) = noev_sema::check_circuits(&ast, &typed);
    Ok(noev_ir::lower(&ast, &typed, &circuits, &sources))
}

fn check_only(source: &str) -> Result<(), String> {
    compile_source(source).map(|_| ())
}

fn eval_program(
    source: &str,
    seed: Option<u64>,
    backend_spec: Option<&str>,
) -> Result<(String, String), String> {
    let program = compile_source(source)?;
    let out_buf = Arc::new(Mutex::new(Vec::new()));
    let err_buf = Arc::new(Mutex::new(Vec::new()));
    let output = Output {
        stdout: Box::new(SharedBuf(Arc::clone(&out_buf))),
        stderr: Box::new(SharedBuf(Arc::clone(&err_buf))),
    };
    let backend = make_repl_backend(backend_spec)?;
    noev_runtime::run_main(&program, &*backend, seed.unwrap_or(0), output)
        .map_err(|e| format!("runtime error: {}", e.message))?;
    let stdout_bytes = out_buf.lock().unwrap().clone();
    let stderr_bytes = err_buf.lock().unwrap().clone();
    Ok((
        String::from_utf8_lossy(&stdout_bytes).into_owned(),
        String::from_utf8_lossy(&stderr_bytes).into_owned(),
    ))
}

fn make_repl_backend(backend_spec: Option<&str>) -> Result<Box<dyn Backend>, String> {
    match backend_spec {
        Some("export") => Ok(Box::new(noev_runtime::backend::Exporter::default())),
        #[cfg(feature = "ketrs")]
        None | Some("ketrs") => Ok(Box::new(noev_runtime::Ketrs)),
        #[cfg(not(feature = "ketrs"))]
        None => Ok(Box::new(noev_runtime::backend::Exporter::default())),
        Some(other) => Err(format!("unsupported REPL backend `{other}`")),
    }
}
