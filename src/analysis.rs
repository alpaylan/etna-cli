//! Survival statistics for PBT trials: Kaplan–Meier curves, the
//! (stratified) log-rank test, Wilson intervals for solve rates, and
//! bootstrap intervals for medians.
//!
//! A trial is a time to failure: the time a strategy took to find the bug.
//! A trial that didn't find it (it timed out, or finished without finding
//! it) is *right-censored* at the time it stopped: its true time to failure
//! is only known to be larger. These methods are the standard ones for such
//! data; they use every trial without treating the censored ones as either
//! successes or missing.

use serde_json::Value;

use crate::{open_pbt_format::Outcome, store::Metric};

/// One trial, as survival data.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Trial {
    /// Seconds until the bug was found (`solved`), or until the trial
    /// stopped without finding it (censored).
    pub(crate) time: f64,
    pub(crate) solved: bool,
}

/// Whether a trial produced a measurement rather than a lower bound.
///
/// On a mutated program the measurement is the time to find the bug, so
/// only a trial that found it counts; one that finished without finding it
/// (`passed`, `gave_up`) is as censored as one that timed out. On the
/// unmutated program there is no bug to find, and a trial that finished in
/// time is the measurement (of the run itself).
pub(crate) fn is_solved(m: &Metric) -> bool {
    let mutated = m
        .data
        .get("mutations")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty());
    match outcome(m) {
        Outcome::FoundBug => true,
        Outcome::TimedOut | Outcome::Aborted => false,
        Outcome::Other => !mutated,
    }
}

pub(crate) fn outcome(m: &Metric) -> Outcome {
    Outcome::of(m.data.get("status").and_then(Value::as_str))
}

/// `m` as survival data, or `None` for an aborted trial (a harness error,
/// not a measurement) or one with no usable time.
///
/// A censored trial without its own `time` (a timeout usually has none) is
/// censored at its `timeout`.
pub(crate) fn trial_of(m: &Metric) -> Option<Trial> {
    if outcome(m) == Outcome::Aborted {
        return None;
    }
    let solved = is_solved(m);
    let recorded = trial_seconds(m).ok().flatten();
    let time = match (solved, recorded) {
        (_, Some(t)) => t,
        (false, None) => m.data.get("timeout").and_then(Value::as_f64)?,
        (true, None) => return None,
    };
    Some(Trial { time, solved })
}

/// A trial's recorded time in seconds: `time` as a duration string
/// (`"1.5ms"`) or a number of seconds, else `time_s` (seconds; the Lean
/// runners report it). `Ok(None)` when neither is there, `Err` when one is
/// there but malformed.
pub(crate) fn trial_seconds(m: &Metric) -> Result<Option<f64>, String> {
    match m.data.get("time") {
        Some(Value::String(t)) => {
            return crate::duration::parse(t)
                .map(|d| Some(d.as_secs_f64()))
                .map_err(|e| format!("unparseable time {t:?}: {e}"));
        }
        Some(Value::Number(n)) => return Ok(n.as_f64()),
        Some(Value::Null) | None => {}
        Some(other) => return Err(format!("time is neither a duration nor a number: {other}")),
    }
    match m.data.get("time_s") {
        Some(Value::Number(n)) => Ok(n.as_f64()),
        Some(Value::Null) | None => Ok(None),
        Some(other) => Err(format!("time_s is not a number: {other}")),
    }
}

/// One step of a Kaplan–Meier curve: just after `time`, the estimated
/// probability that the bug is still unfound is `survival`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct KmStep {
    pub(crate) time: f64,
    pub(crate) survival: f64,
    pub(crate) at_risk: usize,
    pub(crate) events: usize,
}

/// The Kaplan–Meier estimate of P(bug not yet found by t), one step per
/// distinct time at which some trial found the bug. Censored trials count
/// as at risk up to and including their own time.
pub(crate) fn kaplan_meier(trials: &[Trial]) -> Vec<KmStep> {
    let mut sorted = trials.to_vec();
    sorted.sort_by(|a, b| a.time.total_cmp(&b.time));
    let mut steps = Vec::new();
    let mut survival = 1.0;
    let mut i = 0;
    // One sorted sweep: everyone from index i on is still at risk.
    while i < sorted.len() {
        let time = sorted[i].time;
        let at_risk = sorted.len() - i;
        let mut events = 0;
        while i < sorted.len() && sorted[i].time == time {
            events += sorted[i].solved as usize;
            i += 1;
        }
        if events > 0 {
            survival *= 1.0 - events as f64 / at_risk as f64;
            steps.push(KmStep {
                time,
                survival,
                at_risk,
                events,
            });
        }
    }
    steps
}

/// The Kaplan–Meier median time to failure: the first time the curve falls
/// to 0.5 or below. `None` when it never does, i.e. half or more of the
/// trials never found the bug, as far as the data shows.
pub(crate) fn km_median(trials: &[Trial]) -> Option<f64> {
    kaplan_meier(trials)
        .into_iter()
        .find(|s| s.survival <= 0.5)
        .map(|s| s.time)
}

/// The stratified log-rank test of "A and B find bugs at the same rate",
/// with one stratum per task, so a strategy isn't credited for being run on
/// easier tasks. Returns (chi-square with 1 degree of freedom, p-value, and
/// A's observed minus expected events: positive means A finds bugs faster).
/// `None` when no stratum has an event, so there is nothing to compare.
pub(crate) fn log_rank(strata: &[(&[Trial], &[Trial])]) -> Option<(f64, f64, f64)> {
    let (mut o_minus_e, mut var) = (0.0, 0.0);
    for (a, b) in strata {
        let mut times: Vec<f64> = a
            .iter()
            .chain(b.iter())
            .filter(|t| t.solved)
            .map(|t| t.time)
            .collect();
        times.sort_by(f64::total_cmp);
        times.dedup();
        for time in times {
            let at = |g: &[Trial]| g.iter().filter(|t| t.time >= time).count() as f64;
            let ev = |g: &[Trial]| g.iter().filter(|t| t.solved && t.time == time).count() as f64;
            let (na, nb, da, db) = (at(a), at(b), ev(a), ev(b));
            let (n, d) = (na + nb, da + db);
            o_minus_e += da - d * na / n;
            if n > 1.0 {
                var += d * (na / n) * (nb / n) * (n - d) / (n - 1.0);
            }
        }
    }
    if var <= 0.0 {
        return None;
    }
    let chi2 = o_minus_e * o_minus_e / var;
    // Chi-square with 1 df: P(X > chi2) = erfc(sqrt(chi2 / 2)).
    Some((chi2, erfc((chi2 / 2.0).sqrt()), o_minus_e))
}

/// The Wilson score interval for a proportion `k / n` at normal quantile `z`.
pub(crate) fn wilson(k: usize, n: usize, z: f64) -> (f64, f64) {
    if n == 0 {
        return (0.0, 1.0);
    }
    let (k, n) = (k as f64, n as f64);
    let p = k / n;
    let denom = 1.0 + z * z / n;
    let center = (p + z * z / (2.0 * n)) / denom;
    let half = z * (p * (1.0 - p) / n + z * z / (4.0 * n * n)).sqrt() / denom;
    ((center - half).max(0.0), (center + half).min(1.0))
}

/// A percentile bootstrap interval for the Kaplan–Meier median, from `reps`
/// resamples of the trials with replacement. Deterministic in `seed`.
///
/// Each end is `None` when, at that percentile, the resampled median is
/// undefined (too few resamples reach 50% solved): the data can't bound it.
pub(crate) fn bootstrap_median_ci(
    trials: &[Trial],
    reps: usize,
    confidence: f64,
    seed: u64,
) -> (Option<f64>, Option<f64>) {
    if trials.is_empty() || reps == 0 {
        return (None, None);
    }
    let mut rng = XorShift(seed.max(1));
    let mut sample = vec![trials[0]; trials.len()];
    // An undefined median is +inf: it sorts last, like "not found yet".
    let mut medians: Vec<f64> = (0..reps)
        .map(|_| {
            for slot in sample.iter_mut() {
                *slot = trials[rng.below(trials.len())];
            }
            km_median(&sample).unwrap_or(f64::INFINITY)
        })
        .collect();
    medians.sort_by(f64::total_cmp);
    let alpha = (1.0 - confidence) / 2.0;
    let at = |q: f64| {
        let i = ((q * reps as f64).floor() as usize).min(reps - 1);
        Some(medians[i]).filter(|m| m.is_finite())
    };
    (at(alpha), at(1.0 - alpha))
}

/// The standard normal quantile for a two-sided `confidence` level, e.g.
/// 1.96 for 0.95. Acklam's rational approximation (relative error < 1.2e-9).
pub(crate) fn z_for(confidence: f64) -> f64 {
    let p = 1.0 - (1.0 - confidence) / 2.0;
    const A: [f64; 6] = [
        -3.969683028665376e1,
        2.209460984245205e2,
        -2.759285104469687e2,
        1.38357751867269e2,
        -3.066479806614716e1,
        2.506628277459239,
    ];
    const B: [f64; 5] = [
        -5.447609879822406e1,
        1.615858368580409e2,
        -1.556989798598866e2,
        6.680131188771972e1,
        -1.328068155288572e1,
    ];
    const C: [f64; 6] = [
        -7.784894002430293e-3,
        -3.223964580411365e-1,
        -2.400758277161838,
        -2.549732539343734,
        4.374664141464968,
        2.938163982698783,
    ];
    const D: [f64; 4] = [
        7.784695709041462e-3,
        3.224671290700398e-1,
        2.445134137142996,
        3.754408661907416,
    ];
    let low = 0.02425;
    if p < low {
        let q = (-2.0 * p.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if p <= 1.0 - low {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    }
}

/// The complementary error function (Numerical Recipes' Chebyshev fit,
/// fractional error < 1.2e-7 everywhere).
fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.5 * z);
    let r = t
        * (-z * z - 1.26551223
            + t * (1.00002368
                + t * (0.37409196
                    + t * (0.09678418
                        + t * (-0.18628806
                            + t * (0.27886807
                                + t * (-1.13520398
                                    + t * (1.48851587 + t * (-0.82215223 + t * 0.17087277)))))))))
            .exp();
    if x >= 0.0 {
        r
    } else {
        2.0 - r
    }
}

/// xorshift64*: small, fast, and deterministic, which is all a bootstrap
/// needs.
struct XorShift(u64);

impl XorShift {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545F4914F6CDD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solved(t: f64) -> Trial {
        Trial {
            time: t,
            solved: true,
        }
    }
    fn censored(t: f64) -> Trial {
        Trial {
            time: t,
            solved: false,
        }
    }
    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    fn metric(data: serde_json::Value) -> Metric {
        Metric {
            data: data.as_object().unwrap().clone(),
            hash: String::new(),
        }
    }

    /// Regression (#91): Lean runners report `time_s` (seconds) and no
    /// `time`, so every trial of theirs that found the bug was dropped.
    #[test]
    fn trial_time_from_time_or_time_s() {
        let lean =
            metric(serde_json::json!({"status": "FoundBug", "mutations": ["m"], "time_s": 0.25}));
        assert_eq!(
            trial_of(&lean),
            Some(Trial {
                time: 0.25,
                solved: true
            })
        );
        let num =
            metric(serde_json::json!({"status": "found_bug", "mutations": ["m"], "time": 1.5}));
        assert_eq!(trial_of(&num).map(|t| t.time), Some(1.5));
        let dur =
            metric(serde_json::json!({"status": "found_bug", "mutations": ["m"], "time": "2ms"}));
        assert_eq!(trial_of(&dur).map(|t| t.time), Some(0.002));
        let bad = metric(serde_json::json!({"time": "soon"}));
        assert!(trial_seconds(&bad).is_err());
        let none = metric(serde_json::json!({"status": "found_bug", "mutations": ["m"]}));
        assert_eq!(trial_of(&none), None);
    }

    /// The textbook example: events at 1, 3 and 5, censored at 2 and 4.
    #[test]
    fn kaplan_meier_matches_the_hand_computation() {
        let data = [
            solved(1.0),
            censored(2.0),
            solved(3.0),
            censored(4.0),
            solved(5.0),
        ];
        let km = kaplan_meier(&data);
        assert_eq!(km.len(), 3);
        assert!(close(km[0].survival, 4.0 / 5.0));
        assert!(close(km[1].survival, 4.0 / 5.0 * 2.0 / 3.0));
        assert!(close(km[2].survival, 0.0));
        assert_eq!((km[1].at_risk, km[1].events), (3, 1));
        // S(3) = 0.533 is still above one half; it first drops below at 5.
        assert_eq!(km_median(&data), Some(5.0));
    }

    #[test]
    fn km_median_is_undefined_when_most_trials_never_solve() {
        let data = [solved(1.0), censored(10.0), censored(10.0)];
        assert_eq!(km_median(&data), None);
    }

    #[test]
    fn log_rank_separates_fast_from_slow() {
        let fast: Vec<Trial> = (1..=10).map(|i| solved(i as f64)).collect();
        let slow: Vec<Trial> = (1..=10).map(|i| solved(10.0 + i as f64)).collect();
        let (chi2, p, o_minus_e) = log_rank(&[(&fast, &slow)]).unwrap();
        assert!(chi2 > 10.0 && p < 0.01, "chi2 {chi2} p {p}");
        assert!(
            o_minus_e > 0.0,
            "the fast group has more events than expected early"
        );

        let (_, p_same, _) = log_rank(&[(&fast, &fast)]).unwrap();
        assert!(close(p_same, 1.0), "{p_same}");
        assert!(log_rank(&[(&[censored(1.0)][..], &[censored(2.0)][..])]).is_none());
    }

    #[test]
    fn wilson_interval_known_values() {
        let (lo, hi) = wilson(8, 10, 1.959964);
        assert!(close((lo * 1e4).round() / 1e4, 0.4902), "{lo}");
        assert!(close((hi * 1e4).round() / 1e4, 0.9433), "{hi}");
        assert_eq!(wilson(0, 0, 1.96), (0.0, 1.0));
    }

    #[test]
    fn normal_quantiles_and_erfc() {
        assert!((z_for(0.95) - 1.959964).abs() < 1e-5);
        assert!((z_for(0.99) - 2.575829).abs() < 1e-5);
        assert!((erfc(0.0) - 1.0).abs() < 1e-7);
        assert!((erfc(1.0) - 0.157299207).abs() < 1e-6);
    }

    #[test]
    fn bootstrap_interval_brackets_the_median_and_is_deterministic() {
        let data: Vec<Trial> = (1..=20).map(|i| solved(i as f64)).collect();
        let (lo, hi) = bootstrap_median_ci(&data, 500, 0.95, 7);
        let (lo, hi) = (lo.unwrap(), hi.unwrap());
        assert!(lo <= 10.0 && 10.0 <= hi, "[{lo}, {hi}]");
        assert_eq!(
            bootstrap_median_ci(&data, 500, 0.95, 7),
            (Some(lo), Some(hi))
        );

        let mostly_unsolved = [solved(1.0), censored(9.0), censored(9.0), censored(9.0)];
        assert_eq!(bootstrap_median_ci(&mostly_unsolved, 200, 0.95, 1).1, None);
    }
}
