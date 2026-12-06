"""The prompt registry from Python, against a real engine: push, get by version and label, the
version cache, compile, labels, and links from eval runs, other runs and spans."""

import json

import pytest
import vigily
from conftest import ROOT
from vigily import Dataset, Repo, Run, evaluate, prompts, tracing
from vigily import evaluators as ev
from vigily._sender import connection

FIXTURES = ROOT / "crates" / "vigily-api" / "tests" / "fixtures"

CHAT = [
    {"role": "system", "content": "You answer questions about {{product}}."},
    {"placeholder": "history"},
    {"role": "user", "content": "{{ question }}"},
]


def test_variables_and_compile_follow_the_engines_cases():
    """The same cases the engine's parser is tested with (prompt_variables.json)."""
    cases = json.loads((FIXTURES / "prompt_variables.json").read_text())["cases"]
    for c in cases:
        assert prompts.variables(c["template"]) == c["variables"], c["template"]
        v = prompts.PromptVersion("p", 1, "text", c["template"], variables=c["variables"])
        assert v.compile(**c["values"]) == c["compiled"], c["template"]


def test_a_chat_version_from_the_wire_compiles_with_its_placeholder():
    v = prompts.PromptVersion.from_json(json.loads((FIXTURES / "prompt_version.json").read_text()))
    assert (v.ref, v.kind, v.variables, v.placeholders) == (
        "support/answer@8",
        "chat",
        ["product", "question"],
        ["history"],
    )
    history = [{"role": "user", "content": "Hi"}, {"role": "assistant", "content": "Hello."}]
    out = v.compile(product="the example app", question="How do I sign in?", history=history)
    assert out == [
        {
            "role": "system",
            "content": "You answer questions about the example app. Keep answers under 80 words.",
        },
        *history,
        {"role": "user", "content": "How do I sign in?"},
    ]
    assert v.format(product="x", question="y", history=[])[1] == {"role": "user", "content": "y"}
    with pytest.raises(ValueError, match="needs values for: history, question"):
        v.compile(product="x")
    with pytest.raises(ValueError, match="list of messages"):
        v.compile(product="x", question="y", history="not a list")


def test_prompts_are_pushed_read_labelled_and_cached(configured, monkeypatch):
    v1 = prompts.push(
        "support/answer", CHAT, model="example-model", params={"temperature": 0.2}, tags=["support"]
    )
    assert (v1.version, v1.created, v1.kind) == (1, True, "chat")
    assert v1.variables == ["product", "question"]
    again = prompts.push("support/answer", CHAT, model="example-model", params={"temperature": 0.2})
    assert (again.version, again.created) == (1, False)

    longer = [CHAT[0] | {"content": CHAT[0]["content"] + "\nCite the manual."}, *CHAT[1:]]
    v2 = prompts.push(
        "support/answer", longer, model="example-model", commit_message="Cite", labels=["staging"]
    )
    assert (v2.version, v2.created, v2.labels, v2.commit_message) == (2, True, ["staging"], "Cite")

    # No production label yet: the newest version.
    assert prompts.get("support/answer").version == 2
    assert prompts.label("support/answer", 1, "production") == {"production": 1, "staging": 2}
    assert prompts.get("support/answer").version == 1
    assert prompts.get("support/answer", label="staging").version == 2
    assert prompts.get("support/answer", label="latest").version == 2

    # A version is fetched once; label lookups ask each time unless cache_ttl allows otherwise.
    conn = connection()
    calls = []
    real = type(conn).call

    def counting(self, method, path, *a, **kw):
        calls.append((method, path, kw.get("query")))
        return real(self, method, path, *a, **kw)

    monkeypatch.setattr(type(conn), "call", counting)
    assert prompts.get("support/answer", version=1) is prompts.get("support/answer", version=1)
    assert prompts.get("support/answer", version=2).commit_message == "Cite"
    assert calls == [], "both versions were fetched before"
    prompts.get("support/answer", label="staging", cache_ttl=60)
    n = len(calls)
    prompts.label("support/answer", 1, "staging")
    assert prompts.get("support/answer", label="staging", cache_ttl=60).version == 1, "a label move clears it"
    prompts.get("support/answer", label="staging", cache_ttl=60)
    prompts.get("support/answer", label="staging")
    assert len([c for c in calls[n:] if c[0] == "GET"]) == 2, calls[n:]
    monkeypatch.undo()

    text = prompts.push("summarise", "Summarise {{ticket}} in {{n}} points.")
    assert text.compile(ticket="ticket A", n=3) == "Summarise ticket A in 3 points."

    with pytest.raises(ValueError):
        prompts.push("support/answer", "now a text prompt")
    with pytest.raises(ValueError):
        prompts.push("bad//name", "x")
    with pytest.raises(ValueError):
        prompts.label("support/answer", 1, "latest")
    with pytest.raises(FileNotFoundError):
        prompts.get("missing")
    with pytest.raises(FileNotFoundError):
        prompts.get("support/answer", version=9)
    with pytest.raises(ValueError):
        prompts.get("support/answer", version=1, label="staging")


def test_eval_runs_other_runs_and_spans_link_to_prompt_versions(configured):
    prompts.push("intents/classify", "Classify: {{text}}")
    v2 = prompts.push("intents/classify", "Classify the request: {{text}}", labels=["production"])
    ds = Dataset.create("intents-p", [{"id": "a", "input": "refund", "expected": "billing"}])

    def target(x):
        with vigily.trace("classify", kind="llm", prompt=v2):
            return "billing"

    # The target reference names the version, yet both runs share one prompt suite.
    r1 = evaluate(
        ds,
        target,
        [ev.exact_match()],
        target_ref="classifier@1",
        prompt="intents/classify@1",
        experiment="nightly",
    )
    r2 = evaluate(
        ds,
        target,
        [ev.exact_match()],
        target_ref="classifier@2",
        prompt="intents/classify",
        experiment="nightly",
    )
    assert (r1.prompt, r2.prompt) == ("intents/classify@1", "intents/classify@2")
    with pytest.raises(FileNotFoundError):
        evaluate(ds, target, [ev.exact_match()], prompt="intents/classify@staging")

    run = Run(experiment="tuning")
    assert run.link_prompt("intents/classify@production").version == 2
    assert "__prompt__" not in run.params, "reserved parameters stay out of params"
    run.finish()

    with vigily.trace("by-hand", kind="llm") as span:
        span.set_prompt("intents/classify@1")
    with pytest.raises(ValueError):
        vigily.trace("x", prompt="intents/classify@production")
    assert tracing.flush(30)
    vigily.flush(30)

    repo = Repo()
    params = repo.params(r2.run_id)
    assert params["__prompt__"] == {"name": "intents/classify", "version": 2, "content_hash": v2.content_hash}

    conn = connection()
    conn.call("POST", "/api/v1/flush")
    links = conn.call("GET", "/api/v1/prompts/intents%2Fclassify/links")
    by_version = {v["version"]: v for v in links["versions"]}
    assert by_version[2]["eval_runs"] == 1 and by_version[2]["runs"] == 1, links
    assert by_version[1]["eval_runs"] == 1, links
    # One trace per eval item used version 2; the span made by hand used version 1.
    assert by_version[2]["traces"] == 2 and by_version[1]["traces"] == 1, links
    (suite,) = links["suites"]
    assert (suite["dataset"], suite["experiment"], suite["versions"]) == ("intents-p", "nightly", [1, 2])
    assert [r["scores"]["exact_match"] for r in suite["runs"]] == [1.0, 1.0]

    traces = conn.call("GET", "/api/v1/traces")
    used = sorted((p["name"], p["version"]) for t in traces["rows"] for p in t.get("prompts", []))
    assert used == [("intents/classify", 1), ("intents/classify", 2), ("intents/classify", 2)]


def test_diff_reports_how_much_a_version_changed(configured):
    name = "drift/answer"
    prompts.push(name, CHAT, model="example-model", labels=["production"])
    changed = [dict(CHAT[0], content="You answer questions about {{product}}. Respond in JSON."), *CHAT[1:]]
    prompts.push(name, changed, model="example-model-large")
    d = prompts.diff(name)
    assert (d["from"], d["to"], d["pair"]) == (1, 2, "label:production")
    assert d["level"] == "major"
    checks = {c["check"]: c for c in d["checks"]}
    assert checks["parameters"]["findings"][0]["what"] == "model"
    assert any(f["what"] == "format_phrase_added" for f in checks["structural"]["findings"])
    assert d["summary"].endswith("not evaluated yet.")
    assert d["blocks"][0]["message"] == "system"
    same = prompts.diff(name, 2, 2)
    assert same["level"] == "unchanged"


def test_scores_of_production_traces_count_toward_their_prompt_version(configured, monkeypatch):
    # Spans go to the engine configured for this test, not one an earlier test traced to.
    monkeypatch.setattr(tracing, "_target", None)
    name = "scored/answer"
    version = prompts.push(name, "Answer {{question}}.", labels=["production"])
    with vigily.trace("answer", kind="llm", model="example-model", prompt=version) as span:
        span.set_output("Synthetic answer.")
        span.set_usage(input_tokens=10, output_tokens=4)
    assert tracing.score(span, "helpfulness", 0.75) == {"accepted": 1, "linked": 1}
    assert tracing.score(span.trace_id, "thumbs", True, span=span)["linked"] == 1
    # The same name on the same span replaces the earlier score.
    tracing.score(span, "helpfulness", 0.5)
    with pytest.raises(ValueError):
        tracing.score(span, "helpfulness", float("nan"))

    conn = connection()
    t = conn.call("GET", f"/api/v1/traces/{span.trace_id}")
    scores = {s["name"]: s for s in t["scores"]}
    assert scores["helpfulness"]["value"] == 0.5
    assert (scores["thumbs"]["data_type"], scores["thumbs"]["value"]) == ("boolean", 1.0)
    assert scores["thumbs"]["span_id"] == span.span_id
    assert scores["helpfulness"]["prompt"] == {"name": name, "version": 1}
    assert t["spans"][0]["descriptors"]["output_tokens"] == 4

    outputs = conn.call("GET", "/api/v1/prompts/scored%2Fanswer/outputs")
    (v1,) = outputs["versions"]
    assert v1["version"] == 1 and v1["outputs"] == 1
    assert v1["scores"]["helpfulness"] == {"mean": 0.5, "n": 1}
