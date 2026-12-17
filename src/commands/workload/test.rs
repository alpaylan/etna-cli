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

/// `etna workload test`: a smoke test of a workload. Run each of its tasks
/// once, on the unmutated program or under `--mutation`, into a scratch
/// store, and print what each one reported. The experiment's store is not
/// touched.
pub fn invoke(
    experiment: ExperimentMetadata,
    workload: String,
    mutations: Vec<String>,
    timeout: f64,
    params: Vec<(String, String)>,
) -> anyhow::Result<()> {
    let wl = driver::load_workload(&experiment, &workload)?;
    let manifest = WorkloadManifest::read(&wl.dir)?;
    let params: HashMap<String, String> = params.into_iter().collect();

    let mut tasks = Vec::new();
    for t in tests_from_manifest(&manifest)? {
        if !mutations.is_empty() && !mutations.iter().all(|m| t.mutations.contains(m)) {
            continue;
        }
        for task in t.tasks {
            if !tasks.contains(&task) {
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
    }
    if let Some(e) = error {
        println!("  run error: {e:#}");
    }
    if failed > 0 {
        anyhow::bail!("{failed} of {} task(s) did not run cleanly", tasks.len());
    }
    Ok(())
}
