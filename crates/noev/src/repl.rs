//! Interactive Read-Eval-Print Loop (`noev repl`).

use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use noev_runtime::{Backend, Output};
use noev_syntax::SourceMap;

/// Runs the interactive Noev REPL over stdin/stdout.
pub fn run(seed: Option<u64>, backend_spec: Option<&str>) -> ExitCode {
    let stdin = io::stdin();
    let mut stdout = io::stdout();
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
        // Multi-line accumulation while braces are unclosed.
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

        // Classify input: `use` import, top-level item, statement, or expression.
        if trimmed.starts_with("use ") {
            uses.push(trimmed.to_string());
            let src = build_program(&uses, &items, &stmts, None);
            if let Err(err) = check_only(&src) {
                uses.pop();
                let _ = writeln!(io::stderr(), "{err}");
            }
            continue;
        }

        if looks_like_item(trimmed) {
            items.push(trimmed.to_string());
            let src = build_program(&uses, &items, &stmts, None);
            if let Err(err) = check_only(&src) {
                items.pop();
                let _ = writeln!(io::stderr(), "{err}");
            }
            continue;
        }

        if looks_like_stmt(trimmed) {
            let mut next_stmts = stmts.clone();
            next_stmts.push(trimmed.to_string());
            let src = build_program(&uses, &items, &next_stmts, None);
            match eval_program(&src, seed, backend_spec) {
                Ok(out) => {
                    stmts = next_stmts;
                    // Only print newly produced output for print-bearing statements.
                    let prev_src = build_program(&uses, &items, &stmts[..stmts.len() - 1], None);
                    let prev_out = eval_program(&prev_src, seed, backend_spec).unwrap_or_default();
                    let delta = out.strip_prefix(&prev_out).unwrap_or(&out);
                    if !delta.is_empty() {
                        let _ = write!(stdout, "{delta}");
                        let _ = stdout.flush();
                    }
                }
                Err(err) => {
                    let _ = writeln!(io::stderr(), "{err}");
                }
            }
            continue;
        }

        // Otherwise try evaluating as a printable value expression first; if that fails
        // (e.g., it evaluates to `()`), fall back to running it as a statement.
        let expr_probe = format!("let __repl_val = {{\n{trimmed}\n}}\nprint(__repl_val)");
        let src_expr = build_program(&uses, &items, &stmts, Some(&expr_probe));
        let prev_src = build_program(&uses, &items, &stmts, None);
        match eval_program(&src_expr, seed, backend_spec) {
            Ok(out) => {
                let prev_out = eval_program(&prev_src, seed, backend_spec).unwrap_or_default();
                let delta = out.strip_prefix(&prev_out).unwrap_or(&out);
                let _ = write!(stdout, "{delta}");
                let _ = stdout.flush();
            }
            Err(expr_err) => {
                // Retry as a statement (e.g., `print(...)` or void function call).
                let src_stmt = build_program(&uses, &items, &stmts, Some(trimmed));
                match eval_program(&src_stmt, seed, backend_spec) {
                    Ok(out) => {
                        let prev_out =
                            eval_program(&prev_src, seed, backend_spec).unwrap_or_default();
                        let delta = out.strip_prefix(&prev_out).unwrap_or(&out);
                        if !delta.is_empty() {
                            let _ = write!(stdout, "{delta}");
                            let _ = stdout.flush();
                        }
                    }
                    Err(_) => {
                        let _ = writeln!(io::stderr(), "{expr_err}");
                    }
                }
            }
        }
    }

    ExitCode::SUCCESS
}

fn brace_balance(s: &str) -> i32 {
    let mut bal = 0i32;
    let mut in_str = false;
    let mut escape = false;
    for ch in s.chars() {
        if in_str {
            if escape {
                escape = false;
            } else if ch == '\\' {
                escape = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => bal += 1,
            '}' => bal -= 1,
            _ => {}
        }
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

fn looks_like_stmt(s: &str) -> bool {
    s.starts_with("let ") || s.starts_with("assert ")
}

fn build_program(uses: &[String], items: &[String], stmts: &[String], tail: Option<&str>) -> String {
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
        ds.iter().any(|d| d.severity == noev_syntax::Severity::Error)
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

fn eval_program(source: &str, seed: Option<u64>, backend_spec: Option<&str>) -> Result<String, String> {
    let program = compile_source(source)?;
    let buf = Arc::new(Mutex::new(Vec::new()));
    let output = Output {
        stdout: Box::new(SharedBuf(Arc::clone(&buf))),
        stderr: Box::new(io::sink()),
    };
    let backend = make_repl_backend(backend_spec)?;
    noev_runtime::run_main(&program, &*backend, seed.unwrap_or(0), output)
        .map_err(|e| format!("runtime error: {}", e.message))?;
    let bytes = buf.lock().unwrap().clone();
    Ok(String::from_utf8_lossy(&bytes).into_owned())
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
