//! cargo-crush: run a cargo command, then delete the build artifacts it made obsolete.
//!
//! Cargo names every compiled unit with a hash of its inputs (version, features,
//! rustc version, flags...). When any input changes, a new hash directory appears
//! and the old one is never deleted. After a successful build, cargo-crush knows
//! (from cargo's JSON messages) exactly which hashes the build used, and deletes
//! the other hashes of the *same unit* (same package, same targets, same
//! check/build mode) — old dependency versions, old toolchains, old test binaries.
//! It also trims incremental caches and anything unused for a long time.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod analyze;
mod platform;

const HELP: &str = "\
cargo-crush: run a cargo command, then delete the build artifacts it made obsolete

USAGE:
    cargo crush [CRUSH OPTIONS] <cargo subcommand> [ARGS...]
    cargo crush [CRUSH OPTIONS] gc          clean the current project without building
    cargo crush analyze [--manifest-path <PATH>]
                                            diagnose what makes this project slow or big to build

EXAMPLES:
    cargo crush build --release
    cargo crush test -p foo -- --nocapture
    cargo crush gc --dry-run
    cargo crush analyze

CRUSH OPTIONS (must come before the cargo subcommand):
    --dry-run               show what would be deleted, delete nothing
    --keep <N>              older versions of each unit to keep besides the live one [default: 0]
    --keep-incremental <N>  incremental caches to keep per crate name [default: 3]
    --max-age <DAYS>        delete any unit unused for this many days [default: 14]
    --verbose               list every deleted path
    --quiet                 print nothing

The same settings can come from the environment: CARGO_CRUSH_DRY_RUN=1,
CARGO_CRUSH_KEEP, CARGO_CRUSH_KEEP_INCREMENTAL, CARGO_CRUSH_MAX_AGE,
CARGO_CRUSH_VERBOSE=1, CARGO_CRUSH_QUIET=1. CARGO_CRUSH_DISABLE=1 runs cargo unchanged.

Commands that build (build, check, clippy, doc, rustc, rustdoc, fix, test, bench, run)
are tracked. test/bench/run are split in two: a tracked build (--no-run / build),
the cleanup, then the real command with your terminal untouched. Anything else
(fmt, update, add...) is passed straight to cargo.
";

#[derive(Clone)]
struct Opts {
    dry_run: bool,
    keep: usize,
    keep_incremental: usize,
    max_age: Duration,
    verbose: bool,
    quiet: bool,
    /// Compute what would be deleted without printing anything (used by analyze).
    silent: bool,
}

fn env_flag(name: &str) -> bool {
    env::var(name).map(|v| !v.is_empty() && v != "0").unwrap_or(false)
}

fn env_num(name: &str, default: u64) -> u64 {
    env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn main() -> ExitCode {
    let mut args: Vec<String> = env::args().skip(1).collect();
    // `cargo crush ...` invokes us as `cargo-crush crush ...`.
    if args.first().map(String::as_str) == Some("crush") {
        args.remove(0);
    }
    let cargo = env::var("CARGO").unwrap_or_else(|_| "cargo".into());

    if env_flag("CARGO_CRUSH_DISABLE") {
        return passthrough(&cargo, &args);
    }

    let mut opts = Opts {
        dry_run: env_flag("CARGO_CRUSH_DRY_RUN"),
        keep: env_num("CARGO_CRUSH_KEEP", 0) as usize,
        keep_incremental: env_num("CARGO_CRUSH_KEEP_INCREMENTAL", 3) as usize,
        max_age: Duration::from_secs(env_num("CARGO_CRUSH_MAX_AGE", 14) * 86400),
        verbose: env_flag("CARGO_CRUSH_VERBOSE"),
        quiet: env_flag("CARGO_CRUSH_QUIET"),
        silent: false,
    };

    // Our own options come first, before the cargo subcommand.
    while let Some(a) = args.first().cloned() {
        let (name, inline) = match a.split_once('=') {
            Some((n, v)) => (n.to_string(), Some(v.to_string())),
            None => (a.clone(), None),
        };
        let takes_value = matches!(name.as_str(), "--keep" | "--keep-incremental" | "--max-age");
        let is_flag = matches!(name.as_str(), "--dry-run" | "--verbose" | "--quiet");
        if !takes_value && !is_flag {
            break;
        }
        args.remove(0);
        let value = if takes_value {
            match inline.or_else(|| (!args.is_empty()).then(|| args.remove(0))) {
                Some(v) => match v.parse::<u64>() {
                    Ok(n) => Some(n),
                    Err(_) => return die(&format!("{name} expects a number, got `{v}`")),
                },
                None => return die(&format!("{name} expects a value")),
            }
        } else {
            None
        };
        match name.as_str() {
            "--dry-run" => opts.dry_run = true,
            "--verbose" => opts.verbose = true,
            "--quiet" => opts.quiet = true,
            "--keep" => opts.keep = value.unwrap() as usize,
            "--keep-incremental" => opts.keep_incremental = value.unwrap() as usize,
            "--max-age" => opts.max_age = Duration::from_secs(value.unwrap() * 86400),
            _ => unreachable!(),
        }
    }

    match args.first().map(String::as_str) {
        None | Some("-h" | "--help" | "help") => {
            print!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Some("gc") => return gc(&cargo, &args[1..], &opts),
        Some("analyze") => return analyze::run(&cargo, &args[1..], &opts),
        _ => {}
    }

    run(&cargo, args, &opts)
}

fn die(msg: &str) -> ExitCode {
    eprintln!("cargo-crush: error: {msg}");
    ExitCode::from(2)
}

fn exit_code(status: std::process::ExitStatus) -> ExitCode {
    match status.code() {
        Some(0) => ExitCode::SUCCESS,
        Some(c) => ExitCode::from(c.clamp(1, 255) as u8),
        None => ExitCode::from(101),
    }
}

fn passthrough(cargo: &str, args: &[String]) -> ExitCode {
    match Command::new(cargo).args(args).status() {
        Ok(s) => exit_code(s),
        Err(e) => die(&format!("cannot run {cargo}: {e}")),
    }
}

// ---------------------------------------------------------------------------
// Running cargo
// ---------------------------------------------------------------------------

/// Index of the cargo subcommand in `args`, skipping `+toolchain` and global options.
fn subcommand_index(args: &[String]) -> Option<usize> {
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a.starts_with('+') {
            i += 1;
        } else if matches!(a.as_str(), "-C" | "--config" | "-Z" | "--color" | "--explain") {
            i += 2;
        } else if a.starts_with('-') {
            i += 1;
        } else {
            return Some(i);
        }
    }
    None
}

enum Plan {
    /// Build is tracked in one go.
    Single,
    /// Tracked build with these args, then the original command untouched.
    BuildThenRun(Vec<String>),
}

fn run(cargo: &str, args: Vec<String>, opts: &Opts) -> ExitCode {
    let Some(si) = subcommand_index(&args) else {
        return passthrough(cargo, &args);
    };
    let sub = args[si].as_str();
    let dashdash = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let before = &args[..dashdash];

    let user_format = before
        .iter()
        .enumerate()
        .find_map(|(i, a)| {
            if let Some(v) = a.strip_prefix("--message-format=") {
                Some(v.to_string())
            } else if a == "--message-format" {
                Some(before.get(i + 1).cloned().unwrap_or_default())
            } else {
                None
            }
        });
    if let Some(f) = &user_format
        && !f.contains("json") {
            // Human/short output: nothing to learn from, don't guess.
            return passthrough(cargo, &args);
        }

    let plan = match sub {
        "build" | "b" | "check" | "c" | "clippy" | "doc" | "d" | "rustc" | "rustdoc" | "fix" => {
            Plan::Single
        }
        "test" | "t" | "bench" => {
            if before.iter().any(|a| a == "--no-run") || user_format.is_some() {
                Plan::Single
            } else {
                let mut b = before.to_vec();
                b.insert(si + 1, "--no-run".into());
                Plan::BuildThenRun(b)
            }
        }
        "run" | "r" => {
            if user_format.is_some() {
                Plan::Single
            } else {
                let mut b = before.to_vec();
                b[si] = "build".into();
                Plan::BuildThenRun(b)
            }
        }
        _ => return passthrough(cargo, &args),
    };

    let build_args = match &plan {
        Plan::Single => args.clone(),
        Plan::BuildThenRun(b) => b.clone(),
    };
    let start = SystemTime::now();
    let (status, live) = match tracked_build(cargo, &build_args, si, user_format.is_some()) {
        Ok(r) => r,
        Err(e) => return die(&format!("cannot run {cargo}: {e}")),
    };

    if status.success() && live.ok {
        crush_after_build(&live, &command_signature(&build_args), start, opts);
    }

    match plan {
        Plan::BuildThenRun(_) if status.success() => passthrough(cargo, &args),
        _ => exit_code(status),
    }
}

/// What a build told us about the units it used.
#[derive(Default)]
struct Live {
    /// profile dir (e.g. target/debug) -> unit hashes used by this build
    hashes: BTreeMap<PathBuf, HashSet<String>>,
    /// uplifted artifacts without a hash in their path: (file, package)
    uplifted: Vec<(PathBuf, String)>,
    ok: bool,
}

fn tracked_build(
    cargo: &str,
    args: &[String],
    si: usize,
    user_json: bool,
) -> io::Result<(std::process::ExitStatus, Live)> {
    let mut args = args.to_vec();
    if !user_json {
        args.insert(si + 1, "--message-format=json-render-diagnostics".into());
    }
    let mut child = Command::new(cargo)
        .args(&args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()?;

    let mut live = Live { ok: true, ..Default::default() };
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let stdout = io::stdout();
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line)? == 0 {
            break;
        }
        let consumed = line.starts_with(b"{\"reason\":") && handle_message(&line, &mut live);
        if !consumed || user_json {
            let mut out = stdout.lock();
            let _ = out.write_all(&line);
            let _ = out.flush();
        }
    }
    let status = child.wait()?;
    Ok((status, live))
}

/// Returns true if the line was a cargo message (and so must not be shown in human mode).
fn handle_message(line: &[u8], live: &mut Live) -> bool {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) else {
        return false;
    };
    let reason = v["reason"].as_str().unwrap_or("");
    let pkg = package_name(v["package_id"].as_str().unwrap_or(""));
    match reason {
        "compiler-artifact" => {
            let mut paths: Vec<&str> = v["filenames"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            if let Some(e) = v["executable"].as_str()
                && !paths.contains(&e)
            {
                paths.push(e);
            }
            // One message is one unit. If any of its paths carries the unit hash, the
            // hash-less ones (target/debug/libfoo.rlib) are uplifted copies of it.
            let located: Vec<(PathBuf, String)> = paths.iter().filter_map(|p| locate(Path::new(p))).collect();
            if located.is_empty() {
                for p in paths {
                    live.uplifted.push((PathBuf::from(p), pkg.clone()));
                }
            } else {
                for (p, h) in located {
                    live.hashes.entry(p).or_default().insert(h);
                }
            }
            true
        }
        "build-script-executed" => {
            if let Some(o) = v["out_dir"].as_str() {
                record_path(Path::new(o), &pkg, live);
            }
            true
        }
        "build-finished" => {
            if v["success"].as_bool() == Some(false) {
                live.ok = false;
            }
            true
        }
        "compiler-message" | "timing-info" => true,
        _ => false,
    }
}

/// `registry+https://...#serde@1.0.1`, `path+file:///x/demo#0.1.0`, or the old
/// `serde 1.0.1 (registry+...)`.
fn package_name(id: &str) -> String {
    if let Some((url, frag)) = id.rsplit_once('#') {
        if let Some((name, _)) = frag.split_once('@') {
            return name.to_string();
        }
        return url.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string();
    }
    id.split_whitespace().next().unwrap_or("").to_string()
}

fn is_hash(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// `libfoo-0123456789abcdef.rlib` / `foo-0123456789abcdef` -> hash.
fn hash_in_name(name: &str) -> Option<String> {
    name.match_indices('-').find_map(|(i, _)| {
        let suffix = &name[i + 1..];
        let hash = suffix.get(..16)?;
        (is_hash(hash) && (suffix.len() == 16 || suffix.as_bytes()[16] == b'.')).then(|| hash.to_owned())
    })
}

/// Find (profile dir, unit hash) for a path inside a build dir, any cargo layout.
fn locate(path: &Path) -> Option<(PathBuf, String)> {
    let comps: Vec<&str> = path.iter().map(|c| c.to_str().unwrap_or("")).collect();
    let prefix = |n: usize| -> PathBuf { path.iter().take(n).collect() };
    for j in (0..comps.len()).rev() {
        match comps[j] {
            // new layout: <P>/build/<pkg>/<hash>/...   old: <P>/build/<pkg>-<hash>/...
            "build" => {
                if j + 2 < comps.len() && is_hash(comps[j + 2]) {
                    return Some((prefix(j), comps[j + 2].to_string()));
                }
                if j + 1 < comps.len()
                    && let Some(h) = hash_in_name(comps[j + 1]) {
                        return Some((prefix(j), h));
                    }
            }
            // old layout: <P>/deps/libfoo-<hash>.rlib, <P>/examples/foo-<hash>
            "deps" | "examples" | ".fingerprint" if j + 1 < comps.len() => {
                if let Some(h) = hash_in_name(comps[j + 1]) {
                    return Some((prefix(j), h));
                }
            }
            _ => {}
        }
    }
    None
}

fn record_path(path: &Path, pkg: &str, live: &mut Live) {
    match locate(path) {
        Some((p, h)) => {
            live.hashes.entry(p).or_default().insert(h);
        }
        None => live.uplifted.push((path.to_path_buf(), pkg.to_string())),
    }
}

// ---------------------------------------------------------------------------
// Scanning a profile dir
// ---------------------------------------------------------------------------

struct Unit {
    pkg: String,
    /// Fingerprint names, e.g. `lib-serde`, `test-integration-test-foo`.
    kinds: BTreeSet<String>,
    /// "full" (rlib/executable), "meta" (check: rmeta only), "run" (build script run)
    class: &'static str,
    /// Everything that belongs to this unit.
    paths: Vec<PathBuf>,
    /// Files whose inode may be shared with an uplifted artifact.
    artifacts: Vec<PathBuf>,
    mtime: SystemTime,
}

impl Unit {
    fn identity(&self) -> Option<String> {
        if self.kinds.is_empty() || self.pkg.is_empty() {
            return None;
        }
        let kinds: Vec<&str> = self.kinds.iter().map(String::as_str).collect();
        Some(format!("{} {} {}", self.pkg, kinds.join(","), self.class))
    }
}

fn plain_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && !platform::is_link(&m))
}

fn read_dir(p: &Path) -> Vec<fs::DirEntry> {
    if !plain_dir(p) {
        return vec![];
    }
    fs::read_dir(p).map(|r| r.flatten().collect()).unwrap_or_default()
}

fn name_of(e: &fs::DirEntry) -> String {
    e.file_name().to_string_lossy().into_owned()
}

fn mtime(p: &Path) -> SystemTime {
    fs::symlink_metadata(p).and_then(|m| m.modified()).unwrap_or(UNIX_EPOCH)
}

fn fingerprint_kinds(dir: &Path) -> BTreeSet<String> {
    read_dir(dir)
        .iter()
        .map(name_of)
        .filter(|n| {
            !n.starts_with("dep-")
                && !n.starts_with("output-")
                && !n.ends_with(".json")
                && !n.ends_with(".timestamp")
        })
        .collect()
}

fn classify(kinds: &BTreeSet<String>, artifacts: &[PathBuf]) -> &'static str {
    if kinds.iter().any(|k| k.starts_with("run-build-script")) {
        return "run";
    }
    let full = artifacts.iter().any(|p| {
        let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
        match ext {
            "rlib" | "so" | "dylib" | "a" | "wasm" | "exe" | "dll" => true,
            // MSVC static libraries are full outputs. A DLL import library is a sidecar.
            _ if ext.eq_ignore_ascii_case("lib") => !p.file_stem()
                .and_then(|stem| Path::new(stem).extension())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("dll")),
            _ if ext.eq_ignore_ascii_case("dll") => true,
            _ => platform::is_executable(p),
        }
    });
    if full { "full" } else { "meta" }
}

fn scan_profile(p: &Path) -> BTreeMap<String, Unit> {
    let mut units: BTreeMap<String, Unit> = BTreeMap::new();
    let new_unit = |pkg: String| Unit {
        pkg,
        kinds: BTreeSet::new(),
        class: "meta",
        paths: vec![],
        artifacts: vec![],
        mtime: UNIX_EPOCH,
    };

    // New layout: build/<pkg>/<hash>/{fingerprint,out}. Old: build/<pkg>-<hash>/ (build scripts).
    for e in read_dir(&p.join("build")) {
        let name = name_of(&e);
        let path = e.path();
        if let Some(h) = hash_in_name(&name) {
            let pkg = name[..name.len() - 17].to_string();
            let u = units.entry(h).or_insert_with(|| new_unit(pkg));
            u.paths.push(path);
            continue;
        }
        for sub in read_dir(&path) {
            let h = name_of(&sub);
            if !is_hash(&h) {
                continue;
            }
            let dir = sub.path();
            if !plain_dir(&dir) {
                continue;
            }
            let u = units.entry(h).or_insert_with(|| new_unit(name.clone()));
            u.kinds = fingerprint_kinds(&dir.join("fingerprint"));
            u.mtime = mtime(&dir.join("fingerprint"));
            u.artifacts = read_dir(&dir.join("out")).iter().map(|e| e.path()).collect();
            u.paths.push(dir);
        }
    }

    // Old layout: .fingerprint/<pkg>-<hash>/ plus deps/ and examples/ files.
    for e in read_dir(&p.join(".fingerprint")) {
        let name = name_of(&e);
        if let Some(h) = hash_in_name(&name) {
            let pkg = name[..name.len() - 17].to_string();
            let u = units.entry(h).or_insert_with(|| new_unit(pkg.clone()));
            if u.pkg.is_empty() {
                u.pkg = pkg;
            }
            u.kinds = fingerprint_kinds(&e.path());
            u.mtime = mtime(&e.path());
            u.paths.push(e.path());
        }
    }
    for dir in ["deps", "examples"] {
        for e in read_dir(&p.join(dir)) {
            if let Some(h) = hash_in_name(&name_of(&e)) {
                let u = units.entry(h).or_insert_with(|| new_unit(String::new()));
                u.paths.push(e.path());
                u.artifacts.push(e.path());
            }
        }
    }

    for u in units.values_mut() {
        u.class = classify(&u.kinds, &u.artifacts);
        if u.mtime == UNIX_EPOCH {
            u.mtime = u.paths.iter().map(|p| mtime(p)).max().unwrap_or(UNIX_EPOCH);
        }
    }
    units
}

// ---------------------------------------------------------------------------
// State, per profile dir: when each unit was last used through cargo-crush, and
// which units each kind of command used the last time it ran.
// ---------------------------------------------------------------------------

const STATE_FILE: &str = ".crush-state.json";

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

#[derive(Default)]
struct State {
    /// unit hash -> last time a tracked build used it. A unit missing here was
    /// never seen by cargo-crush (plain cargo, rust-analyzer, before install).
    units: HashMap<String, u64>,
    /// command signature (see `command_signature`) -> its last use.
    commands: BTreeMap<String, CommandUse>,
}

struct CommandUse {
    last: u64,
    hashes: BTreeSet<String>,
}

fn load_state(p: &Path) -> io::Result<State> {
    let path = p.join(STATE_FILE);
    let bytes = match fs::symlink_metadata(&path) {
        Ok(m) if m.is_file() && !platform::is_link(&m) => fs::read(path)?,
        Ok(_) => return Err(io::Error::other("expected a regular state file")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(State::default()),
        Err(e) => return Err(e),
    };
    let v: serde_json::Value = serde_json::from_slice(&bytes)?;
    if !v.is_object()
        || v.get("units").is_some_and(|units| !units.is_object())
        || v.get("version").is_some_and(|version| version != 2 || !v["units"].is_object() || !v["commands"].is_object())
    {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid state format"));
    }
    let nums = |o: &serde_json::Map<String, serde_json::Value>| -> HashMap<String, u64> {
        o.iter().filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n))).collect()
    };
    Ok(match v.get("units").and_then(|u| u.as_object()) {
        // version 2
        Some(units) => State {
            units: nums(units),
            commands: v["commands"]
                .as_object()
                .map(|o| {
                    o.iter()
                        .map(|(sig, c)| {
                            let hashes = c["hashes"]
                                .as_array()
                                .map(|a| a.iter().filter_map(|h| h.as_str().map(String::from)).collect())
                                .unwrap_or_default();
                            (sig.clone(), CommandUse { last: c["last"].as_u64().unwrap_or(0), hashes })
                        })
                        .collect()
                })
                .unwrap_or_default(),
        },
        // version 1 (0.2.x): a flat {hash: last_used} object
        None => State { units: v.as_object().map(nums).unwrap_or_default(), commands: BTreeMap::new() },
    })
}

fn save_state(p: &Path, state: &State) -> io::Result<()> {
    use serde_json::{Value, json};
    let units: serde_json::Map<String, Value> = state.units.iter().map(|(k, v)| (k.clone(), (*v).into())).collect();
    let commands: serde_json::Map<String, Value> = state
        .commands
        .iter()
        .map(|(sig, c)| (sig.clone(), json!({ "last": c.last, "hashes": c.hashes })))
        .collect();
    let doc = json!({ "version": 2, "units": units, "commands": commands });
    // Exclusive creation avoids truncating an existing file through a link.
    let tmp = p.join(format!(".crush-state.{}.tmp", std::process::id()));
    let mut file = File::create_new(&tmp)?;
    let written = file.write_all(doc.to_string().as_bytes());
    drop(file);
    let result = written.and_then(|()| fs::rename(&tmp, p.join(STATE_FILE)));
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}

/// What makes two invocations "the same command" for the purpose of keeping
/// their artifacts: the subcommand and the options that select what is built and
/// how (-p, --features, --release, --target, ...). Verbosity, test filters, job
/// counts, `--no-run` and the like are left out. Flags from the environment
/// (RUSTFLAGS) and the toolchain are left out on purpose: changing them
/// supersedes the command's previous artifacts instead of adding a variant.
fn command_signature(args: &[String]) -> String {
    const DROP: &[&str] = &[
        "-v", "-vv", "-vvv", "--verbose", "-q", "--quiet", "--no-run", "--timings", "--offline", "--frozen",
        "--locked", "--keep-going", "--future-incompat-report", "--ignore-rust-version", "--no-fail-fast",
    ];
    const DROP_VALUE: &[&str] = &["--color", "-j", "--jobs", "--message-format"];
    const KEEP_VALUE: &[&str] = &[
        "-p", "--package", "-F", "--features", "--exclude", "--bin", "--example", "--test", "--bench", "--target",
        "--profile", "--manifest-path", "--config", "-Z", "--target-dir", "-C",
    ];
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let si = subcommand_index(&args[..end]);
    let sub = match si.map(|i| args[i].as_str()) {
        Some("build" | "b" | "run" | "r") => "build",
        Some("test" | "t") => "test",
        Some("check" | "c") => "check",
        Some("doc" | "d") => "doc",
        Some(other) => other,
        None => "",
    };
    let mut kept: Vec<String> = vec![];
    let mut i = 0;
    while i < end {
        let a = args[i].as_str();
        i += 1;
        if Some(i - 1) == si || a.starts_with('+') {
            continue;
        }
        let name = a.split_once('=').map_or(a, |(n, _)| n);
        let inline = a.contains('=') && a.starts_with("--");
        if DROP.contains(&a) || name == "--timings" {
            continue;
        }
        if DROP_VALUE.contains(&name) {
            if !inline {
                i += 1;
            }
            continue;
        }
        if KEEP_VALUE.contains(&name) {
            if inline {
                kept.push(a.to_string());
            } else {
                kept.push(format!("{a}={}", args.get(i).map(String::as_str).unwrap_or("")));
                i += 1;
            }
            continue;
        }
        if a.starts_with('-') {
            kept.push(a.to_string());
        }
        // Positional arguments (test name filters) do not change what is built.
    }
    kept.sort();
    let mut sig = sub.to_string();
    for k in kept {
        sig.push(' ');
        sig.push_str(&k);
    }
    sig
}

// ---------------------------------------------------------------------------
// Locking: never delete while another cargo (e.g. rust-analyzer) uses the dir
// ---------------------------------------------------------------------------

fn lock_profile(p: &Path) -> Option<Vec<File>> {
    let mut held = vec![];
    for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
        let path = p.join(name);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() && !platform::is_link(&m) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            _ => return None,
        }
        let f = OpenOptions::new().read(true).write(true).open(&path).ok()?;
        let deadline = SystemTime::now() + Duration::from_secs(3);
        loop {
            match f.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) if SystemTime::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100));
                }
                Err(_) => return None,
            }
        }
        held.push(f);
    }
    (!held.is_empty()).then_some(held)
}

// ---------------------------------------------------------------------------
// Deciding and deleting
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Report {
    units: usize,
    caches: usize,
    bytes: u64,
    skipped_busy: Vec<PathBuf>,
    /// For --verbose: what was looked at.
    profiles: usize,
    live_units: usize,
    /// Units kept because another command still uses them.
    kept_for_others: usize,
    other_commands: BTreeSet<String>,
}

fn disk_usage(p: &Path) -> u64 {
    let Ok(m) = fs::symlink_metadata(p) else { return 0 };
    if platform::is_link(&m) {
        return 0;
    }
    let own = platform::reclaimable_bytes(p, &m);
    if m.is_dir() {
        own + read_dir(p).iter().map(|e| disk_usage(&e.path())).sum::<u64>()
    } else {
        own
    }
}

fn remove(p: &Path, opts: &Opts, report: &mut Report) -> bool {
    if !opts.silent && (opts.verbose || opts.dry_run) {
        eprintln!("  {} {}", if opts.dry_run { "would remove" } else { "removing" }, p.display());
    }
    let result = fs::symlink_metadata(p).and_then(|meta| {
        if platform::is_link(&meta) {
            return Err(io::Error::other("skipping link or reparse point"));
        }
        let bytes = disk_usage(p);
        if !opts.dry_run {
            if meta.is_dir() {
                fs::remove_dir_all(p)?;
            } else {
                fs::remove_file(p)?;
            }
        }
        report.bytes += bytes;
        Ok(())
    });
    match result {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::NotFound => true,
        Err(e) => {
            if !opts.silent {
                eprintln!("cargo-crush: cannot remove {}: {e}", p.display());
            }
            false
        }
    }
}

/// `live`: hashes used by the build that just ran, as command `command`. `None`
/// means "no build ran" (gc). Units used by any command that ran within
/// `--max-age` are kept; a unit cargo-crush never saw keeps its newest copy per
/// identity until the age rule takes it.
fn crush_profile(
    p: &Path,
    live: Option<&HashSet<String>>,
    command: Option<&str>,
    unresolved_pkgs: &HashSet<String>,
    build_start: Option<SystemTime>,
    opts: &Opts,
    report: &mut Report,
) {
    let Some(_locks) = lock_profile(p) else {
        report.skipped_busy.push(p.to_path_buf());
        return;
    };
    let units = scan_profile(p);
    let mut state = match load_state(p) {
        Ok(state) => state,
        Err(e) => {
            if !opts.silent {
                eprintln!("cargo-crush: cannot read state in {}, skipping cleanup: {e}", p.display());
            }
            return;
        }
    };
    let now = now_secs();
    let cutoff = now.saturating_sub(opts.max_age.as_secs());
    let empty = HashSet::new();
    let live_set = live.unwrap_or(&empty);
    // Units never seen by a tracked build, before this one.
    let unknown: HashSet<&String> = units.keys().filter(|h| !state.units.contains_key(*h)).collect();
    for h in live_set {
        state.units.insert(h.clone(), now);
    }
    if let Some(sig) = command
        && !live_set.is_empty()
    {
        state.commands.insert(sig.to_string(), CommandUse { last: now, hashes: live_set.iter().cloned().collect() });
    }
    state.commands.retain(|_, c| c.last >= cutoff);
    // Everything some recent command still uses.
    let mut used_by: HashMap<&String, Vec<&String>> = HashMap::new();
    for (sig, c) in &state.commands {
        for h in &c.hashes {
            used_by.entry(h).or_default().push(sig);
        }
    }
    let referenced = |h: &String| live_set.contains(h) || used_by.contains_key(h);
    let last_used = |h: &str, u: &Unit| -> u64 {
        let m = u.mtime.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        state.units.get(h).copied().unwrap_or(0).max(m)
    };

    let mut doomed: BTreeSet<String> = BTreeSet::new();
    // When the live unit is unknown (gc, or a build artifact that could not be
    // traced to its unit), the newest unit of each identity stands in for it, and
    // is also spared by the age rule (an untouched project must not be emptied).
    let mut presumed_live: HashSet<String> = HashSet::new();

    // 1. Superseded versions of the same unit.
    let mut groups: BTreeMap<String, Vec<&String>> = BTreeMap::new();
    for (h, u) in &units {
        if let Some(id) = u.identity() {
            groups.entry(id).or_default().push(h);
        }
    }
    for hashes in groups.values() {
        let pkg = &units[hashes[0]].pkg;
        let any_live = hashes.iter().any(|h| live_set.contains(*h));
        let any_referenced = hashes.iter().any(|h| referenced(h));
        // The live unit is unknown: gc with no history for this unit, or a build
        // artifact that could not be traced to its unit.
        let presume = match live {
            None => !any_referenced,
            Some(_) => !any_live && unresolved_pkgs.contains(pkg),
        };
        if live.is_some() && !any_live && !presume {
            continue; // this build didn't touch it
        }
        for h in hashes.iter().filter(|h| !live_set.contains(**h) && referenced(h)) {
            report.kept_for_others += 1;
            report.other_commands.extend(used_by.get(*h).into_iter().flatten().map(|s| (*s).clone()));
        }
        let mut stale: Vec<&String> = hashes.iter().copied().filter(|h| !referenced(h)).collect();
        stale.sort_by_key(|h| std::cmp::Reverse(last_used(h, &units[*h])));
        if presume {
            presumed_live.extend(stale.first().map(|h| (*h).clone()));
        }
        // A variant cargo-crush never saw may belong to a command not run through
        // it yet: its newest copy waits for the age rule.
        let spared_unknown = stale.iter().find(|h| unknown.contains(**h)).map(|h| (*h).clone());
        let keep = opts.keep + usize::from(presume);
        doomed.extend(
            stale.into_iter().filter(|h| Some(*h) != spared_unknown.as_ref()).skip(keep).cloned(),
        );
    }

    // 2. Anything unused for too long (also incomplete units with no fingerprint).
    for (h, u) in &units {
        if !referenced(h) && !presumed_live.contains(h) && last_used(h, u) < cutoff {
            doomed.insert(h.clone());
        }
    }

    // Try old-layout artifacts before fingerprints so a locked file can be retried.
    doomed.retain(|h| {
        let removed = units[h].paths.iter().rev().all(|path| remove(path, opts, report));
        if removed {
            report.units += 1;
        }
        removed
    });
    state.units.retain(|h, _| units.contains_key(h) && !doomed.contains(h));
    for c in state.commands.values_mut() {
        c.hashes.retain(|h| units.contains_key(h) && !doomed.contains(h));
    }
    if !opts.dry_run
        && let Err(e) = save_state(p, &state)
    {
        eprintln!("cargo-crush: cannot save state in {}: {e}", p.display());
    }

    // 3. Incremental caches: <crate>-<id>/, no way to map them to units, so keep
    //    the ones this build touched plus the N most recent per crate name.
    let mut by_crate: BTreeMap<String, Vec<(SystemTime, PathBuf)>> = BTreeMap::new();
    for e in read_dir(&p.join("incremental")) {
        let name = name_of(&e);
        if let Some((krate, _)) = name.rsplit_once('-') {
            by_crate.entry(krate.to_string()).or_default().push((mtime(&e.path()), e.path()));
        }
    }
    let cutoff_t = UNIX_EPOCH + Duration::from_secs(cutoff);
    for mut dirs in by_crate.into_values() {
        dirs.sort_by_key(|d| std::cmp::Reverse(d.0));
        for (i, (t, path)) in dirs.iter().enumerate() {
            let touched_now = build_start.is_some_and(|s| *t >= s);
            if !touched_now && (i >= opts.keep_incremental || *t < cutoff_t) && remove(path, opts, report) {
                report.caches += 1;
            }
        }
    }
}

/// Profile dirs (those holding a `.cargo-lock`) under a target/build root.
fn profiles_under(root: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in read_dir(root) {
        let d = e.path();
        if !plain_dir(&d) {
            continue;
        }
        if d.join(".cargo-lock").exists() {
            out.push(d);
        } else {
            // target/<triple>/<profile>
            for e2 in read_dir(&d) {
                if plain_dir(&e2.path()) && e2.path().join(".cargo-lock").exists() {
                    out.push(e2.path());
                }
            }
        }
    }
    out
}

/// The target/build root: nearest ancestor holding cargo's CACHEDIR.TAG.
fn root_of(p: &Path) -> Option<PathBuf> {
    p.ancestors().skip(1).take(3).find(|a| a.join("CACHEDIR.TAG").exists()).map(Path::to_path_buf)
}

/// The profile dir holding an uplifted artifact: target/debug/mybin -> target/debug,
/// target/debug/examples/foo -> target/debug.
fn profile_of(file: &Path) -> Option<PathBuf> {
    file.ancestors().skip(1).take(3).find(|a| a.join(".cargo-lock").exists()).map(Path::to_path_buf)
}

/// Is `artifact` (a file inside a unit) the source of the uplifted file `uplifted`?
/// Same name (new layout: out/mybin), or the same name with the unit hash
/// (out/libfoo-<hash>.rlib, deps/mybin-<hash>).
fn same_artifact_name(artifact: &str, uplifted: &str) -> bool {
    artifact == uplifted || hash_in_name(artifact).is_some_and(|h| artifact.replacen(&format!("-{h}"), "", 1) == uplifted)
}

fn same_content(a: &Path, b: &Path) -> bool {
    use std::io::Read;
    let (Ok(fa), Ok(fb)) = (File::open(a), File::open(b)) else { return false };
    let (mut ra, mut rb) = (BufReader::with_capacity(1 << 16, fa), BufReader::with_capacity(1 << 16, fb));
    let (mut ba, mut bb) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let na = match ra.read(&mut ba) {
            Ok(n) => n,
            Err(_) => return false,
        };
        if na == 0 {
            return rb.read(&mut bb[..1]).map(|n| n == 0).unwrap_or(false);
        }
        if rb.read_exact(&mut bb[..na]).is_err() || ba[..na] != bb[..na] {
            return false;
        }
    }
}

/// Units an uplifted artifact comes from. Cargo hardlinks it when it can (same
/// inode); otherwise it is a copy (e.g. macOS, cargo 1.100), matched by name, size
/// and content. Several matches (identical outputs) are all returned.
fn resolve_uplifted(file: &Path, pkg: &str, scanned: &[(PathBuf, BTreeMap<String, Unit>)]) -> Vec<(PathBuf, String)> {
    let Ok(meta) = fs::metadata(file) else { return vec![] };
    let id = platform::file_id(file, &meta);
    let mut by_name = vec![];
    let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("");
    for (p, units) in scanned {
        for (h, u) in units {
            if !u.pkg.is_empty() && u.pkg != pkg {
                continue;
            }
            for a in &u.artifacts {
                let Ok(am) = fs::metadata(a) else { continue };
                if am.len() != meta.len() {
                    continue;
                }
                if id.is_some() && platform::file_id(a, &am) == id {
                    return vec![(p.clone(), h.clone())];
                }
                let aname = a.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if same_artifact_name(aname, name) {
                    by_name.push((p.clone(), h.clone(), a.clone()));
                }
            }
        }
    }
    by_name.into_iter().filter(|(_, _, a)| same_content(a, file)).map(|(p, h, _)| (p, h)).collect()
}

fn crush_after_build(live: &Live, command: &str, start: SystemTime, opts: &Opts) {
    // Profiles that hold the units of this build (a bin-only build reports nothing
    // but uplifted paths), plus their siblings (age-based only).
    let mut profiles: BTreeSet<PathBuf> = live.hashes.keys().cloned().collect();
    profiles.extend(live.uplifted.iter().filter_map(|(f, _)| profile_of(f)));
    // Cargo messages can name a profile directly, bypassing profiles_under.
    profiles.retain(|p| {
        for dir in p.ancestors().take(4) {
            if !plain_dir(dir) {
                return false;
            }
            if dir.join("CACHEDIR.TAG").exists() {
                break;
            }
        }
        true
    });
    let roots: BTreeSet<PathBuf> = profiles.iter().filter_map(|p| root_of(p)).collect();
    for r in &roots {
        profiles.extend(profiles_under(r));
    }

    // Resolve uplifted artifacts (target/debug/mybin) to their unit.
    let mut hashes = live.hashes.clone();
    let mut unresolved = HashSet::new();
    if !live.uplifted.is_empty() {
        let scanned: Vec<(PathBuf, BTreeMap<String, Unit>)> =
            profiles.iter().map(|p| (p.clone(), scan_profile(p))).collect();
        for (file, pkg) in &live.uplifted {
            let found = resolve_uplifted(file, pkg, &scanned);
            if found.is_empty() {
                if opts.verbose {
                    eprintln!(
                        "cargo-crush: cannot tell which unit produced {}; keeping the newest copies of `{pkg}`",
                        file.display()
                    );
                }
                unresolved.insert(pkg.clone());
            }
            for (p, h) in found {
                hashes.entry(p).or_default().insert(h);
            }
        }
    }

    let mut report = Report::default();
    let empty = HashSet::new();
    for p in &profiles {
        let live_here = hashes.get(p).unwrap_or(&empty);
        report.live_units += live_here.len();
        report.profiles += 1;
        crush_profile(p, Some(live_here), Some(command), &unresolved, Some(start), opts, &mut report);
    }
    print_report(&report, opts);
}

fn gc(cargo: &str, extra: &[String], opts: &Opts) -> ExitCode {
    let out = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .args(extra)
        .stderr(Stdio::inherit())
        .output();
    let out = match out {
        Ok(o) if o.status.success() => o,
        Ok(o) => return exit_code(o.status),
        Err(e) => return die(&format!("cannot run {cargo}: {e}")),
    };
    let v: serde_json::Value = match serde_json::from_slice(&out.stdout) {
        Ok(v) => v,
        Err(e) => return die(&format!("bad cargo metadata output: {e}")),
    };
    let mut roots = BTreeSet::new();
    for key in ["target_directory", "build_directory"] {
        if let Some(d) = v[key].as_str() {
            roots.insert(PathBuf::from(d));
        }
    }
    let mut report = Report::default();
    for root in roots {
        for p in profiles_under(&root) {
            crush_profile(&p, None, None, &HashSet::new(), None, opts, &mut report);
        }
    }
    print_report(&report, opts);
    ExitCode::SUCCESS
}

fn human(bytes: u64) -> String {
    let units = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i + 1 < units.len() {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 { format!("{bytes} B") } else { format!("{v:.1} {}", units[i]) }
}

fn print_report(r: &Report, opts: &Opts) {
    for p in &r.skipped_busy {
        if !opts.quiet {
            eprintln!("cargo-crush: {} is in use by another cargo, skipped", p.display());
        }
    }
    if opts.quiet {
        return;
    }
    if opts.verbose && r.kept_for_others > 0 {
        let cmds: Vec<String> = r.other_commands.iter().map(|c| format!("`{c}`")).collect();
        eprintln!(
            "cargo-crush: kept {} unit(s) still used by other commands: {}",
            r.kept_for_others,
            cmds.join(", ")
        );
    }
    if r.units == 0 && r.caches == 0 && r.bytes == 0 {
        if opts.verbose {
            eprintln!(
                "\x1b[1;32m     Crushed\x1b[0m nothing: {} unit(s) in use, {} profile dir(s) checked",
                r.live_units, r.profiles
            );
        }
        return;
    }
    let verb = if opts.dry_run { "would free" } else { "freed" };
    eprintln!(
        "\x1b[1;32m     Crushed\x1b[0m {} stale unit(s), {} incremental cache(s), {verb} {}",
        r.units,
        r.caches,
        human(r.bytes)
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes() {
        assert_eq!(hash_in_name("libitoa-6e6c27b4a21bd6d8.rlib").as_deref(), Some("6e6c27b4a21bd6d8"));
        assert_eq!(hash_in_name("t1-e7870429c4e02439").as_deref(), Some("e7870429c4e02439"));
        assert_eq!(hash_in_name("aho-corasick-5c3a0d3c05376f3f").as_deref(), Some("5c3a0d3c05376f3f"));
        assert_eq!(hash_in_name("demo-123456789012345é-0123456789abcdef.pdb").as_deref(), Some("0123456789abcdef"));
        assert_eq!(hash_in_name("demo"), None);
        assert_eq!(hash_in_name("build_script_build"), None);
    }

    #[test]
    fn locations() {
        let l = |s: &str| locate(Path::new(s));
        assert_eq!(
            l("/t/debug/build/itoa/d6748eaf721749b4/out/libitoa-d6748eaf721749b4.rlib"),
            Some((PathBuf::from("/t/debug"), "d6748eaf721749b4".into()))
        );
        assert_eq!(
            l("/t/debug/deps/libitoa-6e6c27b4a21bd6d8.rlib"),
            Some((PathBuf::from("/t/debug"), "6e6c27b4a21bd6d8".into()))
        );
        assert_eq!(
            l("/t/debug/build/demo-bc7e38ac2e9ae9a1/out"),
            Some((PathBuf::from("/t/debug"), "bc7e38ac2e9ae9a1".into()))
        );
        assert_eq!(l("/t/debug/demo"), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_locations() {
        for root in [r"C:\projets été", r"\\server\share\projets été", r"\\?\C:\projets été"] {
            let profile = Path::new(root).join("debug");
            for file in [r"deps\demo-0123456789abcdef.dll.lib", r"build\demo\0123456789abcdef\out\demo.pdb"] {
                assert_eq!(locate(&profile.join(file)), Some((profile.clone(), "0123456789abcdef".into())));
            }
        }
    }

    #[test]
    fn msvc_artifacts() {
        let kinds = BTreeSet::new();
        for name in ["demo.lib", "demo.DLL", "demo.exe"] {
            assert_eq!(classify(&kinds, &[name.into()]), "full");
        }
        for ext in ["dll.lib", "dll.exp", "pdb", "d"] {
            let name = format!("demo-0123456789abcdef.{ext}");
            assert_eq!(classify(&kinds, &[name.clone().into()]), "meta");
            assert!(same_artifact_name(&name, &format!("demo.{ext}")));
        }
    }

    #[test]
    fn package_names() {
        assert_eq!(package_name("registry+https://github.com/rust-lang/crates.io-index#serde@1.0.1"), "serde");
        assert_eq!(package_name("path+file:///x/demo#0.1.0"), "demo");
        assert_eq!(package_name("serde 1.0.1 (registry+https://x)"), "serde");
    }

    fn scratch(name: &str) -> PathBuf {
        let d = env::temp_dir().join(format!("cargo-crush-unit-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn write(p: &Path, content: &[u8]) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, content).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_artifact_metadata() {
        let dir = scratch("windows metadata");
        let file = dir.join("demo.EXE");
        let link = dir.join("demo-link.exe");
        let copy = dir.join("demo-copy.exe");
        fs::write(&file, [42u8; 8192]).unwrap();
        fs::hard_link(&file, &link).unwrap();
        fs::copy(&file, &copy).unwrap();

        let id = |p: &Path| platform::file_id(p, &fs::metadata(p).unwrap()).unwrap();
        assert!(platform::is_executable(&file));
        assert!(!platform::is_executable(&dir.join("demo.pdb")));
        assert_eq!(id(&file), id(&link));
        assert_ne!(id(&file), id(&copy));
        assert_eq!(disk_usage(&file), 0);
        fs::remove_file(link).unwrap();
        assert!(disk_usage(&file) > 0);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A hardlink identifies its producer even when another build has identical bytes.
    /// A plain copy leaves both candidates live.
    #[test]
    fn identical_outputs_resolve_by_identity_before_content() {
        let p = scratch("identical");
        let hashes = ["1111111111111111", "2222222222222222"];
        for h in hashes {
            write(&p.join(format!("deps/demo-{h}.exe")), b"same");
        }
        let published = p.join("demo.exe");
        let producer = p.join(format!("deps/demo-{}.exe", hashes[1]));
        let scanned = vec![(p.clone(), scan_profile(&p))];
        fs::hard_link(&producer, &published).unwrap();
        assert_eq!(
            resolve_uplifted(&published, "demo", &scanned),
            vec![(p.clone(), hashes[1].to_string())]
        );
        fs::remove_file(&published).unwrap();
        fs::copy(&producer, &published).unwrap();
        assert_eq!(
            resolve_uplifted(&published, "demo", &scanned),
            hashes.map(|h| (p.clone(), h.to_string()))
        );
        fs::remove_dir_all(p).unwrap();
    }

    #[test]
    fn artifact_names() {
        assert!(same_artifact_name("demobin", "demobin"));
        assert!(same_artifact_name("libdemo-a470ebe7329fb237.rlib", "libdemo.rlib"));
        assert!(same_artifact_name("demobin-5924d2bae08038d1", "demobin"));
        assert!(!same_artifact_name("libdemo-a470ebe7329fb237.rmeta", "libdemo.rlib"));
        assert!(!same_artifact_name("other", "demobin"));
    }

    /// Issue #1: the uplifted binary is a copy, not a hardlink (new layout).
    #[test]
    fn uplifted_copy_new_layout() {
        let p = scratch("new").join("debug");
        write(&p.join(".cargo-lock"), b"");
        for (h, body) in [("5924d2bae08038d1", &b"old binary"[..]), ("5ecac12b39875d1d", &b"new binary"[..])] {
            write(&p.join(format!("build/demobin/{h}/fingerprint/bin-demobin")), b"x");
            write(&p.join(format!("build/demobin/{h}/out/demobin")), body);
        }
        write(&p.join("demobin"), b"new binary"); // a copy of the second one
        let scanned = vec![(p.clone(), scan_profile(&p))];
        assert_eq!(resolve_uplifted(&p.join("demobin"), "demobin", &scanned), vec![(p.clone(), "5ecac12b39875d1d".to_string())]);
        assert_eq!(profile_of(&p.join("demobin")), Some(p.clone()));
    }

    /// Same, classic layout: deps/demobin-<hash>.
    #[test]
    fn uplifted_copy_old_layout() {
        let p = scratch("old").join("debug");
        write(&p.join(".cargo-lock"), b"");
        for (h, body) in [("1111111111111111", &b"aaaa"[..]), ("2222222222222222", &b"bbbb"[..])] {
            write(&p.join(format!(".fingerprint/demobin-{h}/bin-demobin")), b"x");
            write(&p.join(format!("deps/demobin-{h}")), body);
        }
        write(&p.join("demobin"), b"aaaa"); // same size as both, content of the first
        let scanned = vec![(p.clone(), scan_profile(&p))];
        assert_eq!(resolve_uplifted(&p.join("demobin"), "demobin", &scanned), vec![(p.clone(), "1111111111111111".to_string())]);
    }

    /// Issue #1: a lib message lists the uplifted copy and the in-layout file; the
    /// copy must not make the package unresolvable.
    #[test]
    fn lib_message_names_its_unit() {
        let msg = br#"{"reason":"compiler-artifact","package_id":"path+file:///x/demo#0.1.0","filenames":["/x/target/debug/libdemo.rlib","/x/target/debug/build/demo/a470ebe7329fb237/out/libdemo-a470ebe7329fb237.rmeta"],"executable":null,"fresh":false}"#;
        let mut live = Live::default();
        assert!(handle_message(msg, &mut live));
        assert!(live.uplifted.is_empty());
        assert!(live.hashes[Path::new("/x/target/debug")].contains("a470ebe7329fb237"));
    }

    fn sig(args: &[&str]) -> String {
        command_signature(&args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn command_signatures() {
        // Same command: verbosity, filters, --no-run, jobs, toolchain, run vs build.
        assert_eq!(sig(&["test"]), "test");
        assert_eq!(sig(&["+1.93", "t", "-v", "--no-run", "-j", "4", "scale", "--", "--nocapture"]), "test");
        assert_eq!(sig(&["run", "--bin", "srv", "--", "--port", "1"]), sig(&["build", "--bin", "srv"]));
        assert_eq!(sig(&["build", "--color=always", "--message-format", "short"]), "build");
        // Different commands: what is selected and how it is built.
        assert_eq!(sig(&["test", "-p", "web", "--release"]), "test --release -p=web");
        assert_eq!(sig(&["test", "--release", "-p", "web"]), sig(&["test", "-p", "web", "--release"]));
        assert_ne!(sig(&["build", "--features", "x"]), sig(&["build"]));
        assert_ne!(sig(&["build", "--target=wasm32-unknown-unknown"]), sig(&["build"]));
        assert_ne!(sig(&["check"]), sig(&["clippy"]));
    }

    #[cfg(windows)]
    #[test]
    fn locked_artifact_is_retried() {
        use std::os::windows::fs::OpenOptionsExt;
        let p = scratch("locked-artifact");
        write(&p.join(".cargo-lock"), b"");
        let old = "0123456789abcdef";
        let live = "123456789abcdef0";
        for h in [old, live] {
            write(&p.join(format!(".fingerprint/demo-{h}/bin-demo")), b"x");
            write(&p.join(format!("deps/demo-{h}.exe")), &[1; 8192]);
        }
        let mut state = State::default();
        state.units.insert(old.into(), now_secs());
        save_state(&p, &state).unwrap();
        let artifact = p.join(format!("deps/demo-{old}.exe"));
        let lock = OpenOptions::new().read(true).share_mode(1).open(&artifact).unwrap();
        let clean = |dry_run| {
            let opts = Opts {
                dry_run, keep: 0, keep_incremental: 0, max_age: Duration::from_secs(86400),
                verbose: false, quiet: true, silent: true,
            };
            let mut report = Report::default();
            let hashes = HashSet::from([live.to_string()]);
            crush_profile(&p, Some(&hashes), Some("build"), &HashSet::new(), None, &opts, &mut report);
            report
        };
        assert_eq!(clean(true).units, 1);
        assert!(!load_state(&p).unwrap().units.contains_key(live));
        let blocked = clean(false);
        assert_eq!((blocked.units, blocked.bytes), (0, 0));
        assert!(load_state(&p).unwrap().units.contains_key(old));
        assert!(artifact.exists());
        drop(lock);
        assert_eq!(clean(false).units, 1);
        assert!(!artifact.exists());
        assert!(!load_state(&p).unwrap().units.contains_key(old));
        fs::remove_dir_all(p).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn failed_state_replace_preserves_previous_state() {
        use std::os::windows::fs::OpenOptionsExt;
        let p = scratch("locked-state");
        let path = p.join(STATE_FILE);
        write(&path, b"{}");
        let lock = OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();
        assert!(save_state(&p, &State::default()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{}");
        assert_eq!(read_dir(&p).len(), 1);
        drop(lock);
        save_state(&p, &State::default()).unwrap();
        fs::remove_dir_all(p).unwrap();
    }

    #[test]
    fn state_v1_is_still_read() {
        let p = scratch("statev1");
        write(&p.join(STATE_FILE), br#"{"0123456789abcdef": 42}"#);
        let st = load_state(&p).unwrap();
        assert_eq!(st.units.get("0123456789abcdef"), Some(&42));
        assert!(st.commands.is_empty());
        save_state(&p, &st).unwrap();
        assert_eq!(load_state(&p).unwrap().units.get("0123456789abcdef"), Some(&42));
    }

    #[test]
    fn subcommand() {
        let a = |v: &[&str]| subcommand_index(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(a(&["+nightly", "-v", "build"]), Some(2));
        assert_eq!(a(&["--config", "x=1", "test"]), Some(2));
        assert_eq!(a(&[]), None);
    }
}
