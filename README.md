# cargo-crush

Run a cargo command, then delete the build artifacts it made obsolete.

Cargo never deletes anything from `target/`. Every compiled unit lives under a
hash of its inputs (crate version, features, rustc version, flags, profile…).
Change any of them and a new copy appears next to the old one, forever: a
dependency bump, a `rustup update`, a different `--features`, a test edited
twenty times. On a medium workspace this easily reaches 100+ GB.

`cargo-crush` wraps cargo, learns from cargo's own JSON messages exactly which
units the build used, and removes the older copies of those same units.

```console
$ cargo crush test
   Compiling itoa v1.0.15
   ...
     Crushed 4 stale unit(s), 2 incremental cache(s), freed 1.2 GiB
running 42 tests
...
```

## Install

From [crates.io](https://crates.io/crates/cargo-crush):

```sh
cargo install cargo-crush --locked
```

`--locked` builds with the exact dependency versions cargo-crush was tested
with. To get the latest development version:

```sh
cargo install --git https://github.com/Akanoa/cargo-crush.git --locked
```

Requires Rust 1.89 or later to build (it uses `File::try_lock`). Supported
platforms include Linux, macOS and Windows (x86-64 MSVC).

On Windows, install from the root of this checkout to get Windows support.
Then preview cleanup from a Cargo project in PowerShell.

```powershell
cargo install --path . --locked
cargo crush --dry-run gc
```

To use it for every cargo command in a POSIX shell:

```sh
alias cargo=cargo-crush
```

In PowerShell, set the alias for the current session with
`Set-Alias -Name cargo -Value cargo-crush`.

Commands that build nothing (`fmt`, `update`, `add`, …) pass through to cargo
untouched.

## Usage

```sh
cargo crush build --release
cargo crush check
cargo crush clippy --all-targets
cargo crush test -p foo -- --nocapture
cargo crush run --bin server

cargo crush gc              # clean the current project without building
cargo crush --dry-run gc    # show what would be deleted
cargo crush analyze         # diagnose what makes this project slow or big to build
```

### `cargo crush analyze`

A read-only check of the project, each finding with its cause and its fix:

```console
$ cargo crush analyze
Analyzing /home/me/myapp (3 package(s), rustc 1.100.1)

warning: dev and test builds carry `full` debug info
  --> default: no `debug` in [profile.dev], so `full`
   | debug info is usually most of the size of every binary and test executable,
   | and most of the work of each link: it is paid on every rebuild
   = fix: [profile.dev]
          debug = "line-tables-only"   # backtraces keep file:line
          ...

warning: `myapp` has 22 integration test programs
  --> /home/me/myapp/crates/myapp/tests
   ...

warning: target directory: 118.4 GiB, of which 94.5 GiB is stale
   ...
summary: 5 warning(s), 2 note(s)
```

| Check | Level |
|---|---|
| full or limited debug info in dev/test builds, and for dependencies | warning |
| `lto`, `codegen-units` < 16, `incremental = false`, `opt-level` > 0 in dev/test | warning |
| 3+ integration test files in a package (one executable each) | warning |
| sqlx `query!` macros without `.sqlx/` offline data (builds hit the database) | warning |
| `RUSTFLAGS` set in the environment (artifacts rebuilt whenever a tool lacks it) | warning |
| stale artifacts in the target directory (what `cargo crush gc` would free) | warning above 1 GiB or 25% |
| per-package `opt-level` overrides in dev | note |
| 4+ examples (all built by `cargo test`), 5+ binaries | note |
| crates over 40k lines in `src/` | note |
| 3+ dependencies compiled in several versions | note |
| rust-analyzer sharing `target/` (VS Code / Zed settings) | note |
| `target-cpu=native` in rustflags; old toolchain linking with ld.bfd | note |

Profile settings are resolved like cargo does: `CARGO_PROFILE_*` environment
variables, then `.cargo/config.toml` files from the current directory up to
`$CARGO_HOME`, then the workspace `Cargo.toml`; `test` inherits from `dev`.

### Options

Options come **before** the cargo subcommand.

| Option | Env variable | Default | Meaning |
|---|---|---|---|
| `--dry-run` | `CARGO_CRUSH_DRY_RUN=1` | off | show what would be deleted, delete nothing |
| `--keep <N>` | `CARGO_CRUSH_KEEP` | `0` | older copies of each unit to keep besides the live one |
| `--keep-incremental <N>` | `CARGO_CRUSH_KEEP_INCREMENTAL` | `3` | incremental caches to keep per crate name |
| `--max-age <DAYS>` | `CARGO_CRUSH_MAX_AGE` | `14` | delete any unit unused for this many days |
| `--verbose` | `CARGO_CRUSH_VERBOSE=1` | off | list every deleted path |
| `--quiet` | `CARGO_CRUSH_QUIET=1` | off | print nothing |
| | `CARGO_CRUSH_DISABLE=1` | | run cargo unchanged |

## How it works

1. **Track.** The build runs with `--message-format=json-render-diagnostics`.
   Diagnostics are still rendered by cargo on stderr as usual; the JSON
   messages on stdout list every unit the build used, fresh or rebuilt, with
   its hash. Uplifted artifacts (`target/debug/mybin`) are matched to their
   unit by file identity when cargo hardlinks them (device and inode on Unix,
   volume and file ID on Windows). For copies, cargo-crush compares the name,
   size and contents.
2. **Remember per command.** The units are recorded under the command's
   *signature*: the subcommand plus the options that select what is built and
   how (`-p`, `--features`, `--release`, `--target`, `--profile`…), e.g.
   `test`, `build --release`, `test -p web`. Verbosity, test filters, `-j`,
   `--no-run` are ignored, and `run` counts as `build`.
3. **Group.** Every unit in the profile directory is identified by
   *package + targets + mode*: e.g. `serde lib-serde full` or
   `myapp test-integration-test-api full`. `check` (rmeta only) and `build`
   copies are different identities.
4. **Crush.** In each group touched by the build, a unit is deleted when **no
   command run within `--max-age` still uses it**: old dependency versions,
   artifacts from old toolchains, previous versions of test executables.
   Variants that different commands need side by side are kept: `cargo build`
   and `cargo test` often build the same crate with different features
   (dev-dependencies enable more of them), and alternating the two never
   recompiles anything. Changing `RUSTFLAGS` or the toolchain does not make a
   new command: it supersedes the command's previous units.
   A unit cargo-crush never saw (built by plain cargo or rust-analyzer, or
   before you installed it) keeps its newest copy per group until the age rule
   takes it, so a command you have not yet run through cargo-crush does not
   pay a rebuild.
5. **Age.** Units not used for `--max-age` days are deleted, whatever they are.
   The last use of each unit and of each command is recorded in
   `<profile>/.crush-state.json`.
6. **Incremental.** Incremental caches cannot be mapped to units, so per crate
   name the caches touched by this build plus the `--keep-incremental` most
   recent ones are kept.

Nothing is deleted if the build failed (the set of used units is then
incomplete).

`test`, `bench` and `run` are split in two: a tracked build (`--no-run` /
`build`), the cleanup, then your original command with the terminal untouched,
so test colors and interactive programs behave as usual. The second cargo
invocation finds everything fresh and costs a fraction of a second.

`gc` has no build to learn from, so it relies on that history: units used by a
recent command are kept. In a group no command uses, it keeps the most recently
used unit and deletes the others, and that unit is also spared by the age rule,
so a project untouched for months is never emptied. On a target directory
cargo-crush has never tracked, that is a guess: if you alternate commands that
need different variants, `cargo crush --keep 1 gc` keeps one more per group.

`--verbose` tells what was kept for other commands:

```console
cargo-crush: kept 42 unit(s) still used by other commands: `build`
     Crushed nothing: 497 unit(s) in use, 2 profile dir(s) checked
```

### Safety

- Before deleting, cargo-crush takes cargo's own locks on the profile directory
  (`.cargo-lock`, `.cargo-build-lock`, `.cargo-artifact-lock`). If another
  cargo, e.g. rust-analyzer, holds them for more than 3 seconds, cleanup of
  that directory is skipped.
- Both target directory layouts are supported: the classic one
  (`deps/`, `.fingerprint/`, `build/<pkg>-<hash>/`) and the newer
  `build/<pkg>/<hash>/` one.
- On Windows, cleanup skips directory junctions and other reparse points
  during scanning. Keep the target directory on a regular filesystem path.
- If Windows locks an artifact, cargo-crush reports the failure and keeps
  the unit in its history. Close the program or debugger and run
  `cargo crush gc` again. A failed removal adds nothing to the reported
  space savings.
- `--dry-run` previews cleanup without deleting files or updating history.

## Limitations

- **rust-analyzer** builds are not tracked, only the age rule applies to them.
  If it uses other features than your terminal builds, its copies may be
  crushed and rebuilt. Give it its own directory:
  `"rust-analyzer.cargo.targetDir": true`.
- If several units produce identical copies of an artifact, cargo-crush
  keeps all matches. If none matches, it keeps the newest copy of each
  unit of that package, as `gc` does.
- On Windows, MSVC debug symbols (`.pdb`) and import libraries (`.dll.lib`)
  follow their build unit. The space estimate excludes files with other
  hard links and files whose allocation size could not be read.
- `--message-format=short`/`human` disables tracking: the command just runs.

## Reducing what gets built in the first place

cargo-crush removes what is stale; these make every build smaller and faster:

```toml
# Cargo.toml (workspace) or ~/.cargo/config.toml
[profile.dev]
debug = "line-tables-only"   # backtraces keep file:line

[profile.dev.package."*"]
debug = false                # no debug info for dependencies
```

And merge integration tests into one binary: every file in `tests/` is linked
as a separate executable embedding all dependencies. Use
`tests/it/main.rs` with `mod foo; mod bar;` instead.
