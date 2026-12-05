//! End to end: real cargo projects built several times with different flags, as in
//! issue #1. After each tracked build, only one copy of the unit may remain.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn project(name: &str, kind: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("e2e-{name}"));
    let _ = fs::remove_dir_all(&dir);
    let ok = Command::new("cargo")
        .args(["init", "--quiet", kind, "--name", name])
        .arg(&dir)
        .status()
        .expect("cargo init")
        .success();
    assert!(ok, "cargo init failed");
    dir
}

/// Unit hashes of `pkg` in target/debug, whatever the cargo layout.
fn units(dir: &Path, pkg: &str) -> Vec<String> {
    let p = dir.join("target/debug");
    let mut out: Vec<String> = fs::read_dir(p.join("build").join(pkg))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    out.extend(
        fs::read_dir(p.join(".fingerprint"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.strip_prefix(pkg).is_some_and(|rest| rest.len() == 17 && rest.starts_with('-'))),
    );
    out
}

fn crush_build(dir: &Path, cfg: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_cargo-crush"))
        .args(["--verbose", "build"])
        .current_dir(dir)
        .env("RUSTFLAGS", format!("--cfg {cfg}"))
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("run cargo-crush");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "build failed:\n{stderr}");
    stderr
}

fn superseded_units_are_crushed(name: &str, kind: &str) {
    let dir = project(name, kind);
    crush_build(&dir, "first");
    assert_eq!(units(&dir, name).len(), 1);
    for cfg in ["second", "third"] {
        let log = crush_build(&dir, cfg);
        let left = units(&dir, name);
        assert_eq!(left.len(), 1, "after --cfg {cfg}, units left: {left:?}\n{log}");
    }
}

#[test]
fn bin_only_project() {
    superseded_units_are_crushed("demobin", "--bin");
}

#[test]
fn lib_project() {
    superseded_units_are_crushed("demolib", "--lib");
}

#[test]
fn verbose_says_when_nothing_was_done() {
    let dir = project("demoquiet", "--lib");
    crush_build(&dir, "same");
    let log = crush_build(&dir, "same");
    assert!(log.contains("Crushed") && log.contains("nothing"), "{log}");
}

/// A workspace where `cargo build` and `cargo test` need two variants of the same
/// library: the dev-dependency enables a feature of `shared` that the normal
/// dependency does not (like tokio features pulled by test-only crates).
fn two_variant_workspace(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("e2e-{name}"));
    let _ = fs::remove_dir_all(&dir);
    let files = [
        ("Cargo.toml", "[workspace]\nresolver = \"2\"\nmembers = [\"app\", \"shared\"]\n"),
        (
            "shared/Cargo.toml",
            "[package]\nname = \"shared\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[features]\nextra = []\n",
        ),
        (
            "shared/src/lib.rs",
            "pub fn base() -> u32 { 1 }\n#[cfg(feature = \"extra\")]\npub fn extra() -> u32 { 2 }\n",
        ),
        (
            "app/Cargo.toml",
            "[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n[dependencies]\nshared = { path = \"../shared\" }\n\n[dev-dependencies]\nshared = { path = \"../shared\", features = [\"extra\"] }\n",
        ),
        ("app/src/main.rs", "fn main() { println!(\"{}\", shared::base()); }\n#[test]\nfn t() { assert_eq!(shared::extra(), 2); }\n"),
    ];
    for (path, content) in files {
        let p = dir.join(path);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }
    dir
}

fn crush(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_cargo-crush"))
        .args(args)
        .current_dir(dir)
        .env_remove("RUSTFLAGS")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .expect("run cargo-crush");
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{args:?} failed:\n{stderr}");
    stderr
}

/// Alternating build and test must not delete each other's variants: after one
/// round, nothing is compiled again.
#[test]
fn build_and_test_variants_coexist() {
    let dir = two_variant_workspace("pingpong");
    crush(&dir, &["build"]);
    crush(&dir, &["test", "--no-run"]);
    // build: lib; test: lib with `extra`, plus shared's own unit-test executable.
    let baseline = units(&dir, "shared").len();
    assert!(baseline >= 2, "two variants of `shared` expected, got {baseline}");
    for args in [&["build", "-v"][..], &["test", "--no-run", "-v"], &["build", "-v"]] {
        let log = crush(&dir, args);
        assert!(!log.contains("Compiling shared"), "{args:?} recompiled `shared`:\n{log}");
        assert_eq!(units(&dir, "shared").len(), baseline, "after {args:?}:\n{log}");
    }
}

/// A command's previous variant is still crushed once it moves on (here: a flag
/// change), even while another command keeps its own variant.
#[test]
fn superseded_variant_of_one_command_is_crushed() {
    let dir = two_variant_workspace("supersede");
    crush(&dir, &["test", "--no-run"]);
    crush(&dir, &["build"]);
    let baseline = units(&dir, "shared").len();
    // Same command, new flags: its old `shared` unit is superseded.
    let out = Command::new(env!("CARGO_BIN_EXE_cargo-crush"))
        .args(["build"])
        .current_dir(&dir)
        .env("RUSTFLAGS", "--cfg changed")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    assert!(out.status.success());
    // The test variant is still in use by `test`: kept, not recompiled. The old
    // build variant is used by no command anymore: crushed.
    let log = crush(&dir, &["test", "--no-run", "-v"]);
    assert!(!log.contains("Compiling shared"), "test variant was deleted:\n{log}");
    let left = units(&dir, "shared");
    assert_eq!(left.len(), baseline, "the old build variant should be gone, got {left:?}\n{log}");
}
