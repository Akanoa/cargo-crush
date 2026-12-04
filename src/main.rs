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
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

mod analyze;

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
        crush_after_build(&live, start, opts);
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
            if let Some(e) = v["executable"].as_str() {
                paths.push(e);
            }
            for p in paths {
                record_path(Path::new(p), &pkg, live);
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
    let b = name.as_bytes();
    let mut i = 0;
    while let Some(off) = name[i..].find('-') {
        let start = i + off + 1;
        let end = start + 16;
        if end <= b.len() && is_hash(&name[start..end]) && (end == b.len() || b[end] == b'.') {
            return Some(name[start..end].to_string());
        }
        i = start;
    }
    None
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

fn read_dir(p: &Path) -> Vec<fs::DirEntry> {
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
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("");
        match ext {
            "rlib" | "so" | "dylib" | "a" | "wasm" | "exe" | "dll" => true,
            "" => fs::symlink_metadata(p)
                .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                .unwrap_or(false),
            _ => false,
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
// State: when each unit was last used through cargo-crush
// ---------------------------------------------------------------------------

const STATE_FILE: &str = ".crush-state.json";

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn load_state(p: &Path) -> HashMap<String, u64> {
    fs::read(p.join(STATE_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .and_then(|v| {
            v.as_object().map(|o| {
                o.iter().filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n))).collect()
            })
        })
        .unwrap_or_default()
}

fn save_state(p: &Path, state: &HashMap<String, u64>) {
    let obj: serde_json::Map<String, serde_json::Value> =
        state.iter().map(|(k, v)| (k.clone(), (*v).into())).collect();
    let tmp = p.join(".crush-state.json.tmp");
    if fs::write(&tmp, serde_json::Value::Object(obj).to_string()).is_ok() {
        let _ = fs::rename(&tmp, p.join(STATE_FILE));
    }
}

// ---------------------------------------------------------------------------
// Locking: never delete while another cargo (e.g. rust-analyzer) uses the dir
// ---------------------------------------------------------------------------

fn lock_profile(p: &Path) -> Option<Vec<File>> {
    let mut held = vec![];
    for name in [".cargo-lock", ".cargo-build-lock", ".cargo-artifact-lock"] {
        let path = p.join(name);
        if !path.exists() {
            continue;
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
    Some(held)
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
}

fn disk_usage(p: &Path) -> u64 {
    let Ok(m) = fs::symlink_metadata(p) else { return 0 };
    // Count a hardlinked file only when this is its last link (else nothing is freed).
    let own = if m.is_file() && m.nlink() > 1 { 0 } else { m.blocks() * 512 };
    if m.is_dir() {
        own + read_dir(p).iter().map(|e| disk_usage(&e.path())).sum::<u64>()
    } else {
        own
    }
}

fn remove(p: &Path, opts: &Opts, report: &mut Report) {
    report.bytes += disk_usage(p);
    if !opts.silent && (opts.verbose || opts.dry_run) {
        eprintln!("  {} {}", if opts.dry_run { "would remove" } else { "removing" }, p.display());
    }
    if !opts.dry_run {
        let r = if p.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) };
        if let Err(e) = r
            && e.kind() != io::ErrorKind::NotFound {
                eprintln!("cargo-crush: cannot remove {}: {e}", p.display());
            }
    }
}

/// `live`: hashes known to be in use. `None` means "no build ran" (gc): then the
/// most recently used unit of each identity is treated as live.
fn crush_profile(
    p: &Path,
    live: Option<&HashSet<String>>,
    unsafe_pkgs: &HashSet<String>,
    build_start: Option<SystemTime>,
    opts: &Opts,
    report: &mut Report,
) {
    let Some(_locks) = lock_profile(p) else {
        report.skipped_busy.push(p.to_path_buf());
        return;
    };
    let units = scan_profile(p);
    let mut state = load_state(p);
    let now = now_secs();
    let empty = HashSet::new();
    let live_set = live.unwrap_or(&empty);
    for h in live_set {
        state.insert(h.clone(), now);
    }
    let last_used = |h: &str, u: &Unit| -> u64 {
        let m = u.mtime.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        state.get(h).copied().unwrap_or(0).max(m)
    };
    let cutoff = now.saturating_sub(opts.max_age.as_secs());

    let mut doomed: BTreeSet<String> = BTreeSet::new();
    // gc: the newest unit of each identity stands in for the live one, and is
    // also spared by the age rule (an untouched project must not be emptied).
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
        if unsafe_pkgs.contains(pkg) {
            continue;
        }
        let mut stale: Vec<&String> = hashes.iter().copied().filter(|h| !live_set.contains(*h)).collect();
        let keep = match live {
            Some(_) if stale.len() == hashes.len() => continue, // this build didn't touch it
            Some(_) => opts.keep,
            None => opts.keep + 1, // gc: the newest one is presumably the live one
        };
        stale.sort_by_key(|h| std::cmp::Reverse(last_used(h, &units[*h])));
        if live.is_none() {
            presumed_live.extend(stale.first().map(|h| (*h).clone()));
        }
        doomed.extend(stale.into_iter().skip(keep).cloned());
    }

    // 2. Anything unused for too long (also incomplete units with no fingerprint).
    for (h, u) in &units {
        if !live_set.contains(h) && !presumed_live.contains(h) && last_used(h, u) < cutoff {
            doomed.insert(h.clone());
        }
    }

    for h in &doomed {
        for path in &units[h].paths {
            remove(path, opts, report);
        }
        report.units += 1;
        state.remove(h);
    }
    state.retain(|h, _| units.contains_key(h));
    if !opts.dry_run {
        save_state(p, &state);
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
        dirs.sort_by(|a, b| b.0.cmp(&a.0));
        for (i, (t, path)) in dirs.iter().enumerate() {
            let touched_now = build_start.is_some_and(|s| *t >= s);
            if !touched_now && (i >= opts.keep_incremental || *t < cutoff_t) {
                remove(path, opts, report);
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
        if d.join(".cargo-lock").exists() {
            out.push(d);
        } else if d.is_dir() {
            // target/<triple>/<profile>
            for e2 in read_dir(&d) {
                if e2.path().join(".cargo-lock").exists() {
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

fn crush_after_build(live: &Live, start: SystemTime, opts: &Opts) {
    // Profiles that hold the units of this build, plus their siblings (age-based only).
    let mut profiles: BTreeSet<PathBuf> = live.hashes.keys().cloned().collect();
    let roots: BTreeSet<PathBuf> = profiles.iter().filter_map(|p| root_of(p)).collect();
    for r in &roots {
        profiles.extend(profiles_under(r));
    }

    // Resolve uplifted artifacts (target/debug/mybin) by inode to their unit.
    let mut hashes = live.hashes.clone();
    let mut unsafe_pkgs = HashSet::new();
    if !live.uplifted.is_empty() {
        let mut by_inode: HashMap<(u64, u64), (PathBuf, String)> = HashMap::new();
        for p in &profiles {
            for (h, u) in scan_profile(p) {
                for a in &u.artifacts {
                    if let Ok(m) = fs::metadata(a) {
                        by_inode.insert((m.dev(), m.ino()), (p.clone(), h.clone()));
                    }
                }
            }
        }
        for (file, pkg) in &live.uplifted {
            match fs::metadata(file).ok().and_then(|m| by_inode.get(&(m.dev(), m.ino()))) {
                Some((p, h)) => {
                    hashes.entry(p.clone()).or_default().insert(h.clone());
                }
                // Copied rather than hardlinked: we can't tell which unit is live,
                // so leave this package alone.
                None => {
                    unsafe_pkgs.insert(pkg.clone());
                }
            }
        }
    }

    let mut report = Report::default();
    let empty = HashSet::new();
    for p in &profiles {
        let live_here = hashes.get(p).unwrap_or(&empty);
        crush_profile(p, Some(live_here), &unsafe_pkgs, Some(start), opts, &mut report);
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
            crush_profile(&p, None, &HashSet::new(), None, opts, &mut report);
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
    if opts.quiet || (r.units == 0 && r.caches == 0) {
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

    #[test]
    fn package_names() {
        assert_eq!(package_name("registry+https://github.com/rust-lang/crates.io-index#serde@1.0.1"), "serde");
        assert_eq!(package_name("path+file:///x/demo#0.1.0"), "demo");
        assert_eq!(package_name("serde 1.0.1 (registry+https://x)"), "serde");
    }

    #[test]
    fn subcommand() {
        let a = |v: &[&str]| subcommand_index(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(a(&["+nightly", "-v", "build"]), Some(2));
        assert_eq!(a(&["--config", "x=1", "test"]), Some(2));
        assert_eq!(a(&[]), None);
    }
}
