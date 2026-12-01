//! Integration tests for AI-agent ergonomics, structured fixes, prior-aware diagnostics,
//! JSON CLI output, stdin/`-e` execution, doc-tests, `noev explain`/`guide`, and `noev mcp`.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};

fn noev() -> Command {
    Command::new(env!("CARGO_BIN_EXE_noev"))
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "noev_agent_test_{label}_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn parse_ndjson(text: &str) -> Vec<serde_json::Value> {
    text.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap_or_else(|e| panic!("invalid JSON `{l}`: {e}")))
        .collect()
}

#[test]
fn guide_and_explain_commands() {
    let out = noev().arg("guide").output().expect("run guide");
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("# Noev Syntax & Reference"));
    assert!(stdout.contains("N001"));

    for q in ["N001", "n005", "3", "rust-diff", "where", "list"] {
        let out = noev().args(["explain", q]).output().expect("run explain");
        assert!(out.status.success(), "explain {q} failed");
        assert!(!out.stdout.is_empty());
    }

    let bad = noev().args(["explain", "N999"]).output().expect("run explain");
    assert!(!bad.status.success());
}

#[test]
fn new_and_init_create_minimal_agents_md() {
    let root = temp_dir("scaffold");
    let out = noev()
        .current_dir(&root)
        .args(["new", "hello_q"])
        .output()
        .expect("noev new");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let agents = fs::read_to_string(root.join("hello_q/AGENTS.md")).expect("AGENTS.md created");
    assert!(agents.contains("noev guide"));
    assert!(agents.contains("noev check --fix"));
    assert!(agents.lines().count() <= 8, "AGENTS.md should stay minimal");

    let init_dir = root.join("inited_pkg");
    fs::create_dir_all(&init_dir).unwrap();
    let out2 = noev()
        .args(["init", init_dir.to_str().unwrap()])
        .output()
        .expect("noev init");
    assert!(out2.status.success(), "{}", String::from_utf8_lossy(&out2.stderr));
    assert!(init_dir.join("AGENTS.md").is_file());
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn prior_aware_diagnostics_catch_rust_and_qiskit_syntax() {
    let code = r#"
struct S {
    x: Int
}

impl S {
    fn bad(&self, q: &mut Qubit) {
        let ok = true && !false
        println!("hello")
    }
}

fn lifetime_fn<'a>(q: &'a Qubit) {}

fn qiskit_gates() {
    let a = |+>
    let b = |0>
    cx(a, b)
    a.sdg()
    mv a.discard()
    mv b.discard()
}
"#;
    let out = noev()
        .args(["check", "--message-format=json", "-e", code])
        .output()
        .expect("check");
    assert!(!out.status.success());
    let diags = parse_ndjson(&String::from_utf8_lossy(&out.stderr));
    let messages: Vec<String> = diags
        .iter()
        .map(|d| format!("{} :: {}", d["message"], d["help"]))
        .collect();
    let joined = messages.join("\n");
    assert!(joined.contains("inherent `impl`"), "missing inherent impl hint:\n{joined}");
    assert!(joined.contains("ref self"), "missing &self hint:\n{joined}");
    assert!(joined.contains("mut T"), "missing &mut T hint:\n{joined}");
    assert!(joined.contains("`and`"), "missing && hint:\n{joined}");
    assert!(joined.contains("`not`"), "missing ! hint:\n{joined}");
    assert!(joined.contains("println!"), "missing println! hint:\n{joined}");
    assert!(joined.contains("lifetime parameters"), "missing 'a hint:\n{joined}");

    // Check Qiskit gate hints separately on a syntactically valid snippet.
    let qiskit = r#"
fn qiskit_gates() {
    let a = |+>
    let b = |0>
    cx(a, b)
    a.sdg()
    mv a.discard()
    mv b.discard()
}
"#;
    let out2 = noev()
        .args(["check", "--message-format=json", "-e", qiskit])
        .output()
        .expect("check qiskit");
    let diags2 = parse_ndjson(&String::from_utf8_lossy(&out2.stderr));
    let joined2: String = diags2
        .iter()
        .map(|d| format!("{} :: {}", d["message"], d["help"]))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined2.contains("ctrl a { b.x() }"), "missing cx hint:\n{joined2}");
    assert!(joined2.contains("adj q.s()"), "missing sdg hint:\n{joined2}");

    // Check `use crate::...` Rust prior hint.
    let crate_use = noev()
        .args(["check", "--message-format=json", "-e", "use crate::foo\nfn main() {}"])
        .output()
        .expect("check crate use");
    let crate_diags = parse_ndjson(&String::from_utf8_lossy(&crate_use.stderr));
    assert!(
        crate_diags[0]["help"]
            .as_str()
            .unwrap_or("")
            .contains("pkg"),
        "expected pkg hint for `use crate::`: {crate_diags:?}"
    );
}

#[test]
fn suppresses_cascading_n003_in_errored_fn_while_checking_clean_fns() {
    let code = r#"
fn broken() {
    let q = |0>
    nonexistent_gate(q)
}

fn clean_with_n001() -> Bit {
    let q = |0>
    q.measure()
}
"#;
    let out = noev()
        .args(["check", "--message-format=json", "-e", code])
        .output()
        .expect("check");
    assert!(!out.status.success());
    let diags = parse_ndjson(&String::from_utf8_lossy(&out.stderr));
    let codes: Vec<Option<&str>> = diags.iter().map(|d| d["code"].as_str()).collect();
    assert!(!codes.contains(&Some("N003")), "bogus cascading N003 emitted: {diags:?}");
    assert!(codes.contains(&Some("N001")), "expected N001 in clean fn: {diags:?}");
}

#[test]
fn check_fix_auto_repairs_machine_applicable_issues() {
    let dir = temp_dir("autofix");
    let file = dir.join("fixme.nv");
    fs::write(
        &file,
        r#"fn bump(n: mut Int) {
    n += 1
}

fn demo(flag: Bool) -> (Bit, Int) {
    let q = |0>
    h(mv q)
    let x = 0
    if flag && !false {
        bump(x)
    }
    assert_approx(Float(x), Float(x), 1e-9)
    (q.measure(), x)
}
"#,
    )
    .unwrap();

    let out = noev()
        .args(["check", "--fix", file.to_str().unwrap()])
        .output()
        .expect("check --fix");
    assert!(
        out.status.success(),
        "expected fixed file to pass:\nstderr: {}\ncontent:\n{}",
        String::from_utf8_lossy(&out.stderr),
        fs::read_to_string(&file).unwrap()
    );
    let fixed = fs::read_to_string(&file).unwrap();
    assert!(fixed.contains("use std::testing::assert_approx"));
    assert!(fixed.contains("h(q)"));
    assert!(fixed.contains("let mut x = 0"));
    assert!(fixed.contains("flag and not false"));
    assert!(fixed.contains("bump(mut x)"));
    assert!(fixed.contains("mv q.measure()"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stdin_and_inline_eval_check_and_run() {
    // `noev check -` via stdin
    let mut child = noev()
        .args(["check", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn check -");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"fn id(x: Int) -> Int { x }\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());

    // `noev run -e` auto-wraps statements in `fn main()`
    let out = noev()
        .args(["run", "-e", "let x = 6 * 7\nprint(x)"])
        .output()
        .expect("run -e");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42");
}

#[test]
fn json_output_for_plan_and_test() {
    let dir = temp_dir("json_cli");
    let file = dir.join("sample_test.nv");
    fs::write(
        &file,
        r#"fn bell() -> (Bit, Bit) {
    let a = |+>
    let b = |0>
    ctrl a { b.x() }
    (mv a.measure(), mv b.measure())
}

fn main() {
    let _ = sample 10 { bell() }
}

test fn pass_case() {
    let d = sample 20 { bell() }
    assert d.count((0, 1)) == 0
}
"#,
    )
    .unwrap();

    // `noev build --emit=plan --message-format=json`
    let plan_out = noev()
        .args([
            "build",
            "--emit=plan",
            "--message-format=json",
            file.to_str().unwrap(),
        ])
        .output()
        .expect("build plan json");
    assert!(plan_out.status.success());
    let plan: serde_json::Value =
        serde_json::from_slice(&plan_out.stdout).expect("valid plan json");
    assert_eq!(plan["samples"][0]["mode"], "circuit");
    assert_eq!(plan["functions"][0]["name"], "bell");

    // `noev test --message-format=json`
    let test_out = noev()
        .args([
            "test",
            "--message-format=json",
            "--seed",
            "7",
            file.to_str().unwrap(),
        ])
        .output()
        .expect("test json");
    assert!(test_out.status.success());
    let events = parse_ndjson(&String::from_utf8_lossy(&test_out.stdout));
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["event"], "test");
    assert_eq!(events[0]["name"], "pass_case");
    assert_eq!(events[0]["status"], "ok");
    assert_eq!(events[1]["event"], "summary");
    assert_eq!(events[1]["passed"], 1);
    assert_eq!(events[1]["failed"], 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn doctests_run_pass_compile_fail_and_ignore() {
    let dir = temp_dir("doctests");
    let file = dir.join("documented.nv");
    fs::write(
        &file,
        r#"/// Prepares |1>.
///
/// Calls the documented function directly:
/// ```noev
/// assert flip() == 1
/// ```
///
/// Helper function + bare statements without `fn main`:
/// ```noev
/// rev fn toggle(q: mut Qubit) {
///     q.x()
/// }
/// let q = |0>
/// toggle(q)
/// assert mv q.measure() == 1
/// ```
///
/// ```noev,compile_fail
/// let q = |0>
/// let _ = q.measure()
/// ```
///
/// ```noev,ignore
/// this is not valid noev
/// ```
pub fn flip() -> Bit {
    let q = |0>
    q.x()
    mv q.measure()
}
"#,
    )
    .unwrap();

    let out = noev()
        .args([
            "test",
            "--doc",
            "--message-format=json",
            "--seed",
            "1",
            file.to_str().unwrap(),
        ])
        .output()
        .expect("noev test --doc");
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let events = parse_ndjson(&String::from_utf8_lossy(&out.stdout));
    let summary = events.last().expect("summary");
    assert_eq!(summary["event"], "summary");
    assert_eq!(summary["passed"], 3);
    assert_eq!(summary["failed"], 0);
    assert_eq!(summary["ignored"], 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn mcp_server_handles_initialize_list_and_tools() {
    let mut child = noev()
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn noev mcp");

    let requests = [
        serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "noev_explain", "arguments": { "topic": "N001" } }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "noev_check",
                "arguments": {
                    "code": "fn f() -> Bit { let q = |0>\n q.measure() }",
                    "fix": true
                }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "noev_run",
                "arguments": { "code": "print(21 * 2)", "seed": 1 }
            }
        }),
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "noev_symbols",
                "arguments": { "code": "rev fn flip(q: mut Qubit) { q.x() }" }
            }
        }),
    ];

    {
        let stdin = child.stdin.as_mut().unwrap();
        for req in &requests {
            writeln!(stdin, "{req}").unwrap();
        }
    }

    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let responses = parse_ndjson(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(responses.len(), 6); // notification produces no response

    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "noev");
    assert!(responses[1]["result"]["tools"].as_array().unwrap().len() >= 7);
    assert!(
        responses[2]["result"]["structuredContent"]["explanation"]
            .as_str()
            .unwrap()
            .contains("N001")
    );
    assert_eq!(responses[3]["result"]["structuredContent"]["ok"], true);
    assert!(
        responses[3]["result"]["structuredContent"]["fixed_code"]
            .as_str()
            .unwrap()
            .contains("mv q.measure()")
    );
    assert_eq!(responses[4]["result"]["structuredContent"]["ok"], true);
    assert_eq!(
        responses[4]["result"]["structuredContent"]["stdout"]
            .as_str()
            .unwrap()
            .trim(),
        "42"
    );
    assert_eq!(
        responses[5]["result"]["structuredContent"]["functions"][0]["name"],
        "flip"
    );
    assert_eq!(
        responses[5]["result"]["structuredContent"]["functions"][0]["reversible"],
        true
    );
}

#[test]
fn check_fix_rewrites_test_attributes_and_missing_imports_together() {
    let dir = temp_dir("fix_test_attr");
    let file = dir.join("attrs.nv");
    fs::write(
        &file,
        "#[test]\nfn first() {\n    let x = 0\n    x = 1\n    let ok = true && !false\n    let q = |1>\n    let b = q.measure()\n    assert ok\n    assert b == 1\n    assert_approx(Float(x), 1.0, 1e-9)\n}\n\n@test\nfn second() {\n    assert true\n}\n",
    )
    .unwrap();

    let out = noev()
        .args(["check", "--fix", file.to_str().unwrap()])
        .output()
        .expect("noev check --fix");
    assert!(
        out.status.success(),
        "stderr: {}\nfile:\n{}",
        String::from_utf8_lossy(&out.stderr),
        fs::read_to_string(&file).unwrap()
    );
    let fixed = fs::read_to_string(&file).unwrap();
    assert!(fixed.contains("use std::testing::assert_approx"), "fixed:\n{fixed}");
    assert!(fixed.contains("test fn first()"), "fixed:\n{fixed}");
    assert!(fixed.contains("test fn second()"), "fixed:\n{fixed}");
    assert!(fixed.contains("let mut x = 0"), "fixed:\n{fixed}");
    assert!(fixed.contains("mv q.measure()"), "fixed:\n{fixed}");

    let test_out = noev()
        .args(["test", "--seed", "42", file.to_str().unwrap()])
        .output()
        .expect("noev test");
    assert!(
        test_out.status.success(),
        "test failed:\n{}\n{}",
        String::from_utf8_lossy(&test_out.stdout),
        String::from_utf8_lossy(&test_out.stderr)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn doctest_surfaces_host_file_parse_errors() {
    let dir = temp_dir("doctest_host_err");
    let file = dir.join("broken.nv");
    fs::write(
        &file,
        "/// ```noev\n/// assert flip() == 1\n/// ```\npub fn flip() -> Bit {\n    let q = |1>\n    mv q.measure()\n}\n\n@test\nfn broken_test() {\n    assert true\n}\n",
    )
    .unwrap();

    let out = noev()
        .args(["test", "--doc", "--message-format=json", file.to_str().unwrap()])
        .output()
        .expect("noev test --doc");
    assert!(!out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("host file has syntax errors") && stdout.contains("Noev uses `test fn`"),
        "expected host parse error to be surfaced, got:\n{stdout}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn syntax_guide_code_blocks_all_check_cleanly() {
    let guide_out = noev().arg("guide").output().expect("noev guide");
    assert!(guide_out.status.success());
    let guide = String::from_utf8_lossy(&guide_out.stdout);
    let mut blocks = Vec::new();
    let mut rest = guide.as_ref();
    while let Some(start) = rest.find("```noev\n") {
        let after = &rest[start + "```noev\n".len()..];
        let Some(end) = after.find("```") else { break };
        blocks.push(&after[..end]);
        rest = &after[end + 3..];
    }
    assert!(blocks.len() >= 5, "expected >= 5 code blocks in guide");
    for (idx, block) in blocks.iter().enumerate() {
        let mut child = noev()
            .args(["check", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn noev check -");
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(block.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "guide block {} failed `noev check -`:\n{}\nstderr:\n{}",
            idx + 1,
            block,
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
