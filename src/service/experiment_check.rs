//! `etna experiment check`: a checklist that catches the common ways an
//! experiment's results end up wrong without anything failing loudly.
//!
//! Static checks read the test files, the workloads and the store:
//! - every test resolves: its workload, capability, mutations, and every
//!   `${param}` and `Match` guard its steps use;
//! - the store is healthy: no aborted trials, every trial recorded, every
//!   found bug carries a counterexample, every mutation was detected.
//!
//! With `run`, two checks execute the workloads, into a scratch store (the
//! experiment's own store is never written):
//! - the unmutated program passes every property a mutation test uses, so a
//!   failure under a mutation can be blamed on the mutation;
//! - each recorded counterexample, replayed on the unmutated program through
//!   the workload's `test` capability, passes there. If it fails there too,
//!   the bug was already in the code, not introduced by the mutation.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::{Arc, Mutex},
};

use serde_json::Value;

use crate::{
    driver::{self, metric_matches, task_to_strings},
    error_context::Context as _,
    experiment::{ExperimentMetadata, InputSource, Mode, Test},
    manager::Manager,
    open_pbt_format::Outcome,
    store::{Metric, Store},
    workload::{Capability, Step, Workload},
};

/// What `etna experiment check` looks at.
#[derive(Debug, Clone)]
pub struct CheckOptions {
    /// Test file stems; all of the experiment's tests when empty.
    pub tests: Vec<String>,
    /// The `--params` the experiment is run with, so placeholders they
    /// supply aren't reported as missing.
    pub params: Vec<(String, String)>,
    /// Also run the checks that build and execute workloads.
    pub run: bool,
    /// Counterexamples replayed per task, at most.
    pub max_replays: usize,
}

impl Default for CheckOptions {
    fn default() -> Self {
        Self {
            tests: vec![],
            params: vec![],
            run: true,
            max_replays: 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Verdict {
    Passed,
    /// Nothing is broken, but something needs a look or more work.
    Todo,
    Failed,
}

#[derive(Debug, Clone)]
pub struct Finding {
    pub verdict: Verdict,
    pub check: &'static str,
    pub message: String,
}

#[derive(Debug, Default)]
pub struct CheckReport {
    pub findings: Vec<Finding>,
}

impl CheckReport {
    fn push(&mut self, verdict: Verdict, check: &'static str, message: impl Into<String>) {
        self.findings.push(Finding {
            verdict,
            check,
            message: message.into(),
        });
    }

    pub fn count(&self, verdict: Verdict) -> usize {
        self.findings
            .iter()
            .filter(|f| f.verdict == verdict)
            .count()
    }

    /// The worst verdict, which decides the exit code.
    pub fn verdict(&self) -> Verdict {
        self.findings
            .iter()
            .map(|f| f.verdict)
            .max()
            .unwrap_or(Verdict::Passed)
    }
}

const RESOLVE: &str = "tests resolve";
const STORE: &str = "store";
const BASE: &str = "base program";
const CROSSCHECK: &str = "cross-check";

/// A test file's tests, or why it couldn't be read.
type TestFile = (String, anyhow::Result<Vec<Test>>);

pub fn check_experiment(
    mgr: &Manager,
    experiment: &ExperimentMetadata,
    options: &CheckOptions,
) -> anyhow::Result<CheckReport> {
    let mut report = CheckReport::default();
    let params: HashMap<String, String> = options.params.iter().cloned().collect();

    let names = if options.tests.is_empty() {
        super::experiment::list_tests(&experiment.path)?
            .into_iter()
            .map(|t| t.name)
            .collect()
    } else {
        options.tests.clone()
    };
    if names.is_empty() {
        report.push(
            Verdict::Todo,
            RESOLVE,
            "no test files in tests/; add a workload or create a test",
        );
        return Ok(report);
    }
    let files: Vec<TestFile> = names
        .into_iter()
        .map(|name| {
            let path = experiment
                .path
                .join("tests")
                .join(&name)
                .with_extension("json");
            let tests = std::fs::read_to_string(&path)
                .with_context(|| format!("can't read {}", path.display()))
                .and_then(|text| {
                    serde_json::from_str::<Vec<Test>>(&text)
                        .with_context(|| format!("can't parse {}", path.display()))
                });
            (name, tests)
        })
        .collect();

    let mut workloads: BTreeMap<String, Option<Workload>> = BTreeMap::new();
    let mut load = |name: &str| -> Option<Workload> {
        workloads
            .entry(name.to_string())
            .or_insert_with(|| driver::load_workload(experiment, name).ok())
            .clone()
    };

    let tests = check_tests_resolve(experiment, &files, &params, &mut load, &mut report);

    let mut store = Store::new(experiment.store.clone())?;
    store.load_metrics()?;
    check_store(&tests, &store.metrics, &mut report);

    if options.run {
        let _lock = super::experiment::lock_experiment_run(mgr, experiment)?;
        check_base_passes(experiment, &tests, &params, &mut report);
        check_crosscheck(
            experiment,
            &tests,
            &store.metrics,
            &params,
            options.max_replays,
            &mut load,
            &mut report,
        );
    }

    Ok(report)
}

fn capability_of(mode: &Mode) -> Capability {
    match mode {
        Mode::Solve => Capability::Solve,
        Mode::Sample { .. } => Capability::Sample,
        Mode::Test { .. } | Mode::Cross { .. } => Capability::Test,
        Mode::Shrink { .. } => Capability::Shrink,
    }
}

/// The workload whose steps a test runs (the consumer, for Cross).
fn primary_workload(test: &Test) -> &str {
    match &test.mode {
        Mode::Cross { consumer, .. } => &consumer.workload,
        _ => &test.workload,
    }
}

/// Params the driver supplies to every trial step itself.
fn builtin_params(mode: &Mode) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = [
        "language",
        "workload",
        "workload_path",
        "mode",
        "timeout",
        "mutations",
        "experiment",
        "hash",
        "seed",
        "shrink_budget",
    ]
    .into_iter()
    .map(String::from)
    .collect();
    match mode {
        Mode::Test { .. } => {
            names.insert("inputs".into());
        }
        Mode::Shrink { .. } => {
            names.insert("counterexample".into());
        }
        Mode::Cross { .. } => {
            for n in [
                "inputs",
                "producer_language",
                "producer_workload",
                "producer_workload_path",
            ] {
                names.insert(n.into());
            }
        }
        _ => {}
    }
    names
}

fn used_params(steps: &[Step]) -> BTreeSet<String> {
    steps
        .iter()
        .flat_map(|s| s.placeholders().into_iter().chain(s.guards()))
        .collect()
}

/// Report on every test file, and return the tests that resolved: the
/// later checks only look at those, since a test that doesn't resolve can't
/// be matched against the store or run meaningfully.
fn check_tests_resolve(
    experiment: &ExperimentMetadata,
    files: &[TestFile],
    params: &HashMap<String, String>,
    load: &mut impl FnMut(&str) -> Option<Workload>,
    report: &mut CheckReport,
) -> Vec<(String, Test)> {
    let mut resolved = Vec::new();
    for (file, tests) in files {
        let tests = match tests {
            Ok(tests) => tests,
            Err(e) => {
                report.push(
                    Verdict::Failed,
                    RESOLVE,
                    format!("tests/{file}.json: {e:#}"),
                );
                continue;
            }
        };
        let mut problems = Vec::new();
        for test in tests {
            let problems_before = problems.len();
            let wl_name = primary_workload(test);
            let mut names = vec![wl_name.to_string()];
            if let Mode::Cross { producer, .. } = &test.mode {
                names.push(producer.workload.clone());
            }
            let mut loaded = Vec::new();
            for name in &names {
                match load(name) {
                    Some(w) => loaded.push(w),
                    None => problems.push(format!(
                        "workload '{name}' is not in {}/workloads (or its steps.json is broken)",
                        experiment.path.display()
                    )),
                }
            }
            let Some(workload) = loaded.first() else {
                continue;
            };
            let workload = workload.clone();

            let project = driver::workload_project(
                &workload.dir,
                &workload.language,
                &driver::experiment_custom_languages(experiment),
            );
            match project {
                Ok(project) => {
                    let known: BTreeSet<String> = marauders::list_variations(&project)
                        .into_iter()
                        .flat_map(|v| v.variants)
                        .collect();
                    for m in &test.mutations {
                        if !known.contains(m) {
                            problems.push(format!(
                                "mutation '{m}' is not a variant in workload '{wl_name}'"
                            ));
                        }
                    }
                }
                Err(e) if !test.mutations.is_empty() => problems.push(format!(
                    "can't list the mutations of workload '{wl_name}': {e:#}"
                )),
                Err(_) => {}
            }

            let cap = capability_of(&test.mode);
            let Ok(steps) = workload.steps.capability(cap) else {
                problems.push(format!(
                    "workload '{wl_name}' has no '{cap}' capability, which {} mode needs",
                    test.mode.name()
                ));
                continue;
            };

            let mut supplied = builtin_params(&test.mode);
            supplied.extend(params.keys().cloned());
            supplied.extend(test.params.iter().flatten().map(|(k, _)| k.clone()));

            // Build and setup steps see only the base params and the task's
            // strategy, not the other task fields.
            let mut build_supplied: BTreeSet<String> = [
                "workload_path".to_string(),
                "producer_workload_path".to_string(),
            ]
            .into();
            build_supplied.extend(params.keys().cloned());
            build_supplied.extend(test.params.iter().flatten().map(|(k, _)| k.clone()));
            let build_used = used_params(&workload.steps.setup)
                .into_iter()
                .chain(used_params(&workload.steps.build))
                .collect::<BTreeSet<_>>();
            let tasks: Vec<BTreeSet<String>> = if test.tasks.is_empty() {
                vec![BTreeSet::new()]
            } else {
                test.tasks
                    .iter()
                    .map(|t| task_to_strings(t).into_keys().collect())
                    .collect()
            };
            for name in build_used.iter().filter(|n| !build_supplied.contains(*n)) {
                if name == "strategy" {
                    let missing = tasks.iter().filter(|t| !t.contains(name)).count();
                    if missing > 0 {
                        problems.push(format!(
                            "workload '{wl_name}': a build step uses ${{strategy}}, which \
                             {missing} of {} task(s) don't supply",
                            tasks.len()
                        ));
                    }
                    continue;
                }
                problems.push(format!(
                    "workload '{wl_name}': a build step uses ${{{name}}}, which build steps \
                     never receive (only workload_path, the task's strategy and --params / \
                     test params)"
                ));
            }

            let used = used_params(steps);
            for name in &used {
                if supplied.contains(name) {
                    continue;
                }
                let missing = tasks.iter().filter(|t| !t.contains(name)).count();
                if missing > 0 {
                    problems.push(format!(
                        "workload '{wl_name}' {cap} step uses ${{{name}}}, which {missing} of {} \
                         task(s) don't supply (it would be passed through literally)",
                        tasks.len()
                    ));
                }
            }
            if problems.len() == problems_before {
                resolved.push((file.clone(), test.clone()));
            }
        }
        if problems.is_empty() {
            let tasks: usize = tests.iter().map(|t| t.tasks.len()).sum();
            report.push(
                Verdict::Passed,
                RESOLVE,
                format!(
                    "tests/{file}.json ({} test(s), {tasks} task(s))",
                    tests.len()
                ),
            );
        } else {
            problems.dedup();
            for p in problems {
                report.push(Verdict::Failed, RESOLVE, format!("tests/{file}.json: {p}"));
            }
        }
    }
    resolved
}

/// A test's task, in the string form metrics carry it.
fn tasks_of(test: &Test) -> Vec<HashMap<String, String>> {
    if test.tasks.is_empty() {
        vec![HashMap::new()]
    } else {
        test.tasks.iter().map(task_to_strings).collect()
    }
}

fn describe_task(task: &HashMap<String, String>) -> String {
    let mut parts: Vec<_> = task.iter().map(|(k, v)| format!("{k}={v}")).collect();
    parts.sort();
    if parts.is_empty() {
        "(no task fields)".into()
    } else {
        parts.join(" ")
    }
}

fn matching<'a>(
    metrics: &'a [Metric],
    test: &Test,
    task: &HashMap<String, String>,
    mutations: &Vec<String>,
) -> Vec<&'a Metric> {
    let producer = match &test.mode {
        Mode::Cross { producer, .. } => Some(producer),
        _ => None,
    };
    metrics
        .iter()
        .filter(|m| {
            metric_matches(
                m,
                None,
                Some(primary_workload(test)),
                Some(mutations),
                task,
                Some(test.timeout),
                None,
                Some(test.mode.name()),
                producer,
            )
            .is_some()
        })
        .collect()
}

fn outcome(m: &Metric) -> Outcome {
    Outcome::of(m.data.get("status").and_then(Value::as_str))
}

fn counterexample(m: &Metric) -> Option<String> {
    match m.data.get("counterexample")? {
        Value::Null => None,
        Value::String(s) if s.trim().is_empty() => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// Per mutated program (workload and mutation set) across every solve-mode
/// test: trials recorded, trials that found the bug, and the strategies and
/// properties that tried.
#[derive(Default)]
struct MutantTally {
    trials: usize,
    found: usize,
    strategies: BTreeSet<String>,
    properties: BTreeSet<String>,
}

fn mutant_tallies(
    tests: &[(String, Test)],
    metrics: &[Metric],
) -> BTreeMap<(String, Vec<String>), MutantTally> {
    let mut tallies: BTreeMap<(String, Vec<String>), MutantTally> = BTreeMap::new();
    for (_, test) in tests {
        if test.mutations.is_empty() || !matches!(test.mode, Mode::Solve) {
            continue;
        }
        let mut key_mutations = test.mutations.clone();
        key_mutations.sort();
        let tally = tallies
            .entry((test.workload.clone(), key_mutations))
            .or_default();
        for task in tasks_of(test) {
            let ms = matching(metrics, test, &task, &test.mutations);
            tally.trials += ms.iter().filter(|m| outcome(m) != Outcome::Aborted).count();
            tally.found += ms
                .iter()
                .filter(|m| outcome(m) == Outcome::FoundBug)
                .count();
            if !ms.is_empty() {
                tally.strategies.extend(task.get("strategy").cloned());
                tally.properties.extend(task.get("property").cloned());
            }
        }
    }
    tallies
}

fn check_store(tests: &[(String, Test)], metrics: &[Metric], report: &mut CheckReport) {
    let before = report.findings.len();
    let mut checked_tasks = 0;
    let tallies = mutant_tallies(tests, metrics);
    let never_detected = |test: &Test| {
        let mut m = test.mutations.clone();
        m.sort();
        tallies
            .get(&(test.workload.clone(), m))
            .is_some_and(|t| t.found == 0)
    };
    for ((workload, mutations), t) in &tallies {
        if t.trials > 0 && t.found == 0 {
            report.push(
                Verdict::Todo,
                STORE,
                format!(
                    "{workload} mutations {mutations:?}: never detected, in {} trial(s) across \
                     {} strateg(ies) and {} propert(ies); it may be equivalent to the \
                     unmutated program, or no property reaches it",
                    t.trials,
                    t.strategies.len().max(1),
                    t.properties.len().max(1)
                ),
            );
        }
    }
    for (file, test) in tests {
        for task in tasks_of(test) {
            checked_tasks += 1;
            let what = format!(
                "tests/{file}.json {} {} mutations {:?}",
                primary_workload(test),
                describe_task(&task),
                test.mutations
            );
            let ms = matching(metrics, test, &task, &test.mutations);
            let aborted: Vec<_> = ms
                .iter()
                .filter(|m| outcome(m) == Outcome::Aborted)
                .collect();
            if let Some(first) = aborted.first() {
                let error = first
                    .data
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("no error recorded");
                let error: String = error
                    .lines()
                    .next()
                    .unwrap_or("")
                    .chars()
                    .take(160)
                    .collect();
                report.push(
                    Verdict::Failed,
                    STORE,
                    format!("{what}: {} aborted trial(s), first: {error}", aborted.len()),
                );
            }
            let trials: BTreeSet<u64> = ms
                .iter()
                .filter_map(|m| m.data.get("trial").and_then(Value::as_u64))
                .collect();
            if trials.len() < test.trials {
                report.push(
                    Verdict::Todo,
                    STORE,
                    format!(
                        "{what}: {} of {} trial(s) recorded; run the experiment to finish it",
                        trials.len(),
                        test.trials
                    ),
                );
                continue;
            }
            let found: Vec<_> = ms
                .iter()
                .filter(|m| outcome(m) == Outcome::FoundBug)
                .collect();
            // A mutant no strategy ever detects is reported once, above;
            // per task, only a miss on a mutant others did detect.
            if !test.mutations.is_empty()
                && matches!(test.mode, Mode::Solve)
                && found.is_empty()
                && aborted.is_empty()
                && !never_detected(test)
            {
                report.push(
                    Verdict::Todo,
                    STORE,
                    format!(
                        "{what}: no trial found the bug in {} trial(s); the mutation may be \
                         unreachable from this property or the budget too small",
                        trials.len()
                    ),
                );
            }
            let without = found.iter().filter(|m| counterexample(m).is_none()).count();
            if without > 0 {
                report.push(
                    Verdict::Todo,
                    STORE,
                    format!(
                        "{what}: {without} found bug(s) have no counterexample, so they \
                         can't be cross-checked"
                    ),
                );
            }
        }
    }
    if report.findings.len() == before {
        report.push(
            Verdict::Passed,
            STORE,
            format!(
                "{} metric(s) across {checked_tasks} task(s): none aborted, all trials recorded",
                metrics.len()
            ),
        );
    }
}

/// Run `test` into a scratch store and return what it recorded, along with
/// the run's error if it had one (its metrics are still worth reading).
pub(crate) fn probe(
    experiment: &ExperimentMetadata,
    test: &Test,
    params: &HashMap<String, String>,
) -> anyhow::Result<(Vec<Metric>, Option<anyhow::Error>)> {
    let scratch = tempfile::tempdir().context("Failed to create a scratch store")?;
    let mut mgr = Manager::load()?;
    mgr.set_store_path(scratch.path().join("store.jsonl"))?;
    let mgr = Arc::new(Mutex::new(mgr));
    let result = driver::run_experiment(mgr.clone(), test, experiment, false, false, params, None);
    let metrics = mgr.lock().unwrap().require_store()?.metrics.clone();
    Ok((metrics, result.err()))
}

fn check_base_passes(
    experiment: &ExperimentMetadata,
    tests: &[(String, Test)],
    params: &HashMap<String, String>,
    report: &mut CheckReport,
) {
    // Every (workload, task) a Solve-mode mutation test uses, once.
    let mut by_workload: BTreeMap<String, (Test, Vec<HashMap<String, Value>>)> = BTreeMap::new();
    for (_, test) in tests {
        if !matches!(test.mode, Mode::Solve) || test.mutations.is_empty() {
            continue;
        }
        let entry = by_workload
            .entry(test.workload.clone())
            .or_insert_with(|| (test.clone(), vec![]));
        for task in &test.tasks {
            if !entry.1.contains(task) {
                entry.1.push(task.clone());
            }
        }
    }
    if by_workload.is_empty() {
        report.push(
            Verdict::Passed,
            BASE,
            "no solve-mode mutation tests to check against the base program",
        );
        return;
    }

    for (workload, (template, tasks)) in by_workload {
        let probe_test = Test {
            workload: workload.clone(),
            trials: 1,
            timeout: template.timeout,
            mutations: vec![],
            mode: Mode::Solve,
            params: template.params.clone(),
            tasks: tasks.clone(),
        };
        let (metrics, error) = match probe(experiment, &probe_test, params) {
            Ok(r) => r,
            Err(e) => {
                report.push(
                    Verdict::Failed,
                    BASE,
                    format!("{workload}: couldn't run: {e:#}"),
                );
                continue;
            }
        };
        let mut failures = 0;
        for task in tasks.iter().map(task_to_strings) {
            let ms = matching(&metrics, &probe_test, &task, &vec![]);
            if let Some(m) = ms.iter().find(|m| outcome(m) == Outcome::FoundBug) {
                failures += 1;
                report.push(
                    Verdict::Failed,
                    BASE,
                    format!(
                        "{workload} {}: fails on the unmutated program{}; failures under its \
                         mutations can't be attributed to them",
                        describe_task(&task),
                        counterexample(m)
                            .map(|c| format!(" (counterexample {c})"))
                            .unwrap_or_default()
                    ),
                );
            } else if ms.is_empty() || ms.iter().any(|m| outcome(m) == Outcome::Aborted) {
                failures += 1;
                report.push(
                    Verdict::Failed,
                    BASE,
                    format!(
                        "{workload} {}: didn't run on the unmutated program{}",
                        describe_task(&task),
                        error
                            .as_ref()
                            .map(|e| format!(": {e:#}"))
                            .unwrap_or_default()
                    ),
                );
            }
        }
        if failures == 0 {
            report.push(
                Verdict::Passed,
                BASE,
                format!(
                    "{workload}: all {} propert(ies) pass on the unmutated program",
                    tasks.len()
                ),
            );
        }
    }
}

/// What replaying one counterexample on the unmutated program showed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Replay {
    /// It passes there: the mutation caused the failure.
    Confirmed,
    /// It fails there too: the bug was already in the code.
    Preexisting,
    /// It couldn't be replayed, for the reason given.
    Unavailable(String),
}

/// The counterexamples of one (workload, task, mutations) and their replays.
#[derive(Debug)]
pub(crate) struct CrossGroup {
    pub(crate) workload: String,
    pub(crate) task: HashMap<String, String>,
    pub(crate) mutations: Vec<String>,
    /// `None` when the workload has no `test` capability to replay with.
    pub(crate) replays: Option<Vec<(String, Replay)>>,
    /// Distinct counterexamples (beyond `max_replays`) not replayed.
    pub(crate) skipped: usize,
    pub(crate) found: usize,
}

impl CrossGroup {
    fn describe(&self) -> String {
        format!(
            "{} {} mutations {:?}",
            self.workload,
            describe_task(&self.task),
            self.mutations
        )
    }
}

/// The store record of a replay, so later checks and runs reuse it instead
/// of replaying again. Its mode, `crosscheck`, keeps it out of every
/// result selection.
pub(crate) fn crosscheck_record(group: &CrossGroup, cex: &str, replay: &Replay) -> Option<Metric> {
    let status = match replay {
        Replay::Confirmed => "confirmed",
        Replay::Preexisting => "preexisting",
        Replay::Unavailable(_) => return None,
    };
    let mut data = serde_json::Map::new();
    data.insert("workload".into(), group.workload.clone().into());
    data.insert("mutations".into(), serde_json::json!(group.mutations));
    for (k, v) in &group.task {
        data.insert(k.clone(), v.clone().into());
    }
    data.insert("mode".into(), "crosscheck".into());
    data.insert("counterexample".into(), cex.into());
    data.insert("status".into(), status.into());
    data.insert("timestamp".into(), chrono::Utc::now().to_rfc3339().into());
    Some(Metric {
        data,
        hash: String::new(),
    })
}

/// A replay already recorded in the store, if any.
fn recorded_replay(
    metrics: &[Metric],
    workload: &str,
    task: &HashMap<String, String>,
    mutations: &Vec<String>,
    cex: &str,
) -> Option<Replay> {
    metrics.iter().rev().find_map(|m| {
        metric_matches(
            m,
            None,
            Some(workload),
            Some(mutations),
            task,
            None,
            None,
            Some("crosscheck"),
            None,
        )?;
        if counterexample(m).as_deref() != Some(cex) {
            return None;
        }
        match m.data.get("status").and_then(Value::as_str) {
            Some("confirmed") => Some(Replay::Confirmed),
            Some("preexisting") => Some(Replay::Preexisting),
            _ => None,
        }
    })
}

/// Replay the counterexamples `metrics` record for `tests` on the unmutated
/// program, through the workload's `test` capability, at most `max_replays`
/// per task. Replays already recorded in `metrics` are reused.
pub(crate) fn crosscheck(
    experiment: &ExperimentMetadata,
    tests: &[Test],
    metrics: &[Metric],
    params: &HashMap<String, String>,
    max_replays: usize,
    load: &mut impl FnMut(&str) -> Option<Workload>,
) -> Vec<CrossGroup> {
    let mut groups = Vec::new();
    let mut seen: BTreeSet<(String, String, String)> = BTreeSet::new();
    for test in tests {
        if test.mutations.is_empty() || matches!(test.mode, Mode::Cross { .. }) {
            continue;
        }
        let wl = primary_workload(test).to_string();
        let Some(workload) = load(&wl) else { continue };
        for (task_value, task) in test.tasks.iter().zip(tasks_of(test)) {
            let mut cexs: Vec<String> = matching(metrics, test, &task, &test.mutations)
                .into_iter()
                .filter(|m| outcome(m) == Outcome::FoundBug)
                .filter_map(counterexample)
                .collect();
            cexs.sort();
            cexs.dedup();
            cexs.retain(|c| seen.insert((wl.clone(), describe_task(&task), c.clone())));
            if cexs.is_empty() {
                continue;
            }
            let found = cexs.len();
            let mut group = CrossGroup {
                workload: wl.clone(),
                task: task.clone(),
                mutations: test.mutations.clone(),
                replays: None,
                skipped: 0,
                found,
            };
            if workload.steps.capability(Capability::Test).is_err() {
                groups.push(group);
                continue;
            }
            group.skipped = found.saturating_sub(max_replays);
            cexs.truncate(max_replays);
            let mut replays = Vec::new();
            for cex in cexs {
                if let Some(r) = recorded_replay(metrics, &wl, &task, &test.mutations, &cex) {
                    replays.push((cex, r));
                    continue;
                }
                let replay = Test {
                    workload: wl.clone(),
                    trials: 1,
                    timeout: test.timeout,
                    mutations: vec![],
                    mode: Mode::Test {
                        inputs: InputSource::Inline(vec![cex.clone()]),
                    },
                    params: test.params.clone(),
                    tasks: vec![task_value.clone()],
                };
                let verdict = match probe(experiment, &replay, params) {
                    Err(e) => Replay::Unavailable(format!("{e:#}")),
                    Ok((ms, error)) => {
                        let ms = matching(&ms, &replay, &task, &vec![]);
                        if ms.iter().any(|m| outcome(m) == Outcome::FoundBug) {
                            Replay::Preexisting
                        } else if ms.is_empty() || ms.iter().any(|m| outcome(m) == Outcome::Aborted)
                        {
                            Replay::Unavailable(
                                error
                                    .map(|e| format!("{e:#}"))
                                    .unwrap_or_else(|| "the replay recorded no result".into()),
                            )
                        } else {
                            Replay::Confirmed
                        }
                    }
                };
                replays.push((cex, verdict));
            }
            group.replays = Some(replays);
            groups.push(group);
        }
    }
    groups
}

fn check_crosscheck(
    experiment: &ExperimentMetadata,
    tests: &[(String, Test)],
    metrics: &[Metric],
    params: &HashMap<String, String>,
    max_replays: usize,
    load: &mut impl FnMut(&str) -> Option<Workload>,
    report: &mut CheckReport,
) {
    let tests: Vec<Test> = tests.iter().map(|(_, t)| t.clone()).collect();
    let groups = crosscheck(experiment, &tests, metrics, params, max_replays, load);
    if groups.is_empty() {
        report.push(
            Verdict::Passed,
            CROSSCHECK,
            "no recorded counterexamples to cross-check",
        );
    }
    // A workload without a `test` capability: one line for the workload,
    // not one per task.
    let mut unreplayable: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for group in groups.iter().filter(|g| g.replays.is_none()) {
        let e = unreplayable.entry(group.workload.as_str()).or_default();
        e.0 += group.found;
        e.1 += 1;
    }
    for (workload, (found, tasks)) in &unreplayable {
        report.push(
            Verdict::Todo,
            CROSSCHECK,
            format!(
                "{workload}: no `test` capability, so its {found} counterexample(s) across \
                 {tasks} task(s) can't be replayed on the unmutated program"
            ),
        );
    }
    for group in &groups {
        let what = group.describe();
        let Some(replays) = &group.replays else {
            continue;
        };
        let mut confirmed = 0;
        for (cex, replay) in replays {
            match replay {
                Replay::Confirmed => confirmed += 1,
                Replay::Preexisting => report.push(
                    Verdict::Failed,
                    CROSSCHECK,
                    format!(
                        "{what}: counterexample {cex} also fails on the unmutated program, so \
                         this bug was already there"
                    ),
                ),
                Replay::Unavailable(why) => report.push(
                    Verdict::Todo,
                    CROSSCHECK,
                    format!("{what}: couldn't replay {cex}: {why}"),
                ),
            }
        }
        if confirmed > 0 {
            report.push(
                Verdict::Passed,
                CROSSCHECK,
                format!(
                    "{what}: {confirmed} counterexample(s) pass on the unmutated program{}",
                    if group.skipped > 0 {
                        format!(
                            " ({} more not replayed; raise --max-replays)",
                            group.skipped
                        )
                    } else {
                        String::new()
                    }
                ),
            );
        }
    }
}
