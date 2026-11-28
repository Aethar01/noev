//! Runs the conformance suite in `tests/run` via `noev test` (interpreter), plus smoke checks
//! for `noev run` stdout/stderr and inferred `Copy` bound rejection.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn run_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/run")
}

#[test]
fn run() {
    let output = Command::new(env!("CARGO_BIN_EXE_noev"))
        .args(["test", "--seed", "1"])
        .arg(run_dir())
        .output()
        .expect("noev test runs");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "noev test tests/run failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    assert!(
        stdout.contains("test result: ok.") && stdout.contains("0 failed"),
        "unexpected test summary:\n{stdout}"
    );
}

#[test]
fn noev_run_stdout_stderr_and_failed_assert_output() {
    let dir = std::env::temp_dir().join(format!("noev_run_smoke_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let nv = dir.join("hello.nv");
    fs::write(
        &nv,
        r#"
fn main() {
    print("hello", 42, true, [1, 2])
    print()
    eprint("err-line")
}
"#,
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_noev"))
        .args(["run"])
        .arg(&nv)
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "hello 42 true [1, 2]\n\n"
    );
    assert_eq!(String::from_utf8_lossy(&out.stderr), "err-line\n");

    // Output printed before a failed `assert` must be flushed and preserved.
    let fail_nv = dir.join("fail_assert.nv");
    fs::write(
        &fail_nv,
        r#"
fn main() {
    print("before")
    let n = 3
    assert n < 2
    print("after")
}
"#,
    )
    .unwrap();
    let fail_out = Command::new(env!("CARGO_BIN_EXE_noev"))
        .args(["run"])
        .arg(&fail_nv)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(!fail_out.status.success());
    assert_eq!(String::from_utf8_lossy(&fail_out.stdout), "before\n");
    assert!(
        String::from_utf8_lossy(&fail_out.stderr).contains("assertion failed"),
        "stderr:\n{}",
        String::from_utf8_lossy(&fail_out.stderr)
    );
}

#[test]
fn inferred_copy_bound_rejects_qubit() {
    let dir = std::env::temp_dir().join(format!("noev_inferred_copy_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let nv = dir.join("copy_fail.nv");
    fs::write(
        &nv,
        r#"
fn twice<T>(x: T) -> (T, T) { (x, x) }

fn main() {
    let (a, b) = twice(|0>)
    mv a.discard()
    mv b.discard()
}
"#,
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_noev"))
        .args(["check"])
        .arg(&nv)
        .output()
        .unwrap();
    let _ = fs::remove_dir_all(&dir);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("`twice` needs `T: Copy`, but here `T` is `Qubit`"),
        "stderr:\n{stderr}"
    );
}

#[test]
fn try_in_unannotated_closure_and_split_borrowed_qubits_rejected() {
    let dir = std::env::temp_dir().join(format!("noev_sema_regressions_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let nv1 = dir.join("closure_try.nv");
    fs::write(
        &nv1,
        "fn get(x: Int) -> Option<Int> { if x > 0 { Some(x) } else { None } }\nfn main() {\n    let f = |a: Int| { let v = get(a)?; v * 2 }\n    let _ = f(1)\n}\n",
    )
    .unwrap();
    let out1 = Command::new(env!("CARGO_BIN_EXE_noev"))
        .args(["check"])
        .arg(&nv1)
        .output()
        .unwrap();
    assert!(!out1.status.success());
    let err1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        err1.contains("`?` inside a closure requires an explicit `Option` or `Result` return type"),
        "{err1}"
    );

    let nv2 = dir.join("split_ref.nv");
    fs::write(
        &nv2,
        "fn main() {\n    let r = |00>\n    let (a, b) = split::<1>(ref r)\n    let _ = mv a.measure()\n    let _ = mv b.measure()\n    let _ = mv r.measure()\n}\n",
    )
    .unwrap();
    let out2 = Command::new(env!("CARGO_BIN_EXE_noev"))
        .args(["check"])
        .arg(&nv2)
        .output()
        .unwrap();
    assert!(!out2.status.success());
    let err2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        err2.contains("`split` takes an owned array, not a reference to non-`Copy` elements"),
        "{err2}"
    );

    let _ = fs::remove_dir_all(&dir);
}
