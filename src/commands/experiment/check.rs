use crate::{
    experiment::ExperimentMetadata,
    manager::Manager,
    service::experiment_check::{check_experiment, CheckOptions, Verdict},
};

/// `etna experiment check`: print the checklist and exit 0 when everything
/// passed, 2 when only follow-ups remain, and 1 when a check failed.
pub fn invoke(
    mgr: Manager,
    experiment: ExperimentMetadata,
    options: CheckOptions,
) -> anyhow::Result<()> {
    let report = check_experiment(&mgr, &experiment, &options)?;

    println!("etna experiment check: {}", experiment.name);
    let mut findings = report.findings.clone();
    // Stable within a check, worst first.
    findings.sort_by_key(|f| std::cmp::Reverse(f.verdict));
    for f in &findings {
        let label = match f.verdict {
            Verdict::Passed => "passed",
            Verdict::Todo => "to do ",
            Verdict::Failed => "FAILED",
        };
        println!("  {label}  [{}] {}", f.check, f.message);
    }
    if !options.run {
        println!("  (skipped the base-program and cross-check runs: --no-run)");
    }
    let summary = format!(
        "{} passed, {} failed, {} to do",
        report.count(Verdict::Passed),
        report.count(Verdict::Failed),
        report.count(Verdict::Todo)
    );
    println!("etna experiment check: {summary}");

    match report.verdict() {
        Verdict::Passed => Ok(()),
        Verdict::Todo => std::process::exit(2),
        Verdict::Failed => anyhow::bail!("experiment check failed: {summary}"),
    }
}
