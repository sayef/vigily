//! Behavioural prompt drift: did a prompt change make its evaluations worse?
//!
//! The evidence is a **prompt suite**: the eval runs that share an experiment, a dataset and a
//! prompt name. To compare version A with version B, the newest finished run of B is the current
//! run and the newest `window` finished runs of A are its pinned baseline. Items match by id and
//! content; each item's score in B's run is paired with its mean over A's runs.
//!
//! Per score, with the tests of behaviour drift ([`crate::drift`]):
//!
//! - pass/fail scores: McNemar's mid-p (or its z against each item's baseline pass rate); other
//!   scores: Wilcoxon signed-rank with Pratt's zero handling; fewer than 10 matched items:
//!   Mann–Whitney U. The p-value is one-sided, in the direction the score moved;
//! - effect size: the matched-pairs rank-biserial correlation r (for pass/fail scores, the signed
//!   share of items that changed);
//! - power: the minimum detectable effect at α = 0.05 and 80 % power,
//!   δ = (z₀.₀₂₅ + z₀.₂)·sd(d)/√n;
//! - multiplicity: Benjamini–Hochberg at q (0.10) across the comparison's scores.
//!
//! A score `regressed` when it got worse, its adjusted p is below q, |Δ| reaches its minimum
//! effect and |r| ≥ 0.2; `improved` is the mirror image. It is `insufficient` with fewer than 6
//! informative pairs (then no p-value can fall below 0.03) or when the minimum detectable effect
//! exceeds the minimum effect, and `no_change` otherwise. With `segment_by` (the run's), each
//! score is also compared within each segment of at least 20 matched items, corrected across
//! every segment and score; a segment that regressed makes the suite regress, and names itself.

use std::collections::BTreeSet;

use vigily_api::prompt_drift::{BehaviourCheck, BehaviourVerdict, ScoreChange, SegmentChange};

use crate::catalog::Snapshot;
use crate::drift::{self, Draft, DriftConfig, ItemScores, ScoreMeta};
use crate::error::Result;
use crate::evals;
use crate::model::RunStatus;
use crate::records::RecordStore;
use crate::stats;

/// The level at which the minimum detectable effect is reported.
pub const MDE_ALPHA: f64 = 0.05;
/// The smallest |rank-biserial r| that counts as a change.
pub const MIN_R: f64 = 0.2;

/// What one draft says, with its one-sided p and the adjusted p.
pub(crate) struct Judged {
    pub(crate) verdict: BehaviourVerdict,
    pub(crate) p: Option<f64>,
    pub(crate) p_adjusted: Option<f64>,
    pub(crate) note: Option<String>,
}

/// Judges drafts together: one-sided p-values, Benjamini–Hochberg across them, then the rule in
/// the module documentation.
pub(crate) fn judge(drafts: &[&Draft], q: f64, min_effect: f64) -> Vec<Judged> {
    let p: Vec<f64> = drafts
        .iter()
        .map(|d| d.d.test.as_ref().map_or(f64::NAN, |t| (t.p / 2.0).min(1.0)))
        .collect();
    let adjusted = stats::adjust_bh(&p);
    drafts
        .iter()
        .zip(p.iter().zip(adjusted))
        .map(|(draft, (p, adj))| {
            let d = &draft.d;
            let (p, adj) = (p.is_finite().then_some(*p), adj.is_finite().then_some(adj));
            let min = d.min_effect.unwrap_or(min_effect);
            let changed = adj.is_some_and(|a| a < q)
                && d.delta.abs() >= min
                && d.delta != 0.0
                && d.effect_size.is_some_and(|r| r.abs() >= MIN_R);
            let n = d.n_current.min(d.n_baseline);
            let (verdict, note) = if changed && d.worse {
                (BehaviourVerdict::Regressed, None)
            } else if changed {
                (BehaviourVerdict::Improved, None)
            } else if draft.informative < drift::MIN_INFORMATIVE {
                (
                    BehaviourVerdict::Insufficient,
                    Some(format!(
                        "only {} of {n} items changed; a test needs at least {}",
                        draft.informative,
                        drift::MIN_INFORMATIVE
                    )),
                )
            } else if let Some(m) = d.mde.filter(|m| *m > min) {
                (
                    BehaviourVerdict::Insufficient,
                    Some(format!(
                        "could not detect a change smaller than {m:.3} with {n} items"
                    )),
                )
            } else if d.mde.is_none() {
                (
                    BehaviourVerdict::Insufficient,
                    Some(format!("too few items to test ({n})")),
                )
            } else {
                (BehaviourVerdict::NoChange, None)
            };
            Judged {
                verdict,
                p,
                p_adjusted: adj,
                note,
            }
        })
        .collect()
}

/// The prompt suites' verdicts for version `from` → `to` of prompt `name`: one check per suite
/// with finished runs of both versions, newest suite first. Empty when no suite evaluated both.
pub async fn behaviour(
    rs: &dyn RecordStore,
    snap: &Snapshot,
    name: &str,
    from: u32,
    to: u32,
    cfg: &DriftConfig,
    window: usize,
) -> Result<Vec<BehaviourCheck>> {
    let links = crate::prompts::links(snap, &[], name, None);
    let mut out = Vec::new();
    for suite in &links.suites {
        let finished = |v: u32| -> Vec<&vigily_api::prompts::PromptSuiteRun> {
            suite
                .runs
                .iter()
                .filter(|r| r.version == v && r.status == RunStatus::Finished)
                .collect()
        };
        let (a, b) = (finished(from), finished(to));
        let Some(current) = b.last() else { continue };
        if a.is_empty() {
            continue;
        }
        let base_runs: Vec<&str> = a[a.len().saturating_sub(window.max(1))..]
            .iter()
            .map(|r| r.run_id.as_str())
            .collect();
        let mut ids: Vec<&str> = base_runs.clone();
        ids.push(&current.run_id);
        let mut results = evals::results_of_runs(rs, &ids).await?;
        let entry = snap.runs.iter().find(|e| e.run.id == current.run_id);
        let metas = entry.map(|e| drift::score_meta(e)).unwrap_or_default();
        let segment_by: Vec<String> = entry.map(|e| drift::run_segment_by(e)).unwrap_or_default();
        let cur_results = results.remove(&current.run_id).unwrap_or_default();
        let segments = drift::item_segments(rs, &cur_results, &segment_by).await?;
        let base_results: Vec<(&str, Vec<evals::EvalResult>)> = base_runs
            .iter()
            .map(|r| (*r, results.remove(*r).unwrap_or_default()))
            .collect();
        // The minimum detectable effect at α = 0.05; the decision uses q.
        let mcfg = DriftConfig {
            alpha: MDE_ALPHA,
            ..*cfg
        };
        let none = ScoreMeta::default();
        let mut drafts = Vec::new();
        let mut seg_drafts = Vec::new();
        for score in &suite.scores {
            let current_scores = drift::item_scores(&cur_results, score);
            let base_scores: Vec<(&str, ItemScores)> = base_results
                .iter()
                .map(|(r, res)| (*r, drift::item_scores(res, score)))
                .collect();
            let base: Vec<(&str, &ItemScores)> = base_scores.iter().map(|(r, m)| (*r, m)).collect();
            let meta = metas.get(score).unwrap_or(&none);
            if let Some(d) =
                drift::compare(score, &current.run_id, &current_scores, &base, &mcfg, meta)
            {
                drafts.push(d);
            }
            seg_drafts.extend(drift::segment_drafts(
                score,
                &current.run_id,
                &current_scores,
                &base,
                &mcfg,
                meta,
                &segments,
                &segment_by,
            ));
        }
        if drafts.is_empty() {
            continue;
        }
        let judged = judge(&drafts.iter().collect::<Vec<_>>(), cfg.q, cfg.min_effect);
        let scores: Vec<ScoreChange> = drafts
            .iter()
            .zip(judged)
            .map(|(d, j)| {
                let d = &d.d;
                ScoreChange {
                    score: d.score.clone(),
                    verdict: j.verdict,
                    from: d.baseline_mean,
                    to: d.current_mean,
                    delta: d.delta,
                    n: d.n_current,
                    higher_is_better: d.higher_is_better,
                    test: d.test.as_ref().map(|t| t.name.clone()),
                    p: j.p,
                    p_adjusted: j.p_adjusted,
                    rank_biserial: d.effect_size,
                    mde: d.mde,
                    min_effect: d.min_effect.unwrap_or(cfg.min_effect),
                    regressions: d.regressions.len() as u32,
                    fixed: d.fixed.len() as u32,
                    note: j.note,
                }
            })
            .collect();
        let seg_refs: Vec<&Draft> = seg_drafts.iter().map(|(_, _, d)| d).collect();
        let seg_judged = judge(&seg_refs, cfg.q, cfg.min_effect);
        let segments: Vec<SegmentChange> = seg_drafts
            .iter()
            .zip(seg_judged)
            .filter(|(_, j)| {
                matches!(
                    j.verdict,
                    BehaviourVerdict::Regressed | BehaviourVerdict::Improved
                )
            })
            .map(|((key, value, d), j)| SegmentChange {
                key: key.clone(),
                value: value.clone(),
                score: d.d.score.clone(),
                verdict: j.verdict,
                n: d.d.n_current,
                from: d.d.baseline_mean,
                to: d.d.current_mean,
                delta: d.d.delta,
                p: j.p,
                p_adjusted: j.p_adjusted,
                rank_biserial: d.d.effect_size,
            })
            .collect();
        let verdict = if scores
            .iter()
            .any(|s| s.verdict == BehaviourVerdict::Regressed)
            || segments
                .iter()
                .any(|s| s.verdict == BehaviourVerdict::Regressed)
        {
            BehaviourVerdict::Regressed
        } else {
            crate::prompt_drift::combine(
                scores
                    .iter()
                    .map(|s| s.verdict)
                    .chain(segments.iter().map(|s| s.verdict)),
            )
            .unwrap_or(BehaviourVerdict::Insufficient)
        };
        out.push(BehaviourCheck {
            verdict,
            suite: suite.key.clone(),
            experiment: suite.experiment.clone(),
            dataset: suite.dataset.clone(),
            from_runs: base_runs.iter().map(|r| r.to_string()).collect(),
            to_run: current.run_id.clone(),
            scores,
            segments,
            source: Default::default(),
            windows: None,
        });
    }
    Ok(out)
}

/// The pairs of versions with evaluations in a common prompt suite that the engine compares:
/// each evaluated version against the evaluated version before it in the same suite, and the
/// newest evaluated version against `label_version` (where a watched label points) when that
/// was evaluated too. Ascending, each pair once.
pub fn evaluated_pairs(snap: &Snapshot, name: &str, label_versions: &[u32]) -> Vec<(u32, u32)> {
    let links = crate::prompts::links(snap, &[], name, None);
    let mut out = BTreeSet::new();
    for s in &links.suites {
        let versions: BTreeSet<u32> = s
            .runs
            .iter()
            .filter(|r| r.status == RunStatus::Finished)
            .map(|r| r.version)
            .collect();
        let v: Vec<u32> = versions.iter().copied().collect();
        for w in v.windows(2) {
            out.insert((w[0], w[1]));
        }
        if let Some(newest) = v.last() {
            for l in label_versions {
                if versions.contains(l) && l != newest {
                    out.insert((*l, *newest));
                }
            }
        }
    }
    out.into_iter().collect()
}

/// A signature of a prompt's finished eval runs, to tell when its behaviour needs checking again.
pub fn signature(snap: &Snapshot, name: &str) -> String {
    let links = crate::prompts::links(snap, &[], name, None);
    let mut ids: Vec<&str> = links
        .suites
        .iter()
        .flat_map(|s| s.runs.iter())
        .filter(|r| r.status == RunStatus::Finished)
        .map(|r| r.run_id.as_str())
        .collect();
    ids.sort_unstable();
    ids.join(",")
}
