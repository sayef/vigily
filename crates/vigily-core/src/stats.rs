//! Statistical tests for drift detection, implemented here so every number in the UI can be traced
//! to a formula in one file.
//!
//! | Function | Question it answers |
//! |---|---|
//! | [`wilcoxon_signed_rank`] | Did matched items change? (paired rank test on per-item differences) |
//! | [`wilcoxon_signed_rank_with`] | The same, with Pratt's handling of zero differences |
//! | [`mcnemar`] | Did matched pass/fail verdicts change? (exact and mid-p McNemar test) |
//! | [`mcnemar_z`] | The same against a baseline pass rate per item (McNemar's z on differences) |
//! | [`rank_biserial_paired`], [`rank_biserial`] | How consistent is the change? (rank-biserial correlation, −1 to 1) |
//! | [`mde`], [`mde_two_sample`] | What is the smallest change these items could detect? (minimum detectable effect) |
//! | [`adjust_bh`], [`adjust_by`], [`adjust_holm`] | Which of several p-values stay significant together? (multiple testing) |
//! | [`levenshtein`], [`normalized_levenshtein`] | How many tokens changed between two texts? (edit distance) |
//! | [`cusum`] | Has a series drifted slowly away from its target? (tabular CUSUM) |
//! | [`bootstrap_mean`] | A 95 % interval for the mean of per-item differences, resampling items |
//! | [`mann_whitney`] | Do two samples of scores come from the same distribution? (rank test, no normality assumption) |
//! | [`bootstrap_mean_diff`] | How big is the difference of means, with a 95 % interval? |
//! | [`psi`] | How far has a numeric distribution moved? (population stability index) |
//! | [`ks`] | Largest gap between two empirical distributions, with a p-value (Kolmogorov–Smirnov) |
//! | [`chi_squared`] | Do category counts differ? (chi-squared test of homogeneity) |
//! | [`wasserstein`] | How far did a numeric distribution move, in its own units? (earth mover's distance) |
//! | [`js_divergence`] | How far apart are two category distributions? (Jensen–Shannon, base 2, 0 to 1) |

use std::collections::BTreeMap;

pub use vigily_api::drift::{ChiSquared, Ks};

/// The complementary error function, |relative error| < 1.2e-7 (Numerical Recipes `erfcc`).
pub fn erfc(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.5 * z);
    let ans = t
        * (-z * z - 1.265_512_23
            + t * (1.000_023_68
                + t * (0.374_091_96
                    + t * (0.096_784_18
                        + t * (-0.186_288_06
                            + t * (0.278_868_07
                                + t * (-1.135_203_98
                                    + t * (1.488_515_87
                                        + t * (-0.822_152_23 + t * 0.170_872_77)))))))))
            .exp();
    if x >= 0.0 {
        ans
    } else {
        2.0 - ans
    }
}

/// The standard normal cumulative distribution function.
pub fn normal_cdf(x: f64) -> f64 {
    0.5 * erfc(-x / std::f64::consts::SQRT_2)
}

/// The standard normal quantile function (the inverse of [`normal_cdf`]), from Acklam's rational
/// approximation (relative error below 1.2e-9). `NaN` outside (0, 1).
pub fn normal_quantile(p: f64) -> f64 {
    const A: [f64; 6] = [
        -3.969_683_028_665_376e1,
        2.209_460_984_245_205e2,
        -2.759_285_104_469_687e2,
        1.383_577_518_672_69e2,
        -3.066_479_806_614_716e1,
        2.506_628_277_459_239,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e1,
        1.615_858_368_580_409e2,
        -1.556_989_798_598_866e2,
        6.680_131_188_771_972e1,
        -1.328_068_155_288_572e1,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-3,
        -3.223_964_580_411_365e-1,
        -2.400_758_277_161_838,
        -2.549_732_539_343_734,
        4.374_664_141_464_968,
        2.938_163_982_698_783,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-3,
        3.224_671_290_700_398e-1,
        2.445_134_137_142_996,
        3.754_408_661_907_416,
    ];
    if !(p > 0.0 && p < 1.0) {
        return f64::NAN;
    }
    let tail = |q: f64| {
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    };
    const LOW: f64 = 0.024_25;
    if p < LOW {
        tail((-2.0 * p.ln()).sqrt())
    } else if p > 1.0 - LOW {
        -tail((-2.0 * (1.0 - p).ln()).sqrt())
    } else {
        let q = p - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    }
}

pub fn mean(v: &[f64]) -> f64 {
    if v.is_empty() {
        f64::NAN
    } else {
        v.iter().sum::<f64>() / v.len() as f64
    }
}

pub fn std_dev(v: &[f64]) -> f64 {
    if v.len() < 2 {
        return 0.0;
    }
    let m = mean(v);
    (v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / (v.len() - 1) as f64).sqrt()
}

/// The population standard deviation (divisor n, numpy's default).
pub fn std_dev_population(v: &[f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    let m = mean(v);
    (v.iter().map(|x| (x - m).powi(2)).sum::<f64>() / v.len() as f64).sqrt()
}

/// Ranks with ties averaged (1-based).
fn ranks(values: &[f64]) -> (Vec<f64>, f64) {
    let mut idx: Vec<usize> = (0..values.len()).collect();
    idx.sort_by(|a, b| values[*a].total_cmp(&values[*b]));
    let mut out = vec![0.0; values.len()];
    let mut tie_term = 0.0;
    let mut i = 0;
    while i < idx.len() {
        let mut j = i;
        while j + 1 < idx.len() && values[idx[j + 1]] == values[idx[i]] {
            j += 1;
        }
        let r = (i + j) as f64 / 2.0 + 1.0;
        for k in &idx[i..=j] {
            out[*k] = r;
        }
        let t = (j - i + 1) as f64;
        tie_term += t * t * t - t;
        i = j + 1;
    }
    (out, tie_term)
}

/// The result of a Mann–Whitney U test.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct MannWhitney {
    /// U of the first sample.
    pub u: f64,
    pub z: f64,
    /// Two-sided p-value (normal approximation with tie and continuity correction).
    pub p: f64,
}

/// Mann–Whitney U test of `a` against `b`.
pub fn mann_whitney(a: &[f64], b: &[f64]) -> Option<MannWhitney> {
    let (n1, n2) = (a.len() as f64, b.len() as f64);
    if a.is_empty() || b.is_empty() {
        return None;
    }
    let all: Vec<f64> = a.iter().chain(b).copied().collect();
    let (r, tie_term) = ranks(&all);
    let r1: f64 = r[..a.len()].iter().sum();
    let u = r1 - n1 * (n1 + 1.0) / 2.0;
    let mu = n1 * n2 / 2.0;
    let n = n1 + n2;
    let var = n1 * n2 / 12.0 * ((n + 1.0) - tie_term / (n * (n - 1.0)));
    if var <= 0.0 {
        return Some(MannWhitney { u, z: 0.0, p: 1.0 });
    }
    let diff = u - mu;
    let z = (diff.abs() - 0.5).max(0.0) / var.sqrt() * diff.signum() + 0.0;
    let p = (2.0 * (1.0 - normal_cdf(z.abs()))).clamp(0.0, 1.0);
    Some(MannWhitney { u: u + 0.0, z, p })
}

/// The result of a Wilcoxon signed-rank test.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct SignedRank {
    /// The smaller of the positive and negative rank sums (as scipy reports it).
    pub statistic: f64,
    /// Positive when the differences tend to be positive.
    pub z: f64,
    /// Two-sided p-value (normal approximation with tie and continuity correction).
    pub p: f64,
    /// Non-zero differences used.
    pub n: usize,
}

/// How [`wilcoxon_signed_rank_with`] treats differences of exactly zero.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ZeroMethod {
    /// Drop them before ranking (Wilcoxon's method, scipy `zero_method="wilcox"`).
    #[default]
    Wilcox,
    /// Rank them with the others, then leave their ranks out of the sums and correct the mean and
    /// variance (Pratt's method, scipy `zero_method="pratt"`). More conservative when many items do
    /// not change, as with judge scores on a 1–5 scale.
    Pratt,
}

/// Wilcoxon signed-rank test of paired differences `d` against zero. Zero differences are dropped
/// (the "wilcox" method); ties get average ranks and the variance is corrected for them.
pub fn wilcoxon_signed_rank(d: &[f64]) -> Option<SignedRank> {
    wilcoxon_signed_rank_with(d, ZeroMethod::Wilcox)
}

/// Wilcoxon signed-rank test of paired differences `d` against zero, with zero differences treated
/// by `zero`. Non-finite differences are left out. `None` when no difference is non-zero.
///
/// Matches `scipy.stats.wilcoxon(d, zero_method=..., correction=True, method="approx")`.
pub fn wilcoxon_signed_rank_with(d: &[f64], zero: ZeroMethod) -> Option<SignedRank> {
    let finite = d.iter().copied().filter(|x| x.is_finite());
    let used: Vec<f64> = match zero {
        ZeroMethod::Wilcox => finite.filter(|x| *x != 0.0).collect(),
        ZeroMethod::Pratt => finite.collect(),
    };
    let zeros = used.iter().filter(|x| **x == 0.0).count();
    let n = used.len() - zeros;
    if n == 0 {
        return None;
    }
    let abs: Vec<f64> = used.iter().map(|x| x.abs()).collect();
    let (r, mut tie_term) = ranks(&abs);
    let (mut w_plus, mut w_minus) = (0.0, 0.0);
    for (x, r) in used.iter().zip(&r) {
        if *x > 0.0 {
            w_plus += r;
        } else if *x < 0.0 {
            w_minus += r;
        }
    }
    let all = used.len() as f64;
    let z0 = zeros as f64;
    // Pratt (Cureton 1967): the zeros' ranks are not in either sum, so their share of the mean and
    // variance is removed, and their tie group does not count as a tie.
    tie_term -= z0 * z0 * z0 - z0;
    let mean = (all * (all + 1.0) - z0 * (z0 + 1.0)) / 4.0;
    let var = (all * (all + 1.0) * (2.0 * all + 1.0) - z0 * (z0 + 1.0) * (2.0 * z0 + 1.0)) / 24.0
        - tie_term / 48.0;
    // `+ 0.0` turns a negative zero into zero, so it never serialises as -0.0.
    let statistic = w_plus.min(w_minus) + 0.0;
    if var <= 0.0 {
        return Some(SignedRank {
            statistic,
            z: 0.0,
            p: 1.0,
            n,
        });
    }
    let diff = w_plus - mean;
    let z = (diff.abs() - 0.5).max(0.0) / var.sqrt() * diff.signum() + 0.0;
    let p = (2.0 * (1.0 - normal_cdf(z.abs()))).clamp(0.0, 1.0);
    Some(SignedRank { statistic, z, p, n })
}

/// Matched-pairs rank-biserial correlation of paired differences `d`: (R+ − R−) / (R+ + R−) over
/// the non-zero differences, Kerby's simple difference formula. From −1 (every pair fell) to 1
/// (every pair rose); 0 when rises and falls balance. `None` when no difference is non-zero.
pub fn rank_biserial_paired(d: &[f64]) -> Option<f64> {
    let nz: Vec<f64> = d
        .iter()
        .copied()
        .filter(|x| x.is_finite() && *x != 0.0)
        .collect();
    if nz.is_empty() {
        return None;
    }
    let abs: Vec<f64> = nz.iter().map(|x| x.abs()).collect();
    let (r, _) = ranks(&abs);
    let total: f64 = r.iter().sum();
    let plus: f64 = nz
        .iter()
        .zip(&r)
        .filter(|(x, _)| **x > 0.0)
        .map(|(_, r)| r)
        .sum();
    Some((2.0 * plus - total) / total + 0.0)
}

/// Rank-biserial correlation of two independent samples: 2U / (n₁n₂) − 1 with U of `a`. Positive
/// when `a` tends to be larger than `b`, from −1 to 1.
pub fn rank_biserial(a: &[f64], b: &[f64]) -> Option<f64> {
    let t = mann_whitney(a, b)?;
    Some(2.0 * t.u / (a.len() as f64 * b.len() as f64) - 1.0 + 0.0)
}

/// The result of a McNemar test on the discordant pairs of matched pass/fail verdicts.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize)]
pub struct McNemar {
    /// Pairs that went from the first verdict to the second (for example pass to fail).
    pub b: usize,
    /// Pairs that went the other way.
    pub c: usize,
    /// Two-sided exact p-value: twice the binomial tail of min(b, c) at one half, at most 1.
    pub p_exact: f64,
    /// Two-sided mid-p: the exact p-value minus the probability of the observed count. Its type I
    /// error stays close to the nominal level where the exact test is too conservative
    /// (Fagerland, Lydersen and Laake 2013).
    pub p_mid: f64,
}

/// ln C(n, k).
fn ln_choose(n: usize, k: usize) -> f64 {
    ln_gamma(n as f64 + 1.0) - ln_gamma(k as f64 + 1.0) - ln_gamma((n - k) as f64 + 1.0)
}

/// McNemar's test from the discordant counts `b` and `c` of a paired 2 × 2 table. `None` when no
/// pair is discordant.
pub fn mcnemar(b: usize, c: usize) -> Option<McNemar> {
    let n = b + c;
    if n == 0 {
        return None;
    }
    let k = b.min(c);
    let pmf = |i: usize| (ln_choose(n, i) - n as f64 * std::f64::consts::LN_2).exp();
    let tail: f64 = (0..=k).map(pmf).sum();
    let at = pmf(k);
    Some(McNemar {
        b,
        c,
        p_exact: (2.0 * tail).min(1.0),
        p_mid: (2.0 * tail - at).clamp(0.0, 1.0),
    })
}

/// McNemar's test as a z statistic on per-item differences `d` between a verdict now (0 or 1) and
/// the item's baseline: z = Σd / √Σd², two-sided normal p-value. With a baseline of one run every
/// difference is −1, 0 or 1 and this is McNemar's uncorrected statistic, (c − b) / √(b + c). With
/// several baseline runs an item's baseline is its pass rate; each difference still has mean zero
/// when nothing changed, so the self-normalised sum stays approximately standard normal. `None`
/// when no difference is non-zero.
pub fn mcnemar_z(d: &[f64]) -> Option<SignedRank> {
    let nz: Vec<f64> = d
        .iter()
        .copied()
        .filter(|x| x.is_finite() && *x != 0.0)
        .collect();
    if nz.is_empty() {
        return None;
    }
    let sum: f64 = nz.iter().sum();
    let squares: f64 = nz.iter().map(|x| x * x).sum();
    let z = sum / squares.sqrt() + 0.0;
    Some(SignedRank {
        statistic: z * z,
        z,
        // erfc directly: 1 − Φ(|z|) loses every digit below about 1e-16.
        p: erfc(z.abs() / std::f64::consts::SQRT_2).clamp(0.0, 1.0),
        n: nz.len(),
    })
}

/// The effect size of pass/fail differences: Σd / Σ|d|, from −1 (every change a loss) to 1. With
/// whole flips it is (c − b) / (c + b), the rank-biserial correlation of McNemar's table; with
/// baseline pass rates each change counts by its size. `None` when no difference is non-zero.
pub fn signed_share(d: &[f64]) -> Option<f64> {
    let (sum, abs) = d
        .iter()
        .filter(|x| x.is_finite())
        .fold((0.0, 0.0), |a, x| (a.0 + x, a.1 + x.abs()));
    (abs > 0.0).then(|| sum / abs + 0.0)
}

/// The minimum detectable effect of a two-sided test at level `alpha` with the given `power`, for
/// the mean of `n` paired differences with standard deviation `sd`: (z₁₋α/₂ + z_power) · sd / √n
/// (normal approximation). `None` for fewer than 2 differences.
pub fn mde(sd: f64, n: usize, alpha: f64, power: f64) -> Option<f64> {
    (n >= 2 && sd.is_finite()).then(|| {
        (normal_quantile(1.0 - alpha / 2.0) + normal_quantile(power)) * sd / (n as f64).sqrt()
    })
}

/// The minimum detectable difference of two independent means with standard deviations `sd_a`,
/// `sd_b` and sizes `n_a`, `n_b`: (z₁₋α/₂ + z_power) · √(sd_a²/n_a + sd_b²/n_b).
pub fn mde_two_sample(
    sd_a: f64,
    n_a: usize,
    sd_b: f64,
    n_b: usize,
    alpha: f64,
    power: f64,
) -> Option<f64> {
    (n_a >= 2 && n_b >= 2 && sd_a.is_finite() && sd_b.is_finite()).then(|| {
        (normal_quantile(1.0 - alpha / 2.0) + normal_quantile(power))
            * (sd_a * sd_a / n_a as f64 + sd_b * sd_b / n_b as f64).sqrt()
    })
}

/// Indices of the finite p-values in ascending order of p.
fn order(p: &[f64]) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..p.len()).filter(|i| p[*i].is_finite()).collect();
    idx.sort_by(|a, b| p[*a].total_cmp(&p[*b]));
    idx
}

/// Step-up adjustment shared by Benjamini–Hochberg and Benjamini–Yekutieli: p₍ᵢ₎ · m · c / i,
/// made monotone from the largest p down.
fn step_up(p: &[f64], c: f64) -> Vec<f64> {
    let idx = order(p);
    let m = idx.len() as f64;
    let mut out = vec![f64::NAN; p.len()];
    let mut running = 1.0f64;
    for (rank, i) in idx.iter().enumerate().rev() {
        running = running.min(p[*i] * m * c / (rank + 1) as f64);
        out[*i] = running.min(1.0);
    }
    out
}

/// Benjamini–Hochberg adjusted p-values (false discovery rate), in the input order. A test is a
/// discovery at FDR level q when its adjusted p-value is at most q. Valid for independent tests and
/// under positive dependence, such as several scores of the same items. Non-finite p-values stay
/// `NaN` and are not counted. Matches statsmodels `multipletests(method="fdr_bh")`.
pub fn adjust_bh(p: &[f64]) -> Vec<f64> {
    step_up(p, 1.0)
}

/// Benjamini–Yekutieli adjusted p-values: Benjamini–Hochberg times Σ 1/i, valid under any
/// dependence. Matches statsmodels `multipletests(method="fdr_by")`.
pub fn adjust_by(p: &[f64]) -> Vec<f64> {
    let m = p.iter().filter(|x| x.is_finite()).count();
    let c: f64 = (1..=m).map(|i| 1.0 / i as f64).sum();
    step_up(p, c.max(1.0))
}

/// Holm's step-down adjusted p-values (family-wise error rate), in the input order. Matches
/// statsmodels `multipletests(method="holm")`.
pub fn adjust_holm(p: &[f64]) -> Vec<f64> {
    let idx = order(p);
    let m = idx.len();
    let mut out = vec![f64::NAN; p.len()];
    let mut running = 0.0f64;
    for (rank, i) in idx.iter().enumerate() {
        running = running.max(p[*i] * (m - rank) as f64);
        out[*i] = running.min(1.0);
    }
    out
}

/// Above this many tokens per side, [`levenshtein`] gives up rather than spend quadratic time.
pub const LEVENSHTEIN_MAX: usize = 20_000;

/// The Levenshtein distance between two token sequences: the fewest insertions, deletions and
/// substitutions that turn `a` into `b`. Two-row dynamic programme after stripping the common
/// prefix and suffix. `None` when either side has more than [`LEVENSHTEIN_MAX`] tokens.
pub fn levenshtein<T: PartialEq>(a: &[T], b: &[T]) -> Option<usize> {
    if a.len() > LEVENSHTEIN_MAX || b.len() > LEVENSHTEIN_MAX {
        return None;
    }
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let (a, b) = (&a[pre..], &b[pre..]);
    let suf = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let (a, b) = (&a[..a.len() - suf], &b[..b.len() - suf]);
    // The shorter sequence indexes the row, so memory is O(min(|a|, |b|)).
    let (long, short) = if a.len() >= b.len() { (a, b) } else { (b, a) };
    let mut prev: Vec<usize> = (0..=short.len()).collect();
    let mut cur = vec![0; short.len() + 1];
    for (i, x) in long.iter().enumerate() {
        cur[0] = i + 1;
        for (j, y) in short.iter().enumerate() {
            let sub = prev[j] + usize::from(x != y);
            cur[j + 1] = sub.min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    Some(prev[short.len()])
}

/// [`levenshtein`] divided by the longer sequence's length, from 0 (equal) to 1 (nothing in
/// common); 0 for two empty sequences. RapidFuzz's `Levenshtein.normalized_distance`.
pub fn normalized_levenshtein<T: PartialEq>(a: &[T], b: &[T]) -> Option<f64> {
    let longest = a.len().max(b.len());
    let d = levenshtein(a, b)?;
    Some(if longest == 0 {
        0.0
    } else {
        d as f64 / longest as f64
    })
}

/// A tabular CUSUM over a series, in units of the in-control standard deviation.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct Cusum {
    /// C⁺ after each value: evidence that the mean rose above the target.
    pub upper: Vec<f64>,
    /// C⁻ after each value: evidence that the mean fell below it.
    pub lower: Vec<f64>,
    /// The first index where C⁺ exceeded `h`.
    pub alarm_upper: Option<usize>,
    /// The first index where C⁻ exceeded `h`.
    pub alarm_lower: Option<usize>,
    /// The estimated first index after the change that `alarm_upper` signals: where C⁺ last left 0.
    pub change_upper: Option<usize>,
    /// The same for `alarm_lower`.
    pub change_lower: Option<usize>,
}

/// Page's tabular CUSUM of `x` against `target` with in-control standard deviation `sigma`:
/// C⁺ᵢ = max(0, zᵢ − k + C⁺ᵢ₋₁) and C⁻ᵢ = max(0, −zᵢ − k + C⁻ᵢ₋₁) with zᵢ = (xᵢ − target) / σ.
/// `k` (the allowance, often half the shift to detect) and `h` (the decision interval) are in units
/// of σ. Non-finite values leave the sums unchanged. `None` when σ is not positive.
pub fn cusum(x: &[f64], target: f64, sigma: f64, k: f64, h: f64) -> Option<Cusum> {
    if !(sigma > 0.0 && sigma.is_finite()) {
        return None;
    }
    let mut out = Cusum {
        upper: Vec::with_capacity(x.len()),
        lower: Vec::with_capacity(x.len()),
        alarm_upper: None,
        alarm_lower: None,
        change_upper: None,
        change_lower: None,
    };
    let (mut hi, mut lo) = (0.0f64, 0.0f64);
    let (mut hi_from, mut lo_from) = (0, 0);
    for (i, v) in x.iter().enumerate() {
        if v.is_finite() {
            let z = (v - target) / sigma;
            if hi == 0.0 {
                hi_from = i;
            }
            if lo == 0.0 {
                lo_from = i;
            }
            hi = (hi + z - k).max(0.0);
            lo = (lo - z - k).max(0.0);
        }
        out.upper.push(hi);
        out.lower.push(lo);
        if hi > h && out.alarm_upper.is_none() {
            out.alarm_upper = Some(i);
            out.change_upper = Some(hi_from);
        }
        if lo > h && out.alarm_lower.is_none() {
            out.alarm_lower = Some(i);
            out.change_lower = Some(lo_from);
        }
    }
    Some(out)
}

/// A small deterministic random generator (xorshift64*), so bootstrap intervals are reproducible.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// The 95 % percentile bootstrap interval of `mean(a) - mean(b)`.
pub fn bootstrap_mean_diff(
    a: &[f64],
    b: &[f64],
    iterations: usize,
    seed: u64,
) -> Option<(f64, f64)> {
    if a.is_empty() || b.is_empty() {
        return None;
    }
    let mut rng = Rng(seed | 1);
    let mut diffs: Vec<f64> = (0..iterations.max(100))
        .map(|_| {
            let ma = (0..a.len()).map(|_| a[rng.below(a.len())]).sum::<f64>() / a.len() as f64;
            let mb = (0..b.len()).map(|_| b[rng.below(b.len())]).sum::<f64>() / b.len() as f64;
            ma - mb
        })
        .collect();
    diffs.sort_by(f64::total_cmp);
    let q = |p: f64| diffs[((diffs.len() - 1) as f64 * p).round() as usize];
    Some((q(0.025), q(0.975)))
}

/// The 95 % percentile bootstrap interval of the mean of `d`, resampling its elements (items).
pub fn bootstrap_mean(d: &[f64], iterations: usize, seed: u64) -> Option<(f64, f64)> {
    if d.is_empty() {
        return None;
    }
    let mut rng = Rng(seed | 1);
    let mut means: Vec<f64> = (0..iterations.max(100))
        .map(|_| (0..d.len()).map(|_| d[rng.below(d.len())]).sum::<f64>() / d.len() as f64)
        .collect();
    means.sort_by(f64::total_cmp);
    let q = |p: f64| means[((means.len() - 1) as f64 * p).round() as usize];
    Some((q(0.025), q(0.975)))
}

/// Bin edges at the baseline's deciles (fewer when values repeat).
pub fn quantile_edges(baseline: &[f64], bins: usize) -> Vec<f64> {
    let mut v: Vec<f64> = baseline.iter().copied().filter(|x| x.is_finite()).collect();
    if v.is_empty() {
        return vec![];
    }
    v.sort_by(f64::total_cmp);
    let mut edges: Vec<f64> = (1..bins).map(|i| v[(v.len() - 1) * i / bins]).collect();
    edges.dedup();
    edges
}

/// The share of `values` in each bin defined by inner `edges` (`edges.len() + 1` bins).
pub fn bin_shares(values: &[f64], edges: &[f64]) -> Vec<f64> {
    let mut counts = vec![0.0; edges.len() + 1];
    let mut n = 0.0;
    for v in values.iter().filter(|x| x.is_finite()) {
        counts[edges.partition_point(|e| e < v)] += 1.0;
        n += 1.0;
    }
    if n > 0.0 {
        for c in &mut counts {
            *c /= n;
        }
    }
    counts
}

/// Population stability index of `current` against `baseline`, on baseline deciles.
/// Rule of thumb: below 0.1 stable, 0.1 to 0.2 moderate shift, above 0.2 significant shift.
pub fn psi(baseline: &[f64], current: &[f64]) -> Option<f64> {
    if baseline.is_empty() || current.is_empty() {
        return None;
    }
    let edges = quantile_edges(baseline, 10);
    let (b, c) = (bin_shares(baseline, &edges), bin_shares(current, &edges));
    Some(psi_of_shares(&b, &c))
}

/// PSI of two share vectors over the same bins; empty bins count as 0.0001.
pub fn psi_of_shares(b: &[f64], c: &[f64]) -> f64 {
    b.iter()
        .zip(c)
        .map(|(b, c)| {
            let (b, c) = (b.max(1e-4), c.max(1e-4));
            (c - b) * (c / b).ln()
        })
        .sum()
}

/// The Kolmogorov distribution's survival function Q(λ) (Numerical Recipes `probks`).
fn probks(lambda: f64) -> f64 {
    let a2 = -2.0 * lambda * lambda;
    let mut fac = 2.0;
    let mut sum = 0.0;
    let mut termbf = 0.0;
    for j in 1..=100 {
        let term = fac * (a2 * (j * j) as f64).exp();
        sum += term;
        if term.abs() <= 0.001 * termbf || term.abs() <= 1e-8 * sum {
            return sum.clamp(0.0, 1.0);
        }
        fac = -fac;
        termbf = term.abs();
    }
    1.0
}

/// Two-sample Kolmogorov–Smirnov test.
pub fn ks(a: &[f64], b: &[f64]) -> Option<Ks> {
    let mut a: Vec<f64> = a.iter().copied().filter(|x| x.is_finite()).collect();
    let mut b: Vec<f64> = b.iter().copied().filter(|x| x.is_finite()).collect();
    if a.is_empty() || b.is_empty() {
        return None;
    }
    a.sort_by(f64::total_cmp);
    b.sort_by(f64::total_cmp);
    let (n1, n2) = (a.len() as f64, b.len() as f64);
    let (mut i, mut j, mut d) = (0usize, 0usize, 0.0f64);
    while i < a.len() && j < b.len() {
        let x = a[i].min(b[j]);
        while i < a.len() && a[i] <= x {
            i += 1;
        }
        while j < b.len() && b[j] <= x {
            j += 1;
        }
        d = d.max((i as f64 / n1 - j as f64 / n2).abs());
    }
    let ne = (n1 * n2 / (n1 + n2)).sqrt();
    let p = probks((ne + 0.12 + 0.11 / ne) * d);
    Some(Ks { d, p })
}

/// The first Wasserstein (earth mover's) distance between two samples: the area between their
/// empirical distribution functions, in the values' units. Non-finite values are left out.
/// Matches `scipy.stats.wasserstein_distance`.
pub fn wasserstein(a: &[f64], b: &[f64]) -> Option<f64> {
    let mut a: Vec<f64> = a.iter().copied().filter(|x| x.is_finite()).collect();
    let mut b: Vec<f64> = b.iter().copied().filter(|x| x.is_finite()).collect();
    if a.is_empty() || b.is_empty() {
        return None;
    }
    a.sort_by(f64::total_cmp);
    b.sort_by(f64::total_cmp);
    let mut all: Vec<f64> = a.iter().chain(&b).copied().collect();
    all.sort_by(f64::total_cmp);
    let (na, nb) = (a.len() as f64, b.len() as f64);
    let (mut i, mut j, mut area) = (0usize, 0usize, 0.0);
    for w in all.windows(2) {
        while i < a.len() && a[i] <= w[0] {
            i += 1;
        }
        while j < b.len() && b[j] <= w[0] {
            j += 1;
        }
        area += (i as f64 / na - j as f64 / nb).abs() * (w[1] - w[0]);
    }
    Some(area)
}

/// ln Γ(x) (Lanczos, Numerical Recipes `gammln`).
fn ln_gamma(x: f64) -> f64 {
    const C: [f64; 6] = [
        76.180_091_729_471_46,
        -86.505_320_329_416_77,
        24.014_098_240_830_91,
        -1.231_739_572_450_155,
        0.120_865_097_386_617_9e-2,
        -0.539_523_938_495_3e-5,
    ];
    let mut y = x;
    let tmp = x + 5.5;
    let tmp = tmp - (x + 0.5) * tmp.ln();
    let mut ser = 1.000_000_000_190_015;
    for c in C {
        y += 1.0;
        ser += c / y;
    }
    -tmp + (2.506_628_274_631_000_5 * ser / x).ln()
}

/// The regularised upper incomplete gamma function Q(a, x).
pub fn gamma_q(a: f64, x: f64) -> f64 {
    if x <= 0.0 {
        return 1.0;
    }
    if x < a + 1.0 {
        // Series for P, then Q = 1 - P.
        let (mut ap, mut sum) = (a, 1.0 / a);
        let mut del = sum;
        for _ in 0..500 {
            ap += 1.0;
            del *= x / ap;
            sum += del;
            if del.abs() < sum.abs() * 3e-14 {
                break;
            }
        }
        1.0 - sum * (-x + a * x.ln() - ln_gamma(a)).exp()
    } else {
        // Continued fraction for Q (modified Lentz).
        let tiny = 1e-300;
        let mut b = x + 1.0 - a;
        let mut c = 1.0 / tiny;
        let mut d = 1.0 / b;
        let mut h = d;
        for i in 1..500 {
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
            if (del - 1.0).abs() < 3e-14 {
                break;
            }
        }
        (-x + a * x.ln() - ln_gamma(a)).exp() * h
    }
}

/// Chi-squared test of homogeneity of two category count tables.
pub fn chi_squared(a: &BTreeMap<String, f64>, b: &BTreeMap<String, f64>) -> Option<ChiSquared> {
    let cats: Vec<&String> = a
        .keys()
        .chain(b.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect();
    let (na, nb): (f64, f64) = (a.values().sum(), b.values().sum());
    if cats.len() < 2 || na == 0.0 || nb == 0.0 {
        return None;
    }
    let n = na + nb;
    let mut stat = 0.0;
    for c in &cats {
        let (oa, ob) = (*a.get(*c).unwrap_or(&0.0), *b.get(*c).unwrap_or(&0.0));
        let total = oa + ob;
        let (ea, eb) = (total * na / n, total * nb / n);
        if ea > 0.0 {
            stat += (oa - ea).powi(2) / ea;
        }
        if eb > 0.0 {
            stat += (ob - eb).powi(2) / eb;
        }
    }
    let df = (cats.len() - 1) as f64;
    Some(ChiSquared {
        statistic: stat,
        df,
        p: gamma_q(df / 2.0, stat / 2.0).clamp(0.0, 1.0),
    })
}

/// Jensen–Shannon divergence (base 2, from 0 for identical to 1 for disjoint) of two count tables.
pub fn js_divergence(a: &BTreeMap<String, f64>, b: &BTreeMap<String, f64>) -> Option<f64> {
    let (na, nb): (f64, f64) = (a.values().sum(), b.values().sum());
    if na == 0.0 || nb == 0.0 {
        return None;
    }
    let cats: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    let kl = |p: f64, m: f64| if p > 0.0 { p * (p / m).log2() } else { 0.0 };
    let mut js = 0.0;
    for c in cats {
        let p = a.get(c).unwrap_or(&0.0) / na;
        let q = b.get(c).unwrap_or(&0.0) / nb;
        let m = (p + q) / 2.0;
        js += 0.5 * kl(p, m) + 0.5 * kl(q, m);
    }
    Some(js.clamp(0.0, 1.0))
}

/// Category counts of a sample.
pub fn counts(values: &[String]) -> BTreeMap<String, f64> {
    let mut m = BTreeMap::new();
    for v in values {
        *m.entry(v.clone()).or_insert(0.0) += 1.0;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64, tol: f64) -> bool {
        (a - b).abs() <= tol
    }

    #[test]
    fn normal_and_gamma_reference_values() {
        assert!(close(normal_cdf(1.96), 0.975, 1e-4));
        assert!(close(normal_cdf(0.0), 0.5, 1e-7));
        // chi-squared with 1 degree of freedom at 3.841 has p = 0.05; with 5 at 11.07, 0.05.
        assert!(close(gamma_q(0.5, 3.841 / 2.0), 0.05, 1e-3));
        assert!(close(gamma_q(2.5, 11.07 / 2.0), 0.05, 1e-3));
        assert!(close(gamma_q(1.0, 2.0), (-2.0f64).exp(), 1e-9));
    }

    #[test]
    fn mann_whitney_matches_a_textbook_example() {
        // Two groups with U = 3 for the first (classic small example); z with continuity correction.
        let a = [1.1, 2.2, 3.3, 4.4];
        let b = [3.0, 5.5, 6.6, 7.7, 8.8];
        let r = mann_whitney(&a, &b).unwrap();
        assert_eq!(r.u, 2.0);
        assert!(r.z < 0.0);
        assert!(r.p > 0.03 && r.p < 0.1, "{}", r.p);
        let same = mann_whitney(&[1.0, 1.0, 1.0], &[1.0, 1.0]).unwrap();
        assert_eq!(same.p, 1.0);
        // Pass rates 0.9 against 0.6 on 200 items each: clearly different.
        let x: Vec<f64> = (0..200)
            .map(|i| if i % 10 == 0 { 0.0 } else { 1.0 })
            .collect();
        let y: Vec<f64> = (0..200)
            .map(|i| if i % 10 < 4 { 0.0 } else { 1.0 })
            .collect();
        assert!(mann_whitney(&x, &y).unwrap().p < 1e-6);
    }

    #[test]
    fn wilcoxon_matches_scipy() {
        // scipy.stats.wilcoxon(d, zero_method="wilcox", correction=True, method="approx")
        let small = [
            1.83, 0.50, 1.62, 2.48, 1.68, 1.88, 1.55, 3.06, 1.30, -0.3, 0.0, 0.5,
        ];
        let r = wilcoxon_signed_rank(&small).unwrap();
        assert_eq!(r.statistic, 1.0);
        assert!(close(r.p, 0.005077485059608319, 1e-6), "{}", r.p);
        let ties = [
            0.5, -0.5, 1.0, 1.0, -1.0, 0.5, 0.5, 2.0, 0.0, 0.0, 1.5, -0.25, 0.75, 1.0,
        ];
        let r = wilcoxon_signed_rank(&ties).unwrap();
        assert_eq!(r.statistic, 13.0);
        assert!(close(r.p, 0.04380499441476658, 1e-6), "{}", r.p);
        let mut binary = vec![-1.0 / 7.0; 30];
        binary.extend([6.0 / 7.0; 5]);
        binary.extend([-6.0 / 7.0; 40]);
        binary.extend([0.0; 100]);
        let r = wilcoxon_signed_rank(&binary).unwrap();
        assert_eq!((r.statistic, r.n), (265.0, 75));
        assert!(close(r.p, 2.2357704456882971e-10, 1e-14), "{}", r.p);
        assert!(r.z < 0.0);
        assert!(wilcoxon_signed_rank(&[0.0, 0.0]).is_none());
        let balanced = wilcoxon_signed_rank(&[1.0, -1.0]).unwrap();
        assert!(balanced.z.is_sign_positive() && balanced.statistic.is_sign_positive());
        let (lo, hi) = bootstrap_mean(&[1.0, 2.0, 3.0, 4.0], 1000, 3).unwrap();
        assert!(lo >= 1.0 && hi <= 4.0 && lo < 2.5 && hi > 2.5);
    }

    #[test]
    fn bootstrap_interval_covers_the_difference() {
        let a: Vec<f64> = (0..100).map(|i| (i % 10) as f64).collect();
        let b: Vec<f64> = (0..100).map(|i| (i % 10) as f64 + 1.0).collect();
        let (lo, hi) = bootstrap_mean_diff(&a, &b, 1000, 7).unwrap();
        assert!(lo < -1.0 + 0.6 && hi > -1.0 - 0.6 && lo < hi);
        assert_eq!(
            bootstrap_mean_diff(&a, &b, 1000, 7),
            Some((lo, hi)),
            "deterministic"
        );
    }

    #[test]
    fn psi_and_ks_detect_shifts() {
        let base: Vec<f64> = (0..1000).map(|i| (i % 100) as f64).collect();
        let same = base.clone();
        let shifted: Vec<f64> = base.iter().map(|x| x + 30.0).collect();
        assert!(psi(&base, &same).unwrap() < 0.01);
        assert!(psi(&base, &shifted).unwrap() > 0.2);
        let k = ks(&base, &same).unwrap();
        assert_eq!(k.d, 0.0);
        assert!(k.p > 0.99);
        let k = ks(&base, &shifted).unwrap();
        assert!((k.d - 0.3).abs() < 0.01 && k.p < 1e-10);
    }

    #[test]
    fn categorical_tests() {
        let rep = |v: [&str; 5]| -> Vec<String> {
            v.iter().cycle().take(200).map(|s| s.to_string()).collect()
        };
        let a = counts(&rep(["en", "en", "de", "en", "fr"]));
        let b = counts(&rep(["en", "de", "de", "de", "fr"]));
        let c = chi_squared(&a, &b).unwrap();
        assert_eq!(c.df, 2.0);
        assert!(c.p < 1e-6);
        assert!(chi_squared(&a, &a).unwrap().p > 0.99);
        assert_eq!(js_divergence(&a, &a), Some(0.0));
        let only_x = counts(&["x".to_string()]);
        let only_y = counts(&["y".to_string()]);
        assert!(close(js_divergence(&only_x, &only_y).unwrap(), 1.0, 1e-12));
        assert!(js_divergence(&a, &b).unwrap() > 0.05);
    }
    fn all_close(got: &[f64], want: &[f64], tol: f64) {
        assert_eq!(got.len(), want.len());
        for (i, (g, w)) in got.iter().zip(want).enumerate() {
            assert!(close(*g, *w, tol), "[{i}] {g} != {w}");
        }
    }

    #[test]
    fn normal_quantile_matches_scipy() {
        // scipy.stats.norm.ppf (SciPy 1.18.1).
        for (p, want) in [
            (0.975, 1.959963984540054),
            (0.8, 0.8416212335729143),
            (0.995, 2.5758293035489004),
            (0.5, 0.0),
            (0.025, -1.9599639845400545),
            (1e-6, -4.753424308822899),
            (0.999999, 4.753424308817087),
        ] {
            assert!(close(normal_quantile(p), want, 1e-8), "{p}");
        }
        assert!(normal_quantile(0.0).is_nan() && normal_quantile(1.0).is_nan());
    }

    #[test]
    fn wilcoxon_pratt_matches_scipy() {
        // scipy.stats.wilcoxon(d, zero_method="pratt", correction=True, method="approx")
        // (SciPy 1.18.1); the "wilcox" values of `judge` are the same call with zero_method="wilcox".
        let small = [
            1.83, 0.50, 1.62, 2.48, 1.68, 1.88, 1.55, 3.06, 1.30, -0.3, 0.0, 0.5,
        ];
        let r = wilcoxon_signed_rank_with(&small, ZeroMethod::Pratt).unwrap();
        assert_eq!((r.statistic, r.n), (2.0, 11));
        assert!(close(r.p, 0.004693697109343214, 1e-6), "{}", r.p);
        assert!(r.z > 0.0);
        let ties = [
            0.5, -0.5, 1.0, 1.0, -1.0, 0.5, 0.5, 2.0, 0.0, 0.0, 1.5, -0.25, 0.75, 1.0,
        ];
        let r = wilcoxon_signed_rank_with(&ties, ZeroMethod::Pratt).unwrap();
        assert_eq!(r.statistic, 19.0);
        assert!(close(r.p, 0.0463452878377867, 1e-6), "{}", r.p);
        // Differences of judge scores on a 1–5 scale: many zeros.
        let judge = [
            0.0, 0.0, 1.0, -1.0, 0.0, 2.0, 1.0, 0.0, 0.0, 1.0, 1.0, -2.0, 0.0, 1.0, 0.0, 1.0, 0.0,
            0.0, -1.0, 1.0, 2.0, 0.0, 1.0, 0.0,
        ];
        let r = wilcoxon_signed_rank_with(&judge, ZeroMethod::Pratt).unwrap();
        assert_eq!(r.statistic, 56.0);
        assert!(close(r.p, 0.06530014565495774, 1e-6), "{}", r.p);
        let r = wilcoxon_signed_rank_with(&judge, ZeroMethod::Wilcox).unwrap();
        assert_eq!(r.statistic, 23.0);
        assert!(close(r.p, 0.10447898345744235, 1e-6), "{}", r.p);
        assert_eq!(
            wilcoxon_signed_rank_with(&small, ZeroMethod::Wilcox),
            wilcoxon_signed_rank(&small)
        );
        assert!(wilcoxon_signed_rank_with(&[0.0, 0.0], ZeroMethod::Pratt).is_none());
    }

    #[test]
    fn rank_biserial_matches_pingouin() {
        // pingouin.wilcoxon(d, 0)["RBC"] and pingouin.mwu(a, b)["RBC"] (pingouin 0.7.0).
        let small = [
            1.83, 0.50, 1.62, 2.48, 1.68, 1.88, 1.55, 3.06, 1.30, -0.3, 0.0, 0.5,
        ];
        assert!(close(
            rank_biserial_paired(&small).unwrap(),
            0.9696969696969697,
            1e-12
        ));
        let ties = [
            0.5, -0.5, 1.0, 1.0, -1.0, 0.5, 0.5, 2.0, 0.0, 0.0, 1.5, -0.25, 0.75, 1.0,
        ];
        assert!(close(
            rank_biserial_paired(&ties).unwrap(),
            0.6666666666666667,
            1e-12
        ));
        assert!(close(
            rank_biserial(&[1.1, 2.2, 3.3, 4.4], &[3.0, 5.5, 6.6, 7.7, 8.8]).unwrap(),
            -0.8,
            1e-12
        ));
        // Pass/fail differences: 60 items fell, none rose.
        let mut d = vec![-1.0; 60];
        d.extend([0.0; 240]);
        assert_eq!(rank_biserial_paired(&d), Some(-1.0));
        assert_eq!(rank_biserial_paired(&[0.0, 0.0]), None);
    }

    #[test]
    fn mcnemar_matches_statsmodels() {
        // p_exact: statsmodels mcnemar([[0, b], [c, 0]], exact=True).pvalue (statsmodels 0.15.0).
        // p_mid: 2 · binom.cdf(min(b, c), b + c, 0.5) − binom.pmf(min(b, c), b + c, 0.5), at most 1
        // (Fagerland, Lydersen and Laake 2013); the first row is their worked example, 0.070 and 0.039.
        for (b, c, exact, mid) in [
            (1, 7, 0.0703125, 0.039062500000000014),
            (5, 0, 0.0625, 0.03125000000000003),
            (12, 25, 0.04703102743951604, 0.03355243967962451),
            (3, 9, 0.14599609375, 0.09228515624999999),
            (40, 40, 1.0, 1.0),
        ] {
            let m = mcnemar(b, c).unwrap();
            assert!(close(m.p_exact, exact, 1e-9), "{b} {c}: {}", m.p_exact);
            assert!(close(m.p_mid, mid, 1e-9), "{b} {c}: {}", m.p_mid);
        }
        assert!(mcnemar(0, 0).is_none());
        // Large tables stay finite: 60 of 60 discordant pairs in one direction.
        assert!(mcnemar(60, 0).unwrap().p_mid < 1e-15);
    }

    #[test]
    fn mcnemar_z_matches_statsmodels() {
        // statsmodels mcnemar([[0, b], [c, 0]], exact=False, correction=False): statistic and p
        // (statsmodels 0.15.0), from differences −1 (b of them), +1 (c) and zeros.
        for (b, c, chi2, p) in [
            (12, 25, 4.5675675675675675, 0.03258279838561265),
            (1, 7, 4.5, 0.033894853524689295),
            (60, 0, 60.0, 9.485737571073857e-15),
        ] {
            let mut d = vec![-1.0; b];
            d.extend(vec![1.0; c]);
            d.extend([0.0; 100]);
            let r = mcnemar_z(&d).unwrap();
            assert!(close(r.statistic, chi2, 1e-9), "{b} {c}: {}", r.statistic);
            assert!(((r.p - p) / p).abs() < 1e-6, "{b} {c}: {}", r.p);
            assert_eq!(r.n, b + c);
            assert_eq!(r.z < 0.0, b > c);
        }
        // Baseline pass rates: Σd = −2 + 6/7, Σd² = 2 + 6 · 1/49.
        let d = [
            -1.0,
            -1.0,
            1.0 / 7.0,
            1.0 / 7.0,
            1.0 / 7.0,
            1.0 / 7.0,
            1.0 / 7.0,
            1.0 / 7.0,
        ];
        let want = (-2.0 + 6.0 / 7.0) / (2.0f64 + 6.0 / 49.0).sqrt();
        assert!(close(mcnemar_z(&d).unwrap().z, want, 1e-12));
        assert!(close(
            signed_share(&d).unwrap(),
            (-2.0 + 6.0 / 7.0) / (2.0 + 6.0 / 7.0),
            1e-12
        ));
        assert_eq!(signed_share(&[1.0, 1.0, -1.0, 0.0]), Some(1.0 / 3.0));
        assert!(mcnemar_z(&[0.0]).is_none() && signed_share(&[0.0]).is_none());
    }

    #[test]
    fn mde_matches_statsmodels() {
        // (norm.ppf(1 - α/2) + norm.ppf(0.8)) / sqrt(n) with scipy.stats (SciPy 1.18.1).
        // statsmodels NormalIndPower().solve_power(nobs1=n, alpha=α/2, power=0.8, ratio=0,
        // alternative="larger") solves for the same value numerically and agrees within 1e-5.
        for (n, at_05, at_01) in [
            (40, 0.44296951741482976, 0.5403463744135372),
            (300, 0.16174959798351984, 0.19730659875495107),
            (2000, 0.06264534992459173, 0.07641651710747546),
        ] {
            assert!(close(mde(1.0, n, 0.05, 0.8).unwrap(), at_05, 1e-8), "{n}");
            assert!(close(mde(1.0, n, 0.01, 0.8).unwrap(), at_01, 1e-8), "{n}");
            assert!(close(mde(0.3, n, 0.05, 0.8).unwrap(), 0.3 * at_05, 1e-8));
        }
        // Two samples of 120 and 240: (ppf(0.975) + ppf(0.8)) · sqrt(1/120 + 1/240).
        assert!(close(
            mde_two_sample(1.0, 120, 1.0, 240, 0.05, 0.8).unwrap(),
            0.3132267496229586,
            1e-8
        ));
        assert!(mde(1.0, 1, 0.05, 0.8).is_none());
    }

    #[test]
    fn multiple_testing_matches_statsmodels() {
        // Benjamini and Hochberg (1995), section 4: 15 p-values of which BH at q = 0.05 keeps 4.
        // Adjusted values from statsmodels multipletests(p, method=...) (statsmodels 0.15.0).
        let p = [
            0.0001, 0.0004, 0.0019, 0.0095, 0.0201, 0.0278, 0.0298, 0.0344, 0.0459, 0.3240, 0.4262,
            0.5719, 0.6528, 0.7590, 1.000,
        ];
        let bh = adjust_bh(&p);
        all_close(
            &bh,
            &[
                0.0015,
                0.003,
                0.0095,
                0.035625,
                0.0603,
                0.06385714285714286,
                0.06385714285714286,
                0.0645,
                0.07650000000000001,
                0.48600000000000004,
                0.5811818181818182,
                0.7148749999999999,
                0.7532307692307693,
                0.8132142857142857,
                1.0,
            ],
            1e-12,
        );
        assert_eq!(bh.iter().filter(|x| **x <= 0.05).count(), 4);
        all_close(
            &adjust_holm(&p),
            &[
                0.0015,
                0.0056,
                0.0247,
                0.11399999999999999,
                0.2211,
                0.27799999999999997,
                0.27799999999999997,
                0.27799999999999997,
                0.32130000000000003,
                1.0,
                1.0,
                1.0,
                1.0,
                1.0,
                1.0,
            ],
            1e-12,
        );
        all_close(
            &adjust_by(&p),
            &[
                0.004977343489843491,
                0.009954686979686982,
                0.03152317543567544,
                0.11821190788378289,
                0.20008920829170831,
                0.21189262285333715,
                0.21189262285333715,
                0.2140257700632701,
                0.253844517982018,
                1.0,
                1.0,
                1.0,
                1.0,
                1.0,
                1.0,
            ],
            1e-12,
        );
        // Unsorted input with ties keeps its order.
        let p = [0.04, 0.01, 0.03, 0.04, 0.2, 0.001];
        all_close(
            &adjust_bh(&p),
            &[0.048, 0.030000000000000002, 0.048, 0.048, 0.2, 0.006],
            1e-12,
        );
        all_close(
            &adjust_holm(&p),
            &[0.12, 0.05, 0.12, 0.12, 0.2, 0.006],
            1e-12,
        );
        all_close(
            &adjust_by(&p),
            &[
                0.11759999999999998,
                0.0735,
                0.11759999999999998,
                0.11759999999999998,
                0.48999999999999994,
                0.0147,
            ],
            1e-12,
        );
        // One test is not adjusted; NaN stays out of the count.
        assert_eq!(adjust_bh(&[0.03]), vec![0.03]);
        assert_eq!(adjust_holm(&[0.03]), vec![0.03]);
        let with_nan = adjust_bh(&[0.01, f64::NAN, 0.04]);
        assert!(with_nan[1].is_nan());
        all_close(&[with_nan[0], with_nan[2]], &[0.02, 0.04], 1e-12);
        assert!(adjust_bh(&[]).is_empty());
    }

    #[test]
    fn levenshtein_matches_rapidfuzz() {
        // rapidfuzz.distance.Levenshtein.distance and .normalized_distance on token lists
        // (RapidFuzz 3.14.7).
        let a: Vec<&str> = "the quick brown fox jumps over the lazy dog"
            .split(' ')
            .collect();
        let b: Vec<&str> = "the quick red fox jumped over a lazy dog today"
            .split(' ')
            .collect();
        assert_eq!(levenshtein(&a, &b), Some(4));
        assert_eq!(normalized_levenshtein(&a, &b), Some(0.4));
        let (k, s): (Vec<char>, Vec<char>) =
            ("kitten".chars().collect(), "sitting".chars().collect());
        assert_eq!(levenshtein(&k, &s), Some(3));
        assert!(close(
            normalized_levenshtein(&k, &s).unwrap(),
            0.42857142857142855,
            1e-15
        ));
        assert_eq!(levenshtein::<&str>(&[], &["a"]), Some(1));
        assert_eq!(normalized_levenshtein::<&str>(&[], &[]), Some(0.0));
        assert_eq!(levenshtein(&b, &a), Some(4), "symmetric");
        let long = vec![0u32; LEVENSHTEIN_MAX + 1];
        assert_eq!(levenshtein(&long, &[0]), None);
    }

    #[test]
    fn wasserstein_matches_scipy() {
        // scipy.stats.wasserstein_distance (SciPy 1.18.1); the last value divided by numpy's
        // population standard deviation of the first sample, Evidently's normed distance.
        assert_eq!(wasserstein(&[0.0, 1.0, 3.0], &[5.0, 6.0, 8.0]), Some(5.0));
        assert!(close(
            wasserstein(&[3.4, 3.9, 7.5, 7.8], &[4.5, 1.4]).unwrap(),
            2.7,
            1e-12
        ));
        let x: Vec<f64> = (0..1000).map(|i| (i % 100) as f64).collect();
        let y: Vec<f64> = x.iter().map(|v| v + 30.0).collect();
        let w = wasserstein(&x, &y).unwrap();
        assert!(close(w, 30.0, 1e-9));
        assert!(close(w / std_dev_population(&x), 1.0392824499629925, 1e-9));
        assert_eq!(wasserstein(&x, &x), Some(0.0));
        assert!(wasserstein(&[], &[1.0]).is_none());
    }

    #[test]
    fn cusum_matches_montgomery() {
        // Montgomery, Introduction to Statistical Quality Control, Example 9.1: 20 values from
        // N(10, 1), then 10 from N(11, 1); target 10, σ = 1, k = 0.5, h = 5. C⁺ first exceeds h at
        // period 29 (C⁺ = 5.28), and the shift is estimated after period 22.
        let x = [
            9.45, 7.99, 9.29, 11.66, 12.16, 10.18, 8.04, 11.46, 9.20, 10.34, 9.03, 11.47, 10.51,
            9.40, 10.08, 9.37, 10.62, 10.31, 8.52, 10.84, 10.90, 9.33, 12.29, 11.50, 10.60, 11.08,
            10.38, 11.62, 11.31, 10.52,
        ];
        let c = cusum(&x, 10.0, 1.0, 0.5, 5.0).unwrap();
        assert_eq!(c.alarm_upper, Some(28));
        assert_eq!(c.change_upper, Some(22), "the first value after period 22");
        assert!(close(c.upper[28], 5.28, 0.005), "{}", c.upper[28]);
        assert!(close(c.upper[4], 2.82, 0.005) && close(c.lower[2], 1.77, 0.005));
        assert_eq!(c.alarm_lower, None);
        // The mirror image alarms on the lower side at the same period.
        let mirrored: Vec<f64> = x.iter().map(|v| 20.0 - v).collect();
        let m = cusum(&mirrored, 10.0, 1.0, 0.5, 5.0).unwrap();
        assert_eq!((m.alarm_lower, m.change_lower), (Some(28), Some(22)));
        assert!(cusum(&x, 10.0, 0.0, 0.5, 5.0).is_none());
    }
}
