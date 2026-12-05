"""Prompt drift on synthetic prompts: one change that causes a regression and one that causes none.

    uv run --no-sync python examples/prompt_demo.py    # writes ./.vigily through its engine
    vigily prompts diff demo/support-answer 2 3        # the regression, with its segment
    vigily stop                                        # the engine the script started

Everything is synthetic. ``demo/support-answer`` answers 400 questions, half tagged
``language=en`` and half ``language=de``; a stand-in target's accuracy depends on the prompt
version:

- v1 is the baseline;
- v2 rewords one sentence: a few items flip both ways, and the verdict is ``no_change``;
- v3 asks for JSON and drops 7 points on German items only: ``regressed``, naming
  ``language=de``;
- v4 goes back to v2's wording: ``improved`` against v3.

``demo/ticket-summary`` gets four one-word edits after its evaluated v1. Each is ``minor`` and sends
nothing; the cumulative pair (v5 against the last evaluated version, v1) adds them up to
``moderate`` and sends one alert. Behaviour alerts arrive with the engine's next drift check (within
30 seconds); the verdicts below are computed on demand.
"""

from __future__ import annotations

import argparse
import os
from typing import Any

import vigily
from vigily import Dataset, evaluate, prompts
from vigily import evaluators as ev
from vigily._sender import connection

ITEMS = 400
ANSWER = "demo/support-answer"
SUMMARY = "demo/ticket-summary"
EVALUATORS = [ev.exact_match().configure(higher_is_better=True, min_effect=0.03)]

SYSTEM = (
    "You are a support assistant for {{product}}. Answer the customer's question in a friendly, "
    "concise tone. If you do not know the answer, say so and suggest contacting the support team."
)
ANSWER_VERSIONS = [
    SYSTEM,
    SYSTEM.replace("friendly, concise tone", "warm and concise tone"),
    SYSTEM.replace("friendly, concise tone", "warm and concise tone")
    + " Respond in JSON with the key answer.",
    SYSTEM.replace("friendly, concise tone", "warm and concise tone"),
]
TICKET = (
    "Summarise the ticket below for the on-call engineer in at most three short sentences. Name the "
    "affected component, the customer impact and the main request. Leave out greetings, signatures "
    "and quoted replies. If the ticket mentions an outage, say so first. Use plain words and keep "
    "product names as written. Write in the customer's language.\n\nTicket:\n{{ticket}}"
)
EDITS = [("short", "brief"), ("plain", "simple"), ("main", "primary"), ("first", "early")]


def items() -> list[dict[str, Any]]:
    return [
        {
            "id": f"q{i:03d}",
            "input": f"question {i}",
            "expected": f"answer {i % 7}",
            "metadata": {"language": "en" if i % 2 == 0 else "de"},
        }
        for i in range(ITEMS)
    ]


def _base(i: int) -> bool:
    return (i * 7919) % 100 >= 15


def _noise(i: int) -> bool:
    return (i * 31) % 97 < 2


def _dropped(i: int) -> bool:
    return i % 2 == 1 and _base(i) and (i * 13) % 100 < 9


def passes(version: int, i: int) -> bool:
    """Whether the stand-in target answers item ``i`` correctly with prompt version ``version``."""
    if version == 1:
        return _base(i)
    if version == 3:
        return _base(i) != _noise(i) and not _dropped(i)
    return _base(i) != _noise(i)


def target(version: int):
    def answer(question: str) -> str:
        i = int(question.split()[-1])
        return f"answer {i % 7}" if passes(version, i) else "I am not sure."

    return answer


def run(repo: str) -> dict[str, Any]:
    """Pushes and evaluates the demo prompts in ``repo``; returns the verdicts and prompt alerts."""
    ds = Dataset.create("prompt-demo-questions", items(), note="Synthetic questions", repo=repo)
    for n, text in enumerate(ANSWER_VERSIONS, 1):
        p = prompts.push(
            ANSWER,
            [{"role": "system", "content": text}, {"role": "user", "content": "{{question}}"}],
            model="example-model",
            commit_message=f"Demo version {n}",
            repo=repo,
        )
        evaluate(
            ds,
            target(n),
            EVALUATORS,
            target_ref={"model": "example-model"},
            experiment="prompt-demo",
            prompt=p,
            segment_by=["language"],
            concurrency=1,
            repo=repo,
        )
    text = TICKET
    first = prompts.push(SUMMARY, text, model="example-model", repo=repo)
    evaluate(ds, target(1), EVALUATORS, experiment="prompt-demo", prompt=first, concurrency=1, repo=repo)
    for old, new in EDITS:
        text = text.replace(old, new, 1)
        prompts.push(SUMMARY, text, model="example-model", commit_message=f"{old} -> {new}", repo=repo)
    vigily.flush(60)  # the eval runs reach the engine before their verdicts are asked for
    verdicts = {
        "no change (v1 -> v2)": prompts.diff(ANSWER, 1, 2, repo=repo),
        "regression (v2 -> v3)": prompts.diff(ANSWER, 2, 3, repo=repo),
        "fix (v3 -> v4)": prompts.diff(ANSWER, 3, 4, repo=repo),
        "one edit (v4 -> v5)": prompts.diff(SUMMARY, 4, 5, repo=repo),
        "four edits (v1 -> v5)": prompts.diff(SUMMARY, 1, 5, repo=repo),
    }
    alerts = [a for a in connection(repo).call("GET", "/api/v1/alerts") if a["kind"] == "prompt_drift"]
    return {"verdicts": verdicts, "alerts": alerts}


def main() -> None:
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--repo", default=os.environ.get("VIGILY_REPO", ".vigily"))
    args = p.parse_args()
    out = run(args.repo)
    for what, d in out["verdicts"].items():
        print(f"{what}: {d['level']}, behaviour {d.get('behaviour', 'not evaluated')}")
        for line in d["explanation"][:3]:
            print(f"    {line}")
    print()
    for a in out["alerts"]:
        print(f"alert ({a['severity']}): {a['title']}")


if __name__ == "__main__":
    main()
