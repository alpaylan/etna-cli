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
(* |*)
";

fn metric(property: &str, trial: u64, status: &str, extra: serde_json::Value) -> String {
    let mut data = serde_json::json!({
        "language": "Test",
        "workload": "T1",
        "mutations": ["m_1"],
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
    // marauders reads custom languages from the workload's own config.
    TestEtna::plant_marauder_config(&exp.join("workloads/T1"));

    std::fs::write(
        exp.join("tests/mut.json"),
        r#"[{
            "workload": "T1", "trials": 2, "timeout": 10.0,
            "mutations": ["m_1"], "mode": "Solve",
            "tasks": [ { "property": "noop" }, { "property": "crash_pre" } ]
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

    let store = [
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
            "property=crash_pre: fails on the unmutated"
        ),
        "{lines:#?}"
    );
    assert!(
        !has(Verdict::Failed, "base program", "property=noop"),
        "{lines:#?}"
    );
    assert!(
        has(
            Verdict::Passed,
            "cross-check",
            "property=noop mutations [\"m_1\"]: 1 counterexample(s) pass"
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
    assert_eq!(after.lines().count(), 4);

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
