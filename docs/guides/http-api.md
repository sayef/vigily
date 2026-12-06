# HTTP API

The engine (`vigily-engine`, started by `vigily up`, the CLI or the SDK) serves everything the web
app, the CLI and the Python SDK use as JSON over HTTP under `/api/v1`. This page lists the routes
and the scope each needs. The request and answer types are the Rust types of the `vigily-api`
crate; `crates/vigily-api/tests/fixtures` holds a captured example of each answer.

## Conventions

**Authentication.** Every route needs a token except the ones marked *open* below. Send it as
`Authorization: Bearer <token>`; the web app uses the `vigily_token` cookie instead. In local mode
the token is the repository's own (`vigily env` prints it); in server mode it is the admin token or
a token created with `vigily tokens create` ([Tokens](configuration.md#tokens)). A missing or
unknown token is a 401 `unauthorized`, a token without the route's scope a 403 `forbidden`.

| Scope | Allows |
|---|---|
| open | No token needed |
| `read` | Reading runs, metrics, datasets, results, schedules, drift, alerts, traces and prompts |
| `ingest` | Writing runs, points, results, features, dataset versions, spans, prompt versions and labels |
| `admin` | Everything, including edits, deletes, schedules, storage administration and tokens |

`admin` includes `read` and `ingest`; `ingest` does not include `read`.

**Errors.** Every error answer is `{"error": {"code", "message", "position"?}}`, where `code` is one
of `not_found`, `invalid_argument`, `conflict`, `run_deleted`, `unauthorized`, `forbidden`,
`too_large`, `overloaded`, `internal`, `tag_blocks_purge`, `secret_key_missing`,
`prompt_imported` or `bad_signature`, and `position` points into a run query that did not parse.

**Bodies.** Write routes take `Content-Type: application/json` (ingest also
`application/x-ndjson`) and may be gzip-compressed (`Content-Encoding: gzip`), up to 32 MiB after
decompression (413 `too_large`). They refuse an `Origin` header other than the engine's own, so a
web page cannot call them. NaN and infinities travel as the strings `"NaN"`, `"Infinity"` and
`"-Infinity"`. Times are UTC microseconds since the Unix epoch.

**Retries.** `POST /api/v1/ingest` and `POST /api/v1/datasets/{name}/versions` take an
`Idempotency-Key` header; a request repeated with the same key answers the first result with
`Idempotent-Replayed: true` instead of writing again. Ingest also deduplicates by each writer's
`seq`. When the engine holds too much unwritten data it answers 503 `overloaded` with
`Retry-After`.

## Engine and authentication

| Method and path | Scope | Answer |
|---|---|---|
| `GET /api/v1/health` | open | `ok` (plain text) |
| `GET /api/v1/info` | open | `{version, api_version, mode, capabilities}` |
| `GET /api/v1/auth/me` | open | `{authenticated, principal, scopes, mode, auth_required}` |
| `POST /api/v1/auth/session` | open | `{token}` → sets the sign-in cookie; `DELETE` signs out |
| `GET /api/v1/auth/tokens` | admin | the stored tokens, never their secrets |
| `POST /api/v1/auth/tokens` | admin | `{name, scopes, expires_at?}` → the token, shown once |
| `DELETE /api/v1/auth/tokens/{id}` | admin | revokes a token |
| `POST /api/v1/auth/local-token/rotate` | admin | a new local token (local mode only; 409 otherwise) |

## Runs and metrics

| Method and path | Scope | Answer |
|---|---|---|
| `GET /api/v1/meta` | read | counts, experiments, metric keys, parameter keys with kinds and values |
| `GET /api/v1/runs?q=&sort=&desc=&archived=&limit=&offset=&fields=` | read | `{rows, total, matched}`: the runs matching the [query](cli.md#the-query-language), a page of them with `limit` and `offset`; `fields=summary` leaves out parameters and metric statistics |
| `GET /api/v1/runs/{id}` | read | the run with its parameters and series |
| `GET /api/v1/runs/{id}/params` | read | the parameters as a nested object |
| `GET /api/v1/runs/{id}/series` | read | the run's series with their statistics |
| `GET /api/v1/runs/{id}/points?name=&context=&start_time=&stop_time=` | read | one series' points in columns (`context` is a JSON object) |
| `POST /api/v1/chart` | read | `{runs, metric, x?, range?, points?, group_by?, aggregate?}` → resampled series for a chart |
| `GET /api/v1/compare?a=&b=` | read | two evaluation runs side by side |
| `PATCH /api/v1/runs/{id}` | admin | changes `name`, `experiment`, `description`, `tags`, `archived` |
| `POST /api/v1/runs/delete` | admin | `{ids}` → marks runs deleted (see [purge](storage.md#deleting-is-not-erasing-purge)) |
| `GET /api/v1/runs/{id}/audit` | read | the run's audit export |
| `POST /api/v1/runs/{id}/labels` | admin | `{item_id, name, value?, passed?, ...}` → records a human label on an evaluation item |

## Writing runs

| Method and path | Scope | Answer |
|---|---|---|
| `POST /api/v1/runs` | ingest | `{id, name?, experiment?, ...}` with a client-chosen id → `{created, run}`; 201 when created, 200 when the id exists |
| `POST /api/v1/runs/{id}/resume` | ingest | opens the run for more writes → the run, its parameters and each series' last step |
| `POST /api/v1/ingest` | ingest | one batch `{writer, seq, ops}`, or one per line as NDJSON → a report per batch |
| `POST /api/v1/runs/{id}/finish` | ingest | `{status, ended_at?}` → the run |
| `POST /api/v1/runs/{id}/results` | ingest | `{results}` → `{stored}` |
| `POST /api/v1/runs/{id}/features` | ingest | `{samples}` → `{stored}` |
| `POST /api/v1/flush` | ingest | commits buffered writes and refreshes the run list → `{refreshed_at}` |

An ingest batch is an ordered list of operations on runs: `create`, `params`, `points` (one series
in columns: `steps`, `values`, optional `epochs` and `timestamps`), `update`, `heartbeat`, `finish`,
`results` and `features`. The engine applies them in order and stops at the first failure, whose
message names the operation (`operation 3 (points): ...`). Clients choose the steps, so a batch
sent twice replaces points instead of adding them. A write to a deleted run is a 410
`run_deleted`. `crates/vigily-api/tests/fixtures/ingest_batch.json` is a complete example.

## Datasets, evaluations and drift

| Method and path | Scope | Answer |
|---|---|---|
| `GET /api/v1/datasets` | read | the datasets with their latest versions |
| `GET /api/v1/datasets/{name}?version=&q=` | read | one version's items (the newest by default), optionally filtered by text |
| `GET /api/v1/datasets/{name}/versions` | read | the dataset's versions |
| `GET /api/v1/datasets/{name}/versions/{version}/items` | read | the items as NDJSON, one per line |
| `POST /api/v1/datasets/{name}/versions` | ingest | `{items, mode?, note?, ...}` with a required `Idempotency-Key` → the new version |
| `GET /api/v1/runs/{id}/items` | read | an evaluation run's items with outputs, scores and labels |
| `GET /api/v1/runs/{id}/results` | read | an evaluation run's stored results |
| `GET /api/v1/suites` | read | evaluation suites (dataset and evaluator combinations) |
| `GET /api/v1/suites/{key}` | read | a suite's history, baseline and drift, and `trends`: slow drift by score with its change points and alarms ([slow drift](drift.md#slow-drift)) |
| `GET /api/v1/suites/{key}/data-drift` | read | input drift of a suite's features |
| `PUT /api/v1/suites/{key}/baseline` | admin | sets or clears a suite's baseline run |
| `GET /api/v1/alerts` | read | drift alerts; a slow drift's carries `trend: true` and `change_point: {run_id, created_at, version?}` |
| `POST /api/v1/alerts/{id}` | admin | `{acknowledged}` → the alert |

## Schedules

| Method and path | Scope | Answer |
|---|---|---|
| `GET /api/v1/schedules` | read | the engine's schedules with their next and last runs |
| `GET /api/v1/schedules/{name}/runs` | read | a schedule's runs |
| `GET /api/v1/schedules/{name}/runs/{id}` | read | one schedule run with its attempts and captured output |
| `POST /api/v1/schedules/{name}/run` | admin | starts the schedule now → 202 with the run's id; 409 while a run is in progress (an attempt running, or the delay before a retry), with a message naming which |

## Traces

| Method and path | Scope | Answer |
|---|---|---|
| `POST /api/v1/traces/ingest` | ingest | spans in vigily's JSON form → `{stored}` |
| `POST /v1/traces` | ingest | OpenTelemetry OTLP/HTTP (JSON), at the root where exporters expect it |
| `GET /api/v1/traces?run=&model=&status=&since=&until=&q=&prompt=` | read | trace summaries; `prompt` is a prompt name (`support/answer`) or one version (`support/answer@8`) |
| `GET /api/v1/traces/{id}` | read | one trace with its spans and `scores` |
| `POST /api/v1/traces/scores` | ingest | `{scores}`: each `{trace_id, name, value, span_id?, id?, at?}` → `{accepted, linked}` |
| `GET /api/v1/tracing/policy?project=` | read | the payload policy a client applies before sending |
| `DELETE /api/v1/traces/{id}` | admin | deletes one trace with its scores |
| `POST /api/v1/traces/delete` | admin | `{ids, erase?, force?}` → deletes or erases traces |

**Scores.** A score is user feedback, a judge's grade or a check's verdict on a finished trace:
`value` is a number, `true`/`false` (stored as 1 or 0, `data_type: boolean`) or a category (a
string, `data_type: categorical`, at most 64 characters; in `metadata` payload mode only
categories made of letters, digits, `_`, `-`, `.` and `:` are kept). `name` is 1 to 128 characters.
A score with the `id` of a stored one replaces it; without an `id`, the trace's score of the same
name on the same span is replaced. `at` (UTC microseconds) is when it was given, the time it arrives
by default. A stored score is `{id, trace_id, span_id?, name, data_type, value?, category?, source,
at, prompt?}`; `source` is `api`, or `langfuse` for [imported](#connectors) ones, and `prompt` is
the prompt version of the trace when the score arrived. Scores of traces that belong to no run and
name a prompt version are that version's production evidence (`linked`): see
[production evidence](#prompt-drift). Send scores after the trace's spans, so the trace and its
prompt version are known; the SDK's `vigily.tracing.score()` does so.

**Output descriptors.** Each LLM span (kind `llm`, or a model with usage or an output) gets
`descriptors`, computed from the output as sent, before the payload policy cuts or drops it, and
kept in every payload mode: `output_tokens` (the reported output tokens, else the output's words
and punctuation counted), `refusal` (1 when the answer opens with a refusal phrase such as "I can't
help with" in its first 400 characters, or the provider marked it as a refusal), `json_valid` and
`schema_valid` (when the prompt version's `response_format` asks for JSON or carries a JSON schema;
the schema check covers `type`, `enum`, `const`, `properties`, `required`, `additionalProperties`,
`items`, length and range limits, `anyOf`, `oneOf` and `allOf`), `tool_calls` (how many) and
`tool_mix` (the distinct tools, sorted and joined by `+`, or `none`). Outputs are read as plain
text, chat messages (with OpenTelemetry GenAI `parts`), content blocks (`text` and `tool_use`), and
OpenAI chat completions and Responses API objects.

## Prompts

A registry of prompts: each name (`support/answer`; slashes form folders) has immutable versions
numbered from 1, and labels such as `production` that move between them. `latest` always means the
newest version and cannot be set. The `vigily prompts` commands use these routes.

| Method and path | Scope | Answer |
|---|---|---|
| `GET /api/v1/prompts?folder=&tag=&source=&q=` | read | `{prompts, links}`: each prompt `{name, kind, latest_version, labels, tags, source, connector?, created_at, updated_at, drift?}`, by name; `links` maps a listed name to `{eval_runs, runs, suites, traces}` over its versions (names without links are left out) |
| `POST /api/v1/prompts` | ingest | `{name, template, kind?, model?, params?, config?, commit_message?, labels?, tags?}` → 201 with the new version, or 200 with the newest version when the content is the same (`created: false`) |
| `GET /api/v1/prompts/{name}?version=&label=` | read | one version; neither parameter means `production` when it is set, else the newest version |
| `GET /api/v1/prompts/{name}/versions` | read | `{prompt, versions}`: the head and each version's `{version, labels, model?, commit_message?, author?, created_at, content_hash, changes?, drift?, linked?}`, newest first; `linked` is what the [linked schedules](#prompt-drift) did for it |
| `GET /api/v1/prompts/{name}/events` | read | `{name, events}`: each `{at, principal, action, version, label?, previous?}`, newest first |
| `GET /api/v1/prompts/{name}/links?version=` | read | `{name, versions, suites, runs}`: per version `{version, eval_runs, runs, traces}` (newest first, only versions with a link), the prompt suites, and every linked run `{run_id, name, kind, experiment?, created_at, status, version}`, newest first |
| `PUT /api/v1/prompts/{name}/labels/{label}` | ingest | `{version}` → the head with the label moved |
| `DELETE /api/v1/prompts/{name}/labels/{label}` | ingest | removes a label → the head |
| `DELETE /api/v1/prompts/{name}` | admin | the prompt, its versions, events and drift verdicts → `{name, versions}` |
| `GET /api/v1/prompts/{name}/diff?from=&to=` | read | the drift verdict of two versions with the side-by-side `blocks` |
| `GET /api/v1/prompts/{name}/drift` | read | `{name, verdicts}`: every verdict computed for the prompt, newest `to` first |
| `GET /api/v1/prompts/{name}/calibration` | read | `{name, steps, quantiles, thresholds, levels}`: the text distance of each step of the history |
| `GET /api/v1/prompts/{name}/outputs?days=` | read | `{name, days, versions}`: per version `{version, outputs, descriptors, scores, first_at?, last_at?}` over the last `days` (30, at most 365), newest version first: the mean of each output descriptor and each score (`{mean, n}`) of the version's production traces |
| `GET /api/v1/prompts/{name}/trends` | read | `{name, suites}`: per prompt suite `{key, experiment?, dataset?, trends}`, slow drift of each score across versions ([slow drift](drift.md#slow-drift)); shifts add `from_version` and `to_version` |
| `GET /api/v1/prompts/settings` | read | the drift settings (below) |
| `PUT /api/v1/prompts/settings` | admin | the whole settings with the `version` read → the saved settings; 409 when they changed since |
| `GET /api/v1/prompts/settings/embeddings` | read | the embeddings provider of the semantic check: `{provider, enabled, url?, model?, model_digest?, api_key, calibration?, thresholds?, thresholds_from?, cached_vectors, cache_limit}`; `api_key` is a secret state, never the key |
| `POST /api/v1/prompts/settings/embeddings/calibrate` | admin | calibrates the model again → the calibration; 409 without a provider, 502 when the provider fails |

A path names the prompt with each `/` written as `%2F` (`/api/v1/prompts/support%2Fanswer`). A name
is 1 to 200 letters, digits, `.`, `_`, `-` and `/`, with `/` only between folder names; a label is 1
to 64 letters, digits, `.`, `_` and `-`.

**Templates.** `template` is a string for a `text` prompt, or a list for a `chat` prompt of messages
`{"role", "content"}` and placeholders `{"placeholder": "history"}`, where the caller inserts a list
of messages. A prompt's kind is set by its first version and never changes (409 `conflict`).
Variables are written `{{name}}`, with optional spaces or tabs inside the braces; a name starts
with a letter or `_` and continues with letters, digits, `_`, `.` or `-`. Each version lists its
`variables` in order of first appearance.

**Versions.** A version holds `template`, `variables`, `model`, `params` (temperature, max_tokens,
top_p, stop, seed, response_format, tools, ...), `config` (the rest of the provider configuration,
kept as it is), `commit_message`, `author` (the principal that pushed it), `created_at`,
`content_hash` and `changes` (`{from, added, removed}`: template lines against the previous
version). Imported versions add `upstream` (`{connector, id, version, updated_at?}`), `resolved`
(the template with prompt references inlined, when the connector stores it and it differs) and
`upstream_deleted: true` once the source deleted them. `content_hash` is BLAKE3 over the template, model, params and config with object keys
sorted and text in Unicode NFC; labels and tags are not part of it. A push whose hash equals the
newest version's makes no version, so pushes can be retried; its `labels` still move to that
version and its `tags`, when given, replace the prompt's. Pushing an older text again makes a new
version.

**Events and the audit trail.** `action` is `created`, `labelled` (with `previous`, the version the
label pointed at before, when it moved), `unlabelled`, or `deleted` (a version removed at an
import's source). New versions, label moves and deletions are also written to the
[audit trail](#secrets-and-the-audit-trail) as `prompt.created`, `prompt.labelled`, `prompt.unlabelled`,
`prompt.deleted` and `prompt.upstream_deleted`, with targets such as `support/answer@8` and
`support/answer@8 production`.

**Links.** A run links to a version through the reserved parameter `__prompt__ = {name, version,
content_hash?}` (the SDK's `evaluate(prompt=...)` and `run.link_prompt(...)` set it). Eval runs
that share an experiment, a dataset and a prompt name form a **prompt suite** `{key, experiment?,
dataset?, prompt, versions, scores, runs}`, whatever their target reference; each run lists its
`version`, `dataset_version` and the last value of each `eval/<score>` metric. Archived runs are
left out. A span links through its `prompt: {name, version}` field or the attributes
`vigily.prompt.name` and `vigily.prompt.version` (Langfuse's `langfuse.observation.prompt.*` and
`langfuse.prompt.*` names work too); trace summaries list up to 8 distinct versions as `prompts`.
Links are computed from runs and traces, so they stay readable after a prompt is deleted.

Prompts with `source: langfuse` are imported by a [connector](#connectors) and read-only: pushes
and label changes answer 409 `prompt_imported`. `DELETE` removes one from vigily only; a later full
sync imports it again while the connector exists. The name `settings` is reserved
for the settings route.

### Prompt drift

When a version is created, or a watched label (`production` by default) moves to it, the engine
compares it with up to three versions: the one before it (`previous`), the version each watched
label points at (`label:production`; for a move, the version the label left), and the last
evaluated version below it (`cumulative`, the newest version with a finished eval run in a prompt
suite; without one, the version `production` pointed at `cumulative_days` ago). Two pairs of the
same versions are compared once. Versions and label moves a connector imports are checked the same
way. `GET .../diff` compares any two versions: without `to`, the
newest; without `from`, the version `production` points at when that is another one, else the
version before.

A verdict:

```json
{"name": "support/answer", "from": 7, "to": 8, "pair": "label:production", "level": "major",
 "checks": [
   {"check": "structural", "level": "major",
    "findings": [{"what": "variable_removed", "level": "major", "detail": "tone"}]},
   {"check": "text", "level": "moderate", "token_distance": 0.18, "changed_lines": 9,
    "message": "system", "messages": [{"message": "system", "level": "moderate",
    "token_distance": 0.18, "changed_lines": 9}]},
   {"check": "parameters", "level": "minor",
    "findings": [{"what": "param", "level": "minor", "key": "top_p", "from": 1.0, "to": 0.9}]}],
 "summary": "support/answer v7 → v8 (production): major change; variable {{tone}} was removed; not evaluated yet.",
 "explanation": ["Variable {{tone}} was removed; callers that pass it now lose it.",
                 "System message rewritten: 18 % of its words changed.", "top_p 1.0 → 0.9."],
 "computed_at": 1796511804000000, "config_digest": "aafdeb9e4de4c43b"}
```

`level` is `unchanged`, `cosmetic`, `minor`, `moderate` or `major`, the highest of the checks:

| Check | Finding | Level |
|---|---|---|
| structural | kind changed; variable removed or renamed; system message added or removed; `response_format`, `tools`, `functions`, `tool_choice` or `function_call` changed (params or config, as canonical JSON) | major |
| structural | variable added; placeholder added or removed; messages added, removed or reordered; an output-format phrase ("respond in JSON", "return only", a code fence, a JSON schema, ...) added or removed; the number of few-shot examples changed | moderate |
| structural | few-shot content changed (same number) | minor |
| text | token distance (below) of 0.25 or more | major |
| text | from 0.05 | moderate |
| text | above 0 | minor |
| text | whitespace or letter case only | cosmetic |
| parameters | `model` changed (any difference, a dated suffix included) | major |
| parameters | `temperature` moved by 0.3 or more, or to or from 0; `max_tokens` lowered or added | moderate |
| parameters | any other `params` or `config` key | minor |
| semantic | mean distance from the `major` threshold | major |
| semantic | mean distance from `moderate`, or one pair of chunks from `moderate` | moderate |
| semantic | above `minor` | minor |
| semantic | at most `minor` | cosmetic |

**Text.** Each message is compared with its counterpart: by role and position when a role has as
many messages in both versions, else the closest pairs first. Messages without a counterpart are
structural findings. Both texts are normalised (Unicode NFC, `\r\n` → `\n`, trailing whitespace
stripped, runs of spaces collapsed, every `{{variable}}` written `{{}}`, so a renamed variable is a
structural finding only) and split into words, numbers and single punctuation marks. The token
distance is their Levenshtein distance divided by the longer token count (above 20 000 tokens a side,
one minus a line diff's similarity ratio). The prompt's text level is its most changed message's,
named in `message`. Few-shot examples are user/assistant pairs before the last user message, or in
a text prompt blocks opened by lines such as `Example:`, `Input:` or `Q:`.

Text size predicts the effect of an edit poorly, so the levels sort and explain changes; they never
say whether the new version is better. A verdict is kept with the digest of the thresholds it used
and computed again after they change. `vigily prompts calibrate` shows how far each step of a
prompt's history moved its text, to set the thresholds from.

**Semantic.** Off until the settings name an embeddings provider (`embeddings`, below): it is the
only check that sends prompt text out of the engine. With one, the verdict adds:

```json
{"check": "semantic", "level": "minor", "max_distance": 0.1803, "mean_distance": 0.0712,
 "model": "example-embed", "model_digest": "a7a6529934f5c5b1", "calibrated": true,
 "thresholds": {"minor": 0.0611, "moderate": 0.2034, "major": 0.4127},
 "thresholds_from": "calibration", "chunks_from": 3, "chunks_to": 3, "unmatched": 0,
 "chunks": [{"from": "system ¶2", "to": "system ¶2", "distance": 0.1803, "words": 34}]}
```

Each version is split into its messages, each message into paragraphs (blank lines separate them),
and a paragraph over 200 words into even pieces, since small embedding models truncate at 256 word
pieces. The chunks are normalised like the text check's, so whitespace and renamed variables do not
count. Chunks with the same text pair up without being embedded; the rest are embedded,
L2-normalised and aligned by cosine similarity (the Hungarian method up to 50 chunks a side, the
closest pairs first above). A distance is 1 − cos. `max_distance` is the largest of an aligned
pair; `mean_distance` weights every pair by its share of the words of both versions, and a chunk
without a partner (a paragraph added or removed) counts as 1. The level is the mean's, raised to
`moderate` at most by the largest pair: one paragraph whose meaning moved is a real change, but a
`major` one needs most of the prompt to move. `chunks` lists the ten largest distances by section
(`system ¶2`), never their text.

Cosine values depend on the model, so the thresholds come from a calibration: on its first use the
engine embeds a built-in set of 40 synthetic instructions written twice (paraphrase pairs) and 40
pairs of different instructions, and sets `minor` at the paraphrase median, `moderate` at the
paraphrase 95th percentile and `major` at the different-instruction median. A model that does not
separate the two sets, or a calibration that could not run, leaves the check without a `level`;
`thresholds` in the settings replace the calibration. Vectors are cached by text and model, so a
label moved between known versions costs no call. A provider that fails or is refused leaves the
verdict without the check and is logged; it never fails a push.

`blocks` (the diff route only) holds one block per message, `{message, from_role?, to_role?,
lines}`, removed messages where they were; each line is `{tag: equal|delete|insert, old?, new?,
spans}`, and a span `{text, changed?}` marks the words that differ.

**Behaviour.** When a prompt suite evaluated both versions, the verdict adds one `behaviour` check
per suite, and `behaviour` is `regressed`, `improved`, `no_change` or `insufficient`:

```json
{"check": "behaviour", "verdict": "regressed", "suite": "7f98ac1ac9b8", "experiment": "prompt-demo",
 "dataset": "prompt-demo-questions", "from_runs": ["01a2..."], "to_run": "01a2...",
 "scores": [{"score": "exact_match", "verdict": "regressed", "from": 0.8375, "to": 0.7975,
   "delta": -0.04, "n": 400, "higher_is_better": true, "test": "mcnemar mid-p", "p": 7.6e-06,
   "p_adjusted": 7.6e-06, "rank_biserial": -1.0, "mde": 0.0275, "min_effect": 0.03,
   "regressions": 16, "fixed": 0}],
 "segments": [{"key": "language", "value": "de", "score": "exact_match", "verdict": "regressed",
   "n": 200, "from": 0.85, "to": 0.77, "delta": -0.08, "p": 7.6e-06, "p_adjusted": 1.5e-05,
   "rank_biserial": -1.0}]}
```

The newest finished run of `to` is compared with the newest `window` (7) finished runs of `from`,
item by item: each item's score against its mean over those runs. Pass/fail scores use McNemar's
mid-p, other scores the Wilcoxon signed-rank test with Pratt's zero handling (Mann–Whitney U below
10 matched items), one-sided in the direction the score moved; p-values are corrected by
Benjamini–Hochberg at `[drift] q` (0.10) across the comparison's scores. A score `regressed` when it
got worse, its adjusted p is below q, |Δ| reaches its minimum effect (`[drift] min_effect` or the
evaluator's) and the rank-biserial |r| is at least 0.2; `improved` is the mirror image. It is
`insufficient` when fewer than 6 items changed or when the minimum detectable effect (80 % power at
α = 0.05, (z₀.₀₂₅ + z₀.₂)·sd/√n) exceeds the minimum effect, and `no_change` otherwise. With the
runs' `segment_by`, segments of at least 20 items are compared too, corrected across every segment
and score; `segments` lists those that regressed or improved, and one that regressed makes the suite
regress. Several suites combine: `regressed` if any regressed, else `improved` if any improved, else
`no_change` when all say so, else `insufficient`. The summary and the first explanation lines then
state the evidence ("exact_match fell from 0.838 to 0.797 on 400 matched items (p < 0.0001
adjusted)") instead of "not evaluated yet".

The engine checks evaluated versions on its drift tick (every 30 seconds): each version against
the evaluated version before it in the same prompt suite, and the newest against a watched label's
version. The diff route computes the evidence on demand.

**Production evidence.** Traces that name a prompt version and belong to no run (sent to vigily, or
[imported from Langfuse](#connectors)) are production traffic. When a watched label moves from
version A to B, the drift tick compares the traces of A that started in the `trace_window_days` (7)
before the move with the traces of B that started in the `trace_window_days` after it, and before
the label's next move:

- **Scores**, when no prompt suite evaluated both versions: a `behaviour` check with `source:
  traces`. Each trace's scores of one name are averaged, so each trace counts once; numeric and
  boolean scores are compared by the Mann–Whitney U test (the windows hold different traces),
  one-sided, with the rank-biserial correlation, the two-sample minimum detectable effect and
  Benjamini–Hochberg across the scores, and the same decision as for prompt suites. A score with
  fewer than `min_traces` (50) scored traces in either window is `insufficient`.
- **Outputs**, whatever the evals say: an `outputs` check comparing the output descriptors like
  [data drift](drift.md): PSI and Kolmogorov–Smirnov for `output_tokens` and `tool_calls`,
  Jensen–Shannon and chi-squared for the shares (`refusal`, `json_valid`, `schema_valid`) and
  `tool_mix`, at least 100 outputs a side, Benjamini–Hochberg across the descriptors.

```json
{"check": "behaviour", "verdict": "regressed", "suite": "traces", "source": "traces",
 "windows": {"label": "production", "moved_at": 1796520388617000, "from_start": 1795915588617000,
             "to_end": 1796520388633000, "complete": false, "n_from": 120, "n_to": 120},
 "scores": [{"score": "helpfulness", "verdict": "regressed", "from": 0.8, "to": 0.6, "delta": -0.2,
   "n": 120, "higher_is_better": true, "test": "mann-whitney u", "p": 1e-20,
   "p_adjusted": 1e-20, "rank_biserial": -0.89, "mde": 0.03, "min_effect": 0.02,
   "regressions": 0, "fixed": 0}]}
{"check": "outputs", "level": "drift", "windows": {...},
 "features": [{"feature": "refusal", "kind": "categorical", "n_baseline": 120, "n_current": 120,
   "js": 0.14, "chi_squared": {"statistic": 34.3, "df": 1.0, "p": 4.8e-09}, "p_adjusted": 7.9e-09,
   "level": "drift", ...}]}
```

A verdict from traces is observational: the traffic of the two windows may differ (the day of the
week, a campaign, the users), and its explanation says so in its own line. `windows.complete` turns
true once the window after the move has closed; until then each tick that sees more evidence
computes the verdict again. Moves older than twice `trace_window_days` are not checked again.

**Alerts.** The pair with the highest level sends one `prompt_drift` alert when that level reaches
`alert_level` (`moderate`): a warning for moderate, critical for major. Its dedupe key
`prompt/{name}/{from}->{to}/static` keeps a label moved back and forth from repeating it. The alert
names the prompt (`prompt`), the versions (`prompt_versions: {from, to}`) and `prompt_drift: {pair,
level, summary, explanation}` with at most three explanation lines; template text is never part of
an alert. The head's `drift` is the last such verdict `{from, to, pair, level, summary,
computed_at}`; each version's `drift` is its level against the version before.

A behavioural `regressed` score sends a `prompt_drift` alert with `prompt_drift.behaviour`, critical
when |Δ| is at least twice the minimum effect, deduplicated as
`prompt/{name}/{from}->{to}/behaviour/{score}` (`{score}@{key}={value}` for a segment that
regressed). `improved`, `no_change` and `insufficient` send alerts only when listed in `notify_on`.
A regression found in production traces alerts the same way, its detail naming the scored traces
and the observational caveat. An `outputs` check whose level is `drift` sends one warning,
deduplicated as `prompt/{name}/{from}->{to}/outputs`, naming the descriptors that shifted.

**Linked schedules.** The schedules a prompt's settings list (`prompts.{name}.schedules`) and those
whose configuration names it (`prompt = "..."`) start once per version with
`VIGILY_PROMPT=name@N` when version N is created or a watched label moves to it. While they run,
the static alert waits; a behavioural verdict on the version that arrives first drops it, and runs
that end without one (or a day passing) send it.

The first version has no earlier version to compare and starts nothing. A schedule that is busy
gets the version in its pending slot (one per schedule and prompt) and starts it when its run
ends; a later change takes the slot, and the version it held is superseded. A superseded version's
held alert goes out at the next drift tick, ending with a line that names the version that took
its place. Each version records what happened as `linked` in `GET .../versions`:

```json
{"state": "superseded", "at": 1796524595000000, "superseded_by": 4,
 "schedules": [{"schedule": "support-answer-evals", "state": "superseded", "superseded_by": 4,
                "at": 1796524597000000}],
 "note": "support-answer-evals did not run for this version: v4 took its place while support-answer-evals was running."}
```

`state` is `started` (`schedules[].run` is the schedule run), `pending`, `superseded`,
`first_version` (the note says "No earlier version to compare, so no linked schedule started.") or
`not_started` (the schedule is disabled or no longer configured). Overall, `pending` wins while any
schedule waits, then `started`. A watched label moved to a superseded version queues it again.
Pending slots are stored, so they survive a restart of the engine.

**Settings.**

```json
{"version": 2,
 "thresholds": {"text_moderate": 0.05, "text_major": 0.25, "temperature": 0.3},
 "watched_labels": ["production"], "alert_level": "moderate", "notify_on": [],
 "cumulative_days": 30, "window": 7, "trace_window_days": 7, "min_traces": 50,
 "embeddings": {"provider": "openai-compatible", "url": "https://embeddings.example.com",
                "model": "example-embed"},
 "prompts": {"support/answer": {"alert_level": "major", "watched_labels": ["production", "staging"],
                                "thresholds": {"text_moderate": 0.1, "text_major": 0.4, "temperature": 0.3}},
             "legal/terms": {"semantic": false}}}
```

`prompts` overrides `thresholds`, `watched_labels`, `alert_level` and `notify_on` per prompt name,
lists its linked `schedules` (each must exist in the configuration), and with `semantic: false`
keeps that prompt's text out of the semantic check. `window` (1 to 100) is how
many runs of the older version form the behavioural baseline. `trace_window_days` (1 to 90) and
`min_traces` (10 to 100 000) set the windows and the fewest scored traces per window of
production evidence.
`alert_level` is `cosmetic`, `minor`, `moderate` or `major`. The thresholds need `0 < text_moderate <
text_major <= 1`, and `cumulative_days` 1 to 365. Saving writes `prompts.settings` to the audit trail.

`embeddings.provider` is `none` (the default: no semantic check) or `openai-compatible`: any
endpoint that answers `POST /v1/embeddings` with `{"model", "input": [texts]}` the way the OpenAI
API does, hosted or local (Text Embeddings Inference, a sentence-transformers server, ...). `url` is
the base address, one ending in `/v1`, or the full endpoint, http or https without credentials;
`model` is sent as given. `thresholds: {minor, moderate, major}` (cosine distances, `0 <= minor <
moderate < major <= 2`) replace the calibration. The key, when the provider needs one, is the
secret `embeddings.api_key` (`PUT /api/v1/secrets/embeddings.api_key`), sent as a bearer token. In
server mode the provider's host passes the same internal-address check as webhooks, so a local
embeddings server needs `[network] allow_private_networks`. Calibrating writes
`prompts.embeddings.calibrated` to the audit trail.

## Connectors

A connector imports prompts from Langfuse: every version, the labels that point at them and the
prompt's tags, as read-only prompts named `langfuse/<connector>/<name>`. It can also import the
generations that used those prompts as traces, and their scores (off by default). The `vigily
connectors` commands use these routes.

| Method and path | Scope | Answer |
|---|---|---|
| `GET /api/v1/connectors` | read | `{connectors}`: each `{id, name, kind, enabled, settings, secrets, folder, webhook_path, status, created_at, updated_at, changed_by?}`, secrets as states only |
| `POST /api/v1/connectors` | admin | `{name, kind?, enabled?, host?, public_key, interval?, resolve?, prompts?, import?, max_requests_per_minute?, secrets}` → 201 with the connector |
| `GET /api/v1/connectors/{id}` | read | one connector |
| `PATCH /api/v1/connectors/{id}` | admin | `{enabled?, host?, public_key?, interval?, resolve?, prompts?, import?, max_requests_per_minute?, secrets?}` → the connector; the name cannot change, and `import` changes only the fields it holds |
| `DELETE /api/v1/connectors/{id}?prompts=keep\|delete` | admin | removes the connector, its secrets, status and log → `{deleted, prompts_deleted}`; its prompts stay unless `prompts=delete` |
| `GET /api/v1/connectors/{id}/status` | read | `{state, last_sync?, last_success_at?, last_error?, failures, prompts, totals, next_sync_at?, imports?}` |
| `GET /api/v1/connectors/{id}/log?kind=&limit=` | read | `{entries}`: each `{at, level, kind, prompt?, version?, message}`, newest first; `kind` is `sync`, `conflict`, `webhook` or `import` |
| `POST /api/v1/connectors/{id}/sync` | admin | syncs now and answers the report `{trigger, full, prompt?, started_at, finished_at, ok, counts, requests, error?}`; 409 when disabled |
| `POST /api/v1/connectors/{id}/webhook` | open | a Langfuse prompt-version event, signed → 202 `{event, prompt?}`, or 200 with `duplicate: true` for an event id seen in the last 24 hours |

**Settings.** `kind` is `langfuse` (the only kind). `host` is `https://cloud.langfuse.com` (EU) by
default; other Langfuse Cloud regions (`https://us.cloud.langfuse.com`, ...) and self-hosted
addresses work too, as an http(s) URL without user name, query or fragment. `public_key` is the
project's public key (`pk-lf-...`). `interval` is the polling interval in seconds, 60 to 86 400 (300
by default). `resolve: true` also stores each version's resolved template. `prompts` is a list of
glob patterns on Langfuse names (`*` any characters, `?` one); empty imports every prompt, and
imported generations are filtered by their prompt the same way. `import` is `{prompts, traces,
scores, payloads, project?}`, by default `{"prompts": true, "traces": false, "scores": false,
"payloads": false}`; `scores` needs `traces`. `max_requests_per_minute` (1 to 1 000, 20 by default)
bounds the rate-limited requests of the trace and score imports. The
`name` (1 to 64 letters, digits, `.`, `_`, `-`) is the folder of the imported prompts, so it is
fixed. Secret fields are `secret_key` (required) and `webhook_secret` (optional), set as
`{"value": "..."}` or `{"env": "NAME"}` like a channel's and answered as
[states](#secrets-and-the-audit-trail); they are stored as `connector.<id>.secret_key` and
`connector.<id>.webhook_secret`.

**Sync.** The engine syncs each enabled connector once per interval, and on `POST .../sync`. It
reads `GET /api/public/v2/prompts` page by page with HTTP Basic authentication (public key and
secret key): every prompt on the first sync and once a day, otherwise those updated since the last
successful sync less five minutes. For each prompt it fetches the versions it does not have, raw
(`resolve=false`) and, with `resolve`, resolved; it then reads the version each label points at and
sets the prompt's labels and tags to match. Langfuse's own `latest` label is left out, since
`latest` is implicit in vigily. Version numbers stay as in Langfuse, `config.model` becomes `model`,
and `temperature`, `max_tokens`, `top_p`, `stop`, `seed`, `response_format` and `tools` move to
`params`; the rest stays in `config`. A version is identified by its name and number, so syncs and
webhooks never store one twice. A version the source no longer lists is kept, marked
`upstream_deleted`, and loses its labels. Each request times out after 30 seconds and is tried three
times, waiting 2 and 4 seconds, after a connection error, 408, 429 or 5xx; a `Retry-After` in
seconds is waited for as given, up to two minutes. 401 and 403 are not retried.

**Trace and score imports.** With `import.traces`, a polling or manual sync (not a webhook's) also
reads Langfuse's generations: `GET /api/public/v2/observations?type=GENERATION` over a time window,
1 000 a page, following `meta.cursor` until it is absent (a page may be empty and still carry one).
The request names the field groups it reads (`fields=core,basic,time,usage,model,prompt,metadata,metrics`,
and `io` with `import.payloads`); fields of a group not requested are absent. Self-hosted Langfuse
before v3 answers 404 there; the import then reads `GET /api/public/observations` page by page,
and says so in the log. Langfuse Cloud removed that deprecated v1 endpoint, and the v1 and v2
score lists, on 2026-11-16, so the fallbacks only matter for self-hosted instances. Generations without a prompt, or
whose prompt `prompts` filters out, are skipped. Each one becomes a span of a trace with `source:
langfuse`:

| Langfuse | vigily |
|---|---|
| `traceId`, `id`, `parentObservationId` | trace, span and parent ids `lf_<id>` (an id that is not 1 to 61 letters, digits, `-` or `_` becomes `lf_` and its 128-bit FNV-1a hash) |
| `name`, `startTime`, `endTime` | name, start and end (start plus `latency` from `metrics` only when `endTime` is absent) |
| `model` (or `providedModelName`) | `model`, priced from the engine's price table |
| `usageDetails` (or `usage`) | `usage`: input, output and cached tokens |
| `totalCost` (or `costDetails.total`) | attribute `langfuse.cost` |
| `completionStartTime` − `startTime` (else `timeToFirstToken` from `metrics`) | attribute `langfuse.time_to_first_token_ms` |
| `level: ERROR`, `statusMessage` | status `error` and its message |
| `promptName`, `promptVersion` | `prompt: {name: "langfuse/<connector>/<promptName>", version}` |
| `modelParameters`, `metadata`, `environment` | attributes `gen_ai.request.<key>`, `langfuse.metadata.<key>`, `langfuse.environment` |
| `input`, `output` | only with `import.payloads` |

The timestamps are preferred because their unit is unambiguous. Langfuse does not document the
unit of `latency` and `timeToFirstToken`; when vigily falls back to them, it assumes seconds.

Imported spans pass the same ingest as spans sent to vigily: the [payload policy](tracing.md) of
`import.project` (without one, the strictest configured policy, as for any trace whose project is
unknown), the price table and the output descriptors. Without `import.payloads`, inputs and outputs
are not requested (the observations' `fields` leave out `io`), so imported traces hold metadata
only. With `import.scores`, the sync then reads `GET /api/public/v3/scores` (or, on 404, `GET
/api/public/v2/scores` by page) 100 a page, and keeps the scores whose trace was imported as
[trace scores](#traces) with `source: langfuse`: `NUMERIC` as numbers, `BOOLEAN` as 1 or 0,
`CATEGORICAL` as categories. Comments are not imported. Scores are read only up to the time the
generations are complete, so each score's trace is stored before it.

Ids come from the upstream ids, so a generation or score read twice is stored once (a score read
again replaces itself). Each window starts five minutes before the last one ended, for data Langfuse
ingests late; the first one starts 30 days back. Observations and scores count against
`max_requests_per_minute`: they are spaced evenly, and one sync sends at most that many. An import
larger than that keeps its window and cursor and continues at the next sync (`imports.pending`,
and a log entry of kind `import`). Prompt requests are not rate-limited by Langfuse and do not count.

**Status.** `state` is `never`, `ok`, `retrying` (the last sync failed), `failing` (three or more in
a row failed) or `disabled`. `counts` and `totals` hold `{prompts, versions, labels, deleted,
conflicts}`, and with imports `traces` (new traces), `spans` (generations stored) and `scores`.
`imports` is `{traces_until?, scores_until?, backfill_from?, pending?}`: everything that started
(traces) or was given (scores) between `backfill_from` and those times is imported. When a connector reaches three failures in a row, it raises one `connector_failed`
alert (critical) for that run of failures, routed by the [routing rules](#routing-rules) like any
alert; after a successful sync, a new run of failures raises a new one.

**Conflict log.** What cannot be imported cleanly is logged once with `kind: conflict` and skipped:
a Langfuse name or label that breaks vigily's naming rules, a prompt type other than text or chat
(or a message whose content is not text), a name already used by a prompt pushed to vigily or
imported by another connector, and a stored version whose content changed at the source. In the
last case vigily keeps the version it stored first.

**Webhooks.** In Langfuse, add a prompt webhook (Prompts → Automations) whose URL is the engine's
public address followed by `webhook_path`, and store its signing secret as the connector's
`webhook_secret`. The route takes no token. It answers 401 `bad_signature` unless
`x-langfuse-signature: t=<unix seconds>,v1=<hex>` holds the HMAC-SHA256 of `<t>.<raw body>` under
the secret (compared in constant time) and `t` is within five minutes of the engine's clock; 403
when the connector has no webhook secret, 409 when it is disabled. A verified event with
`type: prompt-version` starts a sync of the prompt it names. The event is only a hint: the sync
reads the prompt through the API, so a replayed or reordered event cannot store stale content.
Polling alone keeps prompts current; webhooks bring changes in within seconds.

In server mode the connector's host passes the same check as notification webhooks: an address on
a loopback, private, link-local or unique-local network is refused unless `[network]
allow_private_networks` is set ([configuration](configuration.md#vigilytoml)).

## Notification channels

The web app (Settings → Notifications) and `vigily channels|rules|secrets` use these routes;
[Alert notifications](notifications.md) explains channels, rules and secrets.

| Method and path | Scope | Answer |
|---|---|---|
| `GET /api/v1/notifications/channels` | read | `{channels}`: each `{id, name, kind, enabled, default, settings, secrets, source, created_at, updated_at, changed_by?, last_delivery?}`, secrets as states only |
| `POST /api/v1/notifications/channels` | admin | `{name, kind, enabled?, default?, settings?, secrets?}` → 201 with the channel |
| `GET /api/v1/notifications/channels/{id}` | read | one channel |
| `PATCH /api/v1/notifications/channels/{id}` | admin | `{name?, enabled?, default?, settings?, secrets?}` → the channel; `settings` replaces the settings, each field in `secrets` replaces that secret |
| `DELETE /api/v1/notifications/channels/{id}` | admin | removes the channel and its stored secrets → `{deleted}` |
| `POST /api/v1/notifications/channels/{id}/test` | admin | sends a test alert once → `{ok, status_code?, error?, duration_ms}` |
| `GET /api/v1/alerts/{id}/deliveries` | read | `{deliveries}`: per channel `{status, attempts, status_code?, error?, next_attempt_at?, ...}` |

`kind` is `slack`, `teams`, `discord` (incoming webhooks), `webhook` (any HTTP endpoint) or `email`
(SMTP). Secret fields are `webhook_url` (Slack, Teams, Discord), `url` and the optional
`signing_key` (webhook), and the optional `password` (e-mail). A request sets one as
`{"value": "..."}` (stored encrypted; an empty value removes it) or `{"env": "NAME"}` (read from
the engine's environment when it is used); answers show its [state](#secrets-and-the-audit-trail),
never the value. E-mail settings are `host`, `port` (587, 465 or 25 by default), `security`
(`starttls`, `tls` or `none`), `username`, `from` and `to` (a list); every kind takes `burst` and
`per_minute` (5 and 20 by default), its rate limit.

### Routing rules

| Method and path | Scope | Answer |
|---|---|---|
| `GET /api/v1/notifications/rules` | read | `{version, rules, updated_at?, changed_by?}` |
| `PUT /api/v1/notifications/rules` | admin | `{version, rules}` → the saved rules with the next version; 409 `conflict` when they changed since `version` |

Each rule is `{name?, match: {kinds?, severities?, experiment?, suite?, schedule?}, channels,
stop?, consecutive?}`. `kinds` are alert kinds (`behaviour_drift`, `data_drift`, `schedule_failed`,
`connector_failed`),
`severities` are `warning` and `critical`, and `experiment`, `suite` (its name or key) and
`schedule` are glob patterns (`*` any characters, `?` one); a field left out matches every alert.
Every matching rule adds its channels; after the list, the alert also goes to every channel marked
`default`, unless a matching rule has `stop: true`. Disabled channels get nothing. A configured
`[alerts] webhook` is the read-only channel `config` (`source: config`): rules can name it, and
`PATCH` and `DELETE` answer 409. `consecutive` (1 to 100) holds a drift alert back from the rule's
channels until that many runs in a row drifted on the same score or feature; each drift alert
carries the count as `consecutive`, and a held alert still counts as matched for `stop`.

`GET /api/v1/alerts` adds `deliveries: {sent, failed, pending}` to each alert that was queued for
a channel, and `experiment` and `suite_name` to alerts of a suite. A delivery is retried after no answer, a 5xx, 408 or 429 (five attempts over about eight
minutes, with exponential backoff and jitter); any other answer fails it. Each alert goes to each
channel once.

### The webhook document

A `webhook` channel (and `[alerts] webhook`) posts this JSON document (`Content-Type: application/json`). Its `schema` is
`vigily.alert/1`; fields are only ever added within it.

```json
{
  "event": "vigily.alert",
  "schema": "vigily.alert/1",
  "test": false,
  "alert": {
    "id": "00001794498300556243-381f85",
    "kind": "behaviour_drift",
    "severity": "critical",
    "title": "accuracy dropped on intent-clf-v2",
    "detail": "accuracy is 0.810 against 0.900 on the same 200 items ...",
    "suite": "916d93593f1a",
    "run_id": "01a1d06ee5c1732fb3d654b9a0808e5b",
    "schedule": "nightly-intents",
    "created_at": 1794498300556243,
    "time": "2026-11-12T15:45:00Z",
    "dedupe": "behaviour/916d93593f1a/01a1d06ee5c1732fb3d654b9a0808e5b/accuracy"
  },
  "url": "https://vigily.example.com/drift/916d93593f1a"
}
```

`kind` is `behaviour_drift`, `data_drift`, `schedule_failed`, `prompt_drift`, `connector_failed`,
or `test` for a test send; a client reads kinds it does not know as unknown rather than failing.
`severity` is `warning` or `critical`; `created_at` is in UTC microseconds and `time` is the same instant in
RFC 3339; `url` opens the alert's page in the web app (`--public-url`, else the engine's own
address). A `prompt_drift` alert adds `prompt` (the name), `from_version`, `to_version`, `level`
(the static level) and `behaviour` (the behavioural verdict, when there is one); its `url` opens the
diff, and the template text is never included. With a `signing_key`, each request carries `X-Vigily-Timestamp` (Unix seconds) and
`X-Vigily-Signature: sha256=<hex>`, the HMAC-SHA256 of `<timestamp>.<body>` under the key. A
receiver recomputes it over the raw body, compares in constant time and refuses timestamps more
than a few minutes old:

```python
import hashlib
import hmac
import time


def verify(key: bytes, headers, body: bytes) -> bool:
    ts = headers["X-Vigily-Timestamp"]
    want = "sha256=" + hmac.new(key, ts.encode() + b"." + body, hashlib.sha256).hexdigest()
    return hmac.compare_digest(want, headers["X-Vigily-Signature"]) and abs(time.time() - int(ts)) < 300
```

## Secrets and the audit trail

| Method and path | Scope | Answer |
|---|---|---|
| `GET /api/v1/secrets` | read | `{key, previous_key, can_store, message?, secrets}`: the encryption key's status and each stored secret's `{name, source, hint?, changed_by?, changed_at?, undecryptable?}`, never a value |
| `PUT /api/v1/secrets/{name}` | admin | `{value}` → the secret's state; an empty value removes it; 409 `secret_key_missing` without a key ([Secrets](configuration.md#secrets)) |
| `GET /api/v1/audit?limit=` | admin | `{entries}`: configuration changes, newest first, each `{at, principal, action, target}` |

## Storage administration

| Method and path | Scope | Answer |
|---|---|---|
| `POST /api/v1/admin/optimize` | admin | compacts storage → `{seconds}` |
| `POST /api/v1/admin/purge` | admin | `{force?}` → erases deleted runs and traces from storage |

## Deprecated `/api` paths

The routes of earlier development builds (`/api/meta`, `/api/runs`, `/api/chart`, ...) still
answer as aliases of their `/api/v1` successors, with the same scopes. Their answers carry
`Deprecation: true` and a `Link` header naming the successor, and their errors keep the old flat
`{"error": "..."}` form. They will be removed before 0.1.0; routes added with `/api/v1` have no
alias. `/v1/traces` is OpenTelemetry's own path and stays.

## Example

```bash
export VIGILY_URL=http://127.0.0.1:7600 VIGILY_TOKEN=...   # vigily env prints both for a local engine
curl -s -H "Authorization: Bearer $VIGILY_TOKEN" "$VIGILY_URL/api/v1/runs?q=exp:sweep&limit=5"
curl -s -H "Authorization: Bearer $VIGILY_TOKEN" \
  "$VIGILY_URL/api/v1/runs/<id>/points?name=loss&context=%7B%22subset%22%3A%22val%22%7D"
```
