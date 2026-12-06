//! Slow drift: a score that moves a little with every run, each step too small for one run's
//! test, adds up to a real change.
//!
//! Behaviour drift compares each run with a rolling baseline of the runs before it. A series of
//! drops, each below the minimum effect, moves that baseline with it, so nothing ever counts as
//! drift. This module watches the per-run means of each score with a one-sided tabular CUSUM
//! (Page's cumulative sum, [`stats::cusum`]) toward worse:
//!
//! - **reference**: the suite's pinned runs when it has them; else the first `window` finished
//!   runs (7 by default), and again the `window` runs after each alarm, so a drift that keeps
//!   going is found again from its new level. Fewer than [`TREND_MIN_BASELINE`] baseline runs
//!   leave the score unwatched;
//! - **standardisation**: target μ₀ and σ are the reference runs' mean and standard deviation,
//!   σ no smaller than a quarter of the score's minimum effect;
//! - **allowance and limit**: k = 0.5 × the score's minimum effect (the evaluator's, else
//!   `[drift] min_effect`), so a sustained move of more than half the minimum effect accumulates;
//!   h = 5σ, the textbook decision interval;
//! - **alarm**: when the sum crosses h. The change point is the first run after the sum last left
//!   0. With a pinned reference the sum goes on after an alarm, and alarms again only after it
//!   came back to 0: a lasting shift against the runs a person chose is one alarm, not one every
//!   few runs.
//!
//! I use the minimum effect for the allowance rather than one run's minimum detectable effect:
//! the MDE measures the noise of items within a run, while the CUSUM runs on run means, whose
//! noise σ already standardises it. The floor on σ matters for deterministic evaluations, whose
//! runs barely vary: without it, a dip of a fraction of the minimum effect in one run would cross
//! a limit of 5σ ≈ 0.

use std::collections::{BTreeMap, HashSet};

use crate::catalog::Snapshot;
use crate::drift::{self, DriftConfig, ScoreMeta, Suite};
use crate::evals::{Baseline, BaselineMode};
use crate::model::RunStatus;
use crate::stats;

pub use vigily_api::drift::{
    ScoreTrend, TrendPoint, TrendShift, TREND_ALLOWANCE, TREND_LIMIT, TREND_MIN_BASELINE,
    TREND_SIGMA_FLOOR,
};
use vigily_api::prompts::PromptSuite;

/// One finished run's mean of a score.
#[derive(Clone, Debug, PartialEq)]
pub struct TrendRun {
    pub run_id: String,
    pub created_at: i64,
    pub value: f64,
    /// Prompt suites: the version the run evaluated.
    pub version: Option<u32>,
}

/// What the series is compared with.
#[derive(Clone, Debug, PartialEq)]
pub enum Reference {
    /// These runs, chosen by a person.
    Pinned(Vec<String>),
    /// The first `window` runs, and the `window` runs after each alarm.
    FirstWindow(usize),
}

fn round(x: f64) -> f64 {
    (x * 1e6).round() / 1e6
}

/// The trend of one score over `runs` (finished, oldest first). `min_effect` gives the score's
/// minimum effect for a baseline mean.
pub fn score_trend(
    score: &str,
    runs: &[TrendRun],
    reference: &Reference,
    higher_is_better: bool,
    min_effect: impl Fn(f64) -> f64,
) -> ScoreTrend {
    let mut out = ScoreTrend {
        score: score.to_string(),
        higher_is_better,
        reference: match reference {
            Reference::Pinned(_) => "pinned".into(),
            Reference::FirstWindow(_) => "first_window".into(),
        },
        baseline_runs: Vec::new(),
        target: None,
        sigma: None,
        min_effect: None,
        allowance: None,
        limit: None,
        points: Vec::new(),
        shifts: Vec::new(),
        note: None,
    };
    let runs: Vec<&TrendRun> = runs.iter().filter(|r| r.value.is_finite()).collect();
    let pinned: HashSet<&str> = match reference {
        Reference::Pinned(ids) => ids.iter().map(String::as_str).collect(),
        Reference::FirstWindow(_) => HashSet::new(),
    };
    let window = match reference {
        Reference::FirstWindow(w) => (*w).max(TREND_MIN_BASELINE),
        Reference::Pinned(_) => 0,
    };
    // A reference, and where the runs watched against it start in `runs`.
    let (mut base, mut from): (Vec<&TrendRun>, usize) = match reference {
        Reference::Pinned(_) => {
            let base: Vec<&TrendRun> = runs
                .iter()
                .copied()
                .filter(|r| pinned.contains(r.run_id.as_str()))
                .collect();
            let after = runs
                .iter()
                .rposition(|r| pinned.contains(r.run_id.as_str()))
                .map_or(runs.len(), |p| p + 1);
            (base, after)
        }
        Reference::FirstWindow(_) => (runs.iter().take(window).copied().collect(), window),
    };
    if base.is_empty() || (window > 0 && base.len() < window) {
        out.note = Some(match reference {
            Reference::Pinned(_) => format!("the pinned runs have no {score}"),
            Reference::FirstWindow(_) => format!(
                "{} finished runs have {score}; the trend needs {window} to form its baseline",
                base.len()
            ),
        });
        return out;
    }
    loop {
        let values: Vec<f64> = base.iter().map(|r| r.value).collect();
        let target = stats::mean(&values);
        let delta = min_effect(target);
        if !(delta > 0.0 && delta.is_finite()) {
            out.note = Some(format!("{score} has no minimum effect to judge a trend by"));
            return out;
        }
        let spread = if values.len() > 1 {
            stats::std_dev(&values)
        } else {
            0.0
        };
        let sigma = spread.max(TREND_SIGMA_FLOOR * delta);
        let k = TREND_ALLOWANCE * delta;
        out.baseline_runs = base.iter().map(|r| r.run_id.clone()).collect();
        out.target = Some(round(target));
        out.sigma = Some(round(sigma));
        out.min_effect = Some(round(delta));
        out.allowance = Some(round(k));
        out.limit = Some(round(TREND_LIMIT * sigma));
        let series: Vec<&TrendRun> = runs[from.min(runs.len())..]
            .iter()
            .copied()
            .filter(|r| !pinned.contains(r.run_id.as_str()))
            .collect();
        let x: Vec<f64> = series.iter().map(|r| r.value).collect();
        let Some(c) = stats::cusum(&x, target, sigma, k / sigma, TREND_LIMIT) else {
            return out;
        };
        let sums = if higher_is_better { &c.lower } else { &c.upper };
        // Alarms: the sum crosses h. With a pinned reference the sum goes on, and a new alarm
        // needs it to return to 0 first, so a lasting shift alarms once; with the first window,
        // the reference starts again after the first alarm.
        let mut alarms: Vec<(usize, usize)> = Vec::new();
        let (mut armed, mut left_zero) = (true, 0);
        for (i, v) in sums.iter().enumerate() {
            let before = if i == 0 { 0.0 } else { sums[i - 1] };
            if before == 0.0 {
                left_zero = i;
            }
            if *v == 0.0 {
                armed = true;
            }
            if armed && *v > TREND_LIMIT {
                alarms.push((left_zero, i));
                armed = false;
                if window > 0 {
                    break;
                }
            }
        }
        let end = match (window, alarms.first()) {
            (0, _) | (_, None) => series.len(),
            (_, Some((_, a))) => a + 1,
        };
        for (r, s) in series.iter().zip(sums).take(end) {
            out.points.push(TrendPoint {
                run_id: r.run_id.clone(),
                statistic: round(*s),
            });
        }
        for &(ch, a) in &alarms {
            let mean = stats::mean(&x[ch..=a]);
            out.shifts.push(TrendShift {
                change_run: series[ch].run_id.clone(),
                change_at: series[ch].created_at,
                alarm_run: series[a].run_id.clone(),
                alarm_at: series[a].created_at,
                runs: (a - ch + 1) as u32,
                target: round(target),
                sigma: round(sigma),
                mean: round(mean),
                delta: round(mean - target),
                statistic: round(sums[a]),
                limit: TREND_LIMIT,
                from_version: series[ch].version,
                to_version: series[a].version,
            });
        }
        let Some(&(_, a)) = alarms.first().filter(|_| window > 0) else {
            return out;
        };
        let after = runs
            .iter()
            .position(|r| r.run_id == series[a].run_id)
            .map_or(runs.len(), |p| p + 1);
        base = runs[after.min(runs.len())..]
            .iter()
            .take(window)
            .copied()
            .collect();
        if base.len() < window {
            out.baseline_runs = base.iter().map(|r| r.run_id.clone()).collect();
            out.target = None;
            out.sigma = None;
            out.allowance = None;
            out.limit = None;
            out.note = Some(format!(
                "after the alarm at run {}, the trend waits for {window} runs to form a new \
                 baseline ({} so far)",
                series[a].run_id,
                base.len()
            ));
            return out;
        }
        from = after + window;
    }
}

/// The minimum effect of a score with metadata `meta` at baseline mean `mean`.
fn effect_of<'a>(meta: &'a ScoreMeta, cfg: &'a DriftConfig) -> impl Fn(f64) -> f64 + 'a {
    move |mean| drift::min_effect(meta, cfg, mean)
}

/// The trends of every score of a suite, against its pinned runs or its first `window` runs.
pub fn suite_trends(
    suite: &Suite,
    baseline: &Baseline,
    cfg: &DriftConfig,
) -> BTreeMap<String, ScoreTrend> {
    let reference = match baseline.mode {
        BaselineMode::Pinned if !baseline.runs.is_empty() => {
            Reference::Pinned(baseline.runs.clone())
        }
        _ => Reference::FirstWindow(baseline.window),
    };
    let none = ScoreMeta::default();
    let mut out = BTreeMap::new();
    for score in &suite.scores {
        let runs: Vec<TrendRun> = suite
            .runs
            .iter()
            .filter(|r| r.status == RunStatus::Finished)
            .filter_map(|r| {
                Some(TrendRun {
                    run_id: r.run_id.clone(),
                    created_at: r.created_at,
                    value: *r.scores.get(score)?,
                    version: None,
                })
            })
            .collect();
        let meta = suite.score_meta.get(score).unwrap_or(&none);
        let (higher, _) = drift::direction(score, meta);
        out.insert(
            score.clone(),
            score_trend(score, &runs, &reference, higher, effect_of(meta, cfg)),
        );
    }
    out
}

/// The trends of every score of a prompt suite, against its first `window` runs. Direction and
/// minimum effect come from the evaluators of its newest run.
pub fn prompt_suite_trends(
    snap: &Snapshot,
    suite: &PromptSuite,
    cfg: &DriftConfig,
    window: usize,
) -> BTreeMap<String, ScoreTrend> {
    let newest = suite
        .runs
        .iter()
        .rev()
        .find_map(|r| snap.runs.iter().find(|e| e.run.id == r.run_id));
    let metas = newest.map(|e| drift::score_meta(e)).unwrap_or_default();
    let none = ScoreMeta::default();
    let mut out = BTreeMap::new();
    for score in &suite.scores {
        let runs: Vec<TrendRun> = suite
            .runs
            .iter()
            .filter(|r| r.status == RunStatus::Finished)
            .filter_map(|r| {
                Some(TrendRun {
                    run_id: r.run_id.clone(),
                    created_at: r.created_at,
                    value: *r.scores.get(score)?,
                    version: Some(r.version),
                })
            })
            .collect();
        let meta = metas.get(score).unwrap_or(&none);
        let (higher, _) = drift::direction(score, meta);
        out.insert(
            score.clone(),
            score_trend(
                score,
                &runs,
                &Reference::FirstWindow(window),
                higher,
                effect_of(meta, cfg),
            ),
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runs(values: &[f64]) -> Vec<TrendRun> {
        values
            .iter()
            .enumerate()
            .map(|(i, v)| TrendRun {
                run_id: format!("r{i:02}"),
                created_at: i as i64,
                value: *v,
                version: None,
            })
            .collect()
    }

    #[test]
    fn a_slow_decline_alarms_where_single_runs_do_not() {
        // Seven stable runs, then a drop of 0.005 a run: each step a quarter of the minimum
        // effect (0.02).
        let mut v = vec![0.85, 0.851, 0.849, 0.85, 0.852, 0.848, 0.85];
        for i in 1..=8 {
            v.push(0.85 - 0.005 * i as f64);
        }
        let t = score_trend("acc", &runs(&v), &Reference::FirstWindow(7), true, |_| 0.02);
        let s = &t.shifts[0];
        // σ is the floor, a quarter of 0.02; k = 0.01 = 2σ. The run means fall 1σ a run, so the
        // sum starts at the third watched run (−3σ + 2σ) and passes 5σ at the fifth.
        assert_eq!((s.sigma, s.target), (0.005, 0.85), "{t:?}");
        assert_eq!(s.change_run, "r09");
        assert_eq!(s.alarm_run, "r11");
        assert_eq!(s.runs, 3);
        assert!(s.statistic > 5.0 && s.delta < -0.015, "{s:?}");
        assert_eq!(t.points.len(), 5, "watched runs up to the alarm");
        assert!(t.note.is_some(), "waits for a new baseline after the alarm");
    }

    #[test]
    fn improvements_and_noise_do_not_alarm() {
        let mut v = vec![0.85, 0.851, 0.849, 0.85, 0.852, 0.848, 0.85];
        v.extend((1..=20).map(|i| 0.85 + 0.003 * i as f64));
        let t = score_trend("acc", &runs(&v), &Reference::FirstWindow(7), true, |_| 0.02);
        assert!(t.shifts.is_empty());
        assert_eq!(t.points.len(), 20);
        assert!(t.points.iter().all(|p| p.statistic == 0.0));
        // Lower is better: the same rise is worse.
        let t = score_trend(
            "latency",
            &runs(&v),
            &Reference::FirstWindow(7),
            false,
            |_| 0.02,
        );
        // A rise that keeps going alarms again from each new baseline.
        assert!(!t.shifts.is_empty());
        assert!(t.shifts.iter().all(|s| s.delta > 0.0));
    }

    #[test]
    fn pinned_runs_are_the_reference_and_the_sum_restarts() {
        let mut v = vec![0.80, 0.81, 0.79, 0.80];
        v.extend(std::iter::repeat_n(0.775, 8));
        let t = score_trend(
            "acc",
            &runs(&v),
            &Reference::Pinned(vec!["r00".into(), "r01".into(), "r02".into()]),
            true,
            |_| 0.02,
        );
        assert_eq!(t.reference, "pinned");
        assert_eq!(t.baseline_runs, ["r00", "r01", "r02"]);
        // σ = 0.01 and k = 0.01: each run of 0.775 adds 2.5 − 1 = 1.5, so the sum passes 5 at
        // the fourth such run. It stays above 0 while the shift lasts: one alarm.
        assert_eq!(t.shifts.len(), 1, "{t:?}");
        assert_eq!(
            (
                t.shifts[0].change_run.as_str(),
                t.shifts[0].alarm_run.as_str()
            ),
            ("r04", "r07")
        );
        assert_eq!(t.points.len(), 9, "every watched run");
        assert_eq!(t.target, Some(0.8), "the pinned reference stays");
        // Back at the reference, then down again: a second alarm.
        v.extend(std::iter::repeat_n(0.83, 6));
        v.extend(std::iter::repeat_n(0.775, 4));
        let t = score_trend(
            "acc",
            &runs(&v),
            &Reference::Pinned(vec!["r00".into(), "r01".into(), "r02".into()]),
            true,
            |_| 0.02,
        );
        assert_eq!(t.shifts.len(), 2, "{t:?}");
        assert_eq!(t.shifts[1].change_run, "r18");
    }

    #[test]
    fn too_few_runs_leave_the_score_unwatched() {
        let t = score_trend(
            "acc",
            &runs(&[0.8, 0.8]),
            &Reference::FirstWindow(7),
            true,
            |_| 0.02,
        );
        assert!(t.points.is_empty() && t.shifts.is_empty());
        assert!(t.note.unwrap().contains("needs 7"));
    }
}
