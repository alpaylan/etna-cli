use std::collections::HashMap;

use serde_json::Value;

use crate::{
    analysis::{outcome, trial_of},
    driver,
    experiment::{ExperimentMetadata, Mode},
    open_pbt_format::Outcome,
    service::{experiment_check::probe, workload::tests_from_manifest},
    workload::WorkloadManifest,
};

/// What to run: every declared task, or one picked out to replay a trial.
pub struct Selection {
    pub mutations: Vec<String>,
    /// Only this strategy's tasks.
    pub strategy: Option<String>,
    /// Only this property (it needn't be declared in etna.toml).
    pub property: Option<String>,
    /// The exact seed to pass, as recorded in a trial's `seed`.
    pub seed: Option<u64>,
}

/// `etna workload test`: a smoke test of a workload. Run each of its tasks
/// once, on the unmutated program or under `--mutation`, into a scratch
/// store, and print what each one reported. The experiment's store is not
/// touched. `--strategy`, `--property` and `--seed` narrow it to one task
/// with one seed, which replays a stored trial (#92).
pub fn invoke(
    experiment: ExperimentMetadata,
    workload: String,
    selection: Selection,
    timeout: f64,
    params: Vec<(String, String)>,
) -> anyhow::Result<()> {
    let Selection {
        mutations,
        strategy,
        property,
        seed,
    } = selection;
    let wl = driver::load_workload(&experiment, &workload)?;
    let manifest = WorkloadManifest::read(&wl.dir)?;
    let mut params: HashMap<String, String> = params.into_iter().collect();
    if let Some(seed) = seed {
        params.insert("trial_seed".into(), seed.to_string());
    }
    let replaying = property.is_some() || seed.is_some();

    let mut tasks = Vec::new();
    if let Some(p) = &property {
        let mut task = HashMap::new();
        task.insert("property".to_string(), Value::from(p.as_str()));
        if let Some(s) = &strategy {
            task.insert("strategy".to_string(), Value::from(s.as_str()));
        }
        tasks.push(task);
    }
    for t in tests_from_manifest(&manifest)?
        .into_iter()
        .filter(|_| property.is_none())
    {
        if !mutations.is_empty() && !mutations.iter().all(|m| t.mutations.contains(m)) {
            continue;
        }
        for task in t.tasks {
            let strategy_ok = strategy
                .as_deref()
                .is_none_or(|s| task.get("strategy").and_then(Value::as_str) == Some(s));
            if strategy_ok && !tasks.contains(&task) {
                tasks.push(task);
            }
        }
    }
    if tasks.is_empty() {
        anyhow::bail!(
            "workload '{}' declares no tasks{} in its etna.toml",
            wl.name,
            if mutations.is_empty() {
                String::new()
            } else {
                format!(" for mutations {mutations:?}")
            }
        );
    }

    let test = crate::experiment::Test {
        workload: wl.name.clone(),
        trials: 1,
        timeout,
        mutations: mutations.clone(),
        mode: Mode::Solve,
        params: None,
        tasks: tasks.clone(),
    };
    let (metrics, error) = probe(&experiment, &test, &params)?;
    // Nothing ran at all (typically the build failed): say that once,
    // rather than "no result" for every task.
    if metrics.is_empty() {
        if let Some(e) = error {
            return Err(e.context(format!("workload '{}' didn't run", wl.name)));
        }
    }

    println!(
        "workload '{}' on {}:",
        wl.name,
        if mutations.is_empty() {
            "the unmutated program".to_string()
        } else {
            format!("mutations {mutations:?}")
        }
    );
    let mut failed = 0;
    for task in &tasks {
        let label = {
            let mut parts: Vec<String> = task
                .iter()
                .filter_map(|(k, v)| v.as_str().map(|v| format!("{k}={v}")))
                .collect();
            parts.sort();
            parts.join(" ")
        };
        let m = metrics.iter().find(|m| {
            task.iter()
                .filter(|(_, v)| v.is_string())
                .all(|(k, v)| m.data.get(k) == Some(v))
        });
        let line = match m {
            None => {
                failed += 1;
                "no result".to_string()
            }
            Some(m) => {
                let status = m.data.get("status").and_then(Value::as_str).unwrap_or("?");
                let time = trial_of(m)
                    .map(|t| format!(" in {:.3}s", t.time))
                    .unwrap_or_default();
                if outcome(m) == Outcome::Aborted {
                    failed += 1;
                    let err = m.data.get("error").and_then(Value::as_str).unwrap_or("");
                    format!("aborted: {}", err.lines().next().unwrap_or(""))
                } else {
                    format!("{status}{time}")
                }
            }
        };
        println!("  {label}: {line}");
        // Replaying one trial: show everything the runner reported.
        if let (true, Some(m)) = (replaying, m) {
            println!(
                "    {}",
                serde_json::to_string_pretty(&m.data)
                    .unwrap_or_default()
                    .replace('\n', "\n    ")
            );
        }
    }
    if replaying {
        if let Some((commit, dirty)) = crate::git_driver::source_state(&wl.dir) {
            println!(
                "  (ran at workload commit {commit}{}; check it against the trial's workload_commit)",
                if dirty { ", with uncommitted changes" } else { "" }
            );
        }
    }
    if let Some(e) = error {
        println!("  run error: {e:#}");
    }
    if failed > 0 {
        anyhow::bail!("{failed} of {} task(s) did not run cleanly", tasks.len());
    }
    Ok(())
}
