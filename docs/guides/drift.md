# Drift methods

vigily answers two questions about each new eval run in a suite: did the target get worse on the
same items (**behaviour drift**), and do the inputs look different from before (**data drift**)?
Every number on the Drift page comes from one function in
[`stats.rs`](https://github.com/sayef/vigily/blob/main/crates/vigily-core/src/stats.rs), tested
against reference values.

## Suites and baselines

A **suite** is the eval runs that share an experiment, a target reference and a dataset name. Each run
is compared with a **baseline**:

- **Rolling (default):** the last 7 runs before it that did not drift themselves. Excluding drifted
  runs matters: otherwise a lasting regression becomes the baseline within a week and stops being
  reported. With the exclusion, it is reported until someone fixes the target or pins a new baseline.
- **Pinned:** runs you choose on the Drift page, for example the evaluation you shipped with.

## Behaviour drift

For each score (for example `exact_match`), vigily pairs items: an item in the run matches an item in
the baseline when both its id and its content hash match, so an edited item is never compared with its
old self. Each matched item's score is paired with the same item's mean over the baseline runs.

| Step | Method |
|---|---|
| Test, pass/fail scores | McNemar's test on the items that went from pass to fail against those that went the other way: the exact mid-p when the baseline runs agree on every item, else McNemar's z against each item's baseline pass rate |
| Test, other scores | Wilcoxon signed-rank on the per-item differences, two-sided, unchanged items kept by Pratt's method, with tie and continuity corrections |
| Effect | Mean per-item difference with a 95 % bootstrap interval that resamples items, and an effect size `r` from −1 (every changed item fell) to 1 (every changed item rose) |
| Power | The minimum detectable effect (MDE): the smallest change this comparison finds with 80 % power at `alpha`, from the spread of the differences and the number of items |
| Several scores | The p-values of a run's scores are corrected together: Benjamini–Hochberg at a false discovery rate `q` (0.10), or Holm's method among gate scores |
| Fallback | Fewer than 10 matched items (the dataset changed): Mann–Whitney U of the run's scores against the baseline's per-item means |
| Verdict | Drift when the run is worse, the drop is at least the score's minimum effect, `p < alpha` (0.01) and the corrected p is below `q` (below `alpha` for gates) |
| Evidence | The items that passed in the last baseline run and fail now, with their outputs |

Pairing is why vigily needs fewer items than a two-sample test to see a real drop: item difficulty
cancels out. Pooling repeated baseline runs as independent samples would overstate the baseline's
precision, so vigily does not.

A pass/fail score is one whose values are all 0 or 1. A signed-rank test does not suit it against a
baseline of several runs: an item that failed once in seven baseline runs and passes now differs by
+1/7, an item that fails now differs by about −1, and ranks count the many small gains rather than
the few whole losses. McNemar's statistic, Σd / √Σd², weighs each change by its size; with whole
flips it is McNemar's familiar (c − b) / √(b + c).

### Insufficient evidence

A run that did not drift is not always evidence that nothing changed. Each verdict is one of three:

- **drift**: as above;
- **insufficient**: no drift, but the comparison could not have found a drop of the minimum effect. Its
  MDE is larger than the minimum effect, fewer than 6 items were compared, or the change is large
  enough but fewer than 6 items changed. The verdict says so: "could not detect a change smaller than
  0.034 with 243 items". More items, or a larger minimum effect, turn it into a real answer;
- **stable**: no drift, and a drop of the minimum effect would have been found.

A drifted run is never insufficient. `insufficient` raises no alert.

### What evaluators declare

Without help, vigily guesses a score's direction from its name: names containing latency, error,
loss, cost, toxicity, hallucination or time count as lower-is-better. "uptime" contains "time", so
the guess can be wrong. An evaluator can declare what vigily needs instead:

```python
from vigily import evaluators as ev

ev.custom("latency_ms", measure, higher_is_better=False, min_effect_rel=0.05)  # 5 % of the baseline
ev.custom("judge", grade, higher_is_better=True, min_effect=0.25, pass_threshold=3)  # a 1–5 scale
ev.exact_match().configure(gate=True)
```

| Setting | Meaning | Default |
|---|---|---|
| `higher_is_better` | The direction of the score | guessed from the name; built-in evaluators declare `True` |
| `pass_threshold` | The value from which an item passes, for scores without a pass flag | 0.5 |
| `min_effect` | The smallest change that counts, in the score's units | `[drift] min_effect`, 0.02 |
| `min_effect_rel` | The smallest change as a share of the baseline mean, for scores without a fixed scale (latency, cost) | none; with `min_effect` too, the larger counts |
| `gate` | The run must not get worse on this score: gates are corrected by Holm's method, which bounds the chance of any false alarm among them, and must stay below `alpha` | `False` |

The settings are recorded with each eval run; a suite uses those of its newest run. The Drift page
shows where each score's direction came from.

### Segments

A regression in one part of the data can vanish in the average: German answers drop 8 points while
English ones hold, and the score falls by 4. With `segment_by`, each score is also compared within
each value of an item metadata key:

```python
evaluate(ds, target, evaluators, segment_by=["language"])   # or [drift] segment_by in vigily.toml
```

Each segment with at least 20 matched items is compared like the whole run, on its own items. The
p-values of every segment and score of the run are corrected together by Benjamini–Hochberg at `q`,
and a segment drifts by the same rule as a score. A drifted segment makes its score drift: the
verdict lists every compared segment under `segments` (`{key, value, score, n, current_mean,
baseline_mean, delta, test, p_adjusted, effect_size, worse, drifted}`), and the alert names the
segment ("For language=de, exact_match is 0.770 against 0.850 on 200 items"). Values come from the
items' metadata in the dataset version that was scored; numbers and booleans count as their text.

## Data drift

`evaluate(features=...)` samples up to 5 000 values per feature and run. Each feature is compared with
the baseline runs' pooled samples:

| Feature | Measure | Stable | Moderate | Drift | Reference test |
|---|---|---|---|---|---|
| Numeric | PSI on up to 10 quantile bins of the baseline | < 0.1 | 0.1–0.2 | ≥ 0.2 | Kolmogorov–Smirnov (asymptotic) |
| Categorical | Jensen–Shannon divergence, base 2 | < 0.05 | 0.05–0.1 | ≥ 0.1 | Chi-squared |

The size of the shift decides the level, with guards for small and very large samples:

- **At least 100 values on each side.** With fewer, the feature is `insufficient` and stays stable:
  PSI's expected value grows as samples shrink, so 0.1 at 50 values means little.
- **Bins follow the sample size:** about 20 values per bin of the smaller sample, at most 10 bins.
- **Rare categories** (under 1 % on both sides) are grouped as `(other)`, so a long tail of one-off
  values does not move the divergence.
- **Significance across features:** the reference test's p-value, corrected across the run's features
  by Benjamini–Hochberg, must be below `q` (0.10); otherwise the shift is within chance and the
  feature stays stable.
- **Above 1 000 values a side,** a numeric feature must also move by at least 0.1 baseline standard
  deviations (the Wasserstein distance divided by the baseline's standard deviation, Evidently's
  default for large samples). PSI can jump when a small move crosses a bin edge of a feature with few
  distinct values.

Non-finite values are left out; a feature that lost every finite value counts as drift. A data-drift
alert is critical when at least 30 % of the features compared drift, and at least two of them: the
input population changed, not one noisy feature.

## Slow drift

A rolling baseline follows a score that falls a little with every run: each drop stays under the
minimum effect, the baseline moves with it, and no run counts as drift. So each score's per-run
means also feed a one-sided CUSUM (Page's cumulative sum) toward worse:

- **reference**: the suite's pinned runs; without them its first `window` finished runs (7), and
  again the `window` runs after each alarm, so a drift that keeps going is found again from its new
  level;
- **target and spread**: the reference runs' mean μ₀ and standard deviation σ, with σ at least a
  quarter of the score's minimum effect, so a deterministic evaluation whose runs barely vary does
  not alarm on one small dip;
- **allowance**: k = half the minimum effect (the evaluator's, else `[drift] min_effect`): a lasting
  move of more than half the minimum effect accumulates, noise around the target does not;
- **limit**: h = 5σ. The sum is S = max(0, S + (μ₀ − x)/σ − k/σ) for a score where higher is
  better (the mirror image otherwise), and it alarms when S passes 5;
- **change point**: the first run after S last left 0. A pinned reference alarms again only after
  S came back to 0, so a lasting shift against the runs a person chose is one alarm.

I take the allowance from the minimum effect rather than from one run's minimum detectable effect:
the MDE measures the noise of items within a run, while the CUSUM works on run means, whose spread
σ already standardises it. With a slow linear decline the estimated change point is where the
decline passed the allowance, a few runs after it began.

An alarm at a suite's newest run sends a `behaviour_drift` alert with `trend: true` and
`change_point: {run_id, created_at}`, once per change (dedupe `trend/{suite}/{score}/{change run}`),
critical when the shift is at least twice the minimum effect. The trend waits for the run's own
test, so for its results to arrive; when that test found drift on the score, its alert says it
already and the trend sends none. Prompt suites get the same check
across versions, against their first `window` runs, and their alerts add the prompt and the versions
at the change point and at the alarm (`prompt_versions`); a prompt suite whose runs are exactly an
evaluation suite's is left to the suite. `GET /api/v1/suites/{key}` answers `trends` by score: the
reference, target, σ, allowance and limit, the sum after each watched run (`points`) and every alarm
(`shifts`, the change point and the alarm run to mark on a chart); `GET
/api/v1/prompts/{name}/trends` answers the same for each prompt suite.

## Alerts that persist

A routing rule can wait for drift to persist before it sends: with `consecutive = 2`, a drift alert
goes to the rule's channels only once two runs in a row drifted on the same score or feature. Each
drift alert carries that count. See [routing rules](notifications.md#routing-rules).

## Reading a verdict

The Drift page shows each suite's score per run against the baseline band, a table of every score of
the selected run (Δ, minimum effect, p, corrected p, r, MDE and the verdict), the verdict in a
sentence ("exact_match fell by 0.07 on 412 matched items, p = 0.0003"), the regressed items, and the
feature table. A verdict is evidence for a person to review, not an
automatic decision about a model.

Tune `alpha`, `min_effect` and `q` in [`vigily.toml`](configuration.md), and per score in the
evaluator. Lowering `min_effect` finds smaller drops, raises more alerts on noise, and marks more runs
insufficient, because smaller drops need more items to detect.
