# Prompts

A prompt change is a model change that skips most of the checks a model change gets. One added
sentence can break the JSON a downstream parser expects, or drop accuracy for one language while
the average barely moves. vigily keeps prompts in a registry next to the runs and evaluations that
used them, so every change can be answered with two questions: how much did the prompt change, and
did the evaluations get worse?

This guide follows one prompt, `support/answer`, from its first push to a verdict. The numbers come
from [`examples/prompt_demo.py`](https://github.com/sayef/vigily/blob/main/examples/prompt_demo.py),
which you can run yourself ([below](#try-it-on-synthetic-prompts)).

## Push a version

A prompt is a name with immutable versions numbered from 1. Slashes in the name form folders
(`support/answer` is in `support`). A `text` prompt's template is a string; a `chat` prompt's is a
list of messages and placeholders, where the caller inserts a list of messages such as a
conversation's history. Variables are written `{{name}}`.

### From Python

```python
import vigily

SYSTEM = (
    "You are a support assistant for {{product}}. Answer the customer's question in a friendly, "
    "concise tone. If you do not know the answer, say so and suggest contacting the support team."
)

p = vigily.prompts.push(
    "support/answer",
    [
        {"role": "system", "content": SYSTEM},
        {"placeholder": "history"},
        {"role": "user", "content": "{{question}}"},
    ],
    model="example-model",
    params={"temperature": 0.2},
    commit_message="First version",
    labels=["production"],
)
print(p.ref, p.created)  # support/answer@1 True
```

A version keeps its template, model, parameters (temperature, `max_tokens`, `response_format`,
tools and so on), the rest of the provider configuration, the commit message, who pushed it, and a
content hash. Pushing content equal to the newest version makes no new version and answers that
version with `created` false, so a deployment script can push on every start without filling the
history. Going back to an older text is a new version: the history stays in the order things
happened.

### From the command line

`vigily prompts push` reads a version from a TOML or JSON file, which suits prompts kept in a
repository and pushed from CI:

```toml
# answer.toml
model = "example-model"
commit_message = "Warmer tone"
tags = ["support"]

[params]
temperature = 0.2

[[template]]
role = "system"
content = """You are a support assistant for {{product}}. Answer the customer's question in a \
warm and concise tone. If you do not know the answer, say so and suggest contacting the support \
team."""

[[template]]
placeholder = "history"

[[template]]
role = "user"
content = "{{question}}"
```

```bash
vigily prompts push support/answer --file answer.toml --label staging
vigily prompts history support/answer
```

```text
support/answer (chat, vigily): 2 versions, labels production=1 staging=2

VERSION  LABELS          LINES  AUTHOR  CREATED               MESSAGE
v2       staging,latest  +1 -1  local   2026-12-06 09:14 UTC  Warmer tone
v1       production      -      local   2026-12-06 09:12 UTC  First version

Label moves, newest first:
WHEN                  BY     CHANGE
2026-12-06 09:14 UTC  local  staging: set on v2
2026-12-06 09:12 UTC  local  production: set on v1
```

Pushing and moving labels need a token with the `ingest` scope; reading needs `read`.

### Labels

A label, such as `production` or `staging`, points at one version and moves between them; `latest`
always means the newest version. Applications fetch a prompt by label, so moving `production` is
how a new version goes live:

```bash
vigily prompts label support/answer 2 production
```

```python
vigily.prompts.label("support/answer", 2, "production")
```

Every move is recorded with who made it and where the label pointed before. In the web app, the
prompt's page lists its versions with their label moves.

### Fetch and compile

```python
p = vigily.prompts.get("support/answer")  # production, else the newest version
p = vigily.prompts.get("support/answer", label="staging")  # or version=1, label="latest"
messages = p.compile(product="the example app", question="How do I reset my password?", history=[])
```

`compile` fills in every variable and returns a string for a text prompt or a list of messages for
a chat prompt, ready for a model client. Each placeholder takes a list of messages; a missing
value raises `ValueError` naming it. A version is fetched once per process, since it never changes.
A lookup by label asks the engine each time, unless `cache_ttl=60` accepts an answer up to 60
seconds old.

## Link runs, evaluations and traces

A verdict on a prompt change needs to know which runs used which version. Pass the version along:

```python
from vigily import Dataset, evaluate
from vigily import evaluators as ev

ds = Dataset.create("support-questions", items)
result = evaluate(
    ds,
    make_target(p),
    [ev.exact_match().configure(min_effect=0.03)],
    experiment="support-answer",
    prompt=p,  # or "support/answer@2", or "support/answer@staging"
    segment_by=["language"],
)
print(result.prompt)  # support/answer@2

with vigily.trace("answer", kind="llm", model="example-model", prompt=p) as span:
    span.set_output("Synthetic answer.")
```

- `evaluate(prompt=...)` and `run.link_prompt(...)` resolve a label or a bare name before the run
  starts and record the version with the run.
- A span takes a version (`"support/answer@2"` or a fetched version), not a label, so tracing never
  waits for the engine. Spans from other instrumentation link through the attributes
  `vigily.prompt.name` and `vigily.prompt.version`, and Langfuse's `langfuse.prompt.*` attributes
  work too ([LLM tracing](tracing.md#opentelemetry)).

The prompt's **Evaluations and traces** tab, and `GET /api/v1/prompts/{name}/links`, count what
links to each version.

## Prompt suites

Eval runs that share an experiment, a dataset and a prompt name form a **prompt suite**, whatever
their target reference says. A normal suite also keys on the target reference, so a target that
names the prompt version would start a new suite with every version, and no two versions would
ever be compared. A prompt suite keeps them together: evaluate each version on the same dataset in
the same experiment, and vigily compares them item by item.

### Linked schedules

Evaluating a new version by hand is easy to forget. A [schedule](scheduled-evals.md) can name the
prompt it evaluates:

```toml
[[schedule]]
name = "support-answer-evals"
command = ["python", "evals/support_answer.py"]
cron = "0 2 * * *"
timezone = "Europe/Berlin"
prompt = "support/answer"
```

It still runs on its cron, and also once for each new version of the prompt, or each move of a
watched label, with `VIGILY_PROMPT=support/answer@3` in its environment. The script evaluates the
version it was started for:

```python
p = vigily.prompts.from_env("support/answer")  # VIGILY_PROMPT, else production
evaluate(
    Dataset("support-questions"),
    make_target(p),
    evaluators,
    experiment="support-answer",
    prompt=p,
    segment_by=["language"],
)
```

Keep the experiment and the dataset of the earlier evaluations, so the runs join the same prompt
suite. While a linked run goes, the version's static alert (below) waits. If the evaluation gives a
behavioural verdict first, the static alert is dropped, since the verdict says more; a run that
ends without one lets it go out.

Each version starts the schedule once: moving a label to a version that already had its run starts
nothing. The first version has nothing to be compared with, so it starts nothing and is recorded as
`first_version`. Evaluate it yourself, so the next version has a baseline:

```bash
VIGILY_PROMPT=support/answer@1 python evals/support_answer.py
```

A schedule runs one version at a time. When a version arrives while the schedule is still running
(or waiting to retry), the version is `pending` and starts as soon as that run ends. Each schedule
keeps one pending version per prompt, and the newest change wins: a later version, or a watched
label moving elsewhere, takes the slot, and the version it replaces becomes `superseded`. A
superseded version is never evaluated by the schedule; its held static alert goes out within half a
minute and says which version took its place. Moving a watched label back to it queues it again.
Pending versions survive an engine restart. A version whose schedule is disabled or removed is
`not_started`.

`vigily prompts push` prints the state, and `vigily prompts history` shows it in a LINKED column:

```text
Linked schedules (first_version): No earlier version to compare, so no linked schedule started.
```

The API reports it per version in the `linked` field of `GET /api/v1/prompts/{name}/versions`.

## Prompt drift

When a version is created, or a watched label moves to one, the engine compares it with up to three
versions:

| Pair | Compared with | Why |
|---|---|---|
| `previous` | the version before it | what this one edit did |
| `label:production` | the version each watched label points at; for a label move, the version the label left | what goes live if the label moves, or what just went live |
| `cumulative` | the last version with a finished evaluation in a prompt suite; without one, the version `production` pointed at 30 days ago | small edits that add up |

Two pairs of the same versions are compared once. Only `production` is watched by default: staging
labels move often, and checking every move would mostly add noise.

### The checks

Each check gives a level: `unchanged`, `cosmetic`, `minor`, `moderate` or `major`. The verdict's
level is the highest of them. These levels say how much the prompt changed, never whether the new
version is better: the size of an edit predicts its effect poorly. Only evaluations, and production
evidence, say whether it got worse.

**Structural.** What the code around the prompt depends on. A changed kind, a variable removed or
renamed, a system message added or removed, or a changed `response_format` or tool list is
`major`: callers that pass the old variable or parse the old format break. A variable added,
messages added, removed or reordered, a placeholder added or removed, an output-format phrase such
as "respond in JSON" added or removed, or a different number of few-shot examples is `moderate`.

**Text.** Each message is compared with its counterpart, after normalising whitespace, Unicode and
variable names (a renamed variable is a structural finding only). The token distance is the share
of words, numbers and punctuation marks that changed: from 0.25 it is `major`, from 0.05
`moderate`, below that `minor`, and whitespace or letter case alone is `cosmetic`. The most changed
message sets the level.

**Parameters.** A changed model is `major`, a dated suffix included. Temperature moved by 0.3 or
more, or to or from 0, or `max_tokens` lowered or added, is `moderate`; any other parameter is
`minor`.

**Semantic** (off until you configure it). An embeddings model compares the meaning of each
paragraph with its best counterpart, so a reworded paragraph that says the same thing stays low
and a short edit that reverses an instruction does not. See [Semantic check](#semantic).

**Behaviour.** When a prompt suite evaluated both versions, the newer version's newest run is
compared item by item with the older version's newest runs (7 by default), using the tests of
[behaviour drift](drift.md#behaviour-drift): McNemar's mid-p for pass/fail scores, the Wilcoxon
signed-rank test otherwise, corrected by Benjamini–Hochberg across the scores. Each score is:

- `regressed` (or `improved`): the change is significant after correction, reaches the score's
  minimum effect, and the effect size |r| is at least 0.2;
- `insufficient`: fewer than 6 items changed, or a change of the minimum effect could have gone
  unseen with this many items;
- `no_change`: otherwise.

With `segment_by`, each score is also compared within each value of that item metadata key
([segments](drift.md#segments)), so a drop on German items is found even when the average barely
moves.

**Production evidence.** Traces that name a version and belong to no run, sent by your application
or [imported from Langfuse](langfuse.md#traces-and-scores), are that version's production traffic.
When a watched label moves, the engine compares the version's traces from the week before the move
with the new version's from the week after: their scores when no prompt suite evaluated both
versions, and, whatever the evaluations say, their **output descriptors**: the length of each
answer in tokens, whether it opens with a refusal, whether it is valid JSON (and satisfies the
schema) when the prompt asks for JSON, and the tools it called. A verdict from traffic is
observational: the two weeks may differ in users, days or campaigns, and the verdict says so.
[Production evidence](http-api.md#prompt-drift) has the tests and windows.

### Alerts

- **Static.** For each change, the pair with the highest level sends one `prompt_drift` alert when
  that level reaches the alert level (`moderate` by default): a warning for `moderate`, critical
  for `major`. A label moved back and forth between the same versions does not repeat it.
- **Behaviour.** A `regressed` score sends a `prompt_drift` alert, critical when the drop is at
  least twice the minimum effect. `improved`, `no_change` and `insufficient` send alerts only when
  you ask for them ("Also alert on" in Settings → Prompts).
- **Production.** A regression in production scores alerts like a behavioural one, and a shift in
  the output descriptors sends a warning.

Alerts name the prompt, the versions, the pair, the level and up to three explanation lines, and
link to the diff. They never include template text: prompts can be confidential, and a receiver
that needs the text fetches the diff with a token. [Routing rules](notifications.md#routing-rules)
match prompts by a glob, such as `prompt = "support/*"`, to send changes to the team that owns
them.

### Reading a verdict

`vigily prompts diff` prints a unified diff and the verdict. Here version 3 of the demo prompt added
"Respond in JSON with the key answer." to the system message:

```text
$ vigily prompts diff demo/support-answer 2 3
--- v2 system
+++ v3 system
-You are a support assistant for {{product}}. Answer the customer's question in a warm and concise tone. If you do not know the answer, say so and suggest contacting the support team.
+You are a support assistant for {{product}}. Answer the customer's question in a warm and concise tone. If you do not know the answer, say so and suggest contacting the support team. Respond in JSON with the key answer.

demo/support-answer v2 → v3 (previous version): moderate change; an output-format instruction was added: "respond in json"; exact_match fell from 0.838 to 0.797 on 400 matched items (p < 0.0001 adjusted).

CHECK       LEVEL      EVIDENCE
structural  moderate   format_phrase_added respond in json
text        moderate   token distance 0.174 (system), 2 lines changed
parameters  unchanged
behaviour   regressed  prompt-demo-questions: exact_match 0.838 → 0.797 (regressed)

- exact_match fell from 0.838 to 0.797 on 400 matched items (p < 0.0001 adjusted).
- exact_match fell from 0.850 to 0.770 for language=de on 200 matched items (p < 0.0001 adjusted).
- An output-format instruction was added: "respond in json".
- System message rewritten: 17 % of its words changed.
```

Read it from the top:

1. **The summary** gives the level and the strongest evidence. The static level is `moderate`:
   one sentence was added, but it is an output-format instruction.
2. **The table** shows each check. Here the behaviour check found a regression: exact match fell by
   4 points over all 400 items.
3. **The explanation** puts evidence first. The second line is the one to act on: German items
   fell by 8 points (0.850 to 0.770) while English ones held, so the JSON instruction hurt one
   segment. Without `segment_by=["language"]`, only the smaller overall drop would show.

The same verdict in Python is `vigily.prompts.diff("demo/support-answer", 2, 3)`, and the web app's
diff page sets the two versions side by side with the changed words marked.

Not every edit is a regression. Version 2 of the demo reworded "friendly, concise tone" to "warm
and concise tone": 5 % of the words changed, so the static level is `moderate` and an alert went
out, but its evaluation flipped a few items both ways and the behaviour verdict is `no_change`.
Version 4 removed the JSON sentence again and is `improved` against version 3. The static level
tells you what to look at; the behaviour verdict tells you whether it mattered.

### Gate CI on a prompt change

`vigily prompts diff` exits 0 for `unchanged`, `cosmetic` and `minor`, 3 for `moderate`, and 4 for
`major` or a behavioural regression. Without versions, it compares the newest version with the one
`production` points at, else with the version before. A pipeline that pushes to `staging` can fail on a major change only:

```bash
vigily prompts push support/answer --file answer.toml --label staging
vigily prompts diff support/answer || [ $? -lt 4 ]
```

### Calibrate the thresholds

The default text thresholds (moderate from 0.05, major from 0.25) are a starting point. In a
prompt of 500 words, a one-sentence edit stays below 0.05; in one of 20 words, a single changed word
passes it. `vigily prompts calibrate` lists how far each step of a prompt's history moved its text:

```text
$ vigily prompts calibrate demo/ticket-summary
STEP     TOKEN DISTANCE  TEXT LEVEL
v1 → v2  0.014           minor
v2 → v3  0.014           minor
v3 → v4  0.014           minor
v4 → v5  0.014           minor

Token distance of text changes: p50 0.014, p75 0.014, p90 0.014, p95 0.014, max 0.014
Thresholds: moderate from 0.050, major from 0.250.
Steps by text level: 4 minor.
```

Each of these one-word edits is `minor` and sends nothing. Together they move the text by 0.056,
so the cumulative pair, version 5 against the last evaluated version 1, is `moderate` and sends one
alert: the drift no single edit showed. A team whose usual edits sit near a threshold can move it
until routine edits stay `minor` and rewrites stand out.

### Tuning

**Settings → Prompts** in the web app (or `PUT /api/v1/prompts/settings` with an `admin` token)
holds:

- **Grading:** the text thresholds (moderate and major) and the temperature step;
- **Watching and alerts:** the watched labels, the lowest static level that sends an alert, and the
  behavioural verdicts that also alert;
- **Baselines:** how far back the cumulative pair looks without an evaluated version (30 days),
  and how many runs of the older version form the behavioural baseline (7);
- **Per prompt:** the thresholds, watched labels, alert level and behavioural alerts of one
  prompt, and the schedules linked to it. A prompt whose edits are all rewrites can alert only on
  `major`; a critical one can watch `staging` too. Each prompt's edit history is shown as a guide.

A save made over a newer version of the settings is refused, so two people cannot overwrite each
other's changes. Verdicts are computed again with the new thresholds the next time they are read.

### Semantic

The semantic check is the only part of vigily that sends prompt text out of the engine, so it is
off until you configure an embeddings provider. Any endpoint that speaks the OpenAI embeddings API
works, hosted or local: Text Embeddings Inference, a sentence-transformers server, or a hosted
model. Set it in the prompt settings with an `admin` token:

```python
import json
import os
import urllib.request

url = os.environ["VIGILY_URL"] + "/api/v1/prompts/settings"
auth = {"Authorization": "Bearer " + os.environ["VIGILY_TOKEN"]}
with urllib.request.urlopen(urllib.request.Request(url, headers=auth)) as r:
    settings = json.load(r)
settings["embeddings"] = {
    "provider": "openai-compatible",
    "url": "http://127.0.0.1:8080/v1",
    "model": "example-embed",
}
request = urllib.request.Request(
    url,
    data=json.dumps(settings).encode(),
    method="PUT",
    headers={**auth, "Content-Type": "application/json"},
)
urllib.request.urlopen(request).close()
```

`vigily env` prints `VIGILY_URL` and `VIGILY_TOKEN` for a local engine. A provider that needs a key
reads it from the secret `embeddings.api_key` (`PUT /api/v1/secrets/embeddings.api_key`), stored
encrypted like channel secrets. On a team server, a provider on an internal address needs
`[network] allow_private_networks`.

```bash
vigily prompts embeddings --calibrate
```

Cosine distances mean different things for different models, so on first use the engine
calibrates the model on a built-in set of synthetic sentence pairs: 40 paraphrases and 40 pairs of
different instructions. `minor` starts at the paraphrase median, `moderate` at the paraphrase 95th
percentile and `major` at the different-instruction median. A model that cannot tell the two sets
apart gets no thresholds, and its distances are shown without a level. Each verdict then adds a
`semantic` check with the largest and the mean distance and the section that moved most
(`system ¶2`), never the text.

Only the text of changed paragraphs is sent, and vectors are cached by text and model, so moving a
label between known versions costs no call. A prompt can be kept out with `"semantic": false` in
its per-prompt settings. A provider that fails leaves the verdict without the check; it never fails
a push.

## Try it on synthetic prompts

```bash
uv run --no-sync python examples/prompt_demo.py    # writes ./.vigily through its engine
vigily prompts diff demo/support-answer 2 3        # the regression, with its segment
vigily open                                        # Prompts, under Evaluate
vigily stop                                        # the engine the script started
```

The demo pushes four versions of `demo/support-answer`, evaluates each on 400 synthetic questions
(half tagged `language=en`, half `language=de`) against a stand-in target, and pushes five versions
of `demo/ticket-summary` with one-word edits. It prints each verdict and the alerts:

```text
no change (v1 -> v2): moderate, behaviour no_change
    No score changed on 400 matched items.
    System message rewritten: 5 % of its words changed.
regression (v2 -> v3): moderate, behaviour regressed
    exact_match fell from 0.838 to 0.797 on 400 matched items (p < 0.0001 adjusted).
    exact_match fell from 0.850 to 0.770 for language=de on 200 matched items (p < 0.0001 adjusted).
    An output-format instruction was added: "respond in json".
fix (v3 -> v4): moderate, behaviour improved
    exact_match rose from 0.797 to 0.838 on 400 matched items (p < 0.0001 adjusted).
    exact_match rose from 0.770 to 0.850 for language=de on 200 matched items (p < 0.0001 adjusted).
    An output-format instruction was removed: "respond in json".
one edit (v4 -> v5): minor, behaviour not evaluated
    Template edited: 1 % of its words changed.
four edits (v1 -> v5): moderate, behaviour not evaluated
    Template rewritten: 6 % of its words changed.

alert (warning): demo/ticket-summary v5: moderate change against v1 (cumulative)
alert (warning): demo/support-answer v4: moderate change against v3
alert (warning): demo/support-answer v3: moderate change against v2
alert (warning): demo/support-answer v2: moderate change against v1
```

Behaviour alerts arrive with the engine's next drift check, within 30 seconds; the verdicts above
are computed on demand. Everything in the demo is synthetic, and a verdict is evidence for a person
to review, not an automatic decision about a prompt.
