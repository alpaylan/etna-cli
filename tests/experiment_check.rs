//! `etna experiment check` against the Test fixture, with a hand-written
//! store: one property that only fails under the mutation (its found bugs
//! cross-check as confirmed) and one that fails on the unmutated program
//! too (the base check and the cross-check must both catch it).

mod common;

use common::TestEtna;
use etna::{
    manager::Manager,
    service::{
        experiment as exp_svc,
        experiment_check::{check_experiment, CheckOptions, Verdict},
        types::CreateExperimentOptions,
        workload as wl_svc,
    },
};
use serial_test::serial;

const SOURCE_WITH_MUTATION: &str = "\
(* Fixture source with one marauders variation. *)
(*| m *)
base
(*|| m_1 *)
(*|
mutant
*)
(*|| m_2 *)
(*|
other mutant
*)
(* |*)
";

fn metric(property: &str, trial: u64, status: &str, extra: serde_json::Value) -> String {
    let mut data = serde_json::json!({
        "language": "Test",
        "workload": "T1",
        "mutations": ["m_1"],
        "strategy": "s1",
        "trial": trial,
        "mode": "solve",
        "timeout": 10.0,
        "property": property,
        "status": status,
        "tests": 3,
        "time": "1ms",
    });
    data.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    serde_json::json!({ "data": data, "hash": "h" }).to_string()
}

#[test]
#[serial]
fn checklist_catches_preexisting_bugs_aborts_and_unresolved_params() {
    let fx = TestEtna::new();
    let mut mgr = Manager::load().unwrap();
    let info = exp_svc::create_experiment(
        &mut mgr,
        CreateExperimentOptions {
            name: "exp_check".into(),
            path: Some(fx.scratch().to_path_buf()),
            overwrite: false,
        },
    )
    .unwrap();
    TestEtna::plant_marauder_config(&info.path);
    let exp = info.path;
    let meta = mgr.get_experiment("exp_check").unwrap();
    let t1 = fx.plant_workload_repo("T1");
    wl_svc::add_workload(&mgr, &meta, t1.to_str().unwrap(), None).unwrap();
    std::fs::write(exp.join("workloads/T1/example.st"), SOURCE_WITH_MUTATION).unwrap();

    std::fs::write(
        exp.join("tests/mut.json"),
        r#"[{
            "workload": "T1", "trials": 2, "timeout": 10.0,
            "mutations": ["m_1"], "mode": "Solve",
            "tasks": [ { "property": "noop", "strategy": "s1" }, { "property": "crash_pre", "strategy": "s1" } ]
        }]"#,
    )
    .unwrap();
    // A test whose task lacks the `${property}` the solve step uses.
    std::fs::write(
        exp.join("tests/broken.json"),
        r#"[{ "workload": "T1", "trials": 1, "timeout": 10.0,
              "mutations": ["no_such_variant"], "mode": "Solve", "tasks": [ {} ] }]"#,
    )
    .unwrap();

    // m_2: both strategies tried it and neither ever found the bug.
    std::fs::write(
        exp.join("tests/undetected.json"),
        r#"[{
            "workload": "T1", "trials": 1, "timeout": 10.0,
            "mutations": ["m_2"], "mode": "Solve",
            "tasks": [ { "property": "noop", "strategy": "s1" }, { "property": "noop", "strategy": "s2" } ]
        }]"#,
    )
    .unwrap();
    let missed = |strategy: &str| {
        let mut m: serde_json::Value =
            serde_json::from_str(&metric("noop", 0, "passed", serde_json::json!({}))).unwrap();
        m["data"]["mutations"] = serde_json::json!(["m_2"]);
        m["data"]["strategy"] = strategy.into();
        m.to_string()
    };

    let store = [
        missed("s1"),
        missed("s2"),
        metric(
            "noop",
            0,
            "found_bug",
            serde_json::json!({"counterexample": "5"}),
        ),
        metric(
            "noop",
            1,
            "found_bug",
            serde_json::json!({"counterexample": "5"}),
        ),
        metric(
            "crash_pre",
            0,
            "found_bug",
            serde_json::json!({"counterexample": "7"}),
        ),
        metric(
            "crash_pre",
            1,
            "aborted",
            serde_json::json!({"error": "boom"}),
        ),
    ]
    .join("\n");
    std::fs::write(exp.join("store.jsonl"), store + "\n").unwrap();

    let report = check_experiment(&mgr, &meta, &CheckOptions::default()).unwrap();
    let lines: Vec<String> = report
        .findings
        .iter()
        .map(|f| format!("{:?} [{}] {}", f.verdict, f.check, f.message))
        .collect();
    let has = |verdict: Verdict, check: &str, needle: &str| {
        report
            .findings
            .iter()
            .any(|f| f.verdict == verdict && f.check == check && f.message.contains(needle))
    };

    assert!(
        has(Verdict::Passed, "tests resolve", "tests/mut.json"),
        "{lines:#?}"
    );
    assert!(
        has(Verdict::Failed, "tests resolve", "no_such_variant"),
        "{lines:#?}"
    );
    assert!(
        has(Verdict::Failed, "tests resolve", "${property}"),
        "{lines:#?}"
    );
    assert!(
        has(Verdict::Failed, "store", "1 aborted trial(s), first: boom"),
        "{lines:#?}"
    );
    assert!(
        has(
            Verdict::Failed,
            "base program",
            "property=crash_pre strategy=s1: fails on the unmutated"
        ),
        "{lines:#?}"
    );
    assert!(
        !has(
            Verdict::Failed,
            "base program",
            "property=noop strategy=s1:"
        ),
        "{lines:#?}"
    );
    assert!(
        has(
            Verdict::Passed,
            "cross-check",
            "property=noop strategy=s1 mutations [\"m_1\"]: 1 counterexample(s) pass"
        ),
        "{lines:#?}"
    );
    assert!(
        has(
            Verdict::Failed,
            "cross-check",
            "counterexample 7 also fails"
        ),
        "{lines:#?}"
    );
    assert_eq!(report.verdict(), Verdict::Failed);

    // The experiment's own store is untouched by the probe runs.
    let after = std::fs::read_to_string(exp.join("store.jsonl")).unwrap();
    assert_eq!(after.lines().count(), 6);
    assert!(
        has(
            Verdict::Todo,
            "store",
            "T1 mutations [\"m_2\"]: never detected, in 2 trial(s) across 2 strateg(ies)"
        ),
        "{lines:#?}"
    );
    assert!(
        !has(Verdict::Todo, "store", "undetected.json"),
        "the per-task miss is folded into the mutant line: {lines:#?}"
    );

    // --no-run skips the runs.
    let static_only = check_experiment(
        &mgr,
        &meta,
        &CheckOptions {
            run: false,
            ..CheckOptions::default()
        },
    )
    .unwrap();
    assert!(static_only
        .findings
        .iter()
        .all(|f| f.check != "base program" && f.check != "cross-check"));
}

/// `run --crosscheck` replays found bugs on the unmutated program after the
/// run and records the verdicts in the store, where visualize and compare
/// never select them (their mode is `crosscheck`).
#[test]
#[serial]
fn run_crosscheck_records_preexisting_bugs() {
    use etna::service::types::RunExperimentOptions;

    let fx = TestEtna::new();
    let mut mgr = Manager::load().unwrap();
    let info = exp_svc::create_experiment(
        &mut mgr,
        CreateExperimentOptions {
            name: "exp_runx".into(),
            path: Some(fx.scratch().to_path_buf()),
            overwrite: false,
        },
    )
    .unwrap();
    TestEtna::plant_marauder_config(&info.path);
    let exp = info.path;
    let meta = mgr.get_experiment("exp_runx").unwrap();
    let t1 = fx.plant_workload_repo("T1");
    wl_svc::add_workload(&mgr, &meta, t1.to_str().unwrap(), None).unwrap();
    std::fs::write(exp.join("workloads/T1/example.st"), SOURCE_WITH_MUTATION).unwrap();
    // The fixture harness "finds" a bug in any property containing "crash",
    // mutated or not: exactly a pre-existing bug.
    std::fs::write(
        exp.join("tests/mut.json"),
        r#"[{ "workload": "T1", "trials": 1, "timeout": 10.0, "mutations": ["m_1"],
              "mode": "Solve", "tasks": [ { "property": "crash_pre" } ] }]"#,
    )
    .unwrap();

    exp_svc::run_experiment(
        Manager::load().unwrap(),
        RunExperimentOptions {
            experiment_name: "exp_runx".into(),
            tests: vec!["mut".into()],
            short_circuit: false,
            parallel: false,
            params: vec![],
            crosscheck: true,
        },
        None,
    )
    .unwrap();

    let records: Vec<serde_json::Value> = std::fs::read_to_string(exp.join("store.jsonl"))
        .unwrap()
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let replay = records
        .iter()
        .find(|r| r["data"]["mode"] == "crosscheck")
        .expect("a crosscheck record");
    assert_eq!(replay["data"]["status"], "preexisting", "{replay}");
    assert_eq!(replay["data"]["property"], "crash_pre");
}
