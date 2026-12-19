use std::{
    collections::HashMap,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
};

use marauders::CustomLanguage;
use rayon::iter::{IntoParallelRefIterator as _, ParallelIterator as _};
use serde_json::{Map, Value};
use std::time::{Duration, Instant};

use crate::{
    manager::Manager,
    open_pbt_format::Status,
    process::{run_command_tree, CommandOutput},
    store::{Metric, Store},
    workload::{Capability, Command, Step, Steps, Workload, WorkloadManifest},
};

use crate::error_context::Context;
use crate::experiment::{CexSource, ExperimentMetadata, InputSource, Mode, Target, Test};

type Object = Map<String, Value>;

/// Returned when a run stops because its job was cancelled. Callers that
/// collect per-task failures let this one through instead.
#[derive(Debug)]
pub(crate) struct Cancelled;
impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Job cancelled")
    }
}
impl std::error::Error for Cancelled {}

pub(crate) fn is_cancelled(e: &anyhow::Error) -> bool {
    e.downcast_ref::<Cancelled>().is_some()
}

pub(crate) fn check_cancelled(cancel_flag: &Option<Arc<RwLock<bool>>>) -> anyhow::Result<()> {
    if let Some(flag) = cancel_flag {
        if flag.read().map(|f| *f).unwrap_or(false) {
            tracing::info!("Job cancelled, stopping experiment");
            return Err(anyhow::Error::new(Cancelled));
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct RunConfig {
    pub(crate) experiment_name: String,
    pub(crate) experiment_hash: String,
    /// Primary target. For Cross, this is the consumer's (language, workload).
    pub(crate) language: String,
    pub(crate) workload: String,
    pub(crate) workload_dir: PathBuf,
    pub(crate) mutations: Vec<String>,
    pub(crate) task: HashMap<String, String>,
    pub(crate) trials: usize,
    pub(crate) timeout: f64,
    pub(crate) short_circuit: bool,
    pub(crate) parallel: bool,
    /// Base seed from `--params seed=N` (or the test's params); each trial's
    /// seed is derived from it. See [`trial_seed`].
    pub(crate) seed: Option<u64>,
    /// A seed to pass as is (`--params trial_seed=N`), for replaying one
    /// recorded trial; otherwise each trial's seed derives from `seed`.
    pub(crate) exact_seed: Option<u64>,
    pub(crate) mode: Mode,
    /// For Cross mode only: producer target + its on-disk path. None for other modes.
    pub(crate) producer: Option<TargetPath>,
    /// For Cross mode only: the consumer's `test` capability steps and tags.
    /// Realized per-batch with the input filepath injected as `${inputs}`.
    pub(crate) consumer_test: Option<ConsumerSteps>,
    /// Set by the job manager to stop the run; also kills a running trial.
    pub(crate) cancel_flag: Option<Arc<RwLock<bool>>>,
    /// Recorded in every metric: the etna version, and the commit of each
    /// workload (and whether it had uncommitted changes) the trial ran.
    pub(crate) provenance: Object,
}

/// Run `cmd` under `timeout`, killing it early if `run_config`'s job is
/// cancelled. A cancelled command becomes a [`Cancelled`] error and records
/// no metric, so the trial runs again when the experiment is resumed.
fn run_trial_command(
    cmd: std::process::Command,
    timeout: Duration,
    cancel_flag: &Option<Arc<RwLock<bool>>>,
    what: &dyn std::fmt::Display,
) -> anyhow::Result<CommandOutput> {
    let output = run_command_tree(cmd, timeout, cancel_flag.as_deref())
        .with_context(|| format!("Failed to run command '{what}'"))?;
    if output.cancelled {
        return Err(anyhow::Error::new(Cancelled));
    }
    Ok(output)
}

/// Where a `once` setup step records that it ran: under
/// `$ETNA_HOME/setup-done/`, keyed by the workload directory, its checked-out
/// commit and the command itself. So it runs again after the workload moves
/// to another commit, or the command changes, and `--params rerun_setup=1`
/// forces it. `None` when there's no etna home to write to.
fn setup_marker(build_dir: &Path, step: &Command) -> Option<PathBuf> {
    let home = crate::config::EtnaConfig::get_etna_dir().ok()?;
    let dir = build_dir
        .canonicalize()
        .unwrap_or_else(|_| build_dir.to_path_buf());
    let commit = crate::git_driver::source_state(&dir)
        .map(|(c, _)| c)
        .unwrap_or_default();
    let key = format!("{}\0{commit}\0{step}", dir.display());
    Some(
        home.join("setup-done")
            .join(format!("{:016x}", crate::fs_util::fnv1a64(key.as_bytes()))),
    )
}

/// Default cap on a single setup or build step, in seconds. Override with
/// `--params build_timeout=SECONDS`; `0` means no limit.
const DEFAULT_BUILD_TIMEOUT_SECS: f64 = 2.0 * 60.0 * 60.0;

fn build_timeout(params: &HashMap<String, String>) -> anyhow::Result<Duration> {
    let secs = match params.get("build_timeout") {
        None => DEFAULT_BUILD_TIMEOUT_SECS,
        Some(v) => v
            .parse::<f64>()
            .ok()
            .filter(|t| t.is_finite() && *t >= 0.0)
            .with_context(|| {
                format!("--params build_timeout must be a number of seconds, got '{v}'")
            })?,
    };
    // Duration::MAX overflows `Instant + Duration`; a century is "no limit".
    Ok(if secs == 0.0 {
        Duration::from_secs(100 * 365 * 24 * 60 * 60)
    } else {
        Duration::from_secs_f64(secs)
    })
}

#[derive(Debug, Clone)]
pub(crate) struct TargetPath {
    pub(crate) target: Target,
    /// Producer's language resolved at load time (from its `etna.toml`).
    /// Used for metric tagging; the filter only matches on workload.
    pub(crate) language: String,
    pub(crate) dir: PathBuf,
}

#[derive(Debug, Clone)]
pub(crate) struct ConsumerSteps {
    pub(crate) steps: Vec<Step>,
    pub(crate) tags: HashMap<String, Vec<String>>,
}

pub(crate) fn load_workload(
    experiment: &ExperimentMetadata,
    workload: &str,
) -> anyhow::Result<Workload> {
    let workload_path = experiment.workload_path(workload).ok_or_else(|| {
        anyhow::anyhow!(
            "Workload '{}' not found under '{}/workloads'",
            workload,
            experiment.path.display()
        )
    })?;

    let steps_path = workload_path.join("steps.json");
    let steps_json: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&steps_path)
            .with_context(|| format!("could not read steps at '{}'", steps_path.display()))?,
    )
    .with_context(|| format!("steps file at '{}' is invalid", steps_path.display()))?;
    let steps = Steps::from_value(&steps_json)
        .with_context(|| format!("failed to load steps from '{}'", steps_path.display()))?;

    let manifest = WorkloadManifest::read(&workload_path)?;

    Ok(Workload {
        name: manifest.name,
        language: manifest.language,
        dir: workload_path,
        properties: vec![],
        variations: vec![],
        strategies: vec![],
        steps,
    })
}

/// A test-file param as it is substituted into a command. A JSON string is
/// its contents: `Value::to_string` would keep the quotes and pass `"10"`.
fn param_value_to_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Non-string entries (e.g. `witnesses`) are metadata, not template params.
pub(crate) fn task_to_strings(
    task: &HashMap<String, serde_json::Value>,
) -> HashMap<String, String> {
    task.iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn metric_matches<'a>(
    m: &'a Metric,
    language: Option<&str>,
    workload: Option<&str>,
    mutations: Option<&Vec<String>>,
    task: &HashMap<String, String>,
    timeout: Option<f64>,
    trial: Option<usize>,
    mode: Option<&str>,
    producer: Option<&Target>,
) -> Option<&'a Metric> {
    let language_match = language.is_none_or(|l| {
        m.data
            .get("language")
            .is_some_and(|v| v.as_str() == Some(l))
    });
    let workload_match = workload.is_none_or(|w| {
        m.data
            .get("workload")
            .is_some_and(|v| v.as_str() == Some(w))
    });
    // The stored set must equal the requested one. A subset check made a
    // stored `[]` (the unmutated baseline) match every mutated test, and
    // `["a"]` match `["a", "b"]`, so those runs were skipped as done.
    let mutations_match = mutations.is_none_or(|muts| {
        m.data.get("mutations").is_some_and(|v| {
            v.as_array().is_some_and(|arr| {
                let stored: Option<std::collections::BTreeSet<&str>> =
                    arr.iter().map(|mv| mv.as_str()).collect();
                let wanted: std::collections::BTreeSet<&str> =
                    muts.iter().map(String::as_str).collect();
                stored.is_some_and(|stored| stored == wanted)
            })
        })
    });

    let task_match = task.iter().all(|(k, v)| {
        m.data
            .get(k)
            .is_some_and(|val| val.as_str() == Some(v.as_str()))
    });

    let timeout_match = timeout.is_none_or(|t| {
        m.data
            .get("timeout")
            .and_then(|v| v.as_f64())
            .is_some_and(|v| v >= t)
    });
    let trial_match = trial.is_none_or(|t| {
        m.data
            .get("trial")
            .and_then(|v| v.as_u64())
            .is_some_and(|v| v as usize == t)
    });
    let mode_match =
        mode.is_none_or(|name| m.data.get("mode").and_then(|v| v.as_str()) == Some(name));
    let producer_match = producer.is_none_or(|p| {
        m.data.get("producer_workload").and_then(|v| v.as_str()) == Some(p.workload.as_str())
    });

    if language_match
        && workload_match
        && mutations_match
        && task_match
        && timeout_match
        && trial_match
        && mode_match
        && producer_match
    {
        Some(m)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn task_completed(
    language: &str,
    workload: &str,
    mutations: &Vec<String>,
    task: &HashMap<String, String>,
    timeout: f64,
    trials: usize,
    short_circuit: bool,
    mode_name: &str,
    producer: Option<&Target>,
    metrics: &[Metric],
) -> bool {
    tracing::debug!(
        "Checking if task is completed for language '{}', workload '{}', mutations '{:?}', task '{:?}'",
        language, workload, mutations, task
    );
    let filtered_metrics = metrics
        .iter()
        .filter(|m| {
            metric_matches(
                m,
                Some(language),
                Some(workload),
                Some(mutations),
                task,
                None,
                None,
                Some(mode_name),
                producer,
            )
            .is_some()
        })
        .collect::<Vec<_>>();
    tracing::debug!(
        "Found {} matching metrics for the task",
        filtered_metrics.len()
    );

    let mut timed_out = false;
    (0..trials as u64).all(|i| {
        filtered_metrics
            .iter()
            .find(|m| m.data.get("trial").and_then(|v| v.as_u64()).map(|u| u == i) == Some(true))
            .and_then(|m| {
                tracing::trace!("Checking metric: {:?} for trial {}", m.data, i);
                if short_circuit {
                    if timed_out {
                        return Some(true);
                    }
                    if m.data
                        .get("status")
                        .is_some_and(|v| v.as_str() == Some(Status::TimedOut.to_string().as_str()))
                    {
                        timed_out = true;
                    }
                }
                m.data
                    .get("timeout")
                    .and_then(|v| v.as_f64())
                    .map(|t| t >= timeout)
            })
            == Some(true)
            || timed_out
    })
}

pub(crate) fn run(
    mgr: Arc<Mutex<Manager>>,
    run_config: &RunConfig,
    test_steps: &[Step],
    params: &mut HashMap<String, String>,
    tags: &HashMap<String, Vec<String>>,
    cancel_flag: Option<Arc<RwLock<bool>>>,
) -> anyhow::Result<()> {
    tracing::trace!("Running with config: {:?}", run_config);
    tracing::trace!("Run step: {:?}", test_steps);

    params.extend(run_config.task.clone());
    params.insert("language".to_string(), run_config.language.clone());
    params.insert("workload".to_string(), run_config.workload.clone());
    params.insert(
        "workload_path".to_string(),
        run_config.workload_dir.display().to_string(),
    );
    params.insert("mode".to_string(), run_config.mode.name().to_string());
    params.insert("timeout".to_string(), run_config.timeout.to_string());
    params.insert("mutations".to_string(), run_config.mutations.join(","));
    params.insert("experiment".to_string(), run_config.experiment_name.clone());
    params.insert("hash".to_string(), run_config.experiment_hash.clone());
    // How much a framework may shrink: `default` (its own cap), `none`, or
    // a number. Workloads pass it on, e.g. as ETNA_SHRINKS in a step's env.
    params
        .entry("shrink_budget".to_string())
        .or_insert_with(|| "default".to_string());
    if let Some(prod) = &run_config.producer {
        params.insert("producer_language".to_string(), prod.language.clone());
        params.insert(
            "producer_workload".to_string(),
            prod.target.workload.clone(),
        );
        params.insert(
            "producer_workload_path".to_string(),
            prod.dir.display().to_string(),
        );
    }

    tracing::trace!("Final params for step: {:?}", params);

    let test_steps = realize_steps(test_steps, params, tags)?;

    for step in &test_steps {
        tracing::trace!("Test step: {}", step);
    }

    let producer_target = run_config.producer.as_ref().map(|p| &p.target);

    let mut remaining_trials = vec![];
    {
        let mgr = mgr.lock().unwrap();
        let store = mgr.require_store()?;
        // Walk trials in order. With --short-circuit, a stored timeout
        // means every subsequent trial is treated as completed (because
        // the previous run skipped them after the first timeout). This
        // mirrors the short-circuit logic in `task_completed` so the
        // per-trial dedup doesn't re-queue trials that were
        // intentionally skipped.
        let mut prior_timeout = false;
        for i in 0..run_config.trials {
            if run_config.short_circuit && prior_timeout {
                // Every subsequent trial counts as already completed.
                continue;
            }
            let previous_metric = store.metrics.iter().find(|m| {
                metric_matches(
                    m,
                    Some(&run_config.language),
                    Some(&run_config.workload),
                    Some(&run_config.mutations),
                    &run_config.task,
                    Some(run_config.timeout),
                    Some(i),
                    Some(run_config.mode.name()),
                    producer_target,
                )
                .is_some()
            });

            match previous_metric {
                None => remaining_trials.push(i),
                Some(m) => {
                    if run_config.short_circuit
                        && m.data.get("status").and_then(|v| v.as_str())
                            == Some(Status::TimedOut.to_string().as_str())
                    {
                        prior_timeout = true;
                    }
                }
            }
        }
    }
    if remaining_trials.is_empty() {
        tracing::info!(
            "All trials for the current task with language '{}', workload '{}' and mutations '{:?}', task '{:?}' are already completed, skipping the run steps.",
            run_config.language,
            run_config.workload,
            run_config.mutations,
            run_config.task
        );
        return Ok(());
    } else {
        tracing::info!(
            "{} out of {} trials are remaining for the current task with language '{}', workload '{}', mutations '{:?}', task '{:?}'.",
            remaining_trials.len(),
            run_config.trials,
            run_config.language,
            run_config.workload,
            run_config.mutations,
            run_config.task
        );
    }
    if run_config.parallel {
        run_remaining_trials_parallel(
            mgr,
            run_config,
            test_steps,
            remaining_trials,
            params,
            tags,
            cancel_flag,
        )
    } else {
        run_remaining_trials_sequential(
            mgr,
            run_config,
            test_steps,
            remaining_trials,
            params,
            tags,
            cancel_flag,
        )
    }
}

/// Expand templates in `steps`, keeping the first error instead of
/// reporting only that some step failed.
fn realize_steps(
    steps: &[Step],
    params: &HashMap<String, String>,
    tags: &HashMap<String, Vec<String>>,
) -> anyhow::Result<Vec<Step>> {
    let mut out = Vec::new();
    for step in steps {
        out.extend(
            step.realize(params, tags)
                .with_context(|| format!("Failed to realize step '{step}'"))?,
        );
    }
    Ok(out)
}

/// Pick the command `step` resolves to, and refuse it if a `${name}` is
/// still in it: no task field, param or built-in supplied `name`, and the
/// command would otherwise run with the placeholder as literal text (a
/// property literally named `${property}`, say) and report misleading
/// results. `etna experiment check` reports these ahead of a run.
fn decide_resolved(
    step: &Step,
    params: &HashMap<String, String>,
    tags: &HashMap<String, Vec<String>>,
) -> anyhow::Result<Command> {
    let command = step.decide(params, tags)?;
    let unresolved = Step::Command {
        command: command.command.clone(),
        args: command.args.clone(),
        run_at: command.run_at.clone(),
        mitigation: None,
        env: command.env.clone(),
        once: false,
    }
    .placeholders();
    if !unresolved.is_empty() {
        anyhow::bail!(
            "'{command}' uses {}, which no task field, test param or --params supplies",
            unresolved
                .iter()
                .map(|n| format!("${{{n}}}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    }
    Ok(command)
}

/// Build the per-trial metric context shared across all modes.
fn build_context(run_config: &RunConfig, trial: usize) -> Object {
    let mut ctx = serde_json::json!({
        "language": run_config.language,
        "workload": run_config.workload,
        "experiment": run_config.experiment_name,
        "mutations": run_config.mutations,
        "trial": trial,
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "mode": run_config.mode.name(),
        "timeout": run_config.timeout,
    })
    .as_object()
    .unwrap()
    .to_owned();

    if let Some(prod) = &run_config.producer {
        ctx.insert(
            "producer_language".to_owned(),
            Value::String(prod.language.clone()),
        );
        ctx.insert(
            "producer_workload".to_owned(),
            Value::String(prod.target.workload.clone()),
        );
    }

    for (k, v) in &run_config.task {
        ctx.insert(k.to_owned(), Value::String(v.to_owned()));
    }
    ctx.extend(run_config.provenance.clone());

    ctx
}

const SEED_PLACEHOLDER: &str = "${seed}";

/// The seed for one trial: a deterministic function of the base seed
/// (`--params seed=N`, default 0) and everything that identifies the trial,
/// so rerunning a trial reproduces its seed, while different trials, tasks
/// and mutations get different ones. Kept below 2^31 so every framework can
/// take it as a non-negative 32-bit integer.
pub(crate) fn trial_seed(run_config: &RunConfig, trial: usize) -> u32 {
    let mut mutations = run_config.mutations.clone();
    mutations.sort();
    let mut task: Vec<_> = run_config.task.iter().collect();
    task.sort();
    let key = format!(
        "{}\0{}\0{}\0{:?}\0{:?}\0{}\0{}",
        run_config.seed.unwrap_or(0),
        run_config.language,
        run_config.workload,
        mutations,
        task,
        run_config.mode.name(),
        trial
    );
    (crate::fs_util::fnv1a64(key.as_bytes()) >> 33) as u32
}

/// Dispatch a single trial step to the appropriate per-mode runner.
fn dispatch_step(
    mgr: Arc<Mutex<Manager>>,
    run_config: &RunConfig,
    step: &Step,
    params: &HashMap<String, String>,
    tags: &HashMap<String, Vec<String>>,
    trial: usize,
) -> anyhow::Result<Status> {
    // A step that asks for `${seed}` gets this trial's seed, and the metric
    // records it, so the trial can be rerun exactly. Steps that don't ask
    // are left alone: recording a seed the framework never saw would claim a
    // reproducibility the run doesn't have.
    let mut context = build_context(run_config, trial);
    let seeded;
    let step = if step.contains(SEED_PLACEHOLDER) {
        let seed = run_config
            .exact_seed
            .unwrap_or_else(|| u64::from(trial_seed(run_config, trial)));
        let mut s = step.clone();
        s.replace(SEED_PLACEHOLDER, &seed.to_string());
        context.insert("seed".to_owned(), Value::from(seed));
        seeded = s;
        &seeded
    } else {
        step
    };

    let realized = decide_resolved(step, params, tags)?;
    tracing::trace!("step '{step}' is evaluated to '{realized}' with params: {params:?}");

    let cmd = std::process::Command::from(&realized);
    match &run_config.mode {
        Mode::Cross { .. } => run_cross(mgr, context, &realized, run_config, params, tags),
        Mode::Solve | Mode::Sample { .. } | Mode::Test { .. } | Mode::Shrink { .. } => {
            run_subprocess(mgr, context, cmd, &realized, run_config)
        }
    }
}

fn run_remaining_trials_sequential(
    mgr: Arc<Mutex<Manager>>,
    run_config: &RunConfig,
    test_steps: Vec<Step>,
    remaining_trials: Vec<usize>,
    params: &mut HashMap<String, String>,
    tags: &HashMap<String, Vec<String>>,
    cancel_flag: Option<Arc<RwLock<bool>>>,
) -> anyhow::Result<()> {
    for i in remaining_trials {
        check_cancelled(&cancel_flag)?;

        tracing::trace!("running trial {}", i);

        for step in &test_steps {
            let status = dispatch_step(mgr.clone(), run_config, step, params, tags, i)?;

            if status == Status::TimedOut {
                if run_config.short_circuit {
                    tracing::info!("Short-circuiting the experiment due to timeout");
                    return Ok(());
                } else {
                    tracing::info!("Process timed out, but short-circuit is not enabled, so continuing with the next trial");
                }
            }
        }
    }

    Ok(())
}

#[derive(Debug)]
struct EarlyStop;
impl std::fmt::Display for EarlyStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("early stop requested")
    }
}
impl std::error::Error for EarlyStop {}

fn run_remaining_trials_parallel(
    mgr: Arc<Mutex<Manager>>,
    run_config: &RunConfig,
    test_steps: Vec<Step>,
    remaining_trials: Vec<usize>,
    params: &mut HashMap<String, String>,
    tags: &HashMap<String, Vec<String>>,
    cancel_flag: Option<Arc<RwLock<bool>>>,
) -> anyhow::Result<()> {
    tracing::trace!(
        "Running remaining trials in parallel: {:?}",
        remaining_trials
    );
    let short_circuit = run_config.short_circuit;

    match remaining_trials
        .par_iter()
        .copied()
        .try_for_each(|i| -> anyhow::Result<()> {
            check_cancelled(&cancel_flag)?;

            tracing::trace!("running trial {}", i);

            for step in &test_steps {
                let status = dispatch_step(mgr.clone(), run_config, step, params, tags, i)?;

                if status == Status::TimedOut {
                    if short_circuit {
                        tracing::info!("Short-circuiting the experiment due to timeout");
                        return Err(anyhow::anyhow!(EarlyStop));
                    } else {
                        tracing::info!(
                            "Process timed out, but short-circuit is not enabled; continuing"
                        );
                    }
                }
            }

            Ok(())
        }) {
        // A short-circuit is the expected outcome of a timeout, as in the
        // sequential runner, not a failure.
        Err(e) if e.downcast_ref::<EarlyStop>().is_some() => Ok(()),
        other => other,
    }
}

/// Cross-mode runner: iterates `producer.sample` → `consumer.test` until timeout or FoundBug.
///
/// 1. Run the producer's sampler (passed in as `cmd`).
/// 2. Parse its stdout as a JSON array of `{time, value}` samples.
/// 3. Write the samples to a tempfile in s-expression form `(s1 s2 ...)`.
/// 4. Realize the consumer's `test` capability steps with `${inputs}` bound to the tempfile path.
/// 5. Run the consumer's test steps; the final step's stdout is the campaign-result JSON.
/// 6. Accumulate per-sample durations against the overall timeout; log FoundBug or keep going.
fn run_cross(
    mgr: Arc<Mutex<Manager>>,
    context: Object,
    step: &Command,
    run_config: &RunConfig,
    params: &HashMap<String, String>,
    tags: &HashMap<String, Vec<String>>,
) -> anyhow::Result<Status> {
    match run_cross_inner(mgr.clone(), context.clone(), step, run_config, params, tags) {
        Err(e) if !is_cancelled(&e) => {
            // Unparseable sampler or consumer output used to return without
            // recording anything, so the trial re-ran on every resume.
            tracing::error!("Cross-mode trial failed: {e:#}");
            let mut context = context;
            context.insert(
                "status".to_owned(),
                Value::String(Status::Aborted.to_string()),
            );
            context.insert("error".to_owned(), Value::String(format!("{e:#}")));
            let mut mgr = mgr.lock().unwrap();
            mgr.require_store_mut()?.push(Metric {
                data: context,
                hash: run_config.experiment_hash.clone(),
            })?;
            Ok(Status::Aborted)
        }
        other => other,
    }
}

fn run_cross_inner(
    mgr: Arc<Mutex<Manager>>,
    mut context: Object,
    step: &Command,
    run_config: &RunConfig,
    params: &HashMap<String, String>,
    _tags: &HashMap<String, Vec<String>>,
) -> anyhow::Result<Status> {
    let consumer = run_config
        .consumer_test
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("run_cross called without consumer_test in RunConfig"))?;

    let timeout = Duration::from_secs_f64(run_config.timeout);
    // `total_time` sums the durations the producer reports, which can stay
    // at zero (an empty batch, or zero-length samples), so the loop is also
    // bounded by wall-clock time, and each command gets only what is left.
    let deadline = Instant::now() + timeout;

    let mut total_time = Duration::default();
    let mut total_passed = 0;
    let mut total_discards = 0;
    let mut total_samples = 0;

    while total_time < timeout {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            tracing::info!(
                "Wall-clock timeout reached after {:?}, stopping the run",
                timeout
            );
            break;
        }
        tracing::debug!("sampling command: {}", step);
        let sampler = match run_trial_command(
            std::process::Command::from(step),
            remaining,
            &run_config.cancel_flag,
            step,
        ) {
            Err(e) if is_cancelled(&e) => return Err(e),
            other => other,
        };

        match sampler {
            Ok(output) => {
                if output.timed_out {
                    tracing::warn!(
                        "Sampler '{}' timed out after {:?}, stopping the run",
                        step,
                        timeout
                    );
                    break;
                }
                let status = output.status.ok_or_else(|| {
                    anyhow::anyhow!("sampler '{}' returned no status without timing out", step)
                })?;

                // The sampler's stdout is the sample array, not a result:
                // the cross-mode metric is recorded once the batch is tested.
                tracing::debug!("sampler stdout: {}", output.stdout.join("\n"));
                tracing::debug!("sampler stderr: {}", output.stderr.join("\n"));

                let stdout = output.stdout.join("\n");

                if !status.success() {
                    tracing::error!("Sampler '{}' failed with status: {}", step, status);
                    context.insert(
                        "status".to_owned(),
                        Value::String(Status::Aborted.to_string()),
                    );
                    context.insert(
                        "error".to_owned(),
                        Value::String(format!(
                            "sampler '{}' exited with status {}\nstderr: {}",
                            step,
                            status,
                            output.stderr.join("\n")
                        )),
                    );
                    let mut mgr = mgr.lock().unwrap();
                    mgr.require_store_mut()?.push(Metric {
                        data: context.clone(),
                        hash: run_config.experiment_hash.clone(),
                    })?;
                    return Ok(Status::Aborted);
                }

                let samples: Vec<serde_json::Value> = serde_json::from_str(&stdout)
                    .context(format!("Failed to parse output of command '{}'", step))?;

                // A sample without a value or time used to become the atom
                // `unknown` (or an unparseable duration); now it is an
                // error, which records the trial as aborted.
                let (durations, samples): (Vec<String>, Vec<String>) = samples
                    .into_iter()
                    .enumerate()
                    .map(|(i, s)| -> anyhow::Result<(String, String)> {
                        let duration = s
                            .get("time")
                            .and_then(|v| v.as_str())
                            .with_context(|| format!("sample {i} from '{step}' has no \"time\""))?;
                        let value = s.get("value").and_then(|v| v.as_str()).with_context(|| {
                            format!("sample {i} from '{step}' has no \"value\"")
                        })?;
                        Ok((duration.to_string(), sexp_item(value)))
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?
                    .into_iter()
                    .unzip();

                tracing::debug!("{} samples collected", samples.len());

                // write samples to a temporary file
                let mut temp_file =
                    tempfile::NamedTempFile::new().context("Failed to create temporary file")?;
                temp_file
                    .write_all(format!("({})", samples.join(" ")).as_bytes())
                    .context("Failed to write samples to temporary file")?;

                // Realize consumer's test steps with ${inputs} pointing at the tempfile.
                let mut cparams = params.clone();
                cparams.insert("inputs".to_string(), temp_file.path().display().to_string());

                tracing::debug!(
                    "Running consumer test for workload '{}/{}' with inputs at {}",
                    run_config.language,
                    run_config.workload,
                    temp_file.path().display()
                );

                let remaining = deadline.saturating_duration_since(Instant::now());
                let results = run_consumer_test(
                    &consumer.steps,
                    &cparams,
                    &consumer.tags,
                    remaining,
                    &run_config.cancel_flag,
                );
                if let Err(e) = &results {
                    if is_cancelled(e) {
                        return Err(results.unwrap_err());
                    }
                }

                let Ok(results) = results else {
                    tracing::error!("Failed to run consumer test");
                    let err = results.unwrap_err();
                    tracing::error!("error: {}", err);
                    context.insert(
                        "status".to_owned(),
                        Value::String(Status::Aborted.to_string()),
                    );
                    context.insert("error".to_owned(), Value::String(err.to_string()));
                    let mut mgr = mgr.lock().unwrap();
                    mgr.require_store_mut()?.push(Metric {
                        data: context.clone(),
                        hash: run_config.experiment_hash.clone(),
                    })?;
                    return Ok(Status::Aborted);
                };

                let status = results
                    .get("status")
                    .and_then(|v| serde_json::from_value::<Status>(v.clone()).ok())
                    .context("Failed to get 'status' from consumer output")?;

                let passed = results.get("tests").and_then(|v| v.as_u64()).unwrap_or(0) as usize;

                let discarded = results
                    .get("discarded")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0) as usize;

                let time_cutoff = if status == Status::FoundBug {
                    passed + discarded + 1
                } else {
                    passed + discarded
                };

                let mut timed_out_mid_batch = false;
                for (i, d) in durations.iter().take(time_cutoff).enumerate() {
                    let d = crate::duration::parse(d)
                        .with_context(|| format!("Failed to parse duration: {}", d))?;

                    total_time += d;

                    if total_time > timeout {
                        // these are approximate values, we divide by the time_cutoff to get the average
                        total_passed += passed * i / time_cutoff;
                        total_discards += discarded * i / time_cutoff;
                        total_samples += i;
                        timed_out_mid_batch = true;
                        tracing::info!("Timeout reached after {:?}, stopping the run", total_time);
                        break;
                    }
                }

                if !timed_out_mid_batch {
                    total_passed += passed;
                    total_discards += discarded;
                    total_samples += time_cutoff;
                }

                tracing::debug!(
                    "Total time for this batch: {:?}, total samples: {}",
                    total_time,
                    time_cutoff
                );
                if status == Status::FoundBug {
                    tracing::info!("Found a bug in the canonical serializer, stopping the run");

                    context.insert(
                        "status".to_owned(),
                        serde_json::Value::String(Status::FoundBug.to_string()),
                    );
                    context.insert(
                        "passed".to_owned(),
                        serde_json::Value::Number(total_passed.into()),
                    );
                    context.insert(
                        "discarded".to_owned(),
                        serde_json::Value::Number(total_discards.into()),
                    );
                    context.insert(
                        "tests".to_owned(),
                        serde_json::Value::Number((total_discards + total_passed + 1).into()),
                    );
                    context.insert(
                        "time".to_owned(),
                        serde_json::Value::String(format!("{}ns", total_time.as_nanos())),
                    );
                    context.insert(
                        "counterexample".to_owned(),
                        results
                            .get("counterexample")
                            .unwrap_or(&serde_json::Value::Null)
                            .clone(),
                    );
                    let mut mgr = mgr.lock().unwrap();
                    mgr.require_store_mut()?.push(Metric {
                        data: context.clone(),
                        hash: run_config.experiment_hash.clone(),
                    })?;

                    return Ok(Status::FoundBug);
                } else {
                    tracing::info!(
                        "No bugs found in this batch, continuing to the next batch if time allows"
                    );
                }
            }
            Err(err) => {
                tracing::error!("Failed to spawn child process: {}", err);
                context.insert(
                    "status".to_owned(),
                    serde_json::Value::String(Status::Aborted.to_string()),
                );
                context.insert("error".to_owned(), Value::String(err.to_string()));
                let mut mgr = mgr.lock().unwrap();
                mgr.require_store_mut()?.push(Metric {
                    data: context.clone(),
                    hash: run_config.experiment_hash.clone(),
                })?;

                return Ok(Status::Aborted);
            }
        }
    }

    tracing::info!(
        "Cross-language run completed in {:?} with {} samples",
        total_time,
        total_samples
    );
    context.insert(
        "status".to_owned(),
        serde_json::Value::String(Status::TimedOut.to_string()),
    );
    context.insert(
        "time".to_owned(),
        serde_json::Value::String(format!("{}ns", total_time.as_nanos())),
    );
    context.insert(
        "samples".to_owned(),
        serde_json::Value::Number(total_samples.into()),
    );
    context.insert(
        "passed".to_owned(),
        serde_json::Value::Number(total_passed.into()),
    );
    context.insert(
        "discarded".to_owned(),
        serde_json::Value::Number(total_discards.into()),
    );
    context.insert(
        "tests".to_owned(),
        serde_json::Value::Number((total_passed + total_discards).into()),
    );

    let mut mgr = mgr.lock().unwrap();
    mgr.require_store_mut()?.push(Metric {
        data: context.clone(),
        hash: run_config.experiment_hash.clone(),
    })?;

    Ok(Status::TimedOut)
}

/// One sample as an element of the `(s1 s2 ...)` list the consumer reads.
///
/// Samples are usually s-expressions already (`(Node 1 E E)`, `42`) and go in
/// as they are. Anything that isn't exactly one well-formed datum (several
/// atoms, unbalanced parentheses, an empty string) would split into several
/// inputs or corrupt the list, so it goes in as a string literal instead.
fn sexp_item(sample: &str) -> String {
    if is_single_sexp(sample) {
        sample.to_string()
    } else {
        let escaped = sample.replace('\\', "\\\\").replace('"', "\\\"");
        format!("\"{escaped}\"")
    }
}

/// Whether `s` is exactly one s-expression datum: an atom, a string, or a
/// balanced parenthesized list, with nothing else around it.
fn is_single_sexp(s: &str) -> bool {
    let s = s.trim();
    if s.is_empty() {
        return false;
    }
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escaped = false;
    let mut data = 0; // top-level data started
    let mut in_atom = false;
    for c in s.chars() {
        if in_string {
            match (escaped, c) {
                (true, _) => escaped = false,
                (false, '\\') => escaped = true,
                (false, '"') => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => {
                if depth == 0 {
                    data += 1;
                }
                in_atom = false;
                in_string = true;
            }
            '(' => {
                if depth == 0 {
                    data += 1;
                }
                in_atom = false;
                depth += 1;
            }
            ')' => {
                in_atom = false;
                depth -= 1;
                if depth < 0 {
                    return false;
                }
            }
            c if c.is_whitespace() => in_atom = false,
            _ => {
                if depth == 0 && !in_atom {
                    data += 1;
                }
                in_atom = true;
            }
        }
    }
    depth == 0 && !in_string && data == 1
}

/// Realize the consumer's `test` capability steps (with `${inputs}` already set in `params`),
/// execute them in order, and return the final step's stdout parsed as a campaign-result JSON.
fn run_consumer_test(
    steps: &[Step],
    params: &HashMap<String, String>,
    tags: &HashMap<String, Vec<String>>,
    timeout: Duration,
    cancel_flag: &Option<Arc<RwLock<bool>>>,
) -> anyhow::Result<Object> {
    let realized = realize_steps(steps, params, tags)?;

    let mut last_stdout: Option<String> = None;
    for step in &realized {
        let decided = decide_resolved(step, params, tags)?;
        let cmd = std::process::Command::from(&decided);
        tracing::debug!("Running consumer step: {}", decided);
        let output = run_trial_command(cmd, timeout, cancel_flag, &decided)
            .with_context(|| format!("Failed to run consumer step '{}'", decided))?;
        if output.timed_out {
            anyhow::bail!("consumer step '{}' timed out after {:?}", decided, timeout);
        }
        let status = output.status.ok_or_else(|| {
            anyhow::anyhow!(
                "consumer step '{}' returned no status without timing out",
                decided
            )
        })?;
        if !status.success() {
            anyhow::bail!(
                "consumer step '{}' exited with status {}: {}",
                decided,
                status,
                output.stderr.join("\n")
            );
        }
        last_stdout = Some(output.stdout.join("\n"));
    }

    let stdout =
        last_stdout.ok_or_else(|| anyhow::anyhow!("consumer test capability has no steps"))?;
    serde_json::from_str::<Object>(stdout.trim())
        .with_context(|| format!("Failed to parse consumer output as JSON: '{}'", stdout))
}

fn run_subprocess(
    mgr: Arc<Mutex<Manager>>,
    mut context: Object,
    cmd: std::process::Command,
    step: &Command,
    run_config: &RunConfig,
) -> anyhow::Result<Status> {
    tracing::debug!("Running command: {}", step);

    let output = run_trial_command(
        cmd,
        Duration::from_secs_f64(run_config.timeout),
        &run_config.cancel_flag,
        step,
    );

    tracing::trace!("metadata: {:?}", context);

    match output {
        Err(e) if is_cancelled(&e) => Err(e),
        Ok(output) if output.timed_out => {
            tracing::warn!("Process timed out after {} seconds", run_config.timeout);

            // The process group got SIGTERM and a grace period before
            // SIGKILL. A runner that catches SIGTERM can print its result in
            // that window (#29); keep it rather than dropping its counts.
            let logs = {
                let mut mgr = mgr.lock().unwrap();
                log_process_lines(
                    None,
                    &output.stdout,
                    &output.stderr,
                    mgr.require_store_mut()?,
                    &run_config.experiment_hash,
                    &context,
                )?
            };
            if !logs.is_empty() {
                let reported_timeout = logs.iter().any(|l| {
                    l.get("status").and_then(Value::as_str)
                        == Some(Status::TimedOut.to_string().as_str())
                });
                return Ok(if reported_timeout {
                    Status::TimedOut
                } else {
                    Status::Unknown
                });
            }

            context.insert(
                "status".to_owned(),
                Value::String(Status::TimedOut.to_string()),
            );
            let mut mgr = mgr.lock().unwrap();
            mgr.require_store_mut()?.push(Metric {
                data: context.clone(),
                hash: run_config.experiment_hash.clone(),
            })?;

            Ok(Status::TimedOut)
        }
        Ok(output) => {
            let status = output.status.ok_or_else(|| {
                anyhow::anyhow!("command '{}' returned no status without timing out", step)
            })?;
            if !status.success() {
                tracing::warn!("Command '{}' failed with status: {}", step, status);
            }
            let logs = {
                let mut mgr = mgr.lock().unwrap();
                log_process_lines(
                    Some(status),
                    &output.stdout,
                    &output.stderr,
                    mgr.require_store_mut()?,
                    &run_config.experiment_hash,
                    &context,
                )?
            };

            for log in &logs {
                tracing::debug!("log: {:?}", log);
            }

            // A successful process that emitted no recognizable metric line
            // otherwise records nothing, so the trial looks incomplete and is
            // re-run forever. Record an Aborted metric so it counts as
            // attempted. (A failing process already pushed one above.)
            if logs.is_empty() && status.success() {
                tracing::warn!(
                    "Command '{}' exited successfully but produced no recognizable metric output",
                    step
                );
                context.insert(
                    "status".to_owned(),
                    Value::String(Status::Aborted.to_string()),
                );
                context.insert(
                    "error".to_owned(),
                    Value::String(format!(
                        "command '{}' produced no recognizable metric output",
                        step
                    )),
                );
                let mut mgr = mgr.lock().unwrap();
                mgr.require_store_mut()?.push(Metric {
                    data: context.clone(),
                    hash: run_config.experiment_hash.clone(),
                })?;
                return Ok(Status::Aborted);
            }

            Ok(Status::Unknown)
        }
        Err(err) => {
            tracing::error!("Aborting! Failed to run command '{}': {}", step, err);

            context.insert(
                "status".to_owned(),
                Value::String(Status::Aborted.to_string()),
            );
            context.insert("error".to_owned(), Value::String(err.to_string()));

            let mut mgr = mgr.lock().unwrap();
            mgr.require_store_mut()?.push(Metric {
                data: context.clone(),
                hash: run_config.experiment_hash.clone(),
            })?;

            Ok(Status::Aborted)
        }
    }
}

/// Run one setup or build step in `build_dir` (or its own `run_at`) under
/// `timeout`, returning its exit status and captured output.
fn run_build_step(
    step: &Command,
    build_dir: &Path,
    timeout: Duration,
    cancel_flag: &Option<Arc<RwLock<bool>>>,
) -> anyhow::Result<(std::process::ExitStatus, String, String)> {
    let mut cmd = std::process::Command::from(step);
    if step.run_at.is_none() {
        cmd.current_dir(build_dir);
    }
    let output = run_trial_command(cmd, timeout, cancel_flag, step)?;
    let stdout = output.stdout.join("\n");
    let stderr = output.stderr.join("\n");
    if output.timed_out {
        anyhow::bail!(
            "'{step}' did not finish within {timeout:?} (raise it with --params build_timeout=SECONDS, 0 for no limit)\nstderr: {stderr}"
        );
    }
    let status = output
        .status
        .ok_or_else(|| anyhow::anyhow!("'{step}' returned no status without timing out"))?;
    Ok((status, stdout, stderr))
}

pub(crate) fn build(
    build_dir: &Path,
    setup_steps: &[Step],
    build_steps: &[Step],
    params: &HashMap<String, String>,
    tags: &HashMap<String, Vec<String>>,
    cancel_flag: &Option<Arc<RwLock<bool>>>,
) -> anyhow::Result<()> {
    let timeout = build_timeout(params)?;
    let setup_commands = resolve_build_steps(setup_steps, params, tags, "setup")?;
    run_setup_commands(build_dir, &setup_commands, params, timeout, cancel_flag)?;
    let build_commands = resolve_build_steps(build_steps, params, tags, "build")?;
    run_build_commands(build_dir, &build_commands, timeout, cancel_flag)
}

/// The commands `steps` (setup or build steps, named by `kind`) resolve to
/// under `params`: templates expanded and `Match` steps decided.
fn resolve_build_steps(
    steps: &[Step],
    params: &HashMap<String, String>,
    tags: &HashMap<String, Vec<String>>,
    kind: &str,
) -> anyhow::Result<Vec<Command>> {
    realize_steps(steps, params, tags)
        .with_context(|| format!("Failed to realize {kind} steps"))?
        .iter()
        .map(|step| decide_resolved(step, params, tags))
        .collect()
}

fn run_setup_commands(
    build_dir: &Path,
    setup_commands: &[Command],
    params: &HashMap<String, String>,
    timeout: Duration,
    cancel_flag: &Option<Arc<RwLock<bool>>>,
) -> anyhow::Result<()> {
    let rerun_setup = params
        .get("rerun_setup")
        .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"));
    tracing::info!("running check commands...");

    for step in setup_commands {
        tracing::debug!("running setup step: {}", step);

        let marker = if step.once {
            setup_marker(build_dir, step)
        } else {
            None
        };
        if let Some(marker) = &marker {
            if marker.exists() && !rerun_setup {
                tracing::info!("[✓] '{}' already ran for this checkout (once)", step);
                continue;
            }
        }

        let (status, stdout, stderr) = run_build_step(step, build_dir, timeout, cancel_flag)
            .context("Failed to execute setup command")?;
        if let (Some(marker), true) = (&marker, status.success()) {
            let recorded = marker
                .parent()
                .map(std::fs::create_dir_all)
                .transpose()
                .and_then(|_| std::fs::write(marker, step.to_string()));
            if let Err(e) = recorded {
                tracing::warn!("could not record that '{step}' ran: {e}");
            }
        }

        if !status.success() {
            tracing::info!("[✗] '{}' failed", step);
            if !stdout.trim().is_empty() {
                tracing::info!("--- check stdout ---\n{}", stdout.trim_end());
            }
            if !stderr.trim().is_empty() {
                tracing::info!("--- check stderr ---\n{}", stderr.trim_end());
            }
            anyhow::bail!("check command failed with status: {}", status);
        } else {
            tracing::info!("[✓] '{}' passed", step);
        }
    }
    tracing::info!("check commands are successfull.");
    Ok(())
}

fn run_build_commands(
    build_dir: &Path,
    build_commands: &[Command],
    timeout: Duration,
    cancel_flag: &Option<Arc<RwLock<bool>>>,
) -> anyhow::Result<()> {
    tracing::info!("running build commands...");

    for step in build_commands {
        tracing::debug!("running build step: {}", step);

        let (status, stdout, stderr) = run_build_step(step, build_dir, timeout, cancel_flag)
            .with_context(|| format!("Failed to execute build command '{}'", step))?;

        if !status.success() {
            tracing::info!("[✗] '{}' failed", step);
            tracing::debug!("stdout: {}", stdout);
            anyhow::bail!(
                "build command failed with status: {}\nstderr: {}",
                status,
                stderr
            );
        } else {
            tracing::info!("[✓] '{}' passed", step);
        }
    }
    tracing::info!("build commands are successfull.");

    Ok(())
}

const STRATEGY_PARAM: &str = "strategy";

/// Whether any of `steps` uses `${strategy}` or a `Match` on it.
fn uses_strategy(steps: &[Step]) -> bool {
    steps.iter().any(|step| {
        step.placeholders().contains(STRATEGY_PARAM) || step.guards().contains(STRATEGY_PARAM)
    })
}

/// The setup and build steps of one workload for one test group.
///
/// A group's params have no `strategy`; only its tasks do. So steps that use
/// `${strategy}`, directly or as a `Match` guard, run before each task
/// instead of once up front, realized with the group's params and that
/// task's strategy, and only when they resolve to other commands than the
/// ones that last ran here. Consecutive tasks needing the same build build
/// once, and a strategy no task asks for is never built. Setup steps that
/// don't use the strategy still run once up front; when no step does,
/// everything runs up front, as it always has.
struct WorkloadBuild<'a> {
    dir: &'a Path,
    steps: &'a Steps,
    setup_uses_strategy: bool,
    build_uses_strategy: bool,
    last: Option<LastBuild>,
}

/// The commands that last ran before a task, and their error if they
/// failed, so the tasks after it that need them don't run them again.
struct LastBuild {
    setup: Vec<Command>,
    build: Vec<Command>,
    error: Option<String>,
}

impl<'a> WorkloadBuild<'a> {
    fn new(dir: &'a Path, steps: &'a Steps) -> Self {
        Self {
            dir,
            steps,
            setup_uses_strategy: uses_strategy(&steps.setup),
            build_uses_strategy: uses_strategy(&steps.build),
            last: None,
        }
    }

    fn per_task(&self) -> bool {
        self.setup_uses_strategy || self.build_uses_strategy
    }

    /// Run the steps that don't depend on the task: all of them unless some
    /// use the strategy, then the setup steps if they don't.
    fn before_tasks(
        &self,
        params: &HashMap<String, String>,
        cancel_flag: &Option<Arc<RwLock<bool>>>,
    ) -> anyhow::Result<()> {
        let (setup, build_steps): (&[Step], &[Step]) =
            match (self.setup_uses_strategy, self.build_uses_strategy) {
                (false, false) => (&self.steps.setup, &self.steps.build),
                (false, true) => (&self.steps.setup, &[]),
                (true, _) => return Ok(()),
            };
        build(
            self.dir,
            setup,
            build_steps,
            params,
            &self.steps.tags,
            cancel_flag,
        )
    }

    /// Run the steps that depend on the strategy for a task with fields
    /// `task`, unless they resolve to the commands that ran last. With
    /// strategy-keyed setup steps, the build steps run again after them.
    fn before_task(
        &mut self,
        params: &HashMap<String, String>,
        task: &HashMap<String, String>,
        cancel_flag: &Option<Arc<RwLock<bool>>>,
    ) -> anyhow::Result<()> {
        if !self.per_task() {
            return Ok(());
        }
        let mut params = params.clone();
        let strategy = task.get(STRATEGY_PARAM);
        if let Some(strategy) = strategy {
            params.insert(STRATEGY_PARAM.to_string(), strategy.clone());
        }
        let what = format!(
            "workload '{}' for strategy '{}'",
            self.dir.display(),
            strategy.map_or("<none>", String::as_str)
        );
        let tags = &self.steps.tags;
        let timeout = build_timeout(&params)?;
        let setup = if self.setup_uses_strategy {
            resolve_build_steps(&self.steps.setup, &params, tags, "setup")
                .with_context(|| format!("Failed to resolve the setup steps of {what}"))?
        } else {
            vec![]
        };
        let build_commands = resolve_build_steps(&self.steps.build, &params, tags, "build")
            .with_context(|| format!("Failed to resolve the build steps of {what}"))?;

        if let Some(last) = &self.last {
            if last.setup == setup && last.build == build_commands {
                tracing::info!("build of {what} is the one that last ran, not rebuilding");
                return match &last.error {
                    None => Ok(()),
                    Some(e) => Err(anyhow::anyhow!(
                        "{e} (failed for an earlier task, not retried)"
                    )),
                };
            }
        }

        tracing::info!("building {what}");
        let outcome = run_setup_commands(self.dir, &setup, &params, timeout, cancel_flag)
            .and_then(|()| run_build_commands(self.dir, &build_commands, timeout, cancel_flag))
            .with_context(|| format!("Failed to build {what}"));
        self.last = match &outcome {
            Err(e) if is_cancelled(e) => None,
            _ => Some(LastBuild {
                setup,
                build: build_commands,
                error: outcome.as_ref().err().map(|e| format!("{e:#}")),
            }),
        };
        outcome
    }
}

/// Custom languages from the experiment's own marauders configuration, if
/// it has one.
pub(crate) fn experiment_custom_languages(experiment: &ExperimentMetadata) -> Vec<CustomLanguage> {
    match marauders::Project::new(&experiment.path, None) {
        Ok(project) => {
            tracing::trace!(
                "Using local marauders configuration at '{}'",
                experiment.path.display()
            );
            project
                .config
                .map(|cfg| cfg.custom_languages.clone())
                .unwrap_or_default()
        }
        Err(_) => vec![],
    }
}

/// The marauders project over a workload's sources: the files of its
/// language, which is where its mutations live.
///
/// A workload's own `marauder.toml` wins. Otherwise a custom language (one
/// defined in the experiment's config) is passed to marauders explicitly:
/// marauders' glob-only constructor knows no custom languages, so their
/// files were skipped and their mutations could be neither listed nor set.
#[allow(clippy::ptr_arg)] // marauders takes `&Vec`
pub(crate) fn workload_project(
    dir: &Path,
    language: &str,
    custom_languages: &Vec<CustomLanguage>,
) -> anyhow::Result<marauders::Project> {
    let lang = marauders::Language::name_to_language(language, custom_languages)
        .with_context(|| format!("language '{}' is not known or supported", language))?;
    if dir.join("marauder.toml").is_file() {
        return marauders::Project::new(dir, None);
    }
    if let marauders::Language::Custom(custom) = &lang {
        return marauders::Project::with_config(
            dir,
            marauders::ProjectConfig {
                custom_languages: vec![custom.clone()],
                ..Default::default()
            },
        );
    }
    let glob = format!("*.{}", lang.file_extension());
    marauders::Project::new(dir, Some(&glob))
}

pub(crate) fn run_experiment(
    mgr: Arc<Mutex<Manager>>,
    test: &Test,
    experiment: &ExperimentMetadata,
    short_circuit: bool,
    parallel: bool,
    cli_params: &HashMap<String, String>,
    cancel_flag: Option<Arc<RwLock<bool>>>,
) -> anyhow::Result<()> {
    tracing::info!(
        "Starting experiment '{}' with test: {:?}",
        experiment.name,
        test
    );
    // Snapshot the current version of the workload
    // tracing::trace!("snapshotting current version of the workload...");
    // git_driver::commit(
    //     &experiment.path,
    //     &format!("running experiment {} with test {}", experiment.name, test),
    // )?;

    let custom_languages = experiment_custom_languages(experiment);

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn aux(
        mgr: Arc<Mutex<Manager>>,
        test: &Test,
        experiment: &ExperimentMetadata,
        short_circuit: bool,
        parallel: bool,
        custom_languages: Vec<CustomLanguage>,
        cli_params: &HashMap<String, String>,
        cancel_flag: Option<Arc<RwLock<bool>>>,
    ) -> anyhow::Result<()> {
        // Primary target = where the property runs. For Cross this is the consumer; the
        // producer's sample capability is what we iterate each trial.
        let (primary_wl, producer_target): (String, Option<Target>) = match &test.mode {
            Mode::Cross { producer, consumer } => {
                (consumer.workload.clone(), Some(producer.clone()))
            }
            _ => (test.workload.clone(), None),
        };

        let workload: Workload = load_workload(experiment, &primary_wl)?;
        let primary_lang = workload.language.clone();
        let primary_dir = workload.dir.clone();

        // For Cross, also load the producer workload so we can pick its sample capability.
        let producer_workload: Option<Workload> = match &producer_target {
            Some(t) => Some(load_workload(experiment, &t.workload)?),
            None => None,
        };
        let producer_path: Option<TargetPath> = producer_workload.as_ref().and_then(|pw| {
            producer_target.as_ref().map(|t| TargetPath {
                target: t.clone(),
                language: pw.language.clone(),
                dir: pw.dir.clone(),
            })
        });

        // Apply marauders mutations to the primary target only.
        let mut project = workload_project(&primary_dir, &primary_lang, &custom_languages)?;
        marauders::reset_all(&mut project)?;
        // Record what produced the results before mutations dirty the tree.
        let mut provenance = Object::new();
        provenance.insert("etna_version".into(), env!("CARGO_PKG_VERSION").into());
        for (prefix, dir) in std::iter::once(("workload", &primary_dir)).chain(
            producer_path
                .as_ref()
                .map(|p| ("producer_workload", &p.dir)),
        ) {
            if let Some((commit, dirty)) = crate::git_driver::source_state(dir) {
                provenance.insert(format!("{prefix}_commit"), commit.into());
                provenance.insert(format!("{prefix}_dirty"), dirty.into());
            }
        }
        for variant in test.mutations.iter() {
            marauders::set_variant(&mut project, variant)?;
        }

        // Pick the capability steps that will be iterated each trial, and the tags used for
        // template expansion. For Cross, iterate producer.sample and pass consumer.test as
        // `consumer_test` in RunConfig (realized per-batch inside run_cross).
        let (iter_steps, iter_tags, _iter_dir): (Vec<Step>, HashMap<String, Vec<String>>, PathBuf) =
            match &test.mode {
                Mode::Solve => (
                    workload.steps.capability(Capability::Solve)?.clone(),
                    workload.steps.tags.clone(),
                    primary_dir.clone(),
                ),
                Mode::Sample { .. } => (
                    workload.steps.capability(Capability::Sample)?.clone(),
                    workload.steps.tags.clone(),
                    primary_dir.clone(),
                ),
                Mode::Test { .. } => (
                    workload.steps.capability(Capability::Test)?.clone(),
                    workload.steps.tags.clone(),
                    primary_dir.clone(),
                ),
                Mode::Shrink { .. } => (
                    workload.steps.capability(Capability::Shrink)?.clone(),
                    workload.steps.tags.clone(),
                    primary_dir.clone(),
                ),
                Mode::Cross { .. } => {
                    let pw = producer_workload.as_ref().unwrap();
                    let pp = producer_path.as_ref().unwrap();
                    (
                        pw.steps.capability(Capability::Sample)?.clone(),
                        pw.steps.tags.clone(),
                        pp.dir.clone(),
                    )
                }
            };

        let consumer_test = match &test.mode {
            Mode::Cross { .. } => Some(ConsumerSteps {
                steps: workload.steps.capability(Capability::Test)?.clone(),
                tags: workload.steps.tags.clone(),
            }),
            _ => None,
        };

        // Base params shared across all tasks.
        let mut base_params: HashMap<String, String> = HashMap::new();
        base_params.insert(
            "workload_path".to_string(),
            primary_dir.display().to_string(),
        );
        if let Some(pp) = &producer_path {
            base_params.insert(
                "producer_workload_path".to_string(),
                pp.dir.display().to_string(),
            );
        }

        if let Some(params_) = &test.params {
            for (key, value) in params_.iter() {
                tracing::trace!("Adding test parameter: {} = {}", key, value);
                base_params.insert(key.clone(), param_value_to_string(value));
            }
        }

        // CLI params override test.params (highest precedence)
        for (key, value) in cli_params.iter() {
            tracing::trace!("Applying CLI param: {} = {}", key, value);
            base_params.insert(key.clone(), value.clone());
        }

        // Resolve InputSource once for Test mode; keep the tempfile alive until we're done.
        let _input_tempfile: Option<tempfile::NamedTempFile> = match &test.mode {
            Mode::Test { inputs } => match inputs {
                InputSource::File(p) => {
                    base_params.insert("inputs".to_string(), p.display().to_string());
                    None
                }
                InputSource::Inline(items) => {
                    let mut tf = tempfile::NamedTempFile::new()
                        .context("Failed to create inputs tempfile")?;
                    // The same `(s1 s2 ...)` list cross mode hands its
                    // consumer, so one reader serves both: a workload's
                    // cross-mode consumer is its `test` capability.
                    let body = format!(
                        "({})",
                        items
                            .iter()
                            .map(|i| sexp_item(i))
                            .collect::<Vec<_>>()
                            .join(" ")
                    );
                    tf.write_all(body.as_bytes())
                        .context("Failed to write inputs tempfile")?;
                    base_params.insert("inputs".to_string(), tf.path().display().to_string());
                    Some(tf)
                }
            },
            _ => None,
        };

        // Resolve a non-FromTask counterexample once up-front. FromTask is resolved per-task below.
        let _cex_tempfile: Option<tempfile::NamedTempFile> = match &test.mode {
            Mode::Shrink { counterexample } => match counterexample {
                CexSource::Inline(s) => {
                    base_params.insert("counterexample".to_string(), s.clone());
                    None
                }
                CexSource::File(p) => {
                    let s = std::fs::read_to_string(p).with_context(|| {
                        format!("Failed to read counterexample file '{}'", p.display())
                    })?;
                    base_params.insert("counterexample".to_string(), s.trim().to_string());
                    None
                }
                CexSource::FromTask => None,
            },
            _ => None,
        };

        tracing::trace!(
            "Checking if all tasks for language '{}' and workload '{}' are already completed",
            primary_lang,
            primary_wl
        );

        {
            let mgr = mgr.lock().unwrap();
            let store = mgr.require_store()?;
            let mode_name = test.mode.name();
            let all_tasks_completed = test.tasks.iter().all(|task| {
                let task_strings = task_to_strings(task);
                task_completed(
                    &primary_lang,
                    &primary_wl,
                    &test.mutations,
                    &task_strings,
                    test.timeout,
                    test.trials,
                    short_circuit,
                    mode_name,
                    producer_target.as_ref(),
                    &store.metrics,
                )
            });

            if all_tasks_completed {
                tracing::info!(
                    "All tasks for the current test with language '{}', workload '{}' and mutations '{:?}' are already completed, skipping the build and run steps.",
                    primary_lang,
                    primary_wl,
                    test.mutations
                );
                return Ok(());
            } else {
                tracing::info!(
                    "Not all tasks for the current test with language '{}', workload '{}' and mutations '{:?}' are completed, proceeding with the build and run steps.",
                    primary_lang,
                    primary_wl,
                    test.mutations
                );
            }
        }

        let mut primary_build = WorkloadBuild::new(&primary_dir, &workload.steps);
        primary_build.before_tasks(&base_params, &cancel_flag)?;

        let mut producer_build = match (&producer_workload, &producer_path) {
            (Some(pw), Some(pp)) => Some(WorkloadBuild::new(&pp.dir, &pw.steps)),
            _ => None,
        };
        if let Some(producer_build) = &producer_build {
            producer_build.before_tasks(&base_params, &cancel_flag)?;
        }

        let experiment_hash = experiment.hash()?;

        let mut task_failures = Vec::new();
        for task in test.tasks.iter() {
            check_cancelled(&cancel_flag)?;

            let task_strings = task_to_strings(task);
            let mut params = base_params.clone();
            params.extend(task_strings.clone());

            // FromTask counterexample: pull from the task map.
            if let Mode::Shrink {
                counterexample: CexSource::FromTask,
            } = &test.mode
            {
                let Some(cex) = task_strings.get("counterexample").cloned() else {
                    tracing::error!("Task {:?} has no 'counterexample' to shrink", task_strings);
                    task_failures.push(format!(
                        "task {task_strings:?}: Shrink mode with CexSource::FromTask requires \
                         the task to have a 'counterexample' field"
                    ));
                    continue;
                };
                params.insert("counterexample".to_string(), cex);
            }

            // `seed` is the base for per-trial seeds, not a literal to
            // substitute, so take it out before steps are realized.
            // `trial_seed` replays one trial: its seed is used as given.
            let exact_seed = match params.remove("trial_seed") {
                None => None,
                Some(v) => match v.parse::<u64>() {
                    Ok(seed) => Some(seed),
                    Err(_) => {
                        task_failures.push(format!(
                            "task {task_strings:?}: --params trial_seed must be a non-negative integer, got '{v}'"
                        ));
                        continue;
                    }
                },
            };
            let seed = match params.remove("seed") {
                None => None,
                Some(v) => match v.parse::<u64>() {
                    Ok(seed) => Some(seed),
                    Err(_) => {
                        task_failures.push(format!(
                            "task {task_strings:?}: --params seed must be a non-negative integer, got '{v}'"
                        ));
                        continue;
                    }
                },
            };

            // Strategy-keyed builds, for a task that still has trials to run.
            let needs_build = primary_build.per_task()
                || producer_build.as_ref().is_some_and(WorkloadBuild::per_task);
            if needs_build {
                let done = {
                    let mgr = mgr.lock().unwrap();
                    task_completed(
                        &primary_lang,
                        &primary_wl,
                        &test.mutations,
                        &task_strings,
                        test.timeout,
                        test.trials,
                        short_circuit,
                        test.mode.name(),
                        producer_target.as_ref(),
                        &mgr.require_store()?.metrics,
                    )
                };
                let built = if done {
                    Ok(())
                } else {
                    primary_build
                        .before_task(&base_params, &task_strings, &cancel_flag)
                        .and_then(|()| match &mut producer_build {
                            Some(producer_build) => producer_build.before_task(
                                &base_params,
                                &task_strings,
                                &cancel_flag,
                            ),
                            None => Ok(()),
                        })
                };
                if let Err(e) = built {
                    if is_cancelled(&e) {
                        return Err(e);
                    }
                    tracing::error!("Failed to build for task {:?}: {:#}", task_strings, e);
                    task_failures.push(format!("task {task_strings:?}: {e:#}"));
                    continue;
                }
            }

            let run_config = RunConfig {
                experiment_name: experiment.name.clone(),
                experiment_hash: experiment_hash.clone(),
                language: primary_lang.clone(),
                workload: primary_wl.clone(),
                workload_dir: primary_dir.clone(),
                mutations: test.mutations.clone(),
                task: task_strings,
                trials: test.trials,
                timeout: test.timeout,
                short_circuit,
                parallel,
                seed,
                exact_seed,
                mode: test.mode.clone(),
                producer: producer_path.clone(),
                consumer_test: consumer_test.clone(),
                cancel_flag: cancel_flag.clone(),
                provenance: provenance.clone(),
            };

            let result = run(
                mgr.clone(),
                &run_config,
                &iter_steps,
                &mut params,
                &iter_tags,
                cancel_flag.clone(),
            );

            if let Err(e) = result {
                if is_cancelled(&e) {
                    return Err(e);
                }
                tracing::error!("Failed to run task {:?}: {:#}", run_config.task, e);
                task_failures.push(format!("task {:?}: {e:#}", run_config.task));
            }
        }

        if !task_failures.is_empty() {
            anyhow::bail!(
                "{} of {} task(s) failed:\n    {}",
                task_failures.len(),
                test.tasks.len(),
                task_failures.join("\n    ")
            );
        }

        Ok(())
    }

    let result = aux(
        mgr,
        test,
        experiment,
        short_circuit,
        parallel,
        custom_languages,
        cli_params,
        cancel_flag,
    );
    if let Err(e) = &result {
        tracing::error!("Experiment failed with error: {}", e);
    } else {
        tracing::info!("Experiment completed successfully");
    }

    let mut project = marauders::Project::new(&experiment.path, None)?;
    marauders::reset_all(&mut project)?;
    result
}

/// Record the metrics a finished process reported.
///
/// Every JSON object on stdout is a result line. On stderr, only objects with
/// a `status` field count, so structured logging on stderr isn't mistaken
/// for results. A process that exits non-zero but still reported a result
/// (some frameworks exit 1 when a property fails) is recorded by that
/// result alone; an `Aborted` metric is added only when it reported nothing,
/// so a trial never gets both.
/// Bytes of each stream kept for a bug found on the unmutated program.
const OUTPUT_KEEP: usize = 32 * 1024;

/// The last `max` bytes of `s`, on a char boundary, marked when cut.
fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    format!("[... {start} bytes cut ...]\n{}", &s[start..])
}

fn log_process_lines(
    status: Option<std::process::ExitStatus>,
    stdout_lines: &[String],
    stderr_lines: &[String],
    store: &mut Store,
    experiment_hash: &str,
    context: &Object,
) -> anyhow::Result<Vec<Object>> {
    let stdout = stdout_lines.join("\n");
    let stderr = stderr_lines.join("\n");
    tracing::debug!("stdout: {}", stdout);
    tracing::debug!("stderr: {}", stderr);

    let results = stdout_lines
        .iter()
        .filter_map(|line| serde_json::from_str::<Object>(line).ok())
        .chain(
            stderr_lines
                .iter()
                .filter_map(|line| serde_json::from_str::<Object>(line).ok())
                .filter(|json| json.contains_key("status")),
        )
        .collect::<Vec<_>>();

    let failed = status.filter(|status| !status.success());
    if let Some(status) = failed {
        tracing::error!("Process failed with status: {}", status);
        tracing::error!("stderr: {}", stderr);
    }

    let mut logs = Vec::new();
    for json in results {
        tracing::debug!("Found JSON object: {:?}", json);
        let mut merged = context.clone();
        // Drop task-specified docs counterexample; keep runtime data only.
        merged.remove("counterexample");
        // Runtime JSON should win over context defaults when keys overlap.
        merged.extend(json);
        // A bug "found" on the unmutated program is either an unknown bug
        // or a false positive. Keep what the runner printed, so it can be
        // judged even if a rerun doesn't reproduce it (#92).
        let unmutated = context
            .get("mutations")
            .and_then(Value::as_array)
            .is_some_and(|a| a.is_empty());
        let found =
            crate::open_pbt_format::Outcome::of(merged.get("status").and_then(Value::as_str))
                == crate::open_pbt_format::Outcome::FoundBug;
        if unmutated && found && !merged.contains_key("output") {
            merged.insert(
                "output".to_owned(),
                Value::String(format!(
                    "--- stdout ---\n{}\n--- stderr ---\n{}",
                    tail(&stdout, OUTPUT_KEEP),
                    tail(&stderr, OUTPUT_KEEP)
                )),
            );
        }
        store.push(Metric {
            data: merged.clone(),
            hash: experiment_hash.to_string(),
        })?;
        logs.push(merged);
    }

    if let (Some(status), true) = (failed, logs.is_empty()) {
        let mut error_context = context.clone();
        error_context.remove("counterexample");
        error_context.insert(
            "status".to_owned(),
            Value::String(Status::Aborted.to_string()),
        );
        error_context.insert(
            "error".to_owned(),
            Value::String(format!(
                "Process failed with status: {}\nstderr: {}",
                status, stderr
            )),
        );
        store.push(Metric {
            data: error_context.clone(),
            hash: experiment_hash.to_string(),
        })?;
        logs.push(error_context);
    }

    Ok(logs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mutations_must_match_as_sets() {
        let task = HashMap::new();
        let matches = |stored: serde_json::Value, wanted: &[&str]| {
            let wanted: Vec<String> = wanted.iter().map(|s| s.to_string()).collect();
            metric_matches(
                &metric_with_mutations(stored),
                None,
                None,
                Some(&wanted),
                &task,
                None,
                None,
                None,
                None,
            )
            .is_some()
        };
        // Regression: a stored baseline run (`[]`) matched every mutated
        // test, and a subset matched a superset, so those were skipped.
        assert!(!matches(serde_json::json!([]), &["insert_1"]));
        assert!(!matches(serde_json::json!(["a"]), &["a", "b"]));
        assert!(!matches(serde_json::json!(["a", "b"]), &["a"]));
        assert!(matches(serde_json::json!([]), &[]));
        assert!(matches(serde_json::json!(["b", "a"]), &["a", "b"]));
    }

    /// Regression: a placeholder no one supplied reached the command as
    /// literal text.
    #[test]
    fn unresolved_placeholders_are_refused() {
        let step = Step::Command {
            command: "run".into(),
            args: vec!["${property}".into(), "${tests}".into()],
            run_at: None,
            mitigation: None,
            env: HashMap::new(),
            once: false,
        };
        let tags = HashMap::new();
        let partial = HashMap::from([("property".to_string(), "p".to_string())]);
        let realized = step.realize(&partial, &tags).unwrap().remove(0);
        let Err(err) = decide_resolved(&realized, &partial, &tags) else {
            panic!("an unresolved placeholder was accepted");
        };
        assert!(format!("{err}").contains("${tests}"), "{err}");
        assert!(!format!("{err}").contains("${property}"), "{err}");

        let full = HashMap::from([
            ("property".to_string(), "p".to_string()),
            ("tests".to_string(), "100".to_string()),
        ]);
        let realized = step.realize(&full, &tags).unwrap().remove(0);
        assert_eq!(
            decide_resolved(&realized, &full, &tags).unwrap().args,
            ["p", "100"]
        );
    }

    #[test]
    fn cross_samples_stay_one_list_element_each() {
        for ok in ["42", "(Node 1 E E)", "\"a b\"", "  (x (y z))  ", "foo-bar"] {
            assert_eq!(sexp_item(ok), ok, "{ok:?} should pass through");
        }
        assert_eq!(sexp_item("1 2"), "\"1 2\"");
        assert_eq!(sexp_item("(unbalanced"), "\"(unbalanced\"");
        assert_eq!(sexp_item(")("), "\")(\"");
        assert_eq!(sexp_item(""), "\"\"");
        assert_eq!(sexp_item("say \"hi\" x"), "\"say \\\"hi\\\" x\"");
        assert_eq!(sexp_item("(a) (b)"), "\"(a) (b)\"");
    }

    #[test]
    fn build_timeout_param() {
        let p = |v: &str| HashMap::from([("build_timeout".to_string(), v.to_string())]);
        assert_eq!(
            build_timeout(&HashMap::new()).unwrap(),
            Duration::from_secs_f64(DEFAULT_BUILD_TIMEOUT_SECS)
        );
        assert_eq!(build_timeout(&p("90")).unwrap(), Duration::from_secs(90));
        assert!(build_timeout(&p("0")).unwrap() > Duration::from_secs(365 * 24 * 3600));
        assert!(build_timeout(&p("-1")).is_err());
        assert!(build_timeout(&p("soon")).is_err());
    }

    /// #21: a setup step marked `once` runs the first time only, until the
    /// command changes or `rerun_setup` asks for it again.
    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn once_setup_steps_run_once() {
        let home = tempfile::tempdir().unwrap();
        let _env = crate::fs_util::EnvGuard::set(&[("ETNA_HOME", home.path().to_str().unwrap())]);
        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("count");
        let step = Step::Command {
            command: "sh".into(),
            args: vec!["-c".into(), format!("echo x >> {}", counter.display())],
            run_at: None,
            mitigation: None,
            env: HashMap::new(),
            once: true,
        };
        let runs = || {
            std::fs::read_to_string(&counter)
                .unwrap_or_default()
                .lines()
                .count()
        };
        let none = HashMap::new();
        for _ in 0..3 {
            build(
                dir.path(),
                std::slice::from_ref(&step),
                &[],
                &none,
                &none_tags(),
                &None,
            )
            .unwrap();
        }
        assert_eq!(runs(), 1);
        let rerun = HashMap::from([("rerun_setup".to_string(), "1".to_string())]);
        build(
            dir.path(),
            std::slice::from_ref(&step),
            &[],
            &rerun,
            &none_tags(),
            &None,
        )
        .unwrap();
        assert_eq!(runs(), 2);
    }

    fn none_tags() -> HashMap<String, Vec<String>> {
        HashMap::new()
    }

    /// A step that appends `line` to `log`, then exits with `code`.
    #[cfg(unix)]
    fn log_step(log: &Path, line: &str, code: i32) -> Step {
        Step::Command {
            command: "sh".into(),
            args: vec![
                "-c".into(),
                format!("echo {line} >> {}; exit {code}", log.display()),
            ],
            run_at: None,
            mitigation: None,
            env: HashMap::new(),
            once: false,
        }
    }

    #[cfg(unix)]
    fn log_lines(log: &Path) -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Drive `build` as `run_experiment` does for a group whose tasks have
    /// `strategies`, logging each task to `log` after its build.
    #[cfg(unix)]
    fn run_group(
        build: &mut WorkloadBuild,
        log: &Path,
        strategies: &[&str],
    ) -> Vec<anyhow::Result<()>> {
        let params = HashMap::new();
        build.before_tasks(&params, &None).unwrap();
        strategies
            .iter()
            .map(|strategy| {
                let task = HashMap::from([
                    ("strategy".to_string(), strategy.to_string()),
                    ("property".to_string(), "P".to_string()),
                ]);
                let built = build.before_task(&params, &task, &None);
                if built.is_ok() {
                    let mut file = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(log)
                        .unwrap();
                    writeln!(file, "task {strategy}").unwrap();
                }
                built
            })
            .collect()
    }

    /// Steps whose build is a `Match` on the strategy: tag `a` (strategies
    /// `a1`, `a2`) builds `build-a`, tag `b` (strategy `b1`) `build-b`.
    #[cfg(unix)]
    fn strategy_keyed_steps(log: &Path) -> Steps {
        Steps {
            setup: vec![log_step(log, "setup", 0)],
            build: vec![Step::Match {
                value: "strategy".into(),
                options: HashMap::from([
                    ("a".to_string(), log_step(log, "build-a", 0)),
                    ("b".to_string(), log_step(log, "build-b", 0)),
                ]),
            }],
            capabilities: HashMap::new(),
            tags: HashMap::from([
                ("a".to_string(), vec!["a1".to_string(), "a2".to_string()]),
                ("b".to_string(), vec!["b1".to_string()]),
            ]),
        }
    }

    /// Steps that don't use the strategy build once, before any task.
    #[cfg(unix)]
    #[test]
    fn build_without_strategy_runs_once_up_front() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let steps = Steps {
            setup: vec![log_step(&log, "setup", 0)],
            build: vec![log_step(&log, "build", 0)],
            capabilities: HashMap::new(),
            tags: HashMap::new(),
        };
        let mut build = WorkloadBuild::new(dir.path(), &steps);
        assert!(!build.per_task());
        for result in run_group(&mut build, &log, &["a1", "b1", "a1"]) {
            result.unwrap();
        }
        assert_eq!(
            log_lines(&log),
            ["setup", "build", "task a1", "task b1", "task a1"]
        );
    }

    /// A `Match` on the strategy in the build steps builds each tag before
    /// its tasks, never for a tag no task has, and once for consecutive
    /// tasks with the same build. Setup steps that don't use the strategy
    /// still run once, up front.
    #[cfg(unix)]
    #[test]
    fn strategy_keyed_build_runs_before_the_tasks_that_need_it() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let steps = strategy_keyed_steps(&log);
        let mut build = WorkloadBuild::new(dir.path(), &steps);
        assert!(build.per_task());
        for result in run_group(&mut build, &log, &["a1", "a2", "b1", "a1"]) {
            result.unwrap();
        }
        assert_eq!(
            log_lines(&log),
            [
                "setup", "build-a", "task a1", "task a2", "build-b", "task b1", "build-a",
                "task a1"
            ]
        );

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let steps = strategy_keyed_steps(&log);
        let mut build = WorkloadBuild::new(dir.path(), &steps);
        for result in run_group(&mut build, &log, &["a2", "a1"]) {
            result.unwrap();
        }
        assert_eq!(log_lines(&log), ["setup", "build-a", "task a2", "task a1"]);
    }

    #[cfg(unix)]
    #[test]
    fn strategy_keyed_build_rejects_an_unknown_strategy() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let steps = strategy_keyed_steps(&log);
        let mut build = WorkloadBuild::new(dir.path(), &steps);
        let results = run_group(&mut build, &log, &["zz", "b1"]);
        let err = format!("{:#}", results[0].as_ref().unwrap_err());
        assert!(err.contains("build steps of workload"), "{err}");
        assert!(err.contains("for strategy 'zz'"), "{err}");
        assert!(err.contains("no Match option fits guard 'zz'"), "{err}");
        results[1].as_ref().unwrap();
        assert_eq!(log_lines(&log), ["setup", "build-b", "task b1"]);
    }

    /// A failed strategy-keyed build fails the tasks that need it, without
    /// running again for each, and leaves other strategies' builds alone.
    #[cfg(unix)]
    #[test]
    fn failed_strategy_keyed_build_is_not_retried_for_the_next_task() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let mut steps = strategy_keyed_steps(&log);
        steps.build = vec![Step::Match {
            value: "strategy".into(),
            options: HashMap::from([
                ("a".to_string(), log_step(&log, "build-a", 1)),
                ("b".to_string(), log_step(&log, "build-b", 0)),
            ]),
        }];
        let mut build = WorkloadBuild::new(dir.path(), &steps);
        let results = run_group(&mut build, &log, &["a1", "a2", "b1"]);
        assert!(
            format!("{:#}", results[0].as_ref().unwrap_err()).contains("Failed to build workload")
        );
        assert!(format!("{:#}", results[1].as_ref().unwrap_err()).contains("not retried"));
        results[2].as_ref().unwrap();
        assert_eq!(log_lines(&log), ["setup", "build-a", "build-b", "task b1"]);
    }

    /// Regression: setup and build steps ran with no timeout, so a wedged
    /// build hung the whole experiment.
    #[cfg(unix)]
    #[test]
    fn hung_build_step_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let step = Step::Command {
            command: "sleep".into(),
            args: vec!["30".into()],
            run_at: None,
            mitigation: None,
            env: HashMap::new(),
            once: false,
        };
        let params = HashMap::from([("build_timeout".to_string(), "0.2".to_string())]);
        let start = Instant::now();
        let err = build(dir.path(), &[], &[step], &params, &HashMap::new(), &None)
            .expect_err("a hung build step must fail");
        assert!(format!("{err:#}").contains("did not finish"), "{err:#}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn string_params_lose_their_json_quotes() {
        assert_eq!(param_value_to_string(&serde_json::json!("10")), "10");
        assert_eq!(param_value_to_string(&serde_json::json!(10)), "10");
        assert_eq!(param_value_to_string(&serde_json::json!(true)), "true");
    }

    #[cfg(unix)]
    fn store_in(dir: &tempfile::TempDir) -> Store {
        Store::new(dir.path().join("store.jsonl")).unwrap()
    }

    #[cfg(unix)]
    fn exit(code: i32) -> std::process::ExitStatus {
        use std::os::unix::process::ExitStatusExt as _;
        std::process::ExitStatus::from_raw(code << 8)
    }

    /// Regression: a process that exits non-zero but prints its result was
    /// recorded twice for the same trial, once as Aborted.
    #[cfg(unix)]
    #[test]
    fn failing_process_with_a_result_is_recorded_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let out = vec![r#"{"status":"foundbug","tests":3}"#.to_string()];
        let logs =
            log_process_lines(Some(exit(1)), &out, &[], &mut store, "h", &Object::new()).unwrap();
        assert_eq!(logs.len(), 1);
        assert_eq!(store.metrics.len(), 1);
        assert_eq!(store.metrics[0].data["status"], "foundbug");
    }

    /// #92: a bug "found" on the unmutated program keeps the runner's
    /// output; one found under a mutation doesn't need to.
    #[cfg(unix)]
    #[test]
    fn baseline_failures_keep_the_runner_output() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let out = vec![
            "generating...".to_string(),
            r#"{"status":"found_bug","counterexample":"(E)"}"#.to_string(),
        ];
        let err = vec!["warning: something".to_string()];
        let mut ctx = Object::new();
        ctx.insert("mutations".into(), serde_json::json!([]));
        log_process_lines(Some(exit(0)), &out, &err, &mut store, "h", &ctx).unwrap();
        let kept = store.metrics[0].data["output"].as_str().unwrap();
        assert!(
            kept.contains("generating...") && kept.contains("warning: something"),
            "{kept}"
        );

        ctx.insert("mutations".into(), serde_json::json!(["m_1"]));
        log_process_lines(Some(exit(0)), &out, &err, &mut store, "h", &ctx).unwrap();
        assert!(!store.metrics[1].data.contains_key("output"));
        assert_eq!(tail("abcdef", 3), "[... 3 bytes cut ...]\ndef");
    }

    #[cfg(unix)]
    #[test]
    fn failing_process_without_a_result_is_aborted() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let err = vec!["boom".to_string()];
        log_process_lines(Some(exit(2)), &[], &err, &mut store, "h", &Object::new()).unwrap();
        assert_eq!(store.metrics.len(), 1);
        assert_eq!(store.metrics[0].data["status"], Status::Aborted.to_string());
    }

    #[cfg(unix)]
    #[test]
    fn stderr_json_counts_only_with_a_status() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = store_in(&dir);
        let err = vec![
            r#"{"level":"info","msg":"starting"}"#.to_string(),
            r#"{"status":"passed","tests":100}"#.to_string(),
        ];
        log_process_lines(Some(exit(0)), &[], &err, &mut store, "h", &Object::new()).unwrap();
        assert_eq!(store.metrics.len(), 1);
        assert_eq!(store.metrics[0].data["status"], "passed");
    }

    fn metric_with_mutations(mutations: serde_json::Value) -> Metric {
        let mut data = Object::new();
        data.insert("mutations".into(), mutations);
        Metric {
            data,
            hash: "h".into(),
        }
    }

    /// Regression: a non-string element in a stored mutations array panicked
    /// (poisoning the manager mutex under --parallel) instead of simply not
    /// matching.
    #[test]
    fn metric_matches_tolerates_non_string_mutations() {
        let muts = vec!["insert_1".to_string()];
        let task = HashMap::new();

        let good = metric_with_mutations(serde_json::json!(["insert_1"]));
        assert!(metric_matches(
            &good,
            None,
            None,
            Some(&muts),
            &task,
            None,
            None,
            None,
            None
        )
        .is_some());

        let bad = metric_with_mutations(serde_json::json!([1]));
        assert!(
            metric_matches(&bad, None, None, Some(&muts), &task, None, None, None, None).is_none()
        );
    }
}
