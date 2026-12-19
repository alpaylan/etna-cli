//! CLI smoke tests driving the compiled `etna` binary against the TestEtna
//! fixture. Covers `etna setup`, a full experiment pipeline (new → workload
//! add → create-test → run), `etna experiment visualize`, and `etna bash`.
//! Each test is `#[serial]` because TestEtna mutates process-global env and
//! CWD, which the child process inherits.

mod common;

use assert_cmd::Command;
use common::TestEtna;
use serial_test::serial;

fn etna() -> Command {
    Command::cargo_bin("etna").expect("compiled etna binary")
}

#[test]
#[serial]
fn setup_creates_config_files() {
    let fx = TestEtna::new_without_etna_setup();

    etna().arg("setup").assert().success();

    assert!(
        fx.etna_home().join("config.json").exists(),
        "config.json missing"
    );
    assert!(
        fx.etna_home().join("experiments.json").exists(),
        "experiments.json missing"
    );
}

#[test]
#[serial]
fn experiment_pipeline_produces_store() {
    let fx = TestEtna::new();

    etna().args(["experiment", "new", "toy"]).assert().success();

    let exp_path = fx.scratch().join("toy");
    TestEtna::plant_marauder_config(&exp_path);

    let t1 = fx.plant_workload_repo("T1");
    etna()
        .args(["workload", "add", "--experiment", "toy"])
        .arg(t1.to_str().unwrap())
        .assert()
        .success();

    etna()
        .args([
            "experiment",
            "create-test",
            "--name",
            "toy",
            "--workload",
            "T1",
            "--test",
            "solve_test",
            "--mode",
            "solve",
            "--trials",
            "1",
            "--timeout",
            "10",
        ])
        .assert()
        .success();

    etna()
        .args([
            "experiment",
            "run",
            "--name",
            "toy",
            "--tests",
            "solve_test",
        ])
        .assert()
        .success();

    let store = exp_path.join("store.jsonl");
    let contents = std::fs::read_to_string(&store)
        .unwrap_or_else(|e| panic!("failed to read {}: {}", store.display(), e));
    assert!(
        !contents.trim().is_empty(),
        "store.jsonl should contain at least one metric line"
    );
}

#[test]
#[serial]
fn visualize_emits_figure_files() {
    let fx = TestEtna::new();

    etna().args(["experiment", "new", "viz"]).assert().success();
    let exp_path = fx.scratch().join("viz");
    TestEtna::plant_marauder_config(&exp_path);

    let t1 = fx.plant_workload_repo("T1");
    etna()
        .args(["workload", "add", "--experiment", "viz"])
        .arg(t1.to_str().unwrap())
        .assert()
        .success();
    etna()
        .args(["workload", "build", "--experiment", "viz", "T1"])
        .assert()
        .success()
        .stdout(predicates::str::contains("workload 'T1' built"));
    etna()
        .args(["workload", "test", "--experiment", "viz", "T1"])
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "property=noop strategy=bespoke: passed",
        ));
    etna()
        .args([
            "experiment",
            "create-test",
            "--name",
            "viz",
            "--workload",
            "T1",
            "--test",
            "solve_test",
            "--mode",
            "solve",
            "--trials",
            "1",
            "--timeout",
            "10",
        ])
        .assert()
        .success();
    etna()
        .args([
            "experiment",
            "run",
            "--name",
            "viz",
            "--tests",
            "solve_test",
        ])
        .assert()
        .success();

    etna()
        .args([
            "experiment",
            "visualize",
            "--name",
            "viz",
            "--figure",
            "smoke",
            "--tests",
            "solve_test",
            "--visualization-type",
            "bucket",
        ])
        .assert()
        .success();

    // visualize writes `<figure>_raw.csv` + a chart image under figures/.
    let figures = exp_path.join("figures");
    assert!(
        figures.join("smoke_raw.csv").exists(),
        "smoke_raw.csv not produced"
    );

    // `--stat partial` takes the same inputs and adds no new failure modes.
    etna()
        .args([
            "experiment",
            "visualize",
            "--name",
            "viz",
            "--figure",
            "smoke_partial",
            "--tests",
            "solve_test",
            "--stat",
            "partial",
        ])
        .assert()
        .success();
    let csv = std::fs::read_to_string(figures.join("smoke_partial_raw.csv")).unwrap();
    let header = csv.lines().next().unwrap();
    assert!(header.ends_with("time,solved,trials"), "{header}");

    // solve_test runs on the unmutated program: by default such trials are
    // reported apart and left out of the comparison (#92), so there's
    // nothing to compare...
    etna()
        .args([
            "experiment",
            "compare",
            "--name",
            "viz",
            "--tests",
            "solve_test",
            "--bootstrap",
            "50",
        ])
        .assert()
        .failure()
        .stdout(predicates::str::contains("On the unmutated program"))
        .stdout(predicates::str::contains("1 trial(s), 0 failed"));
    // ...unless they're pooled in.
    etna()
        .args([
            "experiment",
            "compare",
            "--name",
            "viz",
            "--tests",
            "solve_test",
            "--bootstrap",
            "50",
            "--include-baseline",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains("solve rate"));
    // A trial can be replayed on its own, with an exact seed.
    etna()
        .args([
            "workload",
            "test",
            "--experiment",
            "viz",
            "T1",
            "--strategy",
            "bespoke",
            "--property",
            "noop",
            "--seed",
            "42",
        ])
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "property=noop strategy=bespoke: passed",
        ))
        .stdout(predicates::str::contains("ran at workload commit"));
    for f in ["compare_summary.csv", "compare_km.csv", "compare_km.svg"] {
        assert!(figures.join(f).exists(), "{f} not written");
    }

    // The workload's seeded test (tests/T1.json) was never run, so the
    // checklist has follow-ups but no failures: exit code 2.
    etna()
        .args(["experiment", "check", "--name", "viz", "--no-run"])
        .assert()
        .code(2)
        .stdout(predicates::str::contains(
            "passed  [tests resolve] tests/solve_test.json",
        ))
        .stdout(predicates::str::contains("to do   [store] tests/T1.json"));
    let count = std::fs::read_dir(&figures)
        .unwrap()
        .filter_map(Result::ok)
        .count();
    assert!(
        count >= 2,
        "figures/ should contain raw csv + at least one chart, got {count}"
    );
}

#[test]
#[serial]
fn bash_generates_steps_script() {
    let fx = TestEtna::new();
    let t1 = fx.plant_workload_repo("T1");

    etna().args(["bash", "--path"]).arg(&t1).assert().success();

    let script = fx.scratch().join("steps.sh");
    let contents = std::fs::read_to_string(&script)
        .unwrap_or_else(|e| panic!("failed to read {}: {}", script.display(), e));
    assert!(
        contents.starts_with("#!/bin/bash"),
        "steps.sh missing shebang; got:\n{}",
        &contents[..contents.len().min(200)]
    );
}
