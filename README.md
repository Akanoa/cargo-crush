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

```sh
cargo install --git https://gitlab.com/akanoa-test/cargo-crush.git
```

Requires Rust 1.89 or later to build (it uses `File::try_lock`). Linux and other
Unix systems only.

To use it for every cargo command:

```sh
alias cargo=cargo-crush
```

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
```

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
   unit by inode, since cargo hardlinks them.
2. **Group.** Every unit in the profile directory is identified by
   *package + targets + mode*: e.g. `serde lib-serde full` or
   `myapp test-integration-test-api full`. `check` (rmeta only) and `build`
   copies are different identities, so alternating `cargo check` and
   `cargo test` never causes rebuilds.
3. **Crush.** In each group touched by the build, every hash the build did not
   use is deleted: old dependency versions, artifacts from old toolchains,
   previous versions of test executables.
4. **Age.** Units not used for `--max-age` days are deleted, whatever they are.
   The last use of each unit is recorded in `<profile>/.crush-state.json`.
5. **Incremental.** Incremental caches cannot be mapped to units, so per crate
   name the caches touched by this build plus the `--keep-incremental` most
   recent ones are kept.

Nothing is deleted if the build failed (the set of used units is then
incomplete).

`test`, `bench` and `run` are split in two: a tracked build (`--no-run` /
`build`), the cleanup, then your original command with the terminal untouched,
so test colors and interactive programs behave as usual. The second cargo
invocation finds everything fresh and costs a fraction of a second.

`gc` has no build to learn from: in each group it keeps the most recently used
unit and deletes the others, and that unit is also spared by the age rule, so a
project untouched for months is never emptied.

### Safety

- Before deleting, cargo-crush takes cargo's own locks on the profile directory
  (`.cargo-lock`, `.cargo-build-lock`, `.cargo-artifact-lock`). If another
  cargo, e.g. rust-analyzer, holds them for more than 3 seconds, cleanup of
  that directory is skipped.
- Both target directory layouts are supported: the classic one
  (`deps/`, `.fingerprint/`, `build/<pkg>-<hash>/`) and the newer
  `build/<pkg>/<hash>/` one.
- `--dry-run` shows everything before you trust it.

## Limitations

- **rust-analyzer** builds are not tracked, only the age rule applies to them.
  If it uses other features than your terminal builds, its copies may be
  crushed and rebuilt. Give it its own directory:
  `"rust-analyzer.cargo.targetDir": true`.
- If an uplifted artifact was copied instead of hardlinked (cross-filesystem
  target dir), its package is left alone.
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
