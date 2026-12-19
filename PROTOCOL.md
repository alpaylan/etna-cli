# ETNA Proto

ETNA assumes 3 protocols over JSON for communication between ETNA and the framework, one for describing the tests to run,
one for invoking the framework, and one for reading the results from the frameworks.

## Test Description Protocol

The input parameters are passed in a JSON `test` object, examples of which can be found in `templates/tests/`.

The `test` object follows the following structure, `schemas/test.json` contains the schema for validation:

```json
[
        {
        "language": "Haskell",
        "workload": "BST",
        "mutations": [
            "insert_1"
        ],
        "trials": 10,
        "timeout": 60,
        "cross": false,
        "params": [],
        "tasks": [
            {
                "strategy": "Correct",
                "property": "InsertInsert"
            },
            {
                "strategy": "Correct",
                "property": "InsertPost"
            },
        ]
    },
]
```

All top level fields are used by ETNA for configuring the the experiment, the users can inject additional parameters
in the `params` field, which can be passed to the framework using the framework adapter.

## Test Invocation Protocol

The input parameters are passed in a JSON `invoke` object, examples of which can be found in `templates/invokes/`.

The `invoke` object follows the following structure, `schemas/invoke.json` contains the schema for validation:

```json
{
    "clean_steps": [
        {
            "Command": { "command": "make", "args": [ "clean" ] }
        }
    ],
    "build_steps": [
        {
            "Command": { "command": "${workload_path}/build" }
        },
        {
            "Command": { "command": "${workload_path}/build_generator", "args": [ "!{generator}" ] }
        },
        {
            "Command": { "command": "${workload_path}/build_fuzzer", "args": [ "!fuzzer" ] }
        },
        {
            "Command": { "command": "${workload_path}/build_sampler", "args": [ "!sampler" ] }
        }
    ],
    "run_step": {
        "Match": {
            "value": "strategy",
            "options": {
                "fuzzer": {
                    "Command": { "command": "${workload_path}/main_exec", "args": [ "\"${strategy}_exec $property\""] }
                },
                "generator": {
                    "Match": {
                        "value": "cross",
                        "options": {
                            "false": {
                                "Command": { "command": "${workload_path}/${strategy}_test_runner.native", "args": [ "$property" ] }
                            },
                            "true": {
                                "Command": { "command": "${workload_path}/${strategy}_sampler.native", "args": [ "$property", "$tests" ] }
                            }
                        }
                    }
                }
            }
        }
    },
    "tags": {
        "generator": [
            "BespokeGenerator",
            "SpecificationBasedGenerator",
            "TypeBasedGenerator"
        ],
        "fuzzer": [
            "TypeBasedFuzzer"
        ],
        "sampler": [
            "BespokeGenerator"
        ]
    }
}
```

todo: Explain the semantics of each field.

## Result Reading Protocol

The output of the framework is read using a JSON `result` object, examples of which can be found in `templates/results/`.

The `result` object follows the following structure, `schemas/result.json` contains the schema for validation:

```json
{
    "status": "FoundBug",
    "tests": 100,
    "passed": 95,
    "discarded": 4,
    "time": "0.42s",
    "counterexample": "(42 43)",
}
```

```json
{
    "status": "TimedOut",
    "tests": 100,
    "passed": 95,
    "discarded": 5,
    "timeout": 30,
}
```

```json
{
    "status": "Finished",
    "tests": 105,
    "passed": 100,
    "discarded": 5,
}
```

```json
{
    "status": "GaveUp",
    "tests": 105,
    "passed": 5,
    "discarded": 100,
}
```

```json
{
    "status": "Aborted",
    "error": "Failed to run the command",
    "tests": 0,
    "passed": 0,
    "discarded": 0,
}
```

### Timeouts

ETNA runs each trial in its own process group. When the trial's `timeout`
passes, the group gets `SIGTERM`, then `SIGKILL` one second later. A runner
that catches `SIGTERM` and prints a result line (for example
`{"status": "timed_out", "tests": 1234, ...}`) in that second has it recorded
as the trial's result, with its counts. Otherwise the trial is recorded as
`timed_out` with no counts. The budget is available to steps as `${timeout}`.

Setup and build steps are capped at two hours each by default; pass
`--params build_timeout=SECONDS` to change that (`0` for no limit).

### Seeds

A step that contains `${seed}` gets a seed for each trial: a non-negative
integer below 2^31, so every framework can take it as a 32-bit int. The seed
is derived from the trial's identity (language, workload, mutations, task,
mode, trial number) and a base seed, `--params seed=N` (default 0). Rerunning
the same trial gives the same seed, different trials get different seeds, and
changing `N` gives a fresh set. The seed is recorded in the trial's metric as
`seed`. `--params trial_seed=N` passes N itself to every trial instead, to
replay one recorded trial; `etna workload test --seed N` does this.

Steps that don't use `${seed}` are unaffected, and their metrics have no
`seed`, because ETNA can't vouch for a seed the framework never received.
Adapters opt in by passing `${seed}` to their framework's seed option.

### Setup steps that run once

A setup step with `"once": true` runs the first time a run needs it and is
skipped afterwards:

```json
{ "Command": { "command": "opam", "args": ["install", "--deps-only", "."], "once": true } }
```

ETNA records the run under `$ETNA_HOME/setup-done/`, keyed by the workload
directory, its checked-out commit and the command. So the step runs again
when the workload moves to another commit or the command changes, and
`--params rerun_setup=1` forces it. Steps without `once` run before every
test, as before.

### Setup and build steps that depend on the strategy

Setup and build steps see the test's params (`workload_path`, test
`params`, `--params`) and the task's `strategy`, but no other task field.
They may use `${strategy}`, or `Match` on it, to build only what a
strategy needs:

```json
"build_steps": [
    { "Match": { "value": "strategy", "options": {
        "plausible": { "Command": { "command": "lake", "args": ["build"], "run_at": "${workload_path}" } },
        "basalt": { "Command": { "command": "lake", "args": ["build"], "run_at": "${workload_path}/basalt" } }
    } } }
],
"tags": { "basalt": ["basaltDirect", "basaltBespoke"] }
```

An option is picked by the strategy's name, or by a tag that lists it.

How often the steps run:

- If neither the setup nor the build steps use the strategy, they run once
  per test, before its first task.
- If the build steps use it, the setup steps still run once per test, up
  front, and the build steps run before a task when they resolve, with
  that task's strategy, to other commands than the ones that last ran for
  this workload in the test. Consecutive tasks that need the same build
  build once, and a build no task needs never runs. Tasks whose trials are
  all in the store don't build.
- If the setup steps use it, they are treated the same way, and the build
  steps run after each time they do.

In cross mode the producer's steps are handled the same way, with the same
task's strategy. A task whose strategy matches no option, or whose build
fails, fails without a result, like a failed up-front build, and the tasks
after it that need the same build fail without running it again. The
other tasks run. `etna workload build` takes the strategy as
`--params strategy=NAME`.

### Test mode inputs and counterexamples

In `test` mode (and for the consumer in `cross` mode) the step receives, as
`${inputs}`, the path of a file holding the inputs as one s-expression list,
`(s1 s2 ...)`. Each element is one input in the workload's own textual
format, e.g. `((T E 2 1 E) 0 2 0)` for a BST case. An input that isn't a
single s-expression is passed as a string literal. The step runs the
property over the inputs and prints a result line, like `solve` does.

For `experiment check` and `run --crosscheck` to replay found bugs, a
`solve` step's `counterexample` must be in that same format, so the `test`
step can read it back.

### Shrinking

A step can take `${shrink_budget}`: `default` (the framework's own cap,
also used when `--params shrink_budget=...` isn't given), `none` (no
shrinking), or a number N (the framework's cap set to N). What the cap
counts differs between frameworks. For example, QuickCheck counts every
shrink attempt, while Hedgehog counts accepted shrinks. Etna passes the
value through as given. The Haskell workloads read it as `ETNA_SHRINKS`,
e.g. `"env": { "ETNA_SHRINKS": "${shrink_budget}" }` on the solve step.

A result's time is `time` (a duration such as `"1.5ms"`, or a number of
seconds), or `time_s` (seconds).

A result line may report the shrinking phase with these optional fields.
`etna experiment compare` analyses them when they are present:

| Field | Meaning |
|---|---|
| `pre_counterexample` | the failing input as first found, before shrinking (same format as `counterexample`) |
| `time_pre_failure` | seconds until the first failure |
| `time_shrinking` | seconds spent shrinking |
| `shrinking_passed` / `shrinking_failed` / `shrinking_discarded` | shrink candidates on which the property held / still failed / whose precondition failed |
| `shrink_mode` | `default`, `none` or `fixed`, as the workload applied it |
