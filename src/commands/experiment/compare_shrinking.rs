//! The shrinking part of `etna experiment compare`, after "Evaluating
//! Shrinking" (Keles, Miao, Lampropoulos; Haskell Symposium 2026).
//!
//! It runs when the trials report shrinking (`pre_counterexample` or
//! `time_shrinking`), and uses only trials that found the bug. Per trial:
//! - the post-shrink counterexample's tree edit distance to the nearest
//!   ground-truth minimum (`ted-to-gt`), and its size (`cex-size`);
//! - the shrinking time (`time-shrinking-ms`), and that time per unit of
//!   distance removed by shrinking (`ms-per-edit`);
//! - the time spent before the failure (`bug-finding-time-ms`);
//! - the failure rate among shrink candidates (sample efficiency).
//!
//! Ground truth for a task is the set of smallest counterexamples that the
//! `--ground-truth` strategies (e.g. LeanCheck's exhaustive `Lean`) found,
//! and otherwise the task's `witnesses` in the workload's etna.toml.
//!
//! Strategies are compared per metric on per-task medians: Friedman across
//! the tasks every strategy has, then, if it rejects, Holm-corrected
//! pairwise Wilcoxon signed-rank tests with rank-biserial effect sizes.
//! All metrics are lower-is-better.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fmt::Write as _,
};

use serde_json::Value;

use crate::{
    analysis::outcome,
    experiment::ExperimentMetadata,
    nonparametric::{average_ranks, friedman, holm, median, rank_biserial, wilcoxon},
    open_pbt_format::Outcome,
    store::Metric,
    tree_distance,
    workload::{Witness, WorkloadManifest},
};

/// Whether any of `metrics` reports shrinking.
pub(crate) fn reports_shrinking(metrics: &[&Metric]) -> bool {
    metrics
        .iter()
        .any(|m| m.data.contains_key("pre_counterexample") || m.data.contains_key("time_shrinking"))
}

fn text(m: &Metric, k: &str) -> Option<String> {
    match m.data.get(k)? {
        Value::String(s) if !s.trim().is_empty() => Some(s.clone()),
        _ => None,
    }
}

/// A number, or a duration string ("12ms", "0.3s") in seconds.
fn seconds(m: &Metric, k: &str) -> Option<f64> {
    match m.data.get(k)? {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => crate::duration::parse(s).ok().map(|d| d.as_secs_f64()),
        _ => None,
    }
}

fn count(m: &Metric, k: &str) -> Option<f64> {
    m.data.get(k)?.as_f64()
}

/// A task for ground-truth purposes: the property (without a `prop_`
/// prefix) and its mutations, sorted.
fn gt_key(m: &Metric) -> (String, String) {
    let prop = m
        .data
        .get("property")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_start_matches("prop_")
        .to_string();
    (prop, mutations_of(m))
}

fn mutations_of(m: &Metric) -> String {
    let mut muts: Vec<String> = m
        .data
        .get("mutations")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    muts.sort();
    muts.join(",")
}

type GroundTruth = HashMap<(String, String), Vec<String>>;

/// The smallest counterexamples per task: from the trials of
/// `strategies`, or else from the workloads' etna.toml witnesses.
fn ground_truth(
    all: &[&Metric],
    by: &str,
    strategies: &[String],
    experiment: &ExperimentMetadata,
) -> (GroundTruth, &'static str) {
    let mut found: HashMap<(String, String), BTreeSet<String>> = HashMap::new();
    let mut source = "none";
    if !strategies.is_empty() {
        for m in all {
            let s = m.data.get(by).and_then(Value::as_str).unwrap_or("");
            if !strategies.iter().any(|g| g == s) || outcome(m) != Outcome::FoundBug {
                continue;
            }
            if let Some(cex) = text(m, "counterexample").or_else(|| text(m, "pre_counterexample")) {
                found.entry(gt_key(m)).or_default().insert(cex);
            }
        }
        source = "ground-truth strategies";
    }
    if found.is_empty() {
        let workloads: BTreeSet<String> = all
            .iter()
            .filter_map(|m| {
                m.data
                    .get("workload")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .collect();
        for wl in workloads {
            let Some(dir) = experiment.workload_path(&wl) else {
                continue;
            };
            let Ok(manifest) = WorkloadManifest::read(&dir) else {
                continue;
            };
            for g in &manifest.tasks {
                let mut muts = g.mutations.clone();
                muts.sort();
                for t in &g.tasks {
                    for w in &t.witnesses {
                        if let Witness::Input { input, .. } = w {
                            found
                                .entry((
                                    t.property.trim_start_matches("prop_").to_string(),
                                    muts.join(","),
                                ))
                                .or_default()
                                .insert(input.clone());
                        }
                    }
                }
            }
        }
        if !found.is_empty() {
            source = "etna.toml witnesses";
        }
    }
    let gt = found
        .into_iter()
        .map(|(k, cexes)| {
            let min = cexes
                .iter()
                .map(|c| tree_distance::size(c))
                .min()
                .unwrap_or(0);
            let minimal: Vec<String> = cexes
                .into_iter()
                .filter(|c| tree_distance::size(c) == min)
                .collect();
            (k, minimal)
        })
        .collect();
    (gt, source)
}

/// One trial that found the bug, with its shrinking measurements.
struct ShrinkTrial {
    strategy: String,
    task: String,
    row: Vec<String>,
    values: BTreeMap<&'static str, f64>,
}

const METRICS: [(&str, &str, bool); 5] = [
    (
        "ted-to-gt",
        "tree edit distance to the nearest ground-truth minimum",
        false,
    ),
    ("cex-size", "shrunk counterexample size (nodes)", false),
    ("time-shrinking-ms", "shrinking time (ms)", true),
    (
        "ms-per-edit",
        "shrinking ms per unit of distance removed",
        true,
    ),
    ("bug-finding-time-ms", "time before the failure (ms)", true),
];

pub(crate) struct ShrinkReport {
    pub(crate) text: String,
    pub(crate) trials_csv: String,
    pub(crate) stats_md: String,
    pub(crate) ccps: Vec<(String, String)>,
}

/// `selected`: the trials being compared. `all`: every trial in the
/// store's selection, for ground truth. `task_of` names a trial's task.
#[allow(clippy::too_many_arguments)]
pub(crate) fn report(
    selected: &[&Metric],
    all: &[&Metric],
    by: &str,
    task_of: &dyn Fn(&Metric) -> String,
    ground_truth_strategies: &[String],
    order: &[String],
    alpha: f64,
    experiment: &ExperimentMetadata,
) -> ShrinkReport {
    let (gt, gt_source) = ground_truth(all, by, ground_truth_strategies, experiment);
    let mut cache: HashMap<(String, String), Option<usize>> = HashMap::new();
    let mut ted_to_set = |cex: &str, set: &[String]| -> Option<f64> {
        set.iter()
            .filter_map(|g| {
                *cache
                    .entry((cex.to_string(), g.clone()))
                    .or_insert_with(|| tree_distance::distance(cex, g))
            })
            .min()
            .map(|d| d as f64)
    };

    let mut trials = Vec::new();
    for m in selected.iter().filter(|m| outcome(m) == Outcome::FoundBug) {
        let strategy = m
            .data
            .get(by)
            .and_then(Value::as_str)
            .unwrap_or("-")
            .to_string();
        let cex = text(m, "counterexample");
        let pre = text(m, "pre_counterexample");
        let set = gt.get(&gt_key(m));
        let post_ted = cex.as_deref().zip(set).and_then(|(c, s)| ted_to_set(c, s));
        let pre_ted = pre.as_deref().zip(set).and_then(|(c, s)| ted_to_set(c, s));
        let shrink_s = seconds(m, "time_shrinking");
        let pre_s = seconds(m, "time_pre_failure");
        let (sp, sf, sd) = (
            count(m, "shrinking_passed"),
            count(m, "shrinking_failed"),
            count(m, "shrinking_discarded"),
        );
        let mut values = BTreeMap::new();
        if let Some(d) = post_ted {
            values.insert("ted-to-gt", d);
        }
        if let Some(c) = &cex {
            values.insert("cex-size", tree_distance::size(c) as f64);
        }
        if let Some(t) = shrink_s {
            values.insert("time-shrinking-ms", t * 1000.0);
        }
        if let (Some(pre), Some(post), Some(t)) = (pre_ted, post_ted, shrink_s) {
            if pre - post > 0.0 {
                values.insert("ms-per-edit", t * 1000.0 / (pre - post));
            }
        }
        if let Some(t) = pre_s {
            values.insert("bug-finding-time-ms", t * 1000.0);
        }
        let num = |v: Option<f64>| v.map(|v| v.to_string()).unwrap_or_default();
        let row = vec![
            strategy.clone(),
            task_of(m),
            m.data
                .get("trial")
                .map(|v| v.to_string())
                .unwrap_or_default(),
            num(pre.as_deref().map(|c| tree_distance::size(c) as f64)),
            num(cex.as_deref().map(|c| tree_distance::size(c) as f64)),
            num(set
                .and_then(|s| s.first())
                .map(|c| tree_distance::size(c) as f64)),
            num(pre_ted),
            num(post_ted),
            num(shrink_s),
            num(pre_s),
            num(sp),
            num(sf),
            num(sd),
        ];
        trials.push(ShrinkTrial {
            strategy,
            task: task_of(m),
            row,
            values,
        });
    }

    let mut trials_csv = String::from(
        "strategy,task,trial,pre_size,cex_size,gt_size,pre_ted_to_gt,ted_to_gt,time_shrinking_s,time_pre_failure_s,shrinking_passed,shrinking_failed,shrinking_discarded\n",
    );
    for t in &trials {
        let cells: Vec<String> = t.row.iter().map(|c| csv(c)).collect();
        let _ = writeln!(trials_csv, "{}", cells.join(","));
    }

    // In the order the user listed them (`--only`), else alphabetical.
    let mut strategies: Vec<String> = trials
        .iter()
        .map(|t| t.strategy.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    strategies.sort_by_key(|s| order.iter().position(|o| o == s).unwrap_or(usize::MAX));

    let mut text = String::new();
    let _ = writeln!(
        text,
        "\nShrinking ({} trial(s) that found the bug; ground truth: {gt_source}, {} task(s)):",
        trials.len(),
        gt.len()
    );
    // Sample efficiency: the share of shrink candidates that still failed.
    for s in &strategies {
        let (mut f, mut total) = (0.0, 0.0);
        for t in trials.iter().filter(|t| &t.strategy == s) {
            let r = &t.row;
            let p = |i: usize| r[i].parse::<f64>().ok();
            if let (Some(sp), Some(sf), Some(sd)) = (p(10), p(11), p(12)) {
                f += sf;
                total += sp + sf + sd;
            }
        }
        if total > 0.0 {
            let _ = writeln!(
                text,
                "  {s}: {:.0}% of {} shrink candidates still failed",
                100.0 * f / total,
                total as u64
            );
        }
    }

    let mut stats_md = String::from(
        "# Friedman + post-hoc Holm-Wilcoxon\n\nPer metric: Friedman omnibus across tasks on per-task medians; on rejection, Holm-corrected pairwise Wilcoxon signed-rank post-hoc. Lower is better. r = matched-pairs rank-biserial (negative ⇒ first strategy better).\n\n",
    );
    let mut ccps = Vec::new();
    for (metric, label, log) in METRICS {
        // Per strategy, per task: the median over its trials.
        let mut med: BTreeMap<&str, BTreeMap<&str, f64>> = BTreeMap::new();
        let mut per: BTreeMap<(&str, &str), Vec<f64>> = BTreeMap::new();
        for t in &trials {
            if let Some(v) = t.values.get(metric) {
                per.entry((t.strategy.as_str(), t.task.as_str()))
                    .or_default()
                    .push(*v);
            }
        }
        for ((s, task), vs) in &per {
            med.entry(s).or_default().insert(task, median(vs));
        }
        if med.is_empty() {
            continue;
        }
        let ordered: Vec<(&str, Vec<f64>)> = strategies
            .iter()
            .filter_map(|s| {
                med.get(s.as_str())
                    .map(|m| (s.as_str(), m.values().copied().collect()))
            })
            .collect();
        let total_tasks = selected
            .iter()
            .map(|m| task_of(m))
            .collect::<BTreeSet<_>>()
            .len();
        ccps.push((
            metric.to_string(),
            ccp_svg(&ordered, total_tasks, label, log),
        ));
        let common: Vec<&str> = {
            let mut sets = strategies.iter().map(|s| {
                med.get(s.as_str())
                    .map(|m| m.keys().copied().collect::<BTreeSet<_>>())
            });
            match sets.next().flatten() {
                None => vec![],
                Some(first) => sets
                    .try_fold(first, |acc, s| {
                        s.map(|s| acc.intersection(&s).copied().collect())
                    })
                    .map(|s: BTreeSet<&str>| s.into_iter().collect())
                    .unwrap_or_default(),
            }
        };
        let _ = writeln!(stats_md, "- **{metric}**  (N={} tasks)", common.len());
        if strategies.len() < 2 || common.len() < 3 {
            let line = format!(
                "  {metric}: {} common task(s) across {} strateg(ies); not compared",
                common.len(),
                strategies.len()
            );
            let _ = writeln!(text, "{line}");
            let _ = writeln!(stats_md, "  - skipped: {} common task(s)", common.len());
            continue;
        }
        let rows: Vec<Vec<f64>> = common
            .iter()
            .map(|task| strategies.iter().map(|s| med[s.as_str()][task]).collect())
            .collect();
        let all_tied = rows.iter().all(|r| r.iter().all(|v| *v == r[0]));
        let (chi, p) = if all_tied {
            (0.0, 1.0)
        } else {
            friedman(&rows)
        };
        let ranks = average_ranks(&rows);
        let ranks_str = strategies
            .iter()
            .zip(&ranks)
            .map(|(s, r)| format!("{s} {r:.2}"))
            .collect::<Vec<_>>()
            .join(" · ");
        let verdict = if p < alpha { "REJECT" } else { "n.s." };
        let _ = writeln!(
            text,
            "  {metric} (N={} tasks): Friedman chi2={chi:.2}, p={} -> {verdict} | avg ranks: {ranks_str}",
            common.len(),
            g4(p)
        );
        let _ = writeln!(
            stats_md,
            "  - Friedman χ²={chi:.2}, p={} → **{verdict}**  | avg ranks: {ranks_str}",
            g4(p)
        );
        if p >= alpha {
            continue;
        }
        let mut raw = Vec::new();
        let mut info = Vec::new();
        for i in 0..strategies.len() {
            for j in i + 1..strategies.len() {
                let a: Vec<f64> = rows.iter().map(|r| r[i]).collect();
                let b: Vec<f64> = rows.iter().map(|r| r[j]).collect();
                let diffs: Vec<f64> = a.iter().zip(&b).map(|(x, y)| x - y).collect();
                raw.push(wilcoxon(&a, &b).unwrap_or(1.0));
                let (r, nz) = rank_biserial(&a, &b);
                info.push((i, j, median(&diffs), nz, r));
            }
        }
        for ((i, j, mdiff, nz, r), (pr, pa)) in info.iter().zip(raw.iter().zip(holm(&raw))) {
            let star = if pa < 0.001 {
                "***"
            } else if pa < 0.01 {
                "**"
            } else if pa < 0.05 {
                "*"
            } else {
                "n.s."
            };
            let line = format!(
                "{} vs {}: median Δ={mdiff:+.2}, nonzero={nz}/{}, r={r:+.3}, p={}, p_Holm={} {star}",
                strategies[*i],
                strategies[*j],
                common.len(),
                g4(*pr),
                g4(pa)
            );
            let _ = writeln!(text, "    {line}");
            let _ = writeln!(stats_md, "    - {line}");
        }
    }

    ShrinkReport {
        text,
        trials_csv,
        stats_md,
        ccps,
    }
}

/// Python's `{:.4g}`: four significant digits, scientific when tiny.
fn g4(p: f64) -> String {
    if p == 0.0 {
        return "0".into();
    }
    let exp = p.abs().log10().floor() as i32;
    if !(-4..4).contains(&exp) {
        let m = p / 10f64.powi(exp);
        let m = format!("{m:.3}");
        let m = m.trim_end_matches('0').trim_end_matches('.');
        format!("{m}e{}{:02}", if exp < 0 { "-" } else { "+" }, exp.abs())
    } else {
        let decimals = (3 - exp).max(0) as usize;
        let s = format!("{p:.decimals$}");
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s
        }
    }
}

fn csv(s: &str) -> String {
    if s.contains(',') || s.contains('"') || s.contains('\n') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

const PALETTE: [&str; 8] = [
    "#1b7837", "#2166ac", "#b35806", "#762a83", "#d6604d", "#4393c3", "#8c510a", "#e7298a",
];

/// A cumulative count plot: for each strategy, the number of tasks whose
/// median is at most x (log x axis for times).
fn ccp_svg(series: &[(&str, Vec<f64>)], total_tasks: usize, xlabel: &str, log: bool) -> String {
    let (w, h) = (760.0, 460.0);
    let (left, right, top, bottom) = (70.0, 180.0, 30.0, 60.0);
    let (pw, ph) = (w - left - right, h - top - bottom);
    let values: Vec<f64> = series
        .iter()
        .flat_map(|(_, vs)| vs.iter().copied())
        .filter(|v| v.is_finite() && (!log || *v > 0.0))
        .collect();
    let ymax = total_tasks.max(1) as f64;
    let (lo, hi) = if log {
        let mn = values.iter().copied().fold(f64::INFINITY, f64::min);
        let mx = values.iter().copied().fold(0.0, f64::max);
        if mn.is_finite() && mx > mn {
            (mn.log10().floor(), mx.log10().ceil())
        } else {
            (-1.0, 1.0)
        }
    } else {
        let mx = values.iter().copied().fold(0.0, f64::max);
        (0.0, if mx > 0.0 { mx } else { 1.0 })
    };
    let x = |v: f64| {
        let v = if log {
            v.max(10f64.powf(lo)).log10()
        } else {
            v
        };
        left + (v - lo) / (hi - lo) * pw
    };
    let y = |c: f64| top + (1.0 - c / ymax) * ph;
    let mut s = format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" font-family="sans-serif" font-size="12">
<rect width="{w}" height="{h}" fill="white"/>
<rect x="{left}" y="{top}" width="{pw}" height="{ph}" fill="none" stroke="#333"/>
"##
    );
    for i in 0..=4 {
        let c = ymax * i as f64 / 4.0;
        let _ = writeln!(
            s,
            r##"<line x1="{left}" x2="{}" y1="{yy}" y2="{yy}" stroke="#ddd"/><text x="{}" y="{}" text-anchor="end">{:.0}</text>"##,
            left + pw,
            left - 8.0,
            y(c) + 4.0,
            c,
            yy = y(c)
        );
    }
    let ticks: Vec<f64> = if log {
        (lo as i32..=hi as i32).map(|e| 10f64.powi(e)).collect()
    } else {
        (0..=5).map(|i| lo + (hi - lo) * i as f64 / 5.0).collect()
    };
    for t in ticks {
        let lab = if log {
            format!("{t}")
        } else {
            format!("{t:.1}")
        };
        let _ = writeln!(
            s,
            r##"<line x1="{xx}" x2="{xx}" y1="{top}" y2="{}" stroke="#eee"/><text x="{xx}" y="{}" text-anchor="middle">{lab}</text>"##,
            top + ph,
            top + ph + 18.0,
            xx = x(t)
        );
    }
    let _ = writeln!(
        s,
        r#"<text x="{}" y="{}" text-anchor="middle">{}{}</text>
<text transform="translate(18,{}) rotate(-90)" text-anchor="middle">tasks (cumulative)</text>"#,
        left + pw / 2.0,
        h - 18.0,
        xml(xlabel),
        if log { " (log scale)" } else { "" },
        top + ph / 2.0
    );
    // The total number of tasks, which no curve can pass.
    let _ = writeln!(
        s,
        r##"<line x1="{left}" x2="{}" y1="{top}" y2="{top}" stroke="#777" stroke-dasharray="4 3"/><text x="{}" y="{}" fill="#555">{total_tasks} tasks</text>"##,
        left + pw,
        left + 6.0,
        top + 14.0
    );
    for (i, (name, vals)) in series.iter().enumerate() {
        let color = PALETTE[i % PALETTE.len()];
        let mut xs: Vec<f64> = vals.iter().copied().filter(|v| !log || *v > 0.0).collect();
        xs.sort_by(f64::total_cmp);
        let mut d = format!(
            "M{:.1},{:.1}",
            x(if log { 10f64.powf(lo) } else { lo }),
            y(0.0)
        );
        for (k, v) in xs.iter().enumerate() {
            let _ = write!(d, " H{:.1} V{:.1}", x(*v), y((k + 1) as f64));
        }
        let _ = write!(d, " H{:.1}", left + pw);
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
            xml(&format!("{name} (n={})", xs.len()))
        );
    }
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
    use super::g4;

    #[test]
    fn g4_matches_python_format() {
        assert_eq!(g4(0.006888), "0.006888");
        assert_eq!(g4(0.1049), "0.1049");
        assert_eq!(g4(2.86e-18), "2.86e-18");
        assert_eq!(g4(1.984e-10), "1.984e-10");
        assert_eq!(g4(0.6065), "0.6065");
        assert_eq!(g4(1.0), "1");
        assert_eq!(g4(6.029e-06), "6.029e-06");
    }
}

#[cfg(test)]
mod report_tests {
    use super::*;

    fn trial(
        strategy: &str,
        prop: &str,
        trial: u64,
        pre: &str,
        cex: &str,
        shrink_s: f64,
    ) -> Metric {
        let v = serde_json::json!({
            "strategy": strategy, "property": prop, "mutations": ["m_1"], "mode": "solve",
            "trial": trial, "status": "failed", "time": "1ms",
            "pre_counterexample": pre, "counterexample": cex,
            "time_shrinking": shrink_s, "time_pre_failure": 0.001,
            "shrinking_passed": 3, "shrinking_failed": 1, "shrinking_discarded": 0,
        });
        Metric {
            data: v.as_object().unwrap().clone(),
            hash: String::new(),
        }
    }

    #[test]
    fn distances_and_tests_from_ground_truth_strategies() {
        let mut ms = vec![];
        for (i, p) in ["P1", "P2", "P3", "P4"].iter().enumerate() {
            // Exhaustive strategy: the minimum `(a)`.
            ms.push(trial("Lean", p, 0, "(a)", "(a)", 0.0));
            // A shrinks all the way; B stops one edit short; C two.
            ms.push(trial("A", p, 0, "(a b c d)", "(a)", 0.001 * (i + 1) as f64));
            ms.push(trial(
                "B",
                p,
                0,
                "(a b c d)",
                "(a b)",
                0.002 * (i + 1) as f64,
            ));
            ms.push(trial(
                "C",
                p,
                0,
                "(a b c d)",
                "(a b c)",
                0.003 * (i + 1) as f64,
            ));
        }
        let refs: Vec<&Metric> = ms.iter().collect();
        let selected: Vec<&Metric> = refs
            .iter()
            .copied()
            .filter(|m| m.data["strategy"] != "Lean")
            .collect();
        let task_of = |m: &Metric| m.data["property"].as_str().unwrap().to_string();
        let exp = ExperimentMetadata {
            name: "x".into(),
            path: std::env::temp_dir(),
            store: std::env::temp_dir().join("none.jsonl"),
        };
        let r = report(
            &selected,
            &refs,
            "strategy",
            &task_of,
            &["Lean".into()],
            &["A".into(), "B".into(), "C".into()],
            0.05,
            &exp,
        );
        // ted-to-gt per trial: A 0, B 1, C 2, against the minimum `(a)`.
        let rows: Vec<&str> = r.trials_csv.lines().skip(1).collect();
        assert!(
            rows.iter().any(|l| l.starts_with("A,P1,0,5,2,2,3,0,")),
            "{rows:#?}"
        );
        assert!(
            rows.iter().any(|l| l.starts_with("C,P4,0,5,4,2,3,2,")),
            "{rows:#?}"
        );
        // Same ordering on every task: Friedman chi2 = 8 with 4 tasks, 3 strategies.
        assert!(
            r.text.contains("ted-to-gt (N=4 tasks): Friedman chi2=8.00"),
            "{}",
            r.text
        );
        assert!(
            r.text.contains("avg ranks: A 1.00 · B 2.00 · C 3.00"),
            "{}",
            r.text
        );
        assert!(
            r.text.contains("25% of 16 shrink candidates still failed"),
            "{}",
            r.text
        );
        assert!(r
            .ccps
            .iter()
            .any(|(m, svg)| m == "ted-to-gt" && svg.contains("A (n=4)")));
    }
}
