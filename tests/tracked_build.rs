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

#[test]
fn gc_skips_a_profile_while_cargo_is_building() {
    use std::time::{Duration, Instant};

    let dir = project("busy", "--bin");
    fs::write(
        dir.join("build.rs"),
        r#"fn main() {
            std::fs::write("ready", b"").unwrap();
            for _ in 0..300 {
                if std::path::Path::new("release").exists() { return; }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            panic!("test did not release build script");
        }"#,
    ).unwrap();
    let mut cargo = Command::new("cargo")
        .args(["build", "--quiet"])
        .current_dir(&dir)
        .env_remove("CARGO_TARGET_DIR")
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !dir.join("ready").exists() {
        assert!(cargo.try_wait().unwrap().is_none(), "build exited early");
        assert!(start.elapsed() < Duration::from_secs(60), "build did not start");
        std::thread::sleep(Duration::from_millis(50));
    }
    let stderr = crush(&dir, &["--verbose", "gc"]);
    fs::write(dir.join("release"), b"").unwrap();
    assert!(cargo.wait().unwrap().success());
    assert!(stderr.contains("in use by another cargo"), "{stderr}");
    assert!(!dir.join("target/debug/.crush-state.json").exists());
}

#[cfg(windows)]
#[test]
fn gc_does_not_follow_junctions() {
    let dir = project("junctions", "--bin");
    let profile = dir.join("target/debug");
    let external = dir.join("external");
    fs::create_dir_all(&profile).unwrap();
    fs::create_dir(&external).unwrap();
    fs::write(profile.join(".cargo-lock"), b"").unwrap();
    let sentinel = external.join("demo-1234");
    fs::write(&sentinel, b"keep").unwrap();
    let status = Command::new("cmd.exe")
        .current_dir(&dir)
        .args(["/d", "/c", "mklink", "/J", r"target\debug\incremental", "external"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    crush(&dir, &["--keep-incremental", "0", "gc"]);
    assert!(profile.join(".crush-state.json").exists());
    assert_eq!(fs::read(sentinel).unwrap(), b"keep");
    fs::remove_dir(profile.join("incremental")).unwrap();
}

#[test]
fn gc_preserves_corrupt_state_and_skips_deletion() {
    let dir = project("badstate", "--bin");
    let profile = dir.join("target/debug");
    let cache = profile.join("incremental/demo-1234");
    fs::create_dir_all(&cache).unwrap();
    fs::write(profile.join(".cargo-lock"), b"").unwrap();
    let state = profile.join(".crush-state.json");
    fs::write(&state, b"{").unwrap();
    let stderr = crush(&dir, &["--keep-incremental", "0", "gc"]);
    assert!(stderr.contains("cannot read state"), "{stderr}");
    assert!(cache.exists());
    assert_eq!(fs::read(state).unwrap(), b"{");
}

#[cfg(target_env = "msvc")]
#[test]
fn msvc_library_in_custom_target_dir() {
    let dir = project("winlib", "--lib");
    let manifest = dir.join("Cargo.toml");
    let mut contents = fs::read_to_string(&manifest).unwrap();
    contents.push_str("\n[lib]\ncrate-type = [\"cdylib\", \"staticlib\"]\n");
    fs::write(manifest, contents).unwrap();
    fs::write(dir.join("src/lib.rs"), r#"#[unsafe(no_mangle)] pub extern "C" fn exported() {}"#).unwrap();

    let custom = dir.join("sortie été");
    let target = custom.join("target");
    for cfg in ["first", "second"] {
        let out = Command::new(env!("CARGO_BIN_EXE_cargo-crush"))
            .args(["--verbose", "build"])
            .current_dir(&dir)
            .env("CARGO_TARGET_DIR", &target)
            .env("RUSTFLAGS", format!("--cfg {cfg} -Cdebuginfo=2"))
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{log}");
        assert_eq!(units(&custom, "winlib").len(), 1, "{log}");
        for ext in ["dll", "lib", "dll.lib", "dll.exp", "pdb"] {
            assert!(target.join(format!("debug/winlib.{ext}")).is_file(), "{ext}: {log}");
        }
    }
}

#[test]
fn analyze_reads_relative_cargo_home() {
    let dir = project("homeconfig", "--lib");
    let home = "cargo été";
    fs::create_dir(dir.join(home)).unwrap();
    fs::write(
        dir.join(home).join("config.toml"),
        "[build]\nrustflags = [\"-Ctarget-cpu=native\"]\n",
    ).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_cargo-crush"))
        .arg("analyze")
        .current_dir(&dir)
        .env("CARGO_HOME", home)
        .env("CARGO_NET_OFFLINE", "true")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    let log = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "{log}");
    assert!(log.contains("rustflags use target-cpu=native") && log.contains(home), "{log}");
}

/// Exercise both Cargo layouts independently of the installed toolchain.
#[test]
fn gc_preview_and_cleanup_agree_on_debug_files_and_caches() {
    let dir = project("gcpreview", "--bin");
    for (profile, classic) in [("debug", true), ("release", false)] {
        let p = dir.join("target").join(profile);
        let old = "1111111111111111";
        let live = "2222222222222222";
        let files = |hash: &str| {
            let (fingerprint, base) = if classic {
                (
                    p.join(format!(".fingerprint/demo-{hash}")),
                    p.join(format!("deps/demo-{hash}")),
                )
            } else {
                let unit = p.join(format!("build/demo/{hash}"));
                (unit.join("fingerprint"), unit.join("out/demo"))
            };
            [
                fingerprint.join("bin-demo"),
                base.with_extension("exe"),
                base.with_extension("pdb"),
                base.with_extension("d"),
            ]
        };
        for file in files(old).into_iter().chain(files(live)) {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, b"artifact").unwrap();
        }
        let cache = p.join("incremental/demo-123");
        fs::create_dir_all(&cache).unwrap();
        fs::write(p.join(".cargo-lock"), b"").unwrap();
        let state = p.join(".crush-state.json");
        let before = serde_json::json!({ (old): 1, (live): u64::MAX }).to_string();
        fs::write(&state, &before).unwrap();

        let preview = crush(&dir, &["--dry-run", "--keep-incremental", "0", "gc"]);
        assert!(
            preview.contains("1 stale unit(s), 1 incremental cache(s), would free"),
            "{preview}"
        );
        assert_eq!(fs::read_to_string(&state).unwrap(), before);
        assert!(cache.exists());
        for path in files(old).into_iter().chain(files(live)) {
            assert_eq!(fs::read(path).unwrap(), b"artifact");
        }

        let log = crush(&dir, &["--keep-incremental", "0", "gc"]);
        assert!(log.contains("1 stale unit(s), 1 incremental cache(s), freed"), "{log}");
        assert!(!cache.exists());
        assert!(files(old).iter().all(|file| !file.exists()));
        assert!(files(live).iter().all(|file| file.is_file()));
        let after: serde_json::Value = serde_json::from_slice(&fs::read(state).unwrap()).unwrap();
        assert!(after["units"].get(old).is_none());
        assert!(after["units"].get(live).is_some());
    }
}

#[cfg(windows)]
#[test]
fn locked_cache_is_reported_only_after_successful_removal() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = project("busycache", "--bin");
    let profile = dir.join("target/debug");
    let cache = profile.join("incremental/demo-123");
    fs::create_dir_all(&cache).unwrap();
    fs::write(profile.join(".cargo-lock"), b"").unwrap();
    let file = cache.join("work-products.bin");
    fs::write(&file, [42u8; 8192]).unwrap();
    let lock = fs::OpenOptions::new().read(true).share_mode(1).open(&file).unwrap();
    let args = ["--verbose", "--keep-incremental", "0", "gc"];
    let blocked = crush(&dir, &args);
    assert!(
        blocked.contains("cannot remove") && !blocked.contains("freed"),
        "{blocked}"
    );
    assert!(file.exists());
    drop(lock);
    let retry = crush(&dir, &args);
    assert!(retry.contains("1 incremental cache(s), freed"), "{retry}");
    assert!(!cache.exists());
}

#[test]
fn failed_build_preserves_previous_dependency_and_state() {
    let dir = two_variant_workspace("failedbuild");
    crush_build(&dir, "first");
    let previous = units(&dir, "shared");
    assert_eq!(previous.len(), 1);
    let state = dir.join("target/debug/.crush-state.json");
    let before = fs::read(&state).unwrap();

    // Cargo emits the new dependency artifact before the application fails.
    fs::write(dir.join("app/src/main.rs"), r#"compile_error!("intentional failure");"#).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_cargo-crush"))
        .args(["--verbose", "build"])
        .current_dir(&dir)
        .env("RUSTFLAGS", "--cfg second")
        .env_remove("CARGO_TARGET_DIR")
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && log.contains("intentional failure"), "{log}");
    let remaining = units(&dir, "shared");
    assert!(remaining.len() > 1 && remaining.contains(&previous[0]), "{remaining:?}");
    assert_eq!(fs::read(state).unwrap(), before);
}
