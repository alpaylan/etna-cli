use crate::{
    experiment::ExperimentMetadata,
    manager::Manager,
    service::{experiment::run_experiment_at, types::RunExperimentOptions},
};

/// `etna experiment run`: a thin wrapper over the service layer, which the
/// HTTP API uses too, so both apply the same `--params` handling.
pub fn invoke(
    mgr: Manager,
    experiment: ExperimentMetadata,
    test_names: Vec<String>,
    short_circuit: bool,
    parallel: bool,
    cli_params: Vec<(String, String)>,
    crosscheck: bool,
) -> anyhow::Result<()> {
    let options = RunExperimentOptions {
        experiment_name: experiment.name.clone(),
        tests: test_names,
        short_circuit,
        parallel,
        params: cli_params,
        crosscheck,
    };
    run_experiment_at(mgr, experiment, options, None)
}
