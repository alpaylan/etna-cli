//! `etna experiment compare`: compare strategies (or any other field) by how
//! quickly they find bugs, using every trial, including the ones that
//! timed out.
//!
//! - Per strategy: solve rate with a Wilson interval, and the Kaplan–Meier
//!   median time to failure with a bootstrap interval.
//! - Per pair: the log-rank test stratified by task (so a strategy isn't
//!   credited for easier tasks), and a task-by-task tally of which one found
//!   the bug faster.
//! - Files: the Kaplan–Meier curves as CSV and as an SVG chart, and the
//!   summary as CSV, under `figures/`.

use std::{collections::BTreeMap, fmt::Write as _};

use serde_json::Value;

use crate::{
    analysis::{
        bootstrap_median_ci, kaplan_meier, km_median, log_rank, outcome, trial_of, wilson, z_for,
        Trial,
    },
    commands::experiment::visualize::select_metrics,
    error_context::Context as _,
    experiment::ExperimentMetadata,
    open_pbt_format::Outcome,
    store::Store,
};

#[derive(Debug, Clone)]
pub struct CompareOptions {
    /// Test file stems whose results to compare.
    pub tests: Vec<String>,
    /// The field whose values are compared, typically `strategy`.
    pub by: String,
    /// The fields that identify a task; trials are paired and stratified by
    /// these.
    pub within: Vec<String>,
    /// Base name of the files written under `figures/`.
    pub figure: String,
    /// Confidence level of every interval, e.g. 0.95.
    pub confidence: f64,
    /// Bootstrap resamples for the median intervals.
    pub bootstrap: usize,
    /// Compare only these values of `by` (e.g. one generator family);
    /// empty compares every value.
    pub only: Vec<String>,
    /// Strategies whose smallest counterexamples are the ground-truth
    /// minima for shrinking (e.g. an exhaustive `Lean`).
    pub ground_truth: Vec<String>,
    /// Only trials run with this shrink mode (`shrink_mode`; trials that
    /// don't record one count as `default`).
    pub shrink_mode: String,
    /// Pool trials on the unmutated program with the mutated ones. By
    /// default they are left out of the comparison and reported apart.
    pub include_baseline: bool,
}

/// A field's value as a label: strings bare, anything else as JSON.
fn label(v: Option<&Value>) -> String {
    match v {
        None => "-".into(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn fmt_time(t: Option<f64>) -> String {
    match t {
        None => "-".into(),
        Some(t) if t < 1e-3 => format!("{:.0}µs", t * 1e6),
        Some(t) if t < 1.0 => format!("{:.1}ms", t * 1000.0),
        Some(t) => format!("{t:.2}s"),
    }
}

fn fmt_ci((lo, hi): (Option<f64>, Option<f64>)) -> String {
    let hi = match hi {
        Some(_) => fmt_time(hi),
        None => "unbounded".into(),
    };
    format!("[{}, {hi}]", fmt_time(lo))
}

/// A trial on the unmutated program (no mutations).
fn is_baseline(m: &crate::store::Metric) -> bool {
    m.data
        .get("mutations")
        .and_then(Value::as_array)
        .is_none_or(|a| a.is_empty())
}

/// Per strategy, how many trials ran on the unmutated program, and each
/// one that reported a bug there, with what it takes to replay it.
fn baseline_report(
    baseline: &[&crate::store::Metric],
    by: &str,
    task_of: &dyn Fn(&crate::store::Metric) -> String,
) -> String {
    if baseline.is_empty() {
        return String::new();
    }
    let mut text = String::from(
        "\nOn the unmutated program (left out of the comparison above; --include-baseline pools them in):\n",
    );
    let mut per: BTreeMap<String, (usize, Vec<&crate::store::Metric>)> = BTreeMap::new();
    for m in baseline {
        let e = per.entry(label(m.data.get(by))).or_default();
        e.0 += 1;
        if outcome(m) == Outcome::FoundBug {
            e.1.push(m);
        }
    }
    for (strategy, (n, failed)) in &per {
        let _ = writeln!(text, "  {strategy}: {n} trial(s), {} failed", failed.len());
        for m in failed {
            let field = |k: &str| {
                m.data
                    .get(k)
                    .map(|v| label(Some(v)))
                    .unwrap_or_else(|| "-".into())
            };
            let mut cex = field("counterexample");
            if cex.chars().count() > 200 {
                cex = cex.chars().take(200).collect::<String>() + "…";
            }
            let _ = writeln!(
                text,
                "    FAILED {} trial {} seed {} at {}{}: counterexample {cex}\n      an unknown bug or a false positive; replay it with `etna workload test {} --strategy {strategy} --property {} --seed {}`",
                task_of(m),
                field("trial"),
                field("seed"),
                field("workload_commit"),
                if m.data.get("workload_dirty") == Some(&Value::Bool(true)) { " (dirty)" } else { "" },
                field("workload"),
                field("property"),
                field("seed"),
            );
        }
    }
    text
}

/// Trials per compared value, then per task.
type Grouped = BTreeMap<String, BTreeMap<String, Vec<Trial>>>;

pub fn invoke(experiment: ExperimentMetadata, options: CompareOptions) -> anyhow::Result<()> {
    if !(options.confidence > 0.0 && options.confidence < 1.0) {
        anyhow::bail!("--confidence must be between 0 and 1, e.g. 0.95");
    }
    let mut store = Store::new(experiment.store.clone())?;
    store.load_metrics()?;
    // Without --tests, every solve-mode trial in the store.
    let all: Vec<&crate::store::Metric> = if options.tests.is_empty() {
        store
            .metrics
            .iter()
            .filter(|m| m.data.get("mode").and_then(Value::as_str) == Some("solve"))
            .collect()
    } else {
        select_metrics(&experiment, &store, &options.tests)?
    };
    let all: Vec<&crate::store::Metric> = all
        .into_iter()
        .filter(|m| {
            m.data
                .get("shrink_mode")
                .and_then(Value::as_str)
                .unwrap_or("default")
                == options.shrink_mode
        })
        .collect();
    let metrics: Vec<&crate::store::Metric> = all
        .iter()
        .copied()
        .filter(|m| {
            options.only.is_empty() || options.only.contains(&label(m.data.get(&options.by)))
        })
        .collect();
    let task_of = |m: &crate::store::Metric| {
        options
            .within
            .iter()
            .map(|f| format!("{f}={}", label(m.data.get(f))))
            .collect::<Vec<_>>()
            .join(" ")
    };

    // Trials on the unmutated program have no bug to find, so they don't
    // belong in a time-to-failure comparison; a failure there is either an
    // unknown bug or a false positive, and is reported on its own (#92).
    let (baseline, metrics): (Vec<&crate::store::Metric>, Vec<&crate::store::Metric>) =
        if options.include_baseline {
            (vec![], metrics)
        } else {
            metrics.into_iter().partition(|m| is_baseline(m))
        };
    let baseline_text = baseline_report(&baseline, &options.by, &task_of);

    let mut grouped: Grouped = BTreeMap::new();
    let mut aborted: BTreeMap<String, usize> = BTreeMap::new();
    let mut untimed_solved = 0usize;
    for m in &metrics {
        let key = label(m.data.get(&options.by));
        let task = task_of(m);
        match trial_of(m) {
            Some(t) => grouped
                .entry(key)
                .or_default()
                .entry(task)
                .or_default()
                .push(t),
            None if outcome(m) == Outcome::Aborted => *aborted.entry(key).or_default() += 1,
            None if outcome(m) == Outcome::FoundBug => untimed_solved += 1,
            None => {}
        }
    }
    if untimed_solved > 0 {
        tracing::warn!(
            "{untimed_solved} trial(s) that found the bug have no usable time (`time` or `time_s`) \
             and are left out of the comparison"
        );
    }
    if grouped.is_empty() {
        print!("{baseline_text}");
        anyhow::bail!(
            "no usable trials on mutated programs in the selection (all aborted, without times, \
             or on the unmutated program; --include-baseline pools those in)"
        );
    }

    let figures = experiment.path.join("figures");
    std::fs::create_dir_all(&figures)
        .with_context(|| format!("Failed to create {}", figures.display()))?;
    let report = render(&grouped, &aborted, &options);
    print!("{}", report.text);
    if untimed_solved > 0 {
        println!(
            "({untimed_solved} trial(s) that found the bug had no `time` or `time_s` and were left out)"
        );
    }
    print!("{baseline_text}");
    if super::compare_shrinking::reports_shrinking(&metrics) {
        let shrink = super::compare_shrinking::report(
            &metrics,
            &all,
            &options.by,
            &task_of,
            &options.ground_truth,
            &options.only,
            1.0 - options.confidence,
            &experiment,
        );
        print!("{}", shrink.text);
        let mut files = vec![
            (
                format!("{}_shrinking.csv", options.figure),
                shrink.trials_csv,
            ),
            (
                format!("{}_shrinking_stats.md", options.figure),
                shrink.stats_md,
            ),
        ];
        for (metric, svg) in shrink.ccps {
            files.push((format!("{}_ccp_{metric}.svg", options.figure), svg));
        }
        for (name, body) in files {
            let path = figures.join(&name);
            std::fs::write(&path, body)
                .with_context(|| format!("Failed to write {}", path.display()))?;
            println!("wrote {}", path.display());
        }
    }
    for (name, body) in [
        (
            format!("{}_summary.csv", options.figure),
            &report.summary_csv,
        ),
        (format!("{}_km.csv", options.figure), &report.km_csv),
        (format!("{}_km.svg", options.figure), &report.svg),
    ] {
        let path = figures.join(&name);
        std::fs::write(&path, body)
            .with_context(|| format!("Failed to write {}", path.display()))?;
        println!("wrote {}", path.display());
    }
    Ok(())
}

struct Rendered {
    text: String,
    summary_csv: String,
    km_csv: String,
    svg: String,
}

fn render(
    grouped: &Grouped,
    aborted: &BTreeMap<String, usize>,
    options: &CompareOptions,
) -> Rendered {
    let z = z_for(options.confidence);
    let pct = (options.confidence * 100.0).round();
    let mut text = String::new();
    let mut summary_csv = format!(
        "{},trials,solved,aborted,solve_rate,solve_rate_lo,solve_rate_hi,median_s,median_lo_s,median_hi_s\n",
        options.by
    );
    let pooled: BTreeMap<&String, Vec<Trial>> = grouped
        .iter()
        .map(|(k, tasks)| (k, tasks.values().flatten().copied().collect()))
        .collect();

    let width = pooled
        .keys()
        .map(|k| k.len())
        .max()
        .unwrap_or(0)
        .max(options.by.len());
    let _ = writeln!(
        text,
        "{:width$}  {:>6}  {:>6}  {:>21}  {:>8}  {:>26}",
        options.by,
        "trials",
        "solved",
        format!("solve rate [{pct}% CI]"),
        "median",
        format!("median [{pct}% CI]"),
    );
    for (key, trials) in &pooled {
        let solved = trials.iter().filter(|t| t.solved).count();
        let (lo, hi) = wilson(solved, trials.len(), z);
        let median = km_median(trials);
        let ci = bootstrap_median_ci(trials, options.bootstrap, options.confidence, 0x5eed);
        let rate = solved as f64 / trials.len() as f64;
        let _ = writeln!(
            text,
            "{key:width$}  {:>6}  {:>6}  {:>21}  {:>8}  {:>26}",
            trials.len(),
            solved,
            format!(
                "{:.0}% [{:.0}%, {:.0}%]",
                rate * 100.0,
                lo * 100.0,
                hi * 100.0
            ),
            fmt_time(median),
            fmt_ci(ci),
        );
        let num = |v: Option<f64>| v.map(|v| format!("{v:.6}")).unwrap_or_default();
        let _ = writeln!(
            summary_csv,
            "{},{},{solved},{},{rate:.6},{lo:.6},{hi:.6},{},{},{}",
            csv(key),
            trials.len(),
            aborted.get(*key).copied().unwrap_or(0),
            num(median),
            num(ci.0),
            num(ci.1)
        );
    }
    let total_aborted: usize = aborted.values().sum();
    if total_aborted > 0 {
        let _ = writeln!(
            text,
            "({total_aborted} aborted trial(s) left out; `etna experiment check` lists them)"
        );
    }

    let keys: Vec<&String> = grouped.keys().collect();
    if keys.len() > 1 {
        let _ = writeln!(text, "\nPairwise, over the tasks both were run on:");
    }
    for (i, a) in keys.iter().enumerate() {
        for b in &keys[i + 1..] {
            let shared: Vec<(&Vec<Trial>, &Vec<Trial>)> = grouped[*a]
                .iter()
                .filter_map(|(task, ta)| grouped[*b].get(task).map(|tb| (ta, tb)))
                .collect();
            if shared.is_empty() {
                let _ = writeln!(text, "  {a} vs {b}: no tasks in common");
                continue;
            }
            let strata: Vec<(&[Trial], &[Trial])> = shared
                .iter()
                .map(|(x, y)| (x.as_slice(), y.as_slice()))
                .collect();
            let test = match log_rank(&strata) {
                Some((chi2, p, o_minus_e)) => {
                    let faster = if o_minus_e > 0.0 { a } else { b };
                    format!(
                        "log-rank chi2 {chi2:.2}, p {}{}",
                        fmt_p(p),
                        if p < 1.0 - options.confidence {
                            format!(" ({faster} finds bugs faster)")
                        } else {
                            String::from(" (no significant difference)")
                        }
                    )
                }
                None => "log-rank: no bugs found by either".into(),
            };
            let tally = paired_tally(&shared);
            let _ = writeln!(
                text,
                "  {a} vs {b} ({} task(s)): {test}\n    faster: {a} {}, {b} {}, tie {}; only {a} solved {}, only {b} solved {}, neither {}",
                shared.len(),
                tally.a_faster,
                tally.b_faster,
                tally.ties,
                tally.only_a,
                tally.only_b,
                tally.neither
            );
        }
    }

    let mut km_csv = format!("{},time_s,survival,found,at_risk,events\n", options.by);
    let mut curves: Vec<(&String, Vec<(f64, f64)>)> = Vec::new();
    for (key, trials) in &pooled {
        let mut points = Vec::new();
        for step in kaplan_meier(trials) {
            let _ = writeln!(
                km_csv,
                "{},{:.6},{:.6},{:.6},{},{}",
                csv(key),
                step.time,
                step.survival,
                1.0 - step.survival,
                step.at_risk,
                step.events
            );
            points.push((step.time, 1.0 - step.survival));
        }
        let end = trials.iter().map(|t| t.time).fold(0.0, f64::max);
        curves.push((key, with_end(points, end)));
    }
    let svg = svg_chart(&curves, &options.by);

    Rendered {
        text,
        summary_csv,
        km_csv,
        svg,
    }
}

/// Extend a curve flat to the last observed time, so a strategy whose last
/// trials were censored doesn't look like it stopped early.
fn with_end(mut points: Vec<(f64, f64)>, end: f64) -> Vec<(f64, f64)> {
    let last = points.last().map(|p| p.1).unwrap_or(0.0);
    if points.last().is_none_or(|p| p.0 < end) {
        points.push((end, last));
    }
    points
}

fn fmt_p(p: f64) -> String {
    if p < 0.001 {
        "< 0.001".into()
    } else {
        format!("{p:.3}")
    }
}

fn csv(s: &str) -> String {
    if s.contains(',') || s.contains('"') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

#[derive(Debug, Default, PartialEq)]
struct Tally {
    a_faster: usize,
    b_faster: usize,
    ties: usize,
    only_a: usize,
    only_b: usize,
    neither: usize,
}

/// Per task, compare the two Kaplan–Meier medians. A task counts as solved
/// by a side when its median is defined (more than half its trials found
/// the bug, as far as the data shows).
fn paired_tally(shared: &[(&Vec<Trial>, &Vec<Trial>)]) -> Tally {
    let mut t = Tally::default();
    for (a, b) in shared {
        match (km_median(a), km_median(b)) {
            (Some(x), Some(y)) if x < y => t.a_faster += 1,
            (Some(x), Some(y)) if y < x => t.b_faster += 1,
            (Some(_), Some(_)) => t.ties += 1,
            (Some(_), None) => t.only_a += 1,
            (None, Some(_)) => t.only_b += 1,
            (None, None) => t.neither += 1,
        }
    }
    t
}

const PALETTE: [&str; 8] = [
    "#1f77b4", "#d62728", "#2ca02c", "#9467bd", "#ff7f0e", "#17becf", "#8c564b", "#e377c2",
];

/// The fraction of trials that found the bug by time t, one step curve per
/// compared value, on a log time axis (PBT times span orders of magnitude).
fn svg_chart(curves: &[(&String, Vec<(f64, f64)>)], by: &str) -> String {
    let (w, h) = (760.0, 460.0);
    let (left, right, top, bottom) = (70.0, 180.0, 30.0, 60.0);
    let (pw, ph) = (w - left - right, h - top - bottom);
    let times = curves
        .iter()
        .flat_map(|(_, p)| p.iter().map(|q| q.0))
        .filter(|t| *t > 0.0);
    let tmin = times.clone().fold(f64::INFINITY, f64::min);
    let tmax = times.fold(0.0, f64::max);
    let (lo, hi) = if tmin.is_finite() && tmax > tmin {
        (tmin.log10().floor(), tmax.log10().ceil())
    } else {
        (-3.0, 2.0)
    };
    let x = |t: f64| left + ((t.max(10f64.powf(lo)).log10() - lo) / (hi - lo)) * pw;
    let y = |f: f64| top + (1.0 - f) * ph;

    let mut s = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" font-family="sans-serif" font-size="12">
<rect width="{w}" height="{h}" fill="white"/>
"#
    );
    for i in 0..=4 {
        let f = i as f64 / 4.0;
        let _ = writeln!(
            s,
            r##"<line x1="{left}" x2="{}" y1="{y}" y2="{y}" stroke="#ddd"/><text x="{}" y="{}" text-anchor="end">{}%</text>"##,
            left + pw,
            left - 8.0,
            y(f) + 4.0,
            (f * 100.0) as i32,
            y = y(f)
        );
    }
    let mut e = lo as i32;
    while e as f64 <= hi {
        let t = 10f64.powi(e);
        let lab = if t < 1e-3 {
            format!("{}µs", (t * 1e6).round())
        } else if t < 1.0 {
            format!("{}ms", (t * 1e3).round())
        } else {
            format!("{t}s")
        };
        let _ = writeln!(
            s,
            r##"<line x1="{x}" x2="{x}" y1="{top}" y2="{}" stroke="#eee"/><text x="{x}" y="{}" text-anchor="middle">{lab}</text>"##,
            top + ph,
            top + ph + 18.0,
            x = x(t)
        );
        e += 1;
    }
    let _ = writeln!(
        s,
        r##"<rect x="{left}" y="{top}" width="{pw}" height="{ph}" fill="none" stroke="#333"/>
<text x="{}" y="{}" text-anchor="middle">time (log scale)</text>
<text transform="translate(18,{}) rotate(-90)" text-anchor="middle">trials that found the bug (Kaplan–Meier)</text>"##,
        left + pw / 2.0,
        h - 18.0,
        top + ph / 2.0
    );
    for (i, (name, points)) in curves.iter().enumerate() {
        let color = PALETTE[i % PALETTE.len()];
        let mut d = format!("M{:.1},{:.1}", x(10f64.powf(lo)), y(0.0));
        let mut prev = 0.0;
        for (t, f) in points {
            let _ = write!(d, " H{:.1} V{:.1}", x(*t), y(prev));
            let _ = write!(d, " V{:.1}", y(*f));
            prev = *f;
        }
        let _ = writeln!(
            s,
            r#"<path d="{d}" fill="none" stroke="{color}" stroke-width="2"/>"#
        );
        let ly = top + 14.0 + 20.0 * i as f64;
        let _ = writeln!(
            s,
            r#"<line x1="{}" x2="{}" y1="{ly}" y2="{ly}" stroke="{color}" stroke-width="3"/><text x="{}" y="{}">{}</text>"#,
            left + pw + 14.0,
            left + pw + 34.0,
            left + pw + 40.0,
            ly + 4.0,
            xml(name)
        );
    }
    let _ = writeln!(
        s,
        r#"<text x="{}" y="{}" font-weight="bold">{}</text>"#,
        left + pw + 14.0,
        top - 8.0,
        xml(by)
    );
    s.push_str("</svg>\n");
    s
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tr(time: f64, solved: bool) -> Trial {
        Trial { time, solved }
    }

    #[test]
    fn paired_tally_classifies_each_task() {
        let fast = vec![tr(1.0, true), tr(1.0, true)];
        let slow = vec![tr(5.0, true), tr(5.0, true)];
        let never = vec![tr(9.0, false), tr(9.0, false)];
        let shared = vec![
            (&fast, &slow),
            (&slow, &fast),
            (&fast, &fast),
            (&fast, &never),
            (&never, &slow),
            (&never, &never),
        ];
        assert_eq!(
            paired_tally(&shared),
            Tally {
                a_faster: 1,
                b_faster: 1,
                ties: 1,
                only_a: 1,
                only_b: 1,
                neither: 1
            }
        );
    }

    #[test]
    fn render_reports_rates_medians_and_a_significant_log_rank() {
        let mut grouped: Grouped = BTreeMap::new();
        for task in 0..5 {
            let t = format!("task={task}");
            grouped.entry("fast".into()).or_default().insert(
                t.clone(),
                (1..=10).map(|i| tr(0.01 * i as f64, true)).collect(),
            );
            grouped
                .entry("slow".into())
                .or_default()
                .insert(t, (1..=10).map(|i| tr(1.0 + i as f64, i <= 6)).collect());
        }
        let options = CompareOptions {
            tests: vec![],
            by: "strategy".into(),
            within: vec!["task".into()],
            figure: "cmp".into(),
            confidence: 0.95,
            bootstrap: 200,
            only: vec![],
            ground_truth: vec![],
            shrink_mode: "default".into(),
            include_baseline: false,
        };
        let r = render(&grouped, &BTreeMap::new(), &options);
        assert!(r.text.contains("fast vs slow (5 task(s))"), "{}", r.text);
        assert!(r.text.contains("(fast finds bugs faster)"), "{}", r.text);
        assert!(r.text.contains("faster: fast 5, slow 0"), "{}", r.text);
        assert!(r
            .summary_csv
            .lines()
            .nth(1)
            .unwrap()
            .starts_with("fast,50,50,0,1.0"));
        assert!(r.km_csv.starts_with("strategy,time_s,survival"));
        assert!(r.svg.starts_with("<svg") && r.svg.contains(">slow</text>"));
    }
}
