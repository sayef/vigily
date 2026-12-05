import json

import pytest
from vigily import Dataset, Repo, Run, datasets, evaluate
from vigily import evaluators as ev


@pytest.fixture
def repo(tmp_path):
    return str(tmp_path / "repo")


ITEMS = [
    {"id": "q1", "input": "where is my parcel", "expected": "shipping", "metadata": {"lang": "en"}},
    {"id": "q2", "input": "refund please", "expected": "billing", "metadata": {"lang": "en"}},
    {"id": "q3", "input": "wo ist mein paket", "expected": "shipping", "metadata": {"lang": "de"}},
]


def test_dataset_versions(repo, tmp_path):
    v1 = Dataset.create("intents", ITEMS, description="Support intents", note="first", repo=repo)
    assert (v1.version, len(v1)) == (1, 3)
    assert [i.id for i in v1] == ["q1", "q2", "q3"]
    assert Dataset.create("intents", ITEMS, repo=repo).version == 1, "same items, same version"
    v2 = v1.add(
        [{"id": "q2", "input": "refund please", "expected": "refunds"}, ("cancel my plan", "billing")]
    )
    assert v2.version == 2
    assert v2.changes == {"added": 1, "updated": 1, "removed": 0}
    assert Dataset("intents", version=1, repo=repo).items[1].expected == "billing"
    assert Dataset("intents", repo=repo).version == 2
    assert [v["version"] for v in v2.versions()] == [1, 2]
    assert datasets(repo)[0]["description"] == "Support intents"

    jl = tmp_path / "d.jsonl"
    jl.write_text(
        "\n".join(json.dumps({"text": i["input"], "label": i["expected"], "src": "x"}) for i in ITEMS)
    )
    d = Dataset.from_jsonl("from-jsonl", jl, input="text", expected="label", id=None, repo=repo)
    assert len(d) == 3 and d.items[0].metadata == {"src": "x"}
    cs = tmp_path / "d.csv"
    cs.write_text("id,input,expected,lang\nq1,hello,greet,en\nq2,hallo,greet,de\n")
    d = Dataset.from_csv("from-csv", cs, repo=repo)
    assert [i.metadata["lang"] for i in d] == ["en", "de"]
    with pytest.raises(ValueError):
        Dataset.create("bad name", ITEMS, repo=repo)
    with pytest.raises(FileNotFoundError):
        Dataset("missing", repo=repo)


def test_builtin_evaluators():
    def run(e, output, expected=None):
        return e(input=None, output=output, expected=expected, item=None)

    assert run(ev.exact_match(), " shipping ", "shipping").passed
    assert not run(ev.exact_match(case_sensitive=True), "Shipping", "shipping").passed
    assert run(ev.contains(), "it is shipping related", "shipping").passed
    assert run(ev.regex(r"^\d{4}-\d{2}$"), "2026-11").passed
    assert run(ev.numeric(tolerance=0.01), "3.141", 3.14).passed
    assert not run(ev.numeric(tolerance=0.01), "abc", 3.14).passed
    schema = {
        "type": "object",
        "required": ["intent"],
        "properties": {"intent": {"enum": ["shipping", "billing"]}},
    }
    assert run(ev.json_schema(schema), '{"intent": "billing"}').passed
    bad = run(ev.json_schema(schema), '{"intent": "other"}')
    assert not bad.passed and "not one of" in bad.reason
    assert not run(ev.json_schema(schema), "not json").passed
    judge = ev.custom("judge", lambda output: (0.8, True, "close enough"))
    assert run(judge, "x").value == 0.8
    assert judge.version.startswith("sha256:")


def test_evaluators_declare_drift_settings():
    assert ev.exact_match().describe()["higher_is_better"] is True
    latency = ev.custom(
        "latency_ms", lambda output: 1.0, version="1", higher_is_better=False, min_effect_rel=0.05
    )
    assert latency.describe() == {
        "name": "latency_ms",
        "version": "1",
        "kind": "custom",
        "higher_is_better": False,
        "min_effect_rel": 0.05,
    }
    gate = ev.exact_match().configure(gate=True, min_effect=0.01)
    assert (gate.describe()["gate"], gate.describe()["min_effect"]) == (True, 0.01)
    assert "gate" not in ev.exact_match().describe(), "configure returns a copy"
    assert "higher_is_better" not in gate.configure(higher_is_better=None).describe()
    with pytest.raises(TypeError):
        ev.exact_match().configure(gate="yes")
    with pytest.raises(ValueError):
        ev.custom("x", lambda output: 1.0, min_effect=-1)
    with pytest.raises(TypeError):
        ev.exact_match().configure(direction="up")


def test_drift_reads_the_evaluators_settings(repo):
    """A score named "uptime" contains "time"; its evaluator says higher is better, so a drop drifts."""
    items = [{"id": f"q{i}", "input": i, "expected": i} for i in range(40)]
    ds = Dataset.create("uptime-checks", items, repo=repo)
    drop = {"now": 0.0}
    evaluators = [
        ev.custom(
            "uptime",
            lambda input: 99.0 + (input % 5) * 0.1 - drop["now"],
            version="1",
            higher_is_better=True,
            min_effect_rel=0.01,
        ),
        ev.exact_match().configure(gate=True),
    ]
    for day in range(3):
        drop["now"] = 3.0 if day == 2 else 0.0
        evaluate(
            ds,
            lambda x: x,
            evaluators,
            target_ref={"model": "probe"},
            experiment="uptime-nightly",
            created_at=1_780_000_000 + day * 86_400,
            repo=repo,
        )
    r = Repo(repo)
    r._sync()
    [suite] = [s for s in r._conn.call("GET", "/api/v1/suites") if s["experiment"] == "uptime-nightly"]
    detail = r._conn.call("GET", f"/api/v1/suites/{suite['key']}")
    assert detail["score_meta"]["uptime"] == {"higher_is_better": True, "min_effect_rel": 0.01}
    assert detail["score_meta"]["exact_match"] == {"higher_is_better": True, "gate": True}
    assert detail["config"]["q"] == pytest.approx(0.10)
    up = next(d for d in detail["drift"] if d["score"] == "uptime")
    assert (up["direction_from"], up["higher_is_better"], up["drifted"]) == ("evaluator", True, True)
    assert up["test"]["name"] == "wilcoxon signed-rank"
    assert up["effect_size"] == pytest.approx(-1.0)
    assert up["min_effect"] == pytest.approx(0.01 * up["baseline_mean"])
    exact = next(d for d in detail["drift"] if d["score"] == "exact_match")
    assert exact["gate"] and not exact["drifted"]
    verdicts = {v["score"]: v for v in suite["behaviour"]}
    assert verdicts["uptime"]["drifted"] and "p_adjusted" in verdicts["uptime"]


def test_evaluate_records_items_scores_and_features(repo, monkeypatch):
    monkeypatch.setenv("VIGILY_SCHEDULE", "nightly-intents")
    monkeypatch.setenv("VIGILY_SCHEDULE_RUN", "00000000000000000001-1")
    ds = Dataset.create("intents", ITEMS, repo=repo)

    def classify(text):
        if "refund" in text:
            raise RuntimeError("model timeout")
        return "shipping" if "parcel" in text or "paket" in text else "other"

    result = evaluate(
        ds,
        classify,
        [ev.exact_match(), ev.custom("short", lambda output: len(output or "") < 10)],
        target_ref={"model": "intent-clf-v1"},
        experiment="intents-nightly",
        features=lambda item: {"length": len(item.input), "lang": item.metadata["lang"]},
        repo=repo,
    )
    assert (result.items, result.errors) == (3, 1)
    assert result.scores["exact_match"] == pytest.approx(2 / 3)
    assert result.failures == ["q2"]

    r = Repo(repo)
    [info] = [x for x in r.runs() if x["id"] == result.run_id]
    assert info["status"] == "finished"
    assert (info["kind"], info["target"]) == ("eval", {"model": "intent-clf-v1"})
    params = r.params(result.run_id)
    assert set(params["__run__"]) == {"schedule"}
    assert params["__run__"]["schedule"]["name"] == "nightly-intents"
    assert params["__eval__"]["dataset"] == {"name": "intents", "version": 1, "digest": ds.digest, "items": 3}
    assert [e["name"] for e in params["__eval__"]["evaluators"]] == ["exact_match", "short"]
    assert r.metric(result.run_id, "eval/exact_match")["values"] == [pytest.approx(2 / 3)]

    rows = r.results(result.run_id)
    by_id = {x["item_id"]: x for x in rows}
    assert by_id["q2"]["error"].startswith("RuntimeError: model timeout")
    assert by_id["q1"]["scores"][0]["evaluator_version"] == "vigily/exact_match@1"
    assert by_id["q1"]["item_hash"] == ds.items[0].hash

    run = Run(repo=repo, capture_system=False)
    run.log_features([{"x": 1.0}, {"x": 2.0}])
    run.finish()


def test_results_are_stored_before_the_run_is_finished(repo):
    """Another process that sees the eval run finished also sees all its results."""
    import subprocess
    import sys
    import textwrap

    child = textwrap.dedent(
        f"""
        import time
        from vigily import Dataset, evaluate, evaluators as ev
        items = [{{"input": f"q{{i}}", "expected": f"a{{i}}"}} for i in range(50)]
        ds = Dataset.create("toy", items, repo={repo!r})
        r = evaluate(ds, lambda x: "a" + x[1:], [ev.exact_match()], repo={repo!r}, experiment="e")
        print(r.run_id, flush=True)
        time.sleep(30)
        """
    )
    p = subprocess.Popen([sys.executable, "-c", child], stdout=subprocess.PIPE, text=True)
    try:
        run_id = p.stdout.readline().strip()
        r = Repo(repo)
        [info] = [x for x in r.runs() if x["id"] == run_id]
        assert info["status"] == "finished"
        assert len(r.results(run_id)) == 50
    finally:
        p.kill()


def test_demo_evaluations_form_one_scored_drift_suite(repo):
    """The demo's evaluations must be ones drift can compare: a suite is the eval runs sharing an
    experiment, a target and a dataset name, and drift reads their ``eval/<score>`` metrics. Runs
    that only track plain metrics leave every suite empty on the Drift page."""
    import importlib.util
    import pathlib
    import time

    path = pathlib.Path(__file__).parents[2] / "examples" / "demo.py"
    spec = importlib.util.spec_from_file_location("vigily_demo", path)
    demo = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(demo)
    demo.evals(repo, time.time())

    r = Repo(repo)
    runs = sorted((x for x in r.runs() if x["kind"] == "eval"), key=lambda x: x["created_at"])
    assert [x["name"] for x in runs] == [f"eval-bert-lr2e-05-seed{s}" for s in (1, 2, 3)]

    def dataset(run_id):
        return ((r.params(run_id).get("__eval__") or {}).get("dataset") or {}).get("name")

    suites = {(x["experiment"], json.dumps(x["target"], sort_keys=True), dataset(x["id"])) for x in runs}
    assert len(suites) == 1, f"the demo evaluations split into {len(suites)} suites"
    for x in runs:
        assert x["status"] == "finished"
        scores = r.metric(x["id"], "eval/exact_match")["values"]
        assert len(scores) == 1, f"{x['name']} recorded no eval/exact_match score"
        assert 0.8 < scores[0] <= 1.0
