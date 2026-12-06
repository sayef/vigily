//! Golden trends for synthetic score series with known slow drifts.
//!
//! `tests/fixtures/trends/series.json` holds per-run means of one score: stable noise, slow
//! declines and steps each below the minimum effect, an improvement, a latency creep where lower
//! is better, a deterministic evaluation with one dip, and a pinned baseline. Each case says
//! whether I expect an alarm and near which run the drift starts. The full trend of each case is
//! stored in `goldens/{id}.json`, so a change to the CUSUM's allowance, limit, floor or reference
//! shows up as a changed golden. `VIGILY_UPDATE_GOLDENS=1 cargo test -p vigily-core --test trend`
//! rewrites them.

use serde_json::Value;
use vigily_core::trend::{score_trend, Reference, TrendRun};

fn dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/trends")
}

#[test]
fn synthetic_series_match_their_goldens() {
    let cases: Value =
        serde_json::from_str(&std::fs::read_to_string(dir().join("series.json")).unwrap()).unwrap();
    let update = std::env::var_os("VIGILY_UPDATE_GOLDENS").is_some();
    let mut wrong = Vec::new();
    for c in cases["cases"].as_array().unwrap() {
        let id = c["id"].as_str().unwrap();
        let runs: Vec<TrendRun> = c["values"]
            .as_array()
            .unwrap()
            .iter()
            .enumerate()
            .map(|(i, v)| TrendRun {
                run_id: format!("run-{i:03}"),
                created_at: 1_796_000_000_000_000 + i as i64 * 86_400_000_000,
                value: v.as_f64().unwrap(),
                version: None,
            })
            .collect();
        let reference = match c["pinned"].as_u64() {
            Some(n) => Reference::Pinned(
                runs.iter()
                    .take(n as usize)
                    .map(|r| r.run_id.clone())
                    .collect(),
            ),
            None => Reference::FirstWindow(c["window"].as_u64().unwrap() as usize),
        };
        let min_effect = c["min_effect"].as_f64().unwrap();
        let t = score_trend(
            "score",
            &runs,
            &reference,
            c["higher_is_better"].as_bool().unwrap(),
            |_| min_effect,
        );
        let alarm = c["expected"]["alarm"].as_bool().unwrap();
        match (alarm, t.shifts.first()) {
            (false, Some(s)) => wrong.push(format!("{id}: unexpected alarm at {}", s.alarm_run)),
            (true, None) => wrong.push(format!("{id}: no alarm")),
            (true, Some(s)) => {
                let near = c["expected"]["change_near"].as_u64().unwrap() as i64;
                let change: i64 = s.change_run[4..].parse().unwrap();
                let at: i64 = s.alarm_run[4..].parse().unwrap();
                if (change - near).abs() > 3 || at < near {
                    wrong.push(format!(
                        "{id}: change at run {change}, alarm at run {at}; expected the change near {near}"
                    ));
                }
            }
            (false, None) => {}
        }
        let path = dir().join(format!("goldens/{id}.json"));
        let got = serde_json::to_string_pretty(&t).unwrap() + "\n";
        if update {
            std::fs::write(&path, &got).unwrap();
        } else {
            let want = std::fs::read_to_string(&path).unwrap_or_else(|e| {
                panic!(
                    "{}: {e} (VIGILY_UPDATE_GOLDENS=1 writes it)",
                    path.display()
                )
            });
            if want != got {
                wrong.push(format!("{id}: the trend differs from goldens/{id}.json"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
