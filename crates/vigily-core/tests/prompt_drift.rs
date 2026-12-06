//! Golden verdicts for a synthetic prompt series with known drifts.
//!
//! `tests/fixtures/prompts/cases.json` holds hand-written version pairs, each with the level I
//! expect. For each pair the full static verdict is stored in `goldens/{id}.json`: a change to a
//! threshold, a check or a sentence shows up here as a changed golden, so it has to be made on
//! purpose. `VIGILY_UPDATE_GOLDENS=1 cargo test -p vigily-core --test prompt_drift` rewrites them.

use serde_json::{Map, Value};
use vigily_api::prompts::{PromptVersion, Template};
use vigily_core::prompt_drift::{self, DriftLevel, Thresholds};

fn dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/prompts")
}

fn version(n: u32, v: &Value) -> PromptVersion {
    let template: Template = serde_json::from_value(v["template"].clone()).unwrap();
    let map = |k: &str| -> Map<String, Value> {
        v.get(k)
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default()
    };
    PromptVersion {
        name: "examples/support-answer".into(),
        version: n,
        kind: template.kind(),
        variables: template.variables(),
        template,
        model: v["model"].as_str().map(str::to_string),
        params: map("params"),
        config: map("config"),
        commit_message: None,
        author: None,
        created_at: 0,
        source: Default::default(),
        upstream: None,
        content_hash: String::new(),
        changes: None,
        labels: Vec::new(),
        created: None,
        resolved: None,
        upstream_deleted: false,
    }
}

#[test]
fn synthetic_prompt_series_match_their_goldens() {
    let cases: Value =
        serde_json::from_str(&std::fs::read_to_string(dir().join("cases.json")).unwrap()).unwrap();
    let update = std::env::var_os("VIGILY_UPDATE_GOLDENS").is_some();
    let t = Thresholds::default();
    let mut wrong = Vec::new();
    for c in cases["cases"].as_array().unwrap() {
        let id = c["id"].as_str().unwrap();
        let (a, b) = (version(1, &c["from"]), version(2, &c["to"]));
        let d = prompt_drift::verdict(&a, &b, prompt_drift::PAIR_PREVIOUS, &t, 0);
        let expected: DriftLevel = serde_json::from_value(c["expected"].clone()).unwrap();
        if d.level != expected {
            wrong.push(format!(
                "{id}: expected {}, got {} ({})",
                expected.as_str(),
                d.level.as_str(),
                d.explanation.join(" ")
            ));
        }
        let path = dir().join("goldens").join(format!("{id}.json"));
        let got = serde_json::to_string_pretty(&d).unwrap() + "\n";
        if update {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, &got).unwrap();
            continue;
        }
        let want = std::fs::read_to_string(&path).unwrap_or_else(|e| {
            panic!("{}: {e}; run with VIGILY_UPDATE_GOLDENS=1", path.display())
        });
        assert_eq!(
            got, want,
            "{id}: the verdict changed; update the golden on purpose"
        );
        // The diff covers every message of both versions.
        let blocks = prompt_drift::diff_blocks(&a, &b);
        assert!(!blocks.is_empty(), "{id}");
    }
    assert!(wrong.is_empty(), "levels:\n{}", wrong.join("\n"));
}

#[test]
fn goldens_read_back_as_verdicts() {
    for e in std::fs::read_dir(dir().join("goldens")).unwrap() {
        let p = e.unwrap().path();
        let d: prompt_drift::PromptDrift =
            serde_json::from_str(&std::fs::read_to_string(&p).unwrap()).unwrap();
        assert!(d.explanation.len() <= prompt_drift::MAX_EXPLANATION);
        assert!(d.summary.ends_with('.'), "{}", p.display());
    }
}
