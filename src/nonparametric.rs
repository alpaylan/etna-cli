//! Rank-based tests for comparing strategies across tasks (Demšar 2006):
//! the Friedman omnibus test, post-hoc Wilcoxon signed-rank tests with Holm
//! correction, and the matched-pairs rank-biserial effect size.
//!
//! Each task is a "data set" and each strategy an "algorithm": per task,
//! trials are collapsed to a median, and strategies are compared on those
//! medians. The tests follow scipy 1.17 (`friedmanchisquare`, `wilcoxon` with
//! its defaults), which the "Evaluating Shrinking" artifact used, so the
//! numbers agree with its tables.

/// Ranks of `xs`, 1-based, ties getting the average of their ranks.
pub(crate) fn rankdata(xs: &[f64]) -> Vec<f64> {
    let mut idx: Vec<usize> = (0..xs.len()).collect();
    idx.sort_by(|&a, &b| xs[a].total_cmp(&xs[b]));
    let mut ranks = vec![0.0; xs.len()];
    let mut i = 0;
    while i < idx.len() {
        let mut j = i;
        while j + 1 < idx.len() && xs[idx[j + 1]] == xs[idx[i]] {
            j += 1;
        }
        let avg = (i + j) as f64 / 2.0 + 1.0;
        for &k in &idx[i..=j] {
            ranks[k] = avg;
        }
        i = j + 1;
    }
    ranks
}

/// Sizes of the groups of tied values in `xs` (only groups of 2 or more).
fn tie_groups(xs: &[f64]) -> Vec<usize> {
    let mut sorted = xs.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mut groups = Vec::new();
    let mut i = 0;
    while i < sorted.len() {
        let mut j = i;
        while j + 1 < sorted.len() && sorted[j + 1] == sorted[i] {
            j += 1;
        }
        if j > i {
            groups.push(j - i + 1);
        }
        i = j + 1;
    }
    groups
}

pub(crate) fn median(xs: &[f64]) -> f64 {
    let mut v = xs.to_vec();
    v.sort_by(f64::total_cmp);
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

/// The Friedman test over `rows` (one row per task, one column per
/// strategy). Returns (chi-square, p-value). With every row tied, the
/// statistic is undefined; that case returns (0, 1).
pub(crate) fn friedman(rows: &[Vec<f64>]) -> (f64, f64) {
    let n = rows.len() as f64;
    let k = rows.first().map_or(0, Vec::len);
    if rows.is_empty() || k < 2 {
        return (0.0, 1.0);
    }
    let mut rank_sums = vec![0.0; k];
    let mut ties = 0.0;
    for row in rows {
        for (s, r) in rank_sums.iter_mut().zip(rankdata(row)) {
            *s += r;
        }
        ties += tie_groups(row)
            .iter()
            .map(|&t| (t * t * t - t) as f64)
            .sum::<f64>();
    }
    let kf = k as f64;
    let c = 1.0 - ties / (n * kf * (kf * kf - 1.0));
    if c <= 0.0 {
        return (0.0, 1.0);
    }
    let ssum: f64 = rank_sums.iter().map(|r| r * r).sum();
    let chi2 = (12.0 / (n * kf * (kf + 1.0)) * ssum - 3.0 * n * (kf + 1.0)) / c;
    (chi2, chi2_sf(chi2, kf - 1.0))
}

/// Average rank of each column across `rows` (lower is better).
pub(crate) fn average_ranks(rows: &[Vec<f64>]) -> Vec<f64> {
    let k = rows.first().map_or(0, Vec::len);
    let mut sums = vec![0.0; k];
    for row in rows {
        for (s, r) in sums.iter_mut().zip(rankdata(row)) {
            *s += r;
        }
    }
    sums.iter().map(|s| s / rows.len() as f64).collect()
}

/// The two-sided Wilcoxon signed-rank test of paired samples `x` and `y`,
/// with scipy 1.17's defaults: zero differences are dropped (`wilcox`), no
/// continuity correction, and `method="auto"`, which picks
/// - the normal approximation (with tie correction) for more than 50 pairs;
/// - otherwise the exact null distribution when no difference is zero and
///   no two |differences| tie;
/// - otherwise, for at most 13 pairs, an exact permutation test over every
///   sign assignment;
/// - otherwise the normal approximation.
///
/// `None` when every difference is zero.
pub(crate) fn wilcoxon(x: &[f64], y: &[f64]) -> Option<f64> {
    let all: Vec<f64> = x.iter().zip(y).map(|(a, b)| a - b).collect();
    let total = all.len();
    let d: Vec<f64> = all.iter().copied().filter(|d| *d != 0.0).collect();
    let n = d.len();
    if n == 0 {
        return None;
    }
    let has_zeros = n < total;
    let abs: Vec<f64> = d.iter().map(|v| v.abs()).collect();
    let ranks = rankdata(&abs);
    let ties = tie_groups(&abs);
    let r_plus: f64 = ranks
        .iter()
        .zip(&d)
        .filter(|(_, v)| **v > 0.0)
        .map(|(r, _)| r)
        .sum();
    let nf = n as f64;

    if total <= 50 && !has_zeros && ties.is_empty() {
        // Exact: the number of subsets of {1..n} with each rank sum.
        let max = n * (n + 1) / 2;
        let mut counts = vec![0f64; max + 1];
        counts[0] = 1.0;
        for r in 1..=n {
            for s in (r..=max).rev() {
                counts[s] += counts[s - r];
            }
        }
        let all_ways = 2f64.powi(n as i32);
        let rp = r_plus.round() as usize;
        let cdf: f64 = counts[..=rp].iter().sum::<f64>() / all_ways;
        let sf: f64 = counts[rp..].iter().sum::<f64>() / all_ways;
        return Some((2.0 * cdf.min(sf)).min(1.0));
    }
    if total <= 13 {
        // Exact permutation test of R+ over all 2^n sign assignments.
        let mut ge = 0usize;
        let mut le = 0usize;
        let eps = 1e-9 * r_plus.abs().max(1.0);
        for mask in 0u32..(1u32 << n) {
            let rp: f64 = (0..n)
                .filter(|i| mask & (1 << i) != 0)
                .map(|i| ranks[i])
                .sum();
            if rp >= r_plus - eps {
                ge += 1;
            }
            if rp <= r_plus + eps {
                le += 1;
            }
        }
        let all_ways = (1u64 << n) as f64;
        return Some((2.0 * (ge.min(le) as f64) / all_ways).min(1.0));
    }
    let mean = nf * (nf + 1.0) / 4.0;
    let tie_term: f64 = ties.iter().map(|&g| (g * g * g - g) as f64).sum::<f64>() / 2.0;
    let var = (nf * (nf + 1.0) * (2.0 * nf + 1.0) - tie_term) / 24.0;
    if var <= 0.0 {
        return Some(1.0);
    }
    let z = (r_plus - mean) / var.sqrt();
    Some((2.0 * normal_sf(z.abs())).min(1.0))
}

/// Holm–Bonferroni adjusted p-values, in the input's order.
pub(crate) fn holm(pvals: &[f64]) -> Vec<f64> {
    let m = pvals.len();
    let mut order: Vec<usize> = (0..m).collect();
    order.sort_by(|&a, &b| pvals[a].total_cmp(&pvals[b]));
    let mut adj = vec![0.0; m];
    let mut running: f64 = 0.0;
    for (rank, &i) in order.iter().enumerate() {
        running = running.max(((m - rank) as f64 * pvals[i]).min(1.0));
        adj[i] = running;
    }
    adj
}

/// The matched-pairs rank-biserial correlation of differences `x - y` over
/// the nonzero ones: (R+ - R-) / (R+ + R-), negative when `x` is smaller.
/// Returns it with the number of nonzero differences.
pub(crate) fn rank_biserial(x: &[f64], y: &[f64]) -> (f64, usize) {
    let d: Vec<f64> = x
        .iter()
        .zip(y)
        .map(|(a, b)| a - b)
        .filter(|d| *d != 0.0)
        .collect();
    if d.is_empty() {
        return (0.0, 0);
    }
    let ranks = rankdata(&d.iter().map(|v| v.abs()).collect::<Vec<_>>());
    let rp: f64 = ranks
        .iter()
        .zip(&d)
        .filter(|(_, v)| **v > 0.0)
        .map(|(r, _)| r)
        .sum();
    let rn: f64 = ranks
        .iter()
        .zip(&d)
        .filter(|(_, v)| **v < 0.0)
        .map(|(r, _)| r)
        .sum();
    ((rp - rn) / (rp + rn), d.len())
}

/// P(Z > z) for a standard normal Z.
fn normal_sf(z: f64) -> f64 {
    0.5 * erfc(z / std::f64::consts::SQRT_2)
}

/// P(X > x) for X chi-square with `df` degrees of freedom.
pub(crate) fn chi2_sf(x: f64, df: f64) -> f64 {
    if x <= 0.0 {
        return 1.0;
    }
    upper_gamma_regularized(df / 2.0, x / 2.0)
}

/// Q(a, x) = Γ(a, x) / Γ(a), by the series for x < a + 1 and Lentz's
/// continued fraction otherwise (Numerical Recipes 6.2).
fn upper_gamma_regularized(a: f64, x: f64) -> f64 {
    let gln = ln_gamma(a);
    if x < a + 1.0 {
        let (mut sum, mut del, mut ap) = (1.0 / a, 1.0 / a, a);
        for _ in 0..1000 {
            ap += 1.0;
            del *= x / ap;
            sum += del;
            if del.abs() < sum.abs() * 1e-15 {
                break;
            }
        }
        let p = sum * (-x + a * x.ln() - gln).exp();
        (1.0 - p).max(0.0)
    } else {
        let tiny = 1e-300;
        let mut b = x + 1.0 - a;
        let mut c = 1.0 / tiny;
        let mut d = 1.0 / b;
        let mut h = d;
        for i in 1..1000 {
            let an = -(i as f64) * (i as f64 - a);
            b += 2.0;
            d = an * d + b;
            if d.abs() < tiny {
                d = tiny;
            }
            c = b + an / c;
            if c.abs() < tiny {
                c = tiny;
            }
            d = 1.0 / d;
            let del = d * c;
            h *= del;
            if (del - 1.0).abs() < 1e-15 {
                break;
            }
        }
        (-x + a * x.ln() - gln).exp() * h
    }
}

/// ln Γ(x) for x > 0 (Lanczos, g = 7, 9 terms).
fn ln_gamma(x: f64) -> f64 {
    const G: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    if x < 0.5 {
        let pi = std::f64::consts::PI;
        return (pi / (pi * x).sin()).ln() - ln_gamma(1.0 - x);
    }
    let x = x - 1.0;
    let mut a = G[0];
    let t = x + 7.5;
    for (i, g) in G.iter().enumerate().skip(1) {
        a += g / (x + i as f64);
    }
    0.5 * (2.0 * std::f64::consts::PI).ln() + (x + 0.5) * t.ln() - t + a.ln()
}

/// The complementary error function, to near double precision: a Taylor
/// series for small |x| and a continued fraction (Lentz) beyond, so that
/// tiny tail probabilities (p ~ 1e-20) keep their relative accuracy.
fn erfc(x: f64) -> f64 {
    if x < 0.0 {
        return 2.0 - erfc(-x);
    }
    if x < 2.0 {
        // erf(x) = 2/sqrt(pi) * sum (-1)^n x^(2n+1) / (n! (2n+1))
        let (mut term, mut sum) = (x, x);
        for n in 1..200 {
            term *= -x * x / n as f64;
            let add = term / (2 * n + 1) as f64;
            sum += add;
            if add.abs() < 1e-17 * sum.abs() {
                break;
            }
        }
        return 1.0 - 2.0 / std::f64::consts::PI.sqrt() * sum;
    }
    // erfc(x) = exp(-x^2)/sqrt(pi) * 1/(x + 1/2/(x + 1/(x + 3/2/(x + ...))))
    let tiny = 1e-300;
    let mut f = x;
    let mut c = x;
    let mut d = 0.0;
    for i in 1..500 {
        let a = i as f64 / 2.0;
        d = x + a * d;
        if d.abs() < tiny {
            d = tiny;
        }
        c = x + a / c;
        if c.abs() < tiny {
            c = tiny;
        }
        d = 1.0 / d;
        let delta = c * d;
        f *= delta;
        if (delta - 1.0).abs() < 1e-16 {
            break;
        }
    }
    (-x * x).exp() / (f * std::f64::consts::PI.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64, rel: f64) -> bool {
        (a - b).abs() <= rel * b.abs().max(1e-300)
    }

    #[test]
    fn ranks_average_ties() {
        assert_eq!(rankdata(&[10.0, 20.0, 10.0, 5.0]), vec![2.5, 4.0, 2.5, 1.0]);
    }

    #[test]
    fn distributions() {
        // chi2.sf(df=2) is exp(-x/2) exactly.
        assert!(close(chi2_sf(9.96, 2.0), (-9.96f64 / 2.0).exp(), 1e-12));
        // scipy.stats.chi2.sf(7.0, 3) = 0.07189777249646...
        assert!(close(chi2_sf(7.0, 3.0), 0.071_897_772_496_46, 1e-9));
        // scipy.stats.norm.sf(6.0) = 9.865876450376946e-10
        assert!(close(normal_sf(6.0), 9.865_876_450_376_946e-10, 1e-9));
        assert!(close(normal_sf(0.5), 0.308_537_538_725_986_9, 1e-12));
    }

    /// Known scipy outputs: `friedmanchisquare([1,2,3,4],[2,3,4,5],[3,4,1,6])`
    /// is (3.5, 0.17377394345044514).
    #[test]
    fn friedman_matches_scipy() {
        let a = [1.0, 2.0, 3.0, 4.0];
        let b = [2.0, 3.0, 4.0, 5.0];
        let c = [3.0, 4.0, 1.0, 6.0];
        let rows: Vec<Vec<f64>> = (0..4).map(|i| vec![a[i], b[i], c[i]]).collect();
        let (chi2, p) = friedman(&rows);
        assert!(close(chi2, 3.5, 1e-12), "{chi2}");
        assert!(close(p, 0.173_773_943_450_445_14, 1e-9), "{p}");
    }

    /// scipy 1.17.1: `wilcoxon([1,2,3,4,5,6,7,8],[2,4,1,8,9,3,15,20])` has
    /// tied |differences| and 8 pairs, so it is a permutation test: p=0.125.
    #[test]
    fn wilcoxon_matches_scipy() {
        let x = [1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0];
        let y = [2.0, 4.0, 1.0, 8.0, 9.0, 3.0, 15.0, 20.0];
        assert!(close(wilcoxon(&x, &y).unwrap(), 0.125, 1e-12));
        assert_eq!(wilcoxon(&[1.0, 2.0], &[1.0, 2.0]), None);
    }

    #[test]
    fn holm_adjusts_in_input_order() {
        let adj = holm(&[0.01, 0.04, 0.03]);
        assert!(close(adj[0], 0.03, 1e-12));
        assert!(close(adj[2], 0.06, 1e-12));
        assert!(close(adj[1], 0.06, 1e-12));
    }
}
