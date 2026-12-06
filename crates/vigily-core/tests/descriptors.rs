//! Golden output descriptors for synthetic LLM outputs in the shapes the common SDKs produce.
//!
//! `tests/fixtures/descriptors/cases.json` holds each output with the descriptors I expect of it
//! (`expect`, checked exactly); `goldens.json` holds every case's full descriptors, so a change to
//! the phrase list, the token count or a reader shows up as a changed golden and has to be made on
//! purpose. `VIGILY_UPDATE_GOLDENS=1 cargo test -p vigily-core --test descriptors` rewrites it.

use serde_json::{Map, Value};
use vigily_core::descriptors::{self, Expect};

fn dir() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/descriptors")
}

#[test]
fn synthetic_outputs_match_their_goldens() {
    let cases: Value =
        serde_json::from_str(&std::fs::read_to_string(dir().join("cases.json")).unwrap()).unwrap();
    let mut got = Map::new();
    let mut wrong = Vec::new();
    for c in cases["cases"].as_array().unwrap() {
        let id = c["id"].as_str().unwrap();
        let rf = match c.get("response_format") {
            Some(Value::String(s)) if s == "schema" => Some(cases["schema"].clone()),
            other => other.cloned(),
        };
        let expect = Expect::from_response_format(rf.as_ref());
        let d = descriptors::compute(
            c.get("output"),
            c.get("output_tokens").and_then(Value::as_u64),
            &expect,
        );
        for (k, want) in c["expect"].as_object().unwrap() {
            if d.get(k) != Some(want) {
                wrong.push(format!("{id}: {k} should be {want}, is {:?}", d.get(k)));
            }
        }
        // Only the names the API documents, and every value a number or an identifier.
        for (k, v) in &d {
            assert!(descriptors::DESCRIPTORS.contains(&k.as_str()), "{id}: {k}");
            assert!(v.is_number() || v.is_string(), "{id}: {k} = {v}");
        }
        got.insert(id.to_string(), Value::Object(d));
    }
    assert!(wrong.is_empty(), "descriptors:\n{}", wrong.join("\n"));
    let path = dir().join("goldens.json");
    let text = serde_json::to_string_pretty(&Value::Object(got)).unwrap() + "\n";
    if std::env::var_os("VIGILY_UPDATE_GOLDENS").is_some() {
        std::fs::write(&path, &text).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path)
        .unwrap_or_else(|e| panic!("{}: {e}; run with VIGILY_UPDATE_GOLDENS=1", path.display()));
    assert_eq!(
        text, want,
        "the descriptors changed; update the goldens on purpose"
    );
}
