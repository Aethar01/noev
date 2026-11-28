//! Integration tests for CLI ergonomics (`--message-format=json`, `new`/`init`, `expand`, `fmt`).

use std::process::Command;

fn noev() -> Command {
    Command::new(env!("CARGO_BIN_EXE_noev"))
}

#[test]
fn message_format_json_emits_structured_diagnostics() {
    let tmp = std::env::temp_dir().join(format!("noev_cli_json_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let file = tmp.join("bad.nv");
    std::fs::write(&file, "fn main() {\n    let q = |0>\n    q.h()\n}\n").unwrap();

    let out = noev()
        .args(["check", "--message-format=json"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(!out.status.success());
    let stderr = String::from_utf8(out.stderr).unwrap();
    let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(
        !lines.is_empty(),
        "expected JSON diagnostic, got empty stderr"
    );
    let v: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(v["severity"], "error");
    assert_eq!(v["code"], "N003");
    assert!(v["span"]["line"].as_u64().unwrap() >= 1);
    assert!(v["span"]["column"].as_u64().unwrap() >= 1);
    assert!(v["message"].as_str().unwrap().contains("q"));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn new_and_init_scaffold_valid_packages() {
    let tmp = std::env::temp_dir().join(format!("noev_cli_new_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();

    // `noev new` binary package
    let out = noev()
        .current_dir(&tmp)
        .args(["new", "my-app"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let app_dir = tmp.join("my-app");
    assert!(app_dir.join("noev.toml").exists());
    assert!(app_dir.join("src/main.nv").exists());
    let chk = noev().args(["check"]).arg(&app_dir).output().unwrap();
    assert!(
        chk.status.success(),
        "{}",
        String::from_utf8_lossy(&chk.stderr)
    );

    // `noev init --lib` library package
    let lib_dir = tmp.join("my_lib");
    std::fs::create_dir_all(&lib_dir).unwrap();
    let out = noev()
        .args(["init", "--lib"])
        .arg(&lib_dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(lib_dir.join("noev.toml").exists());
    assert!(lib_dir.join("src/lib.nv").exists());
    let chk = noev().args(["check"]).arg(&lib_dir).output().unwrap();
    assert!(
        chk.status.success(),
        "{}",
        String::from_utf8_lossy(&chk.stderr)
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn expand_inserts_inferred_rev_and_explicit_lends() {
    let tmp = std::env::temp_dir().join(format!("noev_cli_expand_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let file = tmp.join("implicit.nv");
    std::fs::write(
        &file,
        "fn flip(q: mut Qubit) {\n    q.x()\n}\n\nfn main() {\n    let q = |0>\n    flip(q)\n    let _ = mv q.measure()\n}\n",
    )
    .unwrap();

    let out = noev().args(["expand"]).arg(&file).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expanded = String::from_utf8(out.stdout).unwrap();
    assert!(
        expanded.contains("rev fn flip"),
        "expected inferred `rev fn flip`, got:\n{expanded}"
    );
    assert!(
        expanded.contains("flip(mut q)"),
        "expected explicit `flip(mut q)`, got:\n{expanded}"
    );

    // Expanded source itself must check cleanly.
    let expanded_file = tmp.join("expanded.nv");
    std::fs::write(&expanded_file, &expanded).unwrap();
    let chk = noev().args(["check"]).arg(&expanded_file).output().unwrap();
    assert!(
        chk.status.success(),
        "{}",
        String::from_utf8_lossy(&chk.stderr)
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn fmt_formats_and_checks_files() {
    let tmp = std::env::temp_dir().join(format!("noev_cli_fmt_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let file = tmp.join("messy.nv");
    std::fs::write(&file, "fn main(){\nlet x=1+2\nprint(x)\n}\n").unwrap();

    // --check fails on unformatted file
    let chk1 = noev().args(["fmt", "--check"]).arg(&file).output().unwrap();
    assert!(!chk1.status.success());

    // Format in place
    let fmt = noev().args(["fmt"]).arg(&file).output().unwrap();
    assert!(
        fmt.status.success(),
        "{}",
        String::from_utf8_lossy(&fmt.stderr)
    );
    let content = std::fs::read_to_string(&file).unwrap();
    assert_eq!(content, "fn main() {\n    let x = 1 + 2\n    print(x)\n}\n");

    // --check now passes
    let chk2 = noev().args(["fmt", "--check"]).arg(&file).output().unwrap();
    assert!(chk2.status.success());

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn doc_extracts_markdown_and_html() {
    let tmp = std::env::temp_dir().join(format!("noev_cli_doc_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let file = tmp.join("mylib.nv");
    std::fs::write(
        &file,
        "/// Applies a Hadamard gate.\npub rev fn had(q: mut Qubit) {\n    q.h()\n}\n\n/// A classical constant.\npub const ANSWER: Int = 42\n",
    )
    .unwrap();

    // Markdown to stdout
    let md = noev().args(["doc"]).arg(&file).output().unwrap();
    assert!(
        md.status.success(),
        "{}",
        String::from_utf8_lossy(&md.stderr)
    );
    let md_text = String::from_utf8(md.stdout).unwrap();
    assert!(md_text.contains("## `fn had`"));
    assert!(md_text.contains("Applies a Hadamard gate."));
    assert!(md_text.contains("## `const ANSWER`"));

    // HTML to output directory
    let out_dir = tmp.join("docs");
    let html = noev()
        .args(["doc", "--format=html", "-o"])
        .arg(&out_dir)
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        html.status.success(),
        "{}",
        String::from_utf8_lossy(&html.stderr)
    );
    let html_text = std::fs::read_to_string(out_dir.join("index.html")).unwrap();
    assert!(html_text.contains("<!doctype html>"));
    assert!(html_text.contains("Applies a Hadamard gate."));

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn repl_evaluates_bindings_functions_and_expressions() {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = noev()
        .args(["repl", "--seed=42"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        writeln!(stdin, "fn double(x: Int) -> Int {{ x * 2 }}").unwrap();
        writeln!(stdin, "let mut a = 20").unwrap();
        writeln!(stdin, "a += 1").unwrap();
        writeln!(stdin, "double(a)").unwrap();
        writeln!(stdin, ":quit").unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(stdout.trim(), "42");
}

#[cfg(all(feature = "llvm", feature = "cranelift"))]
#[test]
fn debug_flag_emits_dwarf_metadata_and_builds() {
    let tmp = std::env::temp_dir().join(format!("noev_cli_dbg_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let file = tmp.join("dbg.nv");
    std::fs::write(
        &file,
        "fn helper(x: Int) -> Int {\n    x + 1\n}\n\nfn main() {\n    print(helper(122))\n}\n",
    )
    .unwrap();

    // LLVM IR with -g contains real DIFile, DISubprogram, and per-instruction DILocation.
    let ir = noev()
        .args(["build", "--emit=llvm-ir", "-g"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        ir.status.success(),
        "{}",
        String::from_utf8_lossy(&ir.stderr)
    );
    let ir_text = String::from_utf8(ir.stdout).unwrap();
    assert!(ir_text.contains("!DICompileUnit"), "{ir_text}");
    assert!(
        ir_text.contains("!DIFile(filename: \"dbg.nv\""),
        "{ir_text}"
    );
    assert!(ir_text.contains("!DISubprogram"), "{ir_text}");
    assert!(ir_text.contains("!DILocation("), "{ir_text}");
    assert!(ir_text.contains(", !dbg !"), "{ir_text}");

    // Multi-function LLVM object file with -g emits actual DWARF sections with zero warnings.
    let obj = tmp.join("dbg.o");
    let obj_out = noev()
        .args(["build", "-g", "--codegen=llvm", "--emit=object", "-o"])
        .arg(&obj)
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        obj_out.status.success(),
        "{}",
        String::from_utf8_lossy(&obj_out.stderr)
    );
    let stderr = String::from_utf8_lossy(&obj_out.stderr);
    assert!(
        !stderr.contains("ignoring invalid debug info") && !stderr.contains("!dbg"),
        "unexpected LLVM debug warning: {stderr}"
    );
    let obj_bytes = std::fs::read(&obj).unwrap();
    assert!(
        obj_bytes
            .windows(b".debug_info".len())
            .any(|w| w == b".debug_info"),
        "expected .debug_info section in emitted LLVM object"
    );
    assert!(
        obj_bytes
            .windows(b".debug_line".len())
            .any(|w| w == b".debug_line"),
        "expected .debug_line section in emitted LLVM object"
    );

    // Native Cranelift binary with -g builds and runs cleanly.
    let bin = tmp.join("dbg_bin");
    let build = noev()
        .args(["build", "-g", "--codegen=cranelift", "-o"])
        .arg(&bin)
        .arg(&file)
        .output()
        .unwrap();
    assert!(
        build.status.success(),
        "{}",
        String::from_utf8_lossy(&build.stderr)
    );
    let run = Command::new(&bin).output().unwrap();
    assert!(run.status.success());
    assert_eq!(String::from_utf8_lossy(&run.stdout).trim(), "123");

    let _ = std::fs::remove_dir_all(&tmp);
}
