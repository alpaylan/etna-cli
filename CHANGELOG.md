# Changelog

## Unreleased

### New

- Setup and build steps may use `${strategy}` and `Match` on it. Such
  steps run before a task, with its strategy, and only when they resolve
  to other commands than the ones that last ran, so a strategy no task
  uses is never built. Workloads whose setup and build steps don't use the
  strategy build once per test, up front, as before. See PROTOCOL.md.

## 0.2.0

This release changes several behaviours that earlier versions got wrong
silently, so results and scripts may differ from 0.1.x. The changes to
check first are under **Behaviour changes**.

### Behaviour changes

- **`experiment run` fails when a task fails.** It still runs every task and
  test, then exits non-zero with a list of the failures. 0.1.x logged them
  and exited 0.
- **`experiment new --overwrite`** only replaces an existing etna experiment
  (a directory with `etna.toml`) or an empty directory, and moves it to
  `$ETNA_HOME/trash/` instead of deleting it. Experiment and workload names
  must be a single path component.
- **A step whose `${name}` nothing supplies is refused** at run time.
  0.1.x ran it with the placeholder as literal text.
- **`etna-server` only answers loopback origins** (and VS Code webviews),
  and rejects requests whose `Host` isn't loopback.
- **`visualize --stat all`** (the default) is NaN for a group in which a
  mutant trial finished without finding the bug, as it was already for
  timeouts. 0.1.x averaged such trials in as if they had found the bug.
- **Stored results that 0.1.x matched wrongly are no longer reused.** A
  stored metric counts as an earlier run of a test only if its mutation set
  equals the test's. 0.1.x let a baseline run (`mutations: []`) stand in for
  every mutated test, so those were skipped as already done; rerunning
  resumes them.
- Results that 0.1.x recorded twice (a non-zero exit with a result line)
  are recorded once.
- Every metric records `etna_version`, `workload_commit` and
  `workload_dirty`.

### New

- `etna experiment compare`: survival analysis across strategies. Solve
  rates with Wilson intervals, Kaplan–Meier medians with bootstrap
  intervals, the stratified log-rank test per pair, task-by-task tallies,
  and Kaplan–Meier curves as CSV and SVG.
- `etna experiment check`: a checklist for silently wrong results, covering
  tests that don't resolve, aborted or missing trials, undetected mutants,
  properties that fail on the unmutated program, and bugs already in the
  code before the mutation. Exits 0, 2 or 1.
- `etna experiment run --crosscheck`: replays found bugs on the unmutated
  program after the run and records the verdicts.
- `test` mode hands a workload its inputs as the same `(s1 s2 ...)`
  s-expression list as cross mode (0.1.x wrote a JSON array), so a
  workload's cross-mode consumer can serve as its `test` capability, which
  is what cross-checking replays through.
- `etna experiment visualize --stat partial`: the censored median for
  partly solved groups, plus `solved` and `trials` columns in the raw CSV.
- `${seed}` in steps: a reproducible per-trial seed, recorded in the
  metric, and set with `--params seed=N`.
- `etna workload build` and `etna workload test` (#55).
- Setup steps with `"once": true` run once per workload checkout (#21).
- `workload add` suggests close catalog names (#53), and accepts a commit
  SHA as `--ref` (#28).
- On timeout, a result line a runner prints after SIGTERM is kept (#29).
- `--params build_timeout=SECONDS` caps setup and build steps (default
  two hours).

### Fixed

- Mutations in custom-language workloads were invisible to marauders unless the
  workload shipped its own `marauder.toml`.
- Test-file string params reached commands with their JSON quotes.
- Cross mode could loop forever on zero-duration samples; non-s-expression
  samples corrupted the consumer's input.
- Cancelling a job now kills the running trial.
- Two runs of one experiment no longer apply mutations concurrently.
- The server no longer saves a stale experiment registry over the CLI's,
  panics on a poisoned lock, or blocks its workers on git.
- `workload add` clones each workload once (partially) instead of twice
  (#19).
- Assorted panics in visualize, the store endpoints and `etna analyze`.
