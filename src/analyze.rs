//! `cargo crush analyze`: diagnose what makes a project slow or big to build.
//!
//! Read-only: it inspects the manifest, cargo's config files, the environment,
//! the sources and the target directory, and prints findings with a fix each.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::env;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use serde_json::Value as Json;
use toml::{Table, Value};

use crate::{Opts, Report, crush_profile, die, disk_usage, human, profiles_under};

// ---------------------------------------------------------------------------
// Findings
// ---------------------------------------------------------------------------

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy)]
enum Level {
    Warning,
    Note,
}

struct Finding {
    level: Level,
    title: String,
    /// Where it comes from: a file and section, or "default".
    at: String,
    detail: Vec<String>,
    fix: Vec<String>,
}

fn finding(level: Level, title: impl Into<String>, at: impl Into<String>) -> Finding {
    Finding { level, title: title.into(), at: at.into(), detail: vec![], fix: vec![] }
}

impl Finding {
    fn detail(mut self, s: impl Into<String>) -> Self {
        self.detail.push(s.into());
        self
    }
    fn fix(mut self, s: impl Into<String>) -> Self {
        self.fix.push(s.into());
        self
    }
}

struct Style {
    on: bool,
}

impl Style {
    fn paint(&self, code: &str, s: &str) -> String {
        if self.on { format!("\x1b[{code}m{s}\x1b[0m") } else { s.to_string() }
    }
}

fn print_findings(findings: &mut [Finding], header: &str) {
    let st = Style { on: std::io::stdout().is_terminal() && env::var_os("NO_COLOR").is_none() };
    println!("{}\n", st.paint("1", header));
    findings.sort_by_key(|f| f.level);
    for f in findings.iter() {
        let tag = match f.level {
            Level::Warning => st.paint("1;33", "warning"),
            Level::Note => st.paint("1;36", "note"),
        };
        println!("{tag}{} {}", st.paint("1", ":"), st.paint("1", &f.title));
        println!("  {} {}", st.paint("1;34", "-->"), f.at);
        for d in &f.detail {
            println!("   {} {d}", st.paint("1;34", "|"));
        }
        for (i, x) in f.fix.iter().enumerate() {
            if i == 0 {
                println!("   {} {}{x}", st.paint("1;34", "="), st.paint("1;32", "fix: "));
            } else {
                println!("          {x}");
            }
        }
        println!();
    }
    let w = findings.iter().filter(|f| f.level == Level::Warning).count();
    let n = findings.len() - w;
    if findings.is_empty() {
        println!("{}", st.paint("1;32", "nothing to report: this project builds the lean way"));
    } else {
        println!("{} {w} warning(s), {n} note(s)", st.paint("1", "summary:"));
    }
}

// ---------------------------------------------------------------------------
// Effective profile settings: env > .cargo/config.toml (deepest first) > Cargo.toml
// ---------------------------------------------------------------------------

struct Settings {
    /// (label, parsed file), highest precedence first. The manifest is last.
    sources: Vec<(String, Table)>,
}

fn load_toml(p: &Path) -> Option<Table> {
    fs::read_to_string(p).ok()?.parse::<Table>().ok()
}

impl Settings {
    fn load(workspace_root: &Path) -> Settings {
        let mut sources = vec![];
        let mut seen = HashSet::new();
        let cwd = env::current_dir().unwrap_or_else(|_| workspace_root.to_path_buf());
        let cargo_home = env::var_os("CARGO_HOME")
            .filter(|home| !home.is_empty())
            .map(|home| cwd.join(home))
            .or_else(|| env::home_dir().map(|home| home.join(".cargo")));
        let mut dirs: Vec<PathBuf> = cwd.ancestors().map(|a| a.join(".cargo")).collect();
        dirs.extend(cargo_home);
        for dir in dirs {
            for name in ["config.toml", "config"] {
                let p = dir.join(name);
                let Ok(canon) = p.canonicalize() else { continue };
                if !seen.insert(canon) {
                    continue;
                }
                if let Some(t) = load_toml(&p) {
                    sources.push((p.display().to_string(), t));
                }
                break; // cargo reads config.toml, or config if the former is absent
            }
        }
        let manifest = workspace_root.join("Cargo.toml");
        if let Some(t) = load_toml(&manifest) {
            sources.push((manifest.display().to_string(), t));
        }
        Settings { sources }
    }

    fn get_in<'a>(t: &'a Table, path: &[&str]) -> Option<&'a Value> {
        let (last, init) = path.split_last()?;
        let mut cur = t;
        for k in init {
            cur = cur.get(*k)?.as_table()?;
        }
        cur.get(*last)
    }

    /// Value of `profile.<profile>.<key...>`, following `test` -> `dev` inheritance.
    fn profile(&self, profile: &str, key: &[&str]) -> Option<(Value, String)> {
        let chain: &[&str] = if profile == "test" { &["test", "dev"] } else { &[profile] };
        for p in chain {
            if key.len() == 1 {
                let var = format!("CARGO_PROFILE_{}_{}", p, key[0]).to_uppercase().replace('-', "_");
                if let Ok(v) = env::var(&var) {
                    let parsed = v.parse::<i64>().map(Value::Integer).unwrap_or_else(|_| match v.as_str() {
                        "true" => Value::Boolean(true),
                        "false" => Value::Boolean(false),
                        _ => Value::String(v.clone()),
                    });
                    return Some((parsed, format!("environment variable {var}")));
                }
            }
            let mut path = vec!["profile", p];
            path.extend_from_slice(key);
            for (label, t) in &self.sources {
                if let Some(v) = Self::get_in(t, &path) {
                    return Some((v.clone(), format!("{label} [profile.{p}] {}", key.join("."))));
                }
            }
        }
        None
    }

    /// Per-package tables under `profile.dev.package` from every source.
    fn package_overrides(&self, profile: &str) -> Vec<(String, String, Table)> {
        let mut out = vec![];
        for (label, t) in &self.sources {
            if let Some(pkgs) = Self::get_in(t, &["profile", profile, "package"]).and_then(Value::as_table) {
                for (name, v) in pkgs {
                    if let Some(tab) = v.as_table() {
                        out.push((label.clone(), name.clone(), tab.clone()));
                    }
                }
            }
        }
        out
    }

    fn rustflags_in_config(&self) -> Vec<(String, String)> {
        let mut out = vec![];
        for (label, t) in &self.sources {
            let mut push = |v: &Value| {
                let s = match v {
                    Value::String(s) => s.clone(),
                    Value::Array(a) => a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" "),
                    _ => return,
                };
                out.push((label.clone(), s));
            };
            if let Some(v) = Self::get_in(t, &["build", "rustflags"]) {
                push(v);
            }
            if let Some(targets) = t.get("target").and_then(Value::as_table) {
                for tt in targets.values() {
                    if let Some(v) = tt.get("rustflags") {
                        push(v);
                    }
                }
            }
        }
        out
    }

    fn linker_configured(&self, host: &str) -> bool {
        self.sources.iter().any(|(_, t)| {
            Self::get_in(t, &["target", host, "linker"]).is_some()
                || Self::get_in(t, &["target", host, "rustflags"])
                    .map(|v| v.to_string().contains("fuse-ld") || v.to_string().contains("linker"))
                    .unwrap_or(false)
        })
    }
}

/// Normalize a `debug` setting to cargo's names.
fn debug_level(v: &Value) -> String {
    match v {
        Value::Boolean(true) => "full".into(),
        Value::Boolean(false) => "none".into(),
        Value::Integer(0) => "none".into(),
        Value::Integer(1) => "limited".into(),
        Value::Integer(_) => "full".into(),
        Value::String(s) => match s.as_str() {
            "0" => "none".into(),
            "1" => "limited".into(),
            "2" | "true" => "full".into(),
            "false" => "none".into(),
            s => s.into(),
        },
        _ => "full".into(),
    }
}

/// True when the setting was written for this very profile (not inherited from dev).
fn set_in(at: &str, profile: &str) -> bool {
    at.contains(&format!("[profile.{profile}]")) || at.contains(&format!("CARGO_PROFILE_{}_", profile.to_uppercase()))
}

fn heavy_debug(level: &str) -> bool {
    matches!(level, "full" | "limited")
}

fn opt_level(v: &Value) -> Option<String> {
    match v {
        Value::Integer(n) => Some(n.to_string()),
        Value::String(s) => Some(s.clone()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// The checks
// ---------------------------------------------------------------------------

const DEBUG_FIX: &str = "[profile.dev]\n          debug = \"line-tables-only\"   # backtraces keep file:line\n\n          [profile.dev.package.\"*\"]\n          debug = false                # no debug info for dependencies";

fn check_profiles(s: &Settings, host: &str, findings: &mut Vec<Finding>) {
    // Debug info.
    let dev = s.profile("dev", &["debug"]);
    let dev_level = dev.as_ref().map(|(v, _)| debug_level(v)).unwrap_or_else(|| "full".into());
    let dev_at = dev.as_ref().map(|(_, at)| at.clone()).unwrap_or_else(|| "default: no `debug` in [profile.dev], so `full`".into());
    if heavy_debug(&dev_level) {
        findings.push(
            finding(Level::Warning, format!("dev and test builds carry `{dev_level}` debug info"), dev_at)
                .detail(if host.ends_with("-windows-msvc") {
                    "MSVC writes debug symbols to .pdb files. Check their size before reducing debug info."
                } else {
                    "debug info can account for much of the binary size and link time on each rebuild"
                })
                .fix(DEBUG_FIX),
        );
    }
    let test = s.profile("test", &["debug"]);
    if let Some((v, at)) = &test {
        let l = debug_level(v);
        if heavy_debug(&l) && !heavy_debug(&dev_level) && at.contains("[profile.test]") {
            findings.push(
                finding(Level::Warning, format!("test builds carry `{l}` debug info"), at.clone())
                    .detail("test executables link every dependency: debug info makes each one huge")
                    .fix("remove `debug` from [profile.test], or set it to \"line-tables-only\""),
            );
        }
    }
    let deps = s.profile("dev", &["package", "*", "debug"]);
    let deps_level = deps.as_ref().map(|(v, _)| debug_level(v)).unwrap_or_else(|| dev_level.clone());
    if heavy_debug(&deps_level) {
        let at = deps.map(|(_, at)| at).unwrap_or_else(|| "default: dependencies inherit [profile.dev] debug".into());
        findings.push(
            finding(Level::Warning, format!("dependencies are built with `{deps_level}` debug info"), at)
                .detail("you rarely step into dependencies in a debugger, but their debug info is")
                .detail("copied into every executable you link")
                .fix("[profile.dev.package.\"*\"]\n          debug = false"),
        );
    }

    // Settings that make debug builds slow.
    for profile in ["dev", "test"] {
        if let Some((v, at)) = s.profile(profile, &["lto"]) {
            let on = !matches!(&v, Value::Boolean(false)) && v.as_str() != Some("off");
            if on && set_in(&at, profile) {
                findings.push(
                    finding(Level::Warning, format!("LTO is enabled in the {profile} profile"), at)
                        .detail("link-time optimization redoes code generation for the whole program at every link")
                        .fix(format!("remove `lto` from [profile.{profile}]; keep it for release")),
                );
            }
        }
        if let Some((Value::Integer(n), at)) = s.profile(profile, &["codegen-units"])
            && n < 16 && set_in(&at, profile) {
                findings.push(
                    finding(Level::Warning, format!("codegen-units = {n} in the {profile} profile"), at)
                        .detail("few codegen units serialize code generation and defeat incremental reuse")
                        .fix(format!("remove `codegen-units` from [profile.{profile}] (default: 256)")),
                );
            }
        if let Some((Value::Boolean(false), at)) = s.profile(profile, &["incremental"])
            && set_in(&at, profile) {
                findings.push(
                    finding(Level::Warning, format!("incremental compilation is off in the {profile} profile"), at)
                        .detail("every edit recompiles your crates from scratch")
                        .fix(format!("remove `incremental = false` from [profile.{profile}]")),
                );
            }
        if let Some((v, at)) = s.profile(profile, &["opt-level"])
            && let Some(o) = opt_level(&v)
                && o != "0" && set_in(&at, profile) {
                    findings.push(
                        finding(Level::Warning, format!("opt-level = {o} for your own crates in the {profile} profile"), at)
                            .detail("optimizing the code you edit makes every rebuild slower")
                            .fix("optimize dependencies only, they are compiled once:")
                            .fix(format!("[profile.{profile}.package.\"*\"]\n          opt-level = {o}"))
                            .fix(format!("and remove opt-level from [profile.{profile}]")),
                    );
                }
    }

    // Per-package optimization: a deliberate trade-off, worth knowing about.
    for (label, name, tab) in s.package_overrides("dev") {
        let Some(o) = tab.get("opt-level").and_then(opt_level) else { continue };
        if o == "0" {
            continue;
        }
        let what = if name == "*" { "every dependency is".to_string() } else { format!("`{name}` is") };
        findings.push(
            finding(Level::Note, format!("{what} optimized (opt-level = {o}) in dev builds"), format!("{label} [profile.dev.package.\"{name}\"]"))
                .detail("this is often deliberate (faster tests); it costs time on builds from scratch")
                .detail("and whenever that package is rebuilt (toolchain update, feature change)"),
        );
    }
}

struct Member {
    name: String,
    dir: PathBuf,
    tests: Vec<String>,
    examples: Vec<String>,
    bins: Vec<String>,
}

fn members(meta: &Json) -> Vec<Member> {
    let ids: HashSet<&str> = meta["workspace_members"]
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    let mut out = vec![];
    for p in meta["packages"].as_array().into_iter().flatten() {
        if !ids.contains(p["id"].as_str().unwrap_or("")) {
            continue;
        }
        let mut m = Member {
            name: p["name"].as_str().unwrap_or("").to_string(),
            dir: Path::new(p["manifest_path"].as_str().unwrap_or("")).parent().unwrap_or(Path::new("")).to_path_buf(),
            tests: vec![],
            examples: vec![],
            bins: vec![],
        };
        for t in p["targets"].as_array().into_iter().flatten() {
            let name = t["name"].as_str().unwrap_or("").to_string();
            let kinds: Vec<&str> = t["kind"].as_array().into_iter().flatten().filter_map(|k| k.as_str()).collect();
            if kinds.contains(&"test") {
                m.tests.push(name);
            } else if kinds.contains(&"example") {
                m.examples.push(name);
            } else if kinds.contains(&"bin") {
                m.bins.push(name);
            }
        }
        out.push(m);
    }
    out
}

fn preview(names: &[String]) -> String {
    let mut v: Vec<&str> = names.iter().map(String::as_str).take(6).collect();
    if names.len() > 6 {
        v.push("…");
    }
    v.join(", ")
}

fn check_targets(members: &[Member], findings: &mut Vec<Finding>) {
    for m in members {
        if m.tests.len() >= 3 {
            findings.push(
                finding(Level::Warning, format!("`{}` has {} integration test programs", m.name, m.tests.len()), m.dir.join("tests").display().to_string())
                    .detail(preview(&m.tests))
                    .detail("every file directly in tests/ is a separate crate, compiled and linked on its own")
                    .detail("with all dependencies: shared generic code is rebuilt and relinked each time")
                    .fix("make them modules of one test crate:")
                    .fix("tests/it/main.rs   ->  mod common; mod scale; mod rollback; …")
                    .fix("in each file:  `mod common;`  ->  `use crate::common;`")
                    .fix("then `cargo test --test it scale::` replaces `cargo test --test scale`"),
            );
        }
        if m.examples.len() >= 4 {
            findings.push(
                finding(Level::Note, format!("`{}` has {} examples, built by every `cargo test`", m.name, m.examples.len()), m.dir.join("examples").display().to_string())
                    .detail(preview(&m.examples))
                    .fix("set `test = false` on examples in Cargo.toml ([[example]] sections) if they need no testing"),
            );
        }
        if m.bins.len() >= 5 {
            findings.push(
                finding(Level::Note, format!("`{}` has {} binaries, each linked separately", m.name, m.bins.len()), m.dir.display().to_string())
                    .detail(preview(&m.bins))
                    .fix("consider one binary with subcommands"),
            );
        }
    }
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let name = e.file_name();
        if name == "target" || name.to_string_lossy().starts_with('.') {
            continue;
        }
        match e.file_type() {
            Ok(t) if t.is_dir() => rust_files(&p, out),
            Ok(t) if t.is_file() && p.extension().is_some_and(|x| x == "rs") => out.push(p),
            _ => {}
        }
    }
}

fn check_sources(members: &[Member], root: &Path, findings: &mut Vec<Finding>) {
    const SQLX_MACROS: [&str; 6] =
        ["query!(", "query_as!(", "query_scalar!(", "query_file!(", "query_file_as!(", "query_file_scalar!("];
    let mut sqlx_users = vec![];
    for m in members {
        let mut files = vec![];
        for d in ["src", "tests", "examples", "benches"] {
            rust_files(&m.dir.join(d), &mut files);
        }
        let mut src_lines = 0usize;
        let mut uses_sqlx_macros = false;
        for f in &files {
            let Ok(text) = fs::read_to_string(f) else { continue };
            if f.starts_with(m.dir.join("src")) {
                src_lines += text.lines().count();
            }
            if !uses_sqlx_macros && SQLX_MACROS.iter().any(|mac| text.contains(mac)) && text.contains("sqlx") {
                uses_sqlx_macros = true;
            }
        }
        if uses_sqlx_macros {
            sqlx_users.push(m);
        }
        if src_lines > 40_000 {
            findings.push(
                finding(Level::Note, format!("`{}` is a large crate ({} lines in src/)", m.name, src_lines), m.dir.join("src").display().to_string())
                    .detail("a crate is rustc's unit of work: one edit re-analyzes the whole crate, and")
                    .detail("everything that depends on it is recompiled")
                    .fix("split stable, rarely edited parts into their own crates of the workspace"),
            );
        }
    }
    let offline_data = std::iter::once(root.to_path_buf())
        .chain(sqlx_users.iter().map(|m| m.dir.clone()))
        .any(|d| d.join(".sqlx").is_dir());
    if !sqlx_users.is_empty() && !offline_data {
        let names: Vec<String> = sqlx_users.iter().map(|m| m.name.clone()).collect();
        findings.push(
            finding(Level::Warning, "sqlx query macros check every query against a live database", preview(&names))
                .detail("without offline data, each compilation connects to DATABASE_URL and runs")
                .detail("one round trip per query: builds wait on the database, and fail without it")
                .fix("cargo install sqlx-cli && cargo sqlx prepare --workspace   # writes .sqlx/")
                .fix("commit .sqlx/ and build with SQLX_OFFLINE=true"),
        );
    }
}

fn rustc_info(root: &Path) -> (String, String, Option<(u64, u64)>) {
    let out = Command::new(env::var("RUSTC").unwrap_or_else(|_| "rustc".into()))
        .arg("-vV")
        .current_dir(root)
        .stderr(Stdio::null())
        .output();
    let text = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    let mut host = String::new();
    let mut release = String::new();
    for l in text.lines() {
        if let Some(h) = l.strip_prefix("host: ") {
            host = h.to_string();
        }
        if let Some(r) = l.strip_prefix("release: ") {
            release = r.to_string();
        }
    }
    let mut it = release.split(['.', '-']).filter_map(|x| x.parse::<u64>().ok());
    let ver = match (it.next(), it.next()) {
        (Some(a), Some(b)) => Some((a, b)),
        _ => None,
    };
    (host, release, ver)
}

fn check_environment(s: &Settings, host: &str, ver: Option<(u64, u64)>, findings: &mut Vec<Finding>) {
    for var in ["RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS"] {
        if let Ok(v) = env::var(var)
            && !v.trim().is_empty() {
                findings.push(
                    finding(Level::Warning, format!("{var} is set in your environment"), format!("{var}={v}"))
                        .detail("flags are part of every artifact hash: builds from a shell without the same")
                        .detail("value (IDE, rust-analyzer, CI, another terminal) rebuild everything, and both")
                        .detail("copies stay in target/")
                        .fix("move the flags to .cargo/config.toml [build] rustflags, seen by every tool"),
                );
            }
    }
    for (label, flags) in s.rustflags_in_config() {
        if flags.contains("target-cpu=native") {
            findings.push(
                finding(Level::Note, "rustflags use target-cpu=native", label)
                    .detail("artifacts become specific to this machine: no sharing through sccache or")
                    .detail("a shared target dir, and binaries may not run elsewhere")
                    .fix("keep it for release builds you run locally; drop it from dev builds"),
            );
        }
    }
    if host == "x86_64-unknown-linux-gnu" && ver.is_some_and(|v| v < (1, 90)) && !s.linker_configured(host) {
        findings.push(
            finding(Level::Note, "linking uses the system linker (slow on large binaries)", format!("rustc for {host}"))
                .detail("Rust 1.90+ links with rust-lld by default on this platform; older toolchains use ld.bfd")
                .fix("update the toolchain, or in .cargo/config.toml:")
                .fix(format!("[target.{host}]\n          rustflags = [\"-C\", \"link-arg=-fuse-ld=lld\"]   # or mold")),
        );
    }
}

fn check_duplicates(meta: &Json, findings: &mut Vec<Finding>) {
    let mut versions: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for p in meta["packages"].as_array().into_iter().flatten() {
        if let (Some(n), Some(v)) = (p["name"].as_str(), p["version"].as_str()) {
            versions.entry(n).or_default().insert(v);
        }
    }
    let dups: Vec<String> = versions
        .iter()
        .filter(|(_, v)| v.len() > 1)
        .map(|(n, v)| format!("{n} ({})", v.iter().copied().collect::<Vec<_>>().join(", ")))
        .collect();
    if dups.len() >= 3 {
        findings.push(
            finding(Level::Note, format!("{} dependencies are compiled in several versions", dups.len()), "Cargo.lock")
                .detail(preview(&dups))
                .detail("each version is a separate crate to compile")
                .fix("`cargo tree -d` shows who pulls each version; `cargo update -p <name>` may unify them"),
        );
    }
}

fn check_rust_analyzer(root: &Path, findings: &mut Vec<Finding>) {
    let editors = [".vscode/settings.json", ".zed/settings.json"];
    let present: Vec<&str> = editors.iter().copied().filter(|e| root.join(e).parent().is_some_and(Path::is_dir)).collect();
    if present.is_empty() {
        return;
    }
    let configured = present.iter().any(|e| {
        fs::read_to_string(root.join(e)).map(|t| t.contains("targetDir")).unwrap_or(false)
    });
    if !configured {
        findings.push(
            finding(Level::Note, "rust-analyzer shares target/ with your terminal builds", present.join(", "))
                .detail("both take the same lock (\"Blocking waiting for file lock\"), and when their")
                .detail("features or flags differ they overwrite each other's artifacts")
                .fix("\"rust-analyzer.cargo.targetDir\": true"),
        );
    }
}

fn check_target_dirs(meta: &Json, opts: &Opts, findings: &mut Vec<Finding>) {
    let mut roots = BTreeSet::new();
    for key in ["target_directory", "build_directory"] {
        if let Some(d) = meta[key].as_str() {
            roots.insert(PathBuf::from(d));
        }
    }
    let mut total = 0;
    let mut report = Report::default();
    let quiet = Opts { dry_run: true, verbose: false, quiet: true, silent: true, ..opts.clone() };
    for root in &roots {
        total += disk_usage(root);
        for p in profiles_under(root) {
            crush_profile(&p, None, None, &HashSet::new(), None, &quiet, &mut report);
        }
    }
    if total == 0 {
        return;
    }
    let at = roots.iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", ");
    let stale = report.bytes;
    let level = if stale >= 1 << 30 || stale * 4 >= total { Level::Warning } else { Level::Note };
    let mut f = finding(level, format!("target directory: {}, of which {} is stale", human(total), human(stale)), at)
        .detail(format!(
            "{} superseded or unused unit(s), {} old incremental cache(s)",
            report.units, report.caches
        ));
    if !report.skipped_busy.is_empty() {
        f = f.detail("(some profile directories were locked by a running cargo and not measured)");
    }
    if level == Level::Warning {
        f = f.fix("cargo crush gc          # once").fix("cargo crush <command>   # keeps it clean on every build");
    }
    findings.push(f);
}

// ---------------------------------------------------------------------------

pub fn run(cargo: &str, extra: &[String], opts: &Opts) -> ExitCode {
    let metadata = |filter: Option<&str>| {
        let mut c = Command::new(cargo);
        c.args(["metadata", "--format-version", "1"]).args(extra);
        if let Some(h) = filter {
            c.args(["--filter-platform", h]);
        }
        c.stderr(Stdio::inherit()).output()
    };

    // First a cheap call to find the workspace root (and the toolchain it pins).
    let shallow = Command::new(cargo)
        .args(["metadata", "--format-version", "1", "--no-deps"])
        .args(extra)
        .stderr(Stdio::inherit())
        .output();
    let shallow: Json = match shallow {
        Ok(o) if o.status.success() => serde_json::from_slice(&o.stdout).unwrap_or(Json::Null),
        Ok(o) => return crate::exit_code(o.status),
        Err(e) => return die(&format!("cannot run {cargo}: {e}")),
    };
    let root = PathBuf::from(shallow["workspace_root"].as_str().unwrap_or("."));
    let (host, release, ver) = rustc_info(&root);

    // Full resolve for duplicates, limited to what builds on this machine.
    let meta = match metadata((!host.is_empty()).then_some(host.as_str())) {
        Ok(o) if o.status.success() => serde_json::from_slice(&o.stdout).unwrap_or(shallow.clone()),
        _ => shallow.clone(),
    };

    let settings = Settings::load(&root);
    let members = members(&shallow);
    let mut findings = vec![];
    check_profiles(&settings, &host, &mut findings);
    check_targets(&members, &mut findings);
    check_sources(&members, &root, &mut findings);
    check_environment(&settings, &host, ver, &mut findings);
    check_duplicates(&meta, &mut findings);
    check_rust_analyzer(&root, &mut findings);
    check_target_dirs(&shallow, opts, &mut findings);

    let header = format!(
        "Analyzing {} ({} package(s), rustc {})",
        root.display(),
        members.len(),
        if release.is_empty() { "?" } else { &release }
    );
    print_findings(&mut findings, &header);
    ExitCode::SUCCESS
}
