use std::collections::HashMap;

use crate::{driver, experiment::ExperimentMetadata};

/// `etna workload build`: run a workload's setup and build steps, as a run
/// would before its trials, without running any.
pub fn invoke(
    experiment: ExperimentMetadata,
    workload: String,
    params: Vec<(String, String)>,
) -> anyhow::Result<()> {
    let wl = driver::load_workload(&experiment, &workload)?;
    let mut params: HashMap<String, String> = params.into_iter().collect();
    params
        .entry("workload_path".into())
        .or_insert_with(|| wl.dir.display().to_string());
    driver::build(
        &wl.dir,
        &wl.steps.setup,
        &wl.steps.build,
        &params,
        &wl.steps.tags,
        &None,
    )?;
    println!("workload '{}' built", wl.name);
    Ok(())
}
