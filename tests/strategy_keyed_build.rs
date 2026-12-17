//! Build steps that `Match` on the strategy, run through `experiment run`:
//! each strategy's build runs before its tasks only, once for consecutive
//! tasks that need it, and not at all for tasks that are already done.

mod common;

use common::TestEtna;
use etna::{
    manager::Manager,
    service::{
        experiment as exp_svc,
        types::{CreateExperimentOptions, RunExperimentOptions},
        workload as wl_svc,
    },
};
use serial_test::serial;

/// A T1 `steps.json` whose build is a `Match` on the strategy (tag `a`:
/// strategies `a1`, `a2`; tag `b`: `b1`) and whose solve step passes; every
/// step appends what it did to `log`.
fn strategy_keyed_steps(log: &std::path::Path) -> String {
    let append = |line: &str| {
        serde_json::json!({ "Command": {
            "command": "sh",
            "args": ["-c", format!("echo {line} >> {}", log.display())],
        }})
    };
    let solve = serde_json::json!({ "Command": {
        "command": "sh",
        "args": ["-c", format!(
            "echo solve ${{strategy}} >> {}; echo '{{\"status\":\"passed\",\"tests\":1,\"time\":\"1ms\"}}'",
            log.display()
        )],
    }});
    serde_json::json!({
        "setup_steps": [append("setup")],
        "build_steps": [{ "Match": {
            "value": "strategy",
            "options": { "a": append("build-a"), "b": append("build-b") },
        }}],
        "tags": { "a": ["a1", "a2"], "b": ["b1"] },
        "capabilities": { "solve": [solve] },
    })
    .to_string()
}

#[test]
#[serial]
fn strategy_keyed_build_runs_per_strategy_in_a_run() {
    let fx = TestEtna::new();
    let mut mgr = Manager::load().unwrap();
    let info = exp_svc::create_experiment(
        &mut mgr,
        CreateExperimentOptions {
            name: "exp_buildstrat".into(),
            path: Some(fx.scratch().to_path_buf()),
            overwrite: false,
        },
    )
    .unwrap();
    TestEtna::plant_marauder_config(&info.path);
    let exp = info.path;
    let meta = mgr.get_experiment("exp_buildstrat").unwrap();
    let t1 = fx.plant_workload_repo("T1");
    wl_svc::add_workload(&mgr, &meta, t1.to_str().unwrap(), None).unwrap();

    let log = fx.scratch().join("build.log");
    std::fs::write(
        exp.join("workloads/T1/steps.json"),
        strategy_keyed_steps(&log),
    )
    .unwrap();
    std::fs::write(
        exp.join("tests/t.json"),
        r#"[{
            "workload": "T1", "trials": 1, "timeout": 10.0, "mutations": [], "mode": "Solve",
            "tasks": [
                { "property": "P", "strategy": "a1" },
                { "property": "Q", "strategy": "a2" },
                { "property": "P", "strategy": "b1" },
                { "property": "P", "strategy": "zz" }
            ]
        }]"#,
    )
    .unwrap();

    let run = || {
        exp_svc::run_experiment(
            Manager::load().unwrap(),
            RunExperimentOptions {
                experiment_name: "exp_buildstrat".into(),
                tests: vec!["t".into()],
                short_circuit: false,
                parallel: false,
                params: vec![],
                crosscheck: false,
            },
            None,
        )
    };
    let lines = || -> Vec<String> {
        std::fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };

    // The task with an unknown strategy fails, like a failed build does,
    // and records nothing; the others run.
    let err = format!("{:#}", run().expect_err("the 'zz' task must fail"));
    assert!(err.contains("1 of 4 task(s) failed"), "{err}");
    assert!(err.contains("for strategy 'zz'"), "{err}");
    assert!(err.contains("no Match option fits guard 'zz'"), "{err}");
    assert_eq!(
        lines(),
        ["setup", "build-a", "solve a1", "solve a2", "build-b", "solve b1"]
    );
    let store = std::fs::read_to_string(exp.join("store.jsonl")).unwrap();
    assert_eq!(store.lines().count(), 3, "{store}");
    assert!(!store.contains("\"zz\""), "{store}");

    // Resuming builds nothing for the tasks that are done.
    run().expect_err("the 'zz' task still fails");
    assert_eq!(
        lines(),
        ["setup", "build-a", "solve a1", "solve a2", "build-b", "solve b1", "setup"]
    );
}
