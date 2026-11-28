//! Runs the packages in `tests/packages` against the `noev` binary, as `tests/packages/README.md`
//! describes.

use std::fs;
use std::path::Path;
use std::process::Command;

#[test]
fn packages() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/packages");
    let mut names: Vec<String> = fs::read_dir(&dir)
        .expect("tests/packages is readable")
        .map(|e| e.expect("directory entry is readable").path())
        .filter(|p| p.is_dir())
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut failures = Vec::new();
    let mut checked = 0;
    for name in &names {
        let package = dir.join(name);
        if let Ok(expected) = fs::read_to_string(package.join("expected.stdout")) {
            checked += 1;
            let output = Command::new(env!("CARGO_BIN_EXE_noev"))
                .args(["run", name, "--seed", "1"])
                .current_dir(&dir)
                .output()
                .expect("noev runs");
            let stdout = String::from_utf8_lossy(&output.stdout);
            if !output.status.success() || stdout != expected {
                failures.push(format!(
                    "{name}: expected to print\n{expected}\nbut printed\n{stdout}\nand \
                     reported\n{}",
                    String::from_utf8_lossy(&output.stderr)
                ));
            }
        }
        if let Ok(expected) = fs::read_to_string(package.join("expected.stderr")) {
            checked += 1;
            let output = Command::new(env!("CARGO_BIN_EXE_noev"))
                .args(["check", name, "--message-format=short"])
                .current_dir(&dir)
                .output()
                .expect("noev runs");
            let stderr = String::from_utf8_lossy(&output.stderr);
            let should_fail = expected.contains(": error");
            if stderr != expected || output.status.success() == should_fail {
                failures.push(format!(
                    "{name}: expected\n{expected}\nbut reported\n{stderr}(exit status {})",
                    output.status
                ));
            }
        }
    }
    assert!(
        checked >= 5,
        "found only {checked} packages with expected output"
    );
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn semver_git_deps_lockfile_and_parallel_modules() {
    let tmp = std::env::temp_dir().join(format!("noev_pkg_upgrade_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp).unwrap();

    // 1. Create a local git library package `qtools` at v1.3.0 with a git tag `v1.3.0`.
    let lib_dir = tmp.join("qtools");
    fs::create_dir_all(lib_dir.join("src")).unwrap();
    fs::write(
        lib_dir.join("noev.toml"),
        "[package]\nname = \"qtools\"\nversion = \"1.3.0\"\n",
    )
    .unwrap();
    fs::write(lib_dir.join("src/lib.nv"), "pub fn magic() -> Int { 77 }\n").unwrap();
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(&lib_dir)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-q"]);
    run_git(&["config", "user.email", "test@noev.dev"]);
    run_git(&["config", "user.name", "Noev Test"]);
    run_git(&["add", "."]);
    run_git(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"]);
    run_git(&["tag", "v1.3.0"]);

    // 2. App using `git` dependency + compatible semver `version = "1.2"` + multiple parallel modules.
    let app_dir = tmp.join("app");
    fs::create_dir_all(app_dir.join("src")).unwrap();
    let cache_dir = tmp.join("cache");
    fs::write(
        app_dir.join("noev.toml"),
        format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nqtools = {{ git = \"{}\", tag = \"v1.3.0\", version = \"1.2\" }}\n",
            lib_dir.display()
        ),
    )
    .unwrap();
    fs::write(app_dir.join("src/m1.nv"), "pub fn a() -> Int { 10 }\n").unwrap();
    fs::write(app_dir.join("src/m2.nv"), "pub fn b() -> Int { 20 }\n").unwrap();
    fs::write(app_dir.join("src/m3.nv"), "pub fn c() -> Int { 30 }\n").unwrap();
    fs::write(
        app_dir.join("src/main.nv"),
        "use qtools::magic\nuse pkg::m1::a\nuse pkg::m2::b\nuse pkg::m3::c\nfn main() {\n    print(magic() + a() + b() + c())\n}\n",
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_noev"))
        .env("NOEV_CACHE_DIR", &cache_dir)
        .args(["run"])
        .arg(&app_dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "137");

    // Verify `noev.lock` was generated with the resolved commit SHA.
    let lock_text = fs::read_to_string(app_dir.join("noev.lock")).expect("noev.lock created");
    assert!(lock_text.contains("name = \"qtools\""), "{lock_text}");
    assert!(lock_text.contains("version = \"1.3.0\""), "{lock_text}");
    assert!(lock_text.contains("rev = \""), "{lock_text}");

    // 3. Incompatible semver requirement `version = "2.0"` fails cleanly.
    let bad_dir = tmp.join("bad_ver");
    fs::create_dir_all(bad_dir.join("src")).unwrap();
    fs::write(
        bad_dir.join("noev.toml"),
        format!(
            "[package]\nname = \"bad_ver\"\nversion = \"0.1.0\"\n\n[dependencies]\nqtools = {{ path = \"{}\", version = \"2.0\" }}\n",
            lib_dir.display()
        ),
    )
    .unwrap();
    fs::write(bad_dir.join("src/main.nv"), "fn main() {}\n").unwrap();
    let bad_out = Command::new(env!("CARGO_BIN_EXE_noev"))
        .args(["check"])
        .arg(&bad_dir)
        .output()
        .unwrap();
    assert!(!bad_out.status.success());
    let stderr = String::from_utf8_lossy(&bad_out.stderr);
    assert!(stderr.contains("does not satisfy `2.0`"), "{stderr}");

    // 4. Changing `tag` in noev.toml invalidates stale `noev.lock` pin.
    fs::write(
        lib_dir.join("noev.toml"),
        "[package]\nname = \"qtools\"\nversion = \"1.4.0\"\n",
    )
    .unwrap();
    fs::write(
        lib_dir.join("src/lib.nv"),
        "pub fn magic() -> Int { 100 }\n",
    )
    .unwrap();
    run_git(&["add", "."]);
    run_git(&["-c", "commit.gpgsign=false", "commit", "-q", "-m", "v1.4.0"]);
    run_git(&["tag", "v1.4.0"]);

    fs::write(
        app_dir.join("noev.toml"),
        format!(
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\n\n[dependencies]\nqtools = {{ git = \"{}\", tag = \"v1.4.0\", version = \"1.2\" }}\n",
            lib_dir.display()
        ),
    )
    .unwrap();
    let out2 = Command::new(env!("CARGO_BIN_EXE_noev"))
        .env("NOEV_CACHE_DIR", &cache_dir)
        .args(["run"])
        .arg(&app_dir)
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out2.stdout).trim(), "160");

    // 5. Git URL / ref flag injection is rejected cleanly.
    let inj_dir = tmp.join("inj_git");
    fs::create_dir_all(inj_dir.join("src")).unwrap();
    fs::write(
        inj_dir.join("noev.toml"),
        "[package]\nname = \"inj_git\"\nversion = \"0.1.0\"\n\n[dependencies]\nevil = { git = \"--upload-pack=touch /tmp/pwned\" }\n",
    )
    .unwrap();
    fs::write(inj_dir.join("src/main.nv"), "fn main() {}\n").unwrap();
    let inj_out = Command::new(env!("CARGO_BIN_EXE_noev"))
        .env("NOEV_CACHE_DIR", &cache_dir)
        .args(["check"])
        .arg(&inj_dir)
        .output()
        .unwrap();
    assert!(!inj_out.status.success());
    let inj_err = String::from_utf8_lossy(&inj_out.stderr);
    assert!(inj_err.contains("invalid git URL"), "{inj_err}");

    let _ = fs::remove_dir_all(&tmp);
}
