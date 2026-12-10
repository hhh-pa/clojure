# Issue #278: Migrate Python and Shell Tooling to Go

Issue: https://github.com/hhh-pa/clojure/issues/278
Reference implementation: https://github.com/hhh-pa/clojure/pull/272

## 1. Goal

Replace every tracked repository `.py` and `.sh` tooling script with a Go
command under `scripts/ci/go`. Preserve the existing command contracts,
observable output, generated artifacts, error handling, and CI integration.
Do not retain Python or shell wrappers around the Go commands.

The inventory at spec time contains 12 scripts:

| Existing script | Required behavior |
|---|---|
| `scripts/bench/hot-text/hot_text.py` | Parse Callgrind profiles and emit stable linker-order scripts, including archive members and Rust symbol mangling |
| `scripts/bench/hot-text/layout_db.py` | Build the per-program AOT layout database from sources, profiles, and optional symbol sizes |
| `scripts/bench/hot-text/merge_run_layout.py` | Merge interpreter-only profiles after the shared-profile block without changing shared order |
| `scripts/bench/hot-text/regen-run.sh` | Build and profile interpreter workloads, generate the interpreter order, and restore the previous order on every exit |
| `scripts/bench/hot-text/regen-aot.sh` | Build and profile AOT workloads and corpus, generate the AOT order and layout table, and restore embedded inputs on every exit |
| `scripts/bench/hot-text/run.sh` | Preserve the repository-root convenience entry point and `--aot` option |
| `scripts/bench/perf-207/run.py` | Run the selected recipe cases, compare normalized output, report elapsed time, and fail on mismatches/timeouts |
| `scripts/ci/setup-instrumentation.sh` | Provision/validate Intel Pin and `inscount.so`, verify the kit checksum, and export the same paths |
| `docs/spec/fence-4b-macroexpand/probes/jvm-matrix/run.sh` | Compile and run the JVM matrix probe with a selected Java executable and ASM dependency |
| `docs/spec/t1174/probes/probe.sh` | Run the pinned T1174 JVM probes, collect output, and report expected exit statuses |
| `docs/spec/t1174/s7-corpus/normalize.py` | Normalize JVM REPL transcripts using the pinned prompt/banner rules |
| `rust/crates/clj-reader/tests/corpus/regen.sh` | Regenerate the JVM oracle corpus and cross-check report while preserving raw outputs |

This list is the scope boundary. Do not migrate inline shell in workflow
steps or unrelated developer scripts as part of this issue.

## 2. Invariants and Non-Goals

1. **Behavioral compatibility:** Existing arguments, defaults, environment
   variables, stdout/stderr purpose, exit status, generated files, and
   deterministic ordering remain equivalent unless explicitly noted here.
2. **Safe regeneration:** Commands that temporarily replace checked-in
   linker inputs restore their original bytes and permissions on success,
   failure, and interruption paths where cleanup can run. Commands must
   not leave temporary build/profile artifacts in the repository.
3. **No shell/Python delegation:** Go commands may invoke required external
   tools (Cargo, Valgrind, Java, compiler, Pin, etc.) directly, but may not
   call Python or shell implementations as hidden helpers.
4. **No unrelated runtime changes:** Evaluator, AOT, VM, value, and other
   runtime behavior is out of scope. PR #272 is a reference for the Go
   ports, not a license to import its unrelated runtime changes.
5. **No CI weakening:** Existing Rust and Go checks remain enabled with
   their current coverage, complexity, safety, and correctness thresholds.
6. **Toolchain compatibility:** Go code must build and test using the Go
   version specified by `scripts/ci/go/go.mod` and the repository's existing
   Go workflow setup.

## 3. User-Observable Scenarios

### 3.1 Hot-text regeneration

- Given a checkout with the same workloads, profiles, compiler, and
  toolchain, when the Go hot-text commands generate linker order files,
  then the output is deterministic and preserves the existing order rules,
  including stable tie ordering, symbol globbing, archive member handling,
  shared-vs-interpreter-only ordering, and per-program layout records.
- Given regeneration fails after temporarily blanking an embedded linker
  order or layout database, when the command exits, then the original
  checked-in inputs are restored and the diagnostic identifies the failed
  command/phase.
- Given the existing run entry point is called with no arguments, an
  output path, or `--aot`, when regeneration runs, then it chooses the
  same workspace/output defaults as the current shell entry point.

### 3.2 Benchmark and instrumentation tools

- Given the four pinned perf-207 cases and resources, when the Go command
  runs, then it checks output with the same per-line trailing-whitespace
  normalization, reports each selected case and elapsed seconds, and exits
  nonzero on a mismatch, runtime error, or timeout.
- Given a valid cached Pin kit and tool, when setup runs, then it reuses
  the installation and exports the same absolute paths.
- Given the kit is missing or invalid, when setup runs, then it downloads
  with retries, checks SHA-256 before extraction, builds the instrumentation
  tool, validates both executables, and exports paths only after validation.
  Missing prerequisites and failed commands return nonzero with actionable
  diagnostics.

### 3.3 Oracle and corpus utilities

- Given the configured Java executable and probe sources, when the JVM
  matrix command runs, then it compiles and executes the same default and
  interpreted modes with clearly labeled output.
- Given the T1174 oracle jars and probe files, when probe/corpus commands
  run, then they preserve the existing classpath, expected exit-code
  reporting, output locations, oracle checks, and cross-check results.
- Given a piped JVM transcript, when the Go normalizer processes it, then
  it removes only the pinned Clojure banner, prompt-only lines, prompts,
  and `Full report at:` lines, preserving all other bytes and line order.

### 3.4 Repository callers

- Given CI, release packaging, or documented developer workflows invoke
  these tools, when the migration lands, then they invoke the Go commands
  directly and no longer require these `.py` or `.sh` files.
- Given a clean repository checkout, when the tracked `.py`/`.sh` inventory
  is checked, then none of the 12 files above remain.

## 4. Technical Design

1. Implement the functionality in the existing `scripts/ci/go` module,
   using focused commands and internal packages consistent with its
   existing structure.
2. Keep pure parsing, ordering, normalization, and comparison behavior
   testable without system tools or network access. Inject command execution,
   filesystem roots, and environment where needed for deterministic tests.
3. Implement orchestration in Go using argument-vector process execution,
   explicit working directories, captured logs, and scoped temporary
   directories. Avoid shell evaluation of paths or arguments.
4. Preserve same-directory and external-tool assumptions explicitly:
   Cargo workspace discovery, Valgrind/Callgrind outputs, nm archive
   parsing, GNU/Linux instrumentation, JVM classpaths, and corpus paths.
5. Update workflow invocations, documentation, and source comments to name
   the Go command. Keep historical evidence understandable; do not rewrite
   archived findings where old command names describe how measurements
   were originally produced.
6. Delete the old `.py`/`.sh` files only after their Go replacement and
   caller updates are covered by tests.

## 5. TDD and Verification Plan

### 5.1 Go tests

Add or extend tests in `scripts/ci/go` to cover:

- Callgrind parsing, symbol mangling, archive member resolution, deterministic
  linker-script generation, layout token/profile parsing, and shared-profile
  merge ordering.
- Argument parsing and repository/workspace/output path defaults for all
  orchestration commands.
- Restoration of original files and modes on success/failure, including
  missing previous layout files.
- Perf-207 output normalization, case filtering, process errors, and timeout.
- Instrumentation cache hit, invalid/missing artifact, checksum mismatch,
  failed build, final validation, and environment export, using fake tools.
- JVM matrix arguments/output labels, T1174 expected exit statuses, corpus
  regeneration/cross-check process failures, and transcript normalization
  edge cases.

Tests for external tools must use temporary directories and fake executables;
unit tests must not download tools, require Pin/Valgrind/Java, or mutate the
checkout's real linker/layout inputs.

### 5.2 Local checks

- `cd scripts/ci/go && go test ./...`
- `cd scripts/ci/go && go vet ./...`
- Relevant Rust corpus/test checks for changed `rust/` test integration,
  plus the repository Rust quality gates when Rust paths or workflow gates
  are changed.
- Linux integration checks for both hot-text regeneration paths, the Pin
  setup path, and the JVM/corpus utilities where their external prerequisites
  are available. Generated artifacts must be compared deterministically with
  committed or independently generated expected outputs.
- Search all tracked paths and callers to verify no in-scope `.py` or `.sh`
  implementation remains and no active documentation/workflow references a
  deleted command.

## 6. CI Impact

This changes Go commands and tests, CI and release workflow invocations,
benchmark orchestration, oracle tooling, and Rust corpus test support.
`go test ./...` is required. The Rust workflow must continue to run for
`scripts/ci/**` and affected `rust/**` / workflow paths. The Linux
`h2h-cpu-mem` and release regeneration steps exercise the hot-text commands;
the relevant Rust test/quality gates remain mandatory. No relaxation to
quality thresholds and no Rust runtime change are intended.
