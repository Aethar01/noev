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
    assert!(!lines.is_empty(), "expected JSON diagnostic, got empty stderr");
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
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let app_dir = tmp.join("my-app");
    assert!(app_dir.join("noev.toml").exists());
    assert!(app_dir.join("src/main.nv").exists());
    let chk = noev().args(["check"]).arg(&app_dir).output().unwrap();
    assert!(chk.status.success(), "{}", String::from_utf8_lossy(&chk.stderr));

    // `noev init --lib` library package
    let lib_dir = tmp.join("my_lib");
    std::fs::create_dir_all(&lib_dir).unwrap();
    let out = noev()
        .args(["init", "--lib"])
        .arg(&lib_dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(lib_dir.join("noev.toml").exists());
    assert!(lib_dir.join("src/lib.nv").exists());
    let chk = noev().args(["check"]).arg(&lib_dir).output().unwrap();
    assert!(chk.status.success(), "{}", String::from_utf8_lossy(&chk.stderr));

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
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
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
    assert!(chk.status.success(), "{}", String::from_utf8_lossy(&chk.stderr));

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
    assert!(fmt.status.success(), "{}", String::from_utf8_lossy(&fmt.stderr));
    let content = std::fs::read_to_string(&file).unwrap();
    assert_eq!(content, "fn main() {\n    let x = 1 + 2\n    print(x)\n}\n");

    // --check now passes
    let chk2 = noev().args(["fmt", "--check"]).arg(&file).output().unwrap();
    assert!(chk2.status.success());

    let _ = std::fs::remove_dir_all(&tmp);
}
