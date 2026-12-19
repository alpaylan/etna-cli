//! Failure-path coverage for the service layer: missing workload, invalid
//! mode JSON in a hand-written test file, and run cancellation via the
//! shared cancel flag.

mod common;

use std::{
    path::Path,
    sync::{Arc, RwLock},
    thread,
    time::Duration,
};

use common::TestEtna;
use etna::{
    experiment::Mode,
    manager::Manager,
    service::{
        experiment as exp_svc,
        types::{CreateExperimentOptions, RunExperimentOptions},
        workload as wl_svc,
    },
};
use serial_test::serial;

fn fresh(name: &str) -> (TestEtna, std::path::PathBuf) {
    let fx = TestEtna::new();
    let mut mgr = Manager::load().expect("Manager::load");
    let info = exp_svc::create_experiment(
        &mut mgr,
        CreateExperimentOptions {
            name: name.into(),
            path: Some(fx.scratch().to_path_buf()),
            overwrite: false,
        },
    )
    .expect("create_experiment");
    TestEtna::plant_marauder_config(&info.path);
    (fx, info.path)
}

fn exp_name(path: &Path) -> String {
    path.file_name().unwrap().to_string_lossy().into_owned()
}

#[test]
#[serial]
fn missing_workload_returns_error() {
    let (fx, exp) = fresh("exp_missing");
    let mgr = Manager::load().expect("Manager::load");
    let meta = mgr.get_experiment(&exp_name(&exp)).unwrap();

    let bogus = fx.etna_home().join("does-not-exist");
    let err = wl_svc::add_workload(&mgr, &meta, bogus.to_str().unwrap(), None)
        .expect_err("add_workload should fail for a missing workload");
    let msg = format!("{err:?}").to_lowercase();
    assert!(
        msg.contains("does-not-exist") || msg.contains("clone") || msg.contains("not found"),
        "unexpected error: {msg}"
    );
}

#[test]
#[serial]
fn invalid_mode_json_fails_run() {
    let (fx, exp) = fresh("exp_badmode");

    {
        let mgr = Manager::load().expect("Manager::load");
        let meta = mgr.get_experiment(&exp_name(&exp)).unwrap();
        let t1 = fx.plant_workload_repo("T1");
        wl_svc::add_workload(&mgr, &meta, t1.to_str().unwrap(), None).expect("add_workload");
    }

    // Hand-write a tests/*.json with a bogus Mode discriminant — the file
    // parses as JSON but not as a valid `Vec<Test>`, so run_experiment's
    // per-test read should bail.
    let bogus = r#"[
      {
        "language": "Test",
        "workload": "T1",
        "trials": 1,
        "timeout": 10.0,
        "mutations": [],
        "mode": "NotARealMode",
        "tasks": []
      }
    ]"#;
    std::fs::write(exp.join("tests").join("bogus.json"), bogus).unwrap();

    let mgr = Manager::load().expect("Manager::load");
    let err = exp_svc::run_experiment(
        mgr,
        RunExperimentOptions {
            experiment_name: exp_name(&exp),
            tests: vec!["bogus".into()],
            short_circuit: false,
            parallel: false,
            params: vec![],
            crosscheck: false,
        },
        None,
    )
    .expect_err("run_experiment should fail on bogus mode JSON");
    let msg = format!("{err:?}");
    assert!(
        msg.to_lowercase().contains("mode")
            || msg.to_lowercase().contains("parse")
            || msg.to_lowercase().contains("deserialize")
            || msg.to_lowercase().contains("invalid"),
        "unexpected error on bogus mode: {msg}"
    );
}

#[test]
#[serial]
fn cancel_flag_aborts_run() {
    let (fx, exp) = fresh("exp_cancel");

    {
        let mgr = Manager::load().expect("Manager::load");
        let meta = mgr.get_experiment(&exp_name(&exp)).unwrap();
        let t1 = fx.plant_workload_repo("T1");
        wl_svc::add_workload(&mgr, &meta, t1.to_str().unwrap(), None).expect("add_workload");
        // A Solve test with a larger trial count so we can set the flag
        // mid-flight — the driver checks the flag between trials.
        exp_svc::create_test(
            &mgr,
            &meta,
            "t",
            "T1",
            /*trials*/ 50,
            /*timeout*/ 10.0,
            Mode::Solve,
            vec![],
        )
        .expect("create_test");
    }

    let flag = Arc::new(RwLock::new(false));
    let flag_flipper = flag.clone();
    let exp_name_s = exp_name(&exp);

    let t = thread::spawn(move || {
        let mgr = Manager::load().expect("Manager::load");
        exp_svc::run_experiment(
            mgr,
            RunExperimentOptions {
                experiment_name: exp_name_s,
                tests: vec!["t".into()],
                short_circuit: false,
                parallel: false,
                params: vec![],
                crosscheck: false,
            },
            Some(flag),
        )
    });

    // Give the run a beat to start, then flip.
    thread::sleep(Duration::from_millis(50));
    *flag_flipper.write().unwrap() = true;

    let result = t.join().expect("run thread panicked");
    let err = result.expect_err("run_experiment should report cancellation");
    let msg = format!("{err:?}").to_lowercase();
    assert!(
        msg.contains("cancel"),
        "expected 'cancel' in err, got: {msg}"
    );
}

/// Shared body for the hung-subprocess tests: build a T1→T2 cross experiment
/// whose fixture harness hangs (marker chosen by `property`), run it with a
/// 2s timeout, and require the run to terminate and record the outcome.
fn run_cross_with_hang(exp_label: &str, property: &str, expected_in_store: &str) {
    let (fx, exp) = fresh(exp_label);
    {
        let mgr = Manager::load().expect("Manager::load");
        let meta = mgr.get_experiment(&exp_name(&exp)).unwrap();
        let t1 = fx.plant_workload_repo("T1");
        let t2 = fx.plant_workload_repo("T2");
        wl_svc::add_workload(&mgr, &meta, t1.to_str().unwrap(), None).expect("add_workload T1");
        wl_svc::add_workload(&mgr, &meta, t2.to_str().unwrap(), None).expect("add_workload T2");
    }

    let test = format!(
        r#"[
      {{
        "workload": "T2",
        "trials": 1,
        "timeout": 5.0,
        "mutations": [],
        "mode": {{"Cross": {{"producer": {{"workload": "T1"}}, "consumer": {{"workload": "T2"}}}}}},
        "tasks": [{{"property": "{property}"}}]
      }}
    ]"#
    );
    std::fs::write(exp.join("tests").join("hang.json"), test).unwrap();

    let start = std::time::Instant::now();
    let mgr = Manager::load().expect("Manager::load");
    exp_svc::run_experiment(
        mgr,
        RunExperimentOptions {
            experiment_name: exp_name(&exp),
            tests: vec!["hang".into()],
            short_circuit: false,
            parallel: false,
            params: vec![],
            crosscheck: false,
        },
        None,
    )
    .expect("run_experiment should complete despite the hung subprocess");
    assert!(
        start.elapsed() < Duration::from_secs(30),
        "hung subprocess was not killed by the timeout (took {:?})",
        start.elapsed()
    );

    let store = std::fs::read_to_string(exp.join("store.jsonl")).unwrap();
    assert!(
        store.contains(expected_in_store),
        "expected {expected_in_store:?} in the store after a hung subprocess: {store}"
    );
}

/// Regression: the cross-mode producer sampler ran with no wall-clock cap, so
/// a wedged workload hung the harness forever.
#[test]
#[serial]
fn cross_hanging_sampler_times_out() {
    run_cross_with_hang("exp_hangs", "hang_sample", "timed_out");
}

/// Regression: cross-mode consumer steps ran with no wall-clock cap either.
#[test]
#[serial]
fn cross_hanging_consumer_aborts_with_timeout_error() {
    run_cross_with_hang("exp_hangc", "hang_test", "timed out");
}

/// Regression: `experiment new .. --overwrite` resolved to the parent of the
/// root path and `remove_dir_all`'d it. Names must be one path component.
#[test]
#[serial]
fn experiment_names_that_escape_the_root_are_rejected() {
    let fx = TestEtna::new();
    let mut mgr = Manager::load().expect("Manager::load");
    let root = fx.scratch().join("root");
    std::fs::create_dir_all(root.join("keep")).unwrap();
    std::fs::write(fx.scratch().join("sibling.txt"), "x").unwrap();

    for bad in ["..", ".", "", "a/../../b", "../escaped"] {
        let res = exp_svc::create_experiment(
            &mut mgr,
            CreateExperimentOptions {
                name: bad.into(),
                path: Some(root.clone()),
                overwrite: true,
            },
        );
        assert!(res.is_err(), "accepted experiment name {bad:?}");
    }
    assert!(root.join("keep").is_dir());
    assert!(fx.scratch().join("sibling.txt").is_file());
    assert!(!fx.scratch().join("escaped").exists());
}

/// `--overwrite` must not wipe a directory that isn't an experiment, and
/// must move a replaced experiment to the trash instead of deleting it.
#[test]
#[serial]
fn overwrite_only_replaces_experiments_and_keeps_them_in_trash() {
    let fx = TestEtna::new();
    let mut mgr = Manager::load().expect("Manager::load");
    let root = fx.scratch().to_path_buf();
    let opts = |overwrite| CreateExperimentOptions {
        name: "data".into(),
        path: Some(root.clone()),
        overwrite,
    };

    std::fs::create_dir_all(root.join("data")).unwrap();
    std::fs::write(root.join("data/precious.txt"), "x").unwrap();
    let err = exp_svc::create_experiment(&mut mgr, opts(true))
        .expect_err("overwrite of a non-experiment directory should fail");
    assert!(
        format!("{err:#}").contains("not an etna experiment"),
        "{err:#}"
    );
    assert!(root.join("data/precious.txt").is_file());

    std::fs::remove_dir_all(root.join("data")).unwrap();
    exp_svc::create_experiment(&mut mgr, opts(false)).expect("create");
    std::fs::write(root.join("data/marker.txt"), "old").unwrap();
    exp_svc::create_experiment(&mut mgr, opts(true)).expect("overwrite experiment");
    assert!(!root.join("data/marker.txt").exists());

    let trashed = std::fs::read_dir(fx.etna_home().join("trash"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .any(|p| p.join("marker.txt").is_file());
    assert!(trashed, "replaced experiment was not kept in the trash");
}

/// Regression: `register` stored the path as given, so `.` or a relative
/// path resolved against whatever directory a later command ran from.
#[test]
#[serial]
fn register_stores_an_absolute_path_and_validates_the_name() {
    let fx = TestEtna::new();
    let mut mgr = Manager::load().expect("Manager::load");
    let dir = fx.scratch().join("rel");
    std::fs::create_dir_all(&dir).unwrap();
    std::env::set_current_dir(fx.scratch()).unwrap();

    let info = exp_svc::register_experiment(&mut mgr, None, Some("rel".into())).expect("register");
    assert!(info.path.is_absolute(), "stored {:?}", info.path);
    assert_eq!(info.name, "rel");

    let err = exp_svc::register_experiment(&mut mgr, Some("".into()), Some("rel".into()));
    assert!(err.is_err(), "accepted an empty experiment name");
}

/// Regression: an error inside a task (here, a shrink task without the
/// counterexample it needs) was only logged, or ended the test, and the run still
/// returned Ok, so CLI and API callers saw a successful experiment. Later
/// tasks must still run.
#[test]
#[serial]
fn failing_task_fails_the_run_but_later_tasks_still_run() {
    let (fx, exp) = fresh("exp_taskfail");
    {
        let mgr = Manager::load().expect("Manager::load");
        let meta = mgr.get_experiment(&exp_name(&exp)).unwrap();
        let t1 = fx.plant_workload_repo("T1");
        wl_svc::add_workload(&mgr, &meta, t1.to_str().unwrap(), None).expect("add_workload");
    }
    let test = r#"[
      {
        "workload": "T1",
        "trials": 1,
        "timeout": 10.0,
        "mutations": [],
        "mode": { "Shrink": { "counterexample": "from_task" } },
        "tasks": [
          { "property": "noop" },
          { "property": "noop", "counterexample": "(1 2)" }
        ]
      }
    ]"#;
    std::fs::write(exp.join("tests").join("half.json"), test).unwrap();

    let mgr = Manager::load().expect("Manager::load");
    let err = exp_svc::run_experiment(
        mgr,
        RunExperimentOptions {
            experiment_name: exp_name(&exp),
            tests: vec!["half".into()],
            short_circuit: false,
            parallel: false,
            params: vec![],
            crosscheck: false,
        },
        None,
    )
    .expect_err("a failing task must fail the run");
    assert!(
        format!("{err:#}").contains("1 of 2 task(s) failed"),
        "{err:#}"
    );

    let store = std::fs::read_to_string(exp.join("store.jsonl")).unwrap();
    assert!(
        store.contains("\"shrink\""),
        "the task after the failing one did not run: {store}"
    );
}

/// Regression: only the CLI applied `--params trials=N` / `timeout=N` to the
/// run loop; the service path (used by etna-server) ignored them.
#[test]
#[serial]
fn service_run_applies_trials_and_timeout_params() {
    let (fx, exp) = fresh("exp_params");
    {
        let mgr = Manager::load().expect("Manager::load");
        let meta = mgr.get_experiment(&exp_name(&exp)).unwrap();
        let t1 = fx.plant_workload_repo("T1");
        wl_svc::add_workload(&mgr, &meta, t1.to_str().unwrap(), None).expect("add_workload");
        exp_svc::create_test(&mgr, &meta, "t", "T1", 1, 10.0, Mode::Solve, vec![])
            .expect("create_test");
    }

    let mgr = Manager::load().expect("Manager::load");
    exp_svc::run_experiment(
        mgr,
        RunExperimentOptions {
            experiment_name: exp_name(&exp),
            tests: vec!["t".into()],
            short_circuit: false,
            parallel: false,
            params: vec![
                ("trials".into(), "3".into()),
                ("timeout".into(), "7".into()),
            ],
            crosscheck: false,
        },
        None,
    )
    .expect("run_experiment");

    let store = std::fs::read_to_string(exp.join("store.jsonl")).unwrap();
    let metrics: Vec<serde_json::Value> = store
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(metrics.len(), 3, "{store}");
    assert!(
        metrics.iter().all(|m| m["data"]["timeout"] == 7.0),
        "{store}"
    );
}

/// Regression: two runs of one experiment (two server jobs, or the CLI and
/// the server) applied marauders mutations to the same sources at once.
#[test]
#[serial]
fn a_second_concurrent_run_of_an_experiment_is_refused() {
    let (fx, exp) = fresh("exp_lock");
    {
        let mgr = Manager::load().expect("Manager::load");
        let meta = mgr.get_experiment(&exp_name(&exp)).unwrap();
        let t1 = fx.plant_workload_repo("T1");
        wl_svc::add_workload(&mgr, &meta, t1.to_str().unwrap(), None).expect("add_workload");
        exp_svc::create_test(&mgr, &meta, "t", "T1", 1, 10.0, Mode::Solve, vec![])
            .expect("create_test");
    }
    let mgr = Manager::load().expect("Manager::load");
    let meta = mgr.get_experiment(&exp_name(&exp)).unwrap();
    let held = exp_svc::lock_experiment_run(&mgr, &meta).expect("first lock");

    let run = || {
        exp_svc::run_experiment(
            Manager::load().expect("Manager::load"),
            RunExperimentOptions {
                experiment_name: exp_name(&exp),
                tests: vec!["t".into()],
                short_circuit: false,
                parallel: false,
                params: vec![],
                crosscheck: false,
            },
            None,
        )
    };
    let err = run().expect_err("a concurrent run must be refused");
    assert!(format!("{err:#}").contains("already being run"), "{err:#}");

    drop(held);
    run().expect("runs once the lock is free");
}

/// Regression: a long-lived Manager (the server's) saved its stale copy of
/// experiments.json over experiments registered by another process.
#[test]
#[serial]
fn registry_updates_from_two_managers_are_both_kept() {
    let fx = TestEtna::new();
    let mut a = Manager::load().expect("Manager::load");
    let mut b = Manager::load().expect("Manager::load");
    for (mgr, name) in [(&mut a, "from_a"), (&mut b, "from_b")] {
        exp_svc::create_experiment(
            mgr,
            CreateExperimentOptions {
                name: name.into(),
                path: Some(fx.scratch().to_path_buf()),
                overwrite: false,
            },
        )
        .expect("create_experiment");
    }
    let reloaded = Manager::load().expect("Manager::load");
    assert!(reloaded.get_experiment("from_a").is_some());
    assert!(reloaded.get_experiment("from_b").is_some());
}

/// Seeds: a step that uses `${seed}` gets a per-trial seed, recorded in the
/// metric; reruns reproduce it, and `--params seed=N` changes the family.
#[test]
#[serial]
fn steps_that_use_seed_get_a_reproducible_per_trial_seed() {
    let (fx, exp) = fresh("exp_seed");
    {
        let mgr = Manager::load().expect("Manager::load");
        let meta = mgr.get_experiment(&exp_name(&exp)).unwrap();
        let t1 = fx.plant_workload_repo("T1");
        wl_svc::add_workload(&mgr, &meta, t1.to_str().unwrap(), None).expect("add_workload");
        exp_svc::create_test(&mgr, &meta, "t", "T1", 3, 10.0, Mode::Solve, vec![])
            .expect("create_test");
    }
    // Make the fixture's solve step pass the seed (the harness ignores it).
    let steps_path = exp.join("workloads/T1/steps.json");
    let steps = std::fs::read_to_string(&steps_path).unwrap().replacen(
        r#""args": ["solve", "--property", "${property}"]"#,
        r#""args": ["solve", "--property", "${property}", "--seed", "${seed}"]"#,
        1,
    );
    assert!(steps.contains("${seed}"));
    std::fs::write(&steps_path, steps).unwrap();

    let run = |params: Vec<(String, String)>| {
        std::fs::write(exp.join("store.jsonl"), "").unwrap();
        exp_svc::run_experiment(
            Manager::load().expect("Manager::load"),
            RunExperimentOptions {
                experiment_name: exp_name(&exp),
                tests: vec!["t".into()],
                short_circuit: false,
                parallel: false,
                params,
                crosscheck: false,
            },
            None,
        )
        .expect("run_experiment");
        let mut seeds: Vec<(u64, u64)> = std::fs::read_to_string(exp.join("store.jsonl"))
            .unwrap()
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| {
                let m: serde_json::Value = serde_json::from_str(l).unwrap();
                (
                    m["data"]["trial"].as_u64().unwrap(),
                    m["data"]["seed"].as_u64().expect("metric has a seed"),
                )
            })
            .collect();
        seeds.sort();
        seeds
    };

    let first = run(vec![]);
    assert_eq!(first.len(), 3);
    let distinct: std::collections::HashSet<_> = first.iter().map(|(_, s)| s).collect();
    assert_eq!(distinct.len(), 3, "trials share a seed: {first:?}");
    assert_eq!(run(vec![]), first, "a rerun must reproduce the seeds");
    assert_ne!(run(vec![("seed".into(), "7".into())]), first);
    // `trial_seed` replays a recorded trial: that seed exactly, every trial.
    let exact = run(vec![("trial_seed".into(), "123456789".into())]);
    assert!(exact.iter().all(|(_, s)| *s == 123_456_789), "{exact:?}");
}
