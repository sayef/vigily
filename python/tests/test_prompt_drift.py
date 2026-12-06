"""Behavioural prompt drift against a real engine: the prompt demo's verdicts (a change that
causes a regression in one segment, one that causes none, a fix) and the cumulative pair that adds
up four minor edits."""

import importlib.util
import os
import pathlib

import pytest
from vigily import prompts

DEMO = pathlib.Path(__file__).parents[2] / "examples" / "prompt_demo.py"


@pytest.fixture
def demo():
    spec = importlib.util.spec_from_file_location("prompt_demo", DEMO)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_the_demo_shows_a_regression_a_harmless_change_and_a_cumulative_drift(configured, demo):
    out = demo.run(None)
    v = out["verdicts"]

    harmless = v["no change (v1 -> v2)"]
    assert (harmless["level"], harmless["behaviour"]) == ("moderate", "no_change"), harmless["summary"]

    regression = v["regression (v2 -> v3)"]
    assert regression["behaviour"] == "regressed", regression["summary"]
    behaviour = next(c for c in regression["checks"] if c["check"] == "behaviour")
    assert [(s["key"], s["value"], s["verdict"]) for s in behaviour["segments"]] == [
        ("language", "de", "regressed")
    ]
    score = behaviour["scores"][0]
    assert score["test"] == "mcnemar mid-p" and score["regressions"] > 0
    assert score["p_adjusted"] < 0.10 and abs(score["rank_biserial"]) >= 0.2
    assert "language=de" in regression["summary"] or "language=de" in " ".join(regression["explanation"])

    assert v["fix (v3 -> v4)"]["behaviour"] == "improved"

    assert v["one edit (v4 -> v5)"]["level"] == "minor"
    cumulative = v["four edits (v1 -> v5)"]
    assert cumulative["level"] == "moderate" and cumulative["pair"] == "request"
    dedupes = {a["dedupe"] for a in out["alerts"]}
    assert "prompt/demo/ticket-summary/1->5/static" in dedupes, dedupes
    assert not any(d.startswith("prompt/demo/ticket-summary/") and "->5" not in d for d in dedupes), dedupes


def test_from_env_names_the_version_a_linked_schedule_runs_for(configured, monkeypatch):
    prompts.push("env/prompt", "Hello {{name}}")
    prompts.push("env/prompt", "Hi {{name}}")
    monkeypatch.setenv("VIGILY_PROMPT", "env/prompt@1")
    assert prompts.from_env("env/prompt").version == 1
    monkeypatch.delenv("VIGILY_PROMPT")
    assert prompts.from_env("env/prompt").version == 2
    assert prompts.from_env() is None
    assert os.environ.get("VIGILY_PROMPT") is None
