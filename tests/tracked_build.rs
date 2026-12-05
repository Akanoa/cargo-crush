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
