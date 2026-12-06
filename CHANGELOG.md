# Changelog

All notable changes to vigily are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.1.0-beta.4](https://github.com/sayef/vigily/releases/tag/v0.1.0-beta.4) - 2026-12-06

### Added

- The web app's prompt page shows what linked schedules did for each version: started, pending,
  superseded by a later version, first version or not started, with each schedule linked to its
  run when one started, and the engine's note.

### Fixed

- `POST /api/v1/schedules/{name}/run` (and `vigily schedules run`) no longer starts a schedule that
  is waiting to retry a failed attempt: it answers 409 with "schedule NAME is waiting to retry:
  attempt 1 failed (run ID) and attempt 2 starts at TIME UTC; start it again once that run ends".
  Before, only an attempt recorded as running counted, so a start in the retry delay overlapped
  the run.
- A cron fire is skipped as an overlap while a run started by hand or for a prompt version is in
  progress. Before, the scheduler only saw its own runs and could start a second one alongside.
- The engine listens for SIGTERM before it reports ready, so a stop sent right after start (by a
  supervisor, `docker stop` or a test) shuts it down gracefully instead of killing it.

## [0.1.0-beta.3](https://github.com/sayef/vigily/releases/tag/v0.1.0-beta.3) - 2026-12-06

### Changed

- Fewer, better-founded drift alerts. A run's scores are now judged together: each score still needs
  `p < alpha` (0.01), and its p-value corrected for the run's other scores by Benjamini–Hochberg must
  also be below `[drift] q` (0.10, new). A run with one score is judged as before; with many scores,
  a chance result on one of them no longer raises an alert. Scores an evaluator marks as gates are
  corrected among themselves by Holm's method and must stay below `alpha`.
- Pass/fail scores are tested by McNemar's test (the exact mid-p when the baseline runs agree on
  every item, else McNemar's z against each item's baseline pass rate) instead of the signed-rank
  test, whose ranks counted the many small differences of flaky items rather than the drop. Other
  scores keep the Wilcoxon signed-rank test, now with unchanged items kept by Pratt's method.
- Data drift needs at least 100 values on each side, bins PSI by sample size (at most 10 bins, about
  20 values each), groups categories under 1 % on both sides as `(other)`, requires the
  Kolmogorov–Smirnov or chi-squared test to stay significant after Benjamini–Hochberg across the
  run's features, and above 1 000 values a side requires a numeric shift of at least 0.1 baseline
  standard deviations (normed Wasserstein distance). A data-drift alert is critical when at least
  30 % of the features compared drift, and at least two.
- The drift module's documentation describes the current methods.
- `GET /api/v1/prompts/{name}/versions` adds `linked` to each version that triggered linked
  schedules: `started`, `pending`, `superseded` (with `superseded_by`), `first_version` or
  `not_started`, per schedule and with a `note`. The first version still starts nothing, since
  there is no earlier version to compare, and now says so instead of looking like a skip.
  `vigily prompts push` prints the state and `vigily prompts history` adds a LINKED column.
- `vigily connectors add` runs the first sync at once and prints its counts (exit 1 when it
  fails), unless `--disabled` is given.
- `--interval` of `vigily connectors add` and `edit` also takes days (`1d`).

### Added

- `insufficient`: a run that did not drift is no longer always "stable". When its minimum detectable
  effect (the smallest change the comparison would find with 80 % power) exceeds the score's minimum
  effect, when fewer than 6 items were compared, or when a large enough change rests on fewer than 6
  changed items, the verdict is `insufficient` and says why ("could not detect a change smaller than
  0.034 with 243 items"). It raises no alert; more items or a larger minimum effect turn it into a
  real answer. A feature with fewer than 100 values on a side is `insufficient` too.
- Each behaviour verdict reports `p_adjusted`, `adjustment`, `effect_size` (rank-biserial r, or the
  signed share of change for pass/fail scores), `mde`, `min_effect`, `insufficient`, `note`,
  `direction_from` and `gate`; suite summaries and history points add `p_adjusted`, `effect_size`,
  `mde` and `insufficient`; features add `p_adjusted`, `wasserstein` and `insufficient`; suites add
  `score_meta`. Every new field is optional, so earlier clients keep reading the answers.
- Evaluators declare how drift reads their score: `higher_is_better`, `pass_threshold`, `min_effect`,
  `min_effect_rel` (a share of the baseline mean, for latency or cost) and `gate`, through
  `evaluators.custom(...)` or `Evaluator.configure(...)`. Built-in evaluators declare
  `higher_is_better=True`. Without a declaration the direction is still guessed from the name.
- Routing rules take `consecutive`: a drift alert goes to the rule's channels only once that many
  runs in a row drifted on the same score or feature. Drift alerts carry the count.
- The Drift page shows a table of every score of the selected run (Δ, minimum effect, p, corrected
  p, r, MDE and the verdict), the insufficient verdict, the corrected p and the normed Wasserstein
  distance of features, and where each score's direction came from.
- Statistics in `stats.rs`, each checked against SciPy, statsmodels, pingouin or RapidFuzz:
  Benjamini–Hochberg, Benjamini–Yekutieli and Holm adjustments, McNemar's exact, mid-p and z tests,
  Pratt's zero handling for the signed-rank test, rank-biserial correlations, the normal quantile
  and minimum detectable effects, token Levenshtein distance, the Wasserstein distance and a
  tabular CUSUM.
- A prompt registry. Each prompt name (`support/answer`; slashes form folders) is a `text` or
  `chat` prompt with immutable versions numbered from 1, and labels such as `production` that move
  between them; `latest` always means the newest version. A version keeps its template (a string,
  or messages and `{"placeholder": ...}` entries), its `{{variables}}`, model, params, the rest of
  the provider configuration, commit message, author, a BLAKE3 content hash (over Unicode NFC
  text) and the template lines it added and removed against the version before it. Pushing
  content equal to the newest version makes no new version, so pushes can be retried.
- Routes under `/api/v1/prompts`: list (`?folder=&tag=&source=&q=`), push (`ingest`; 201 for a new
  version, 200 with `created: false` otherwise), one version by number or label, the version
  list, the label history, moving and removing labels (`ingest`) and deleting a prompt (`admin`).
  New versions, label moves and deletions are written to the audit trail (`prompt.created`,
  `prompt.labelled`, `prompt.unlabelled`, `prompt.deleted`). `GET /api/v1/info` lists the
  `prompts` capability; the error code `prompt_imported` is reserved for prompts a connector
  imports. The typed client has a method for each route.
- `vigily prompts list|show|push|label|history`: push a version from a TOML or JSON file, show a
  version by number or label, move a label, and read the versions with their line changes and
  the label moves.
- Linking prompt versions to runs and traces. The Python SDK gains `vigily.prompts` (`push`,
  `get` by version, label or `production`, `label`, `variables`, and `PromptVersion.compile` for
  text and chat templates with placeholders), `evaluate(prompt=...)`, `Run.link_prompt(...)` and
  `vigily.trace(prompt=...)` / `Span.set_prompt(...)`. `get` keeps fetched versions for the life
  of the process; label lookups are cached only with `cache_ttl`. Runs record the reserved
  parameter `__prompt__ = {name, version, content_hash}`.
- Spans link to a prompt version through their `prompt` field or the attributes
  `vigily.prompt.name` and `vigily.prompt.version`; Langfuse's `langfuse.observation.prompt.*` and
  `langfuse.prompt.*` attributes work too, so traces exported with Langfuse instrumentation link
  without code changes. The link is kept in every payload mode, and trace summaries list up to 8
  distinct versions as `prompts`.
- Prompt suites: eval runs that share an experiment, a dataset and a prompt name, whatever their
  target reference, so successive prompt versions stay comparable. `GET
  /api/v1/prompts/{name}/links?version=` answers the linked runs, the prompt suites and the
  number of eval runs, other runs and traces per version.
- Static prompt drift. When a prompt version is created, or a watched label (`production` by
  default) moves to it, the engine compares it with the version before it, with the version each
  watched label points at (or, for a move, the one it left) and with the last evaluated version
  (else the version `production` pointed at 30 days ago). Three checks each give a level from
  `unchanged` through `cosmetic`, `minor` and `moderate` to `major`: structure (kind, message
  sequence, system message, variables, placeholders, few-shot examples, `response_format` and
  tools, output-format phrases), text (the token Levenshtein distance of each message against its
  counterpart after normalisation: minor below 0.05, moderate below 0.25, major from 0.25) and
  parameters (a changed model is major; temperature moved by 0.3 or across 0, or `max_tokens`
  lowered, is moderate). Versions and label moves imported from Langfuse are checked too. The
  levels describe how much changed, not whether it got worse. Each
  verdict carries its evidence, a one-line summary and up to six explanation lines, and is cached
  until the thresholds change.
- `GET /api/v1/prompts/{name}/diff?from=&to=` (the verdict with a side-by-side diff, words that
  changed marked), `GET /api/v1/prompts/{name}/drift` (every verdict of a prompt) and
  `GET /api/v1/prompts/{name}/calibration`. Prompts and versions report their last `drift`.
  `GET/PUT /api/v1/prompts/settings` holds the thresholds, the watched labels, the alert level and
  per-prompt overrides, with a version that refuses stale writes (409); saving it is audited as
  `prompts.settings`. The name `settings` is reserved.
- `vigily prompts diff NAME [FROM] [TO]`: a unified diff and the verdict, exiting 0 for no change or
  a minor one, 3 for moderate and 4 for major, so CI can gate on it. `vigily prompts calibrate NAME`
  lists the text distance of every step of the history, to set the thresholds from.
  `vigily.prompts.diff(...)` in the Python SDK.
- The `prompt_drift` alert kind. A change whose highest level reaches `moderate` sends one alert, a
  warning for moderate and critical for major, deduplicated per pair of versions so moving a label
  back and forth does not repeat it. Every channel kind shows the prompt, the versions, the pair,
  the level and up to three explanation lines with a link to the diff, never the template text;
  the webhook document adds `prompt`, `from_version`, `to_version`, `level` and `behaviour`.
  Routing rules match prompts with a `prompt` glob.
- Clients read alert kinds they do not know as `unknown`, so a newer engine's alerts do not break an
  older command line. `vigily rules set` still refuses kinds it does not know. The web app's Alerts
  page names prompt changes, shows alerts of kinds it does not know, and the rules editor offers
  `prompt_drift`.
- Behavioural prompt drift. When a prompt suite evaluated two versions, the newer version's newest
  run is compared with the older version's newest runs (7 by default), item by item: McNemar's
  mid-p for pass/fail scores, the Wilcoxon signed-rank test with Pratt's zero handling otherwise,
  one-sided in the direction of the change and corrected by Benjamini–Hochberg at q = 0.10 across
  the scores. A score `regressed` (or `improved`) when its adjusted p is below q, the change reaches
  its minimum effect and the rank-biserial |r| is at least 0.2; it is `insufficient` when fewer than
  6 items changed or a change of the minimum effect could have gone unseen (80 % power at
  α = 0.05), else `no_change`. The verdict's `behaviour` check carries every number, and its
  summary states the evidence. The engine checks newly evaluated versions on its drift tick; the
  diff route computes the evidence on demand. A regression sends a `prompt_drift` alert per score,
  critical when the drop is at least twice the minimum effect; `notify_on` adds `improved` and the
  other verdicts.
- Linked schedules. A schedule with `prompt = "name"` in `vigily.toml`, or listed in the prompt's
  settings, starts once per new version (or watched label move) with `VIGILY_PROMPT=name@N`;
  `vigily.prompts.from_env(...)` reads it. The version's static alert waits for those runs and is
  dropped when a behavioural verdict arrives first. `GET /api/v1/schedules` reports each
  schedule's `prompt`; the prompt settings add `window` and per-prompt `schedules`.
- Segment analysis. `evaluate(..., segment_by=["language"])` or `[drift] segment_by` compares each
  score also within each value of item metadata keys, in segments of at least 20 matched items,
  corrected by Benjamini–Hochberg across every segment and score. A segment that drifts makes its
  score drift and is named in the verdict (`segments`) and the alert, for evaluation suites and
  prompt suites alike.
- `examples/prompt_demo.py`: synthetic prompts where one change causes a regression on German items,
  one causes none, a fix improves, and four minor edits add up to a moderate cumulative change.
- Langfuse connectors. A connector imports every prompt of a Langfuse project (Langfuse Cloud's EU
  region by default, other regions or a self-hosted address) as read-only prompts named
  `langfuse/<connector>/<name>`: each version with its Langfuse number, template (and, with
  `resolve`, the resolved template too), model, parameters and commit message; the labels that
  point at them (moves and removals are recorded as label events by `langfuse:<connector>`); and
  the prompt's tags. The engine polls each enabled connector (every 300 s by default; incremental
  since the last sync, in full once a day), retries with back-off and honours `Retry-After`, and
  never stores a version twice. Versions deleted at the source are kept and marked
  `upstream_deleted`. What cannot be imported cleanly goes to a conflict log.
- Routes under `/api/v1/connectors`: list, add, show, change and remove connectors (`admin` to
  change), their status and log (`read`), and `POST .../sync` (`admin`). The secret key and the
  optional webhook secret are write-only secrets like channel secrets. `GET /api/v1/info` lists the
  `connectors` capability, and the typed client has a method for each route.
- `POST /api/v1/connectors/{id}/webhook` takes Langfuse prompt-version webhooks without a token:
  the `x-langfuse-signature` HMAC-SHA256 is checked in constant time against the connector's
  webhook secret, timestamps more than five minutes off and repeated event ids are refused, and a
  verified event syncs that prompt within seconds. The new error code `bad_signature` answers a
  missing or wrong signature.
- The `connector_failed` alert kind: after three failed syncs in a row a connector is `failing`
  and raises one critical alert per run of failures, routed by the routing rules like any alert.
  Clients read alert kinds they do not know as unknown instead of failing; routing rules and
  `vigily rules set` still refuse them.
- `vigily connectors list|add|edit|show|sync|status|remove`. Secret values come from a prompt
  without echo or from standard input with `--stdin`, never from arguments.
- Imported prompt versions answer `resolved` and `upstream_deleted`, and prompt heads
  `upstream_deleted`; version deletions at the source are written to the audit trail as
  `prompt.upstream_deleted`.
- Trace and score imports from Langfuse, off by default (`import.traces`, `import.scores` on a
  connector). Generations that used a prompt (`GET /api/public/v2/observations`, cursor pages of
  1 000; the page-numbered v1 endpoint for self-hosted Langfuse before v3, since Langfuse Cloud
  removed it on 2026-11-16) become traces with `source: langfuse` and ids `lf_<upstream id>`,
  linked to the imported prompt version, with model, token usage, latency, Langfuse's cost (`langfuse.cost`), model parameters and metadata. They pass
  the engine's payload policy like any trace (of `import.project`, else the strictest configured);
  inputs and outputs are not requested unless `import.payloads` is set. Their scores (`GET
  /api/public/v3/scores`, or v2 by page) become trace scores; comments are not imported. Imports
  are idempotent, start 30 days back, re-read the last five minutes of each window, and stay within
  `max_requests_per_minute` (20 by default, under Langfuse Cloud's Hobby limit of 30): requests are
  spaced evenly, one sync sends at most that many, and a larger import continues at the next sync.
  Connector status adds `imports` and the totals `traces`, `spans` and `scores`; the log adds
  entries of kind `import`; `vigily connectors add|edit` take `--import-traces`, `--import-scores`,
  `--import-payloads`, `--import-project` and `--max-requests-per-minute`.
- Trace scores: `POST /api/v1/traces/scores` (`ingest`) and `vigily.tracing.score(span, name,
  value)` attach numbers, pass/fail or categories to a finished trace, idempotent by id (or by
  trace, span and name). `GET /api/v1/traces/{id}` answers them; deleting a trace deletes them.
- Output descriptors on LLM spans: output length in tokens, refusal (a phrase list), JSON validity
  and JSON-schema validity against the prompt version's `response_format`, the number of tool calls
  and the mix of tools. They are computed before the payload policy and kept in every mode.
- Production evidence for prompt drift. When a watched label moves from one version to another,
  the scores of production traces (sent or imported, belonging to no run) in the 7 days before and
  after the move are compared by the Mann–Whitney U test with Benjamini–Hochberg across scores,
  when no prompt suite evaluated both versions: a `behaviour` check with `source: traces`, the same
  verdicts and alerts as prompt suites, `insufficient` below 50 scored traces a window, and a
  sentence in its explanation saying the comparison is observational. The output descriptors of the
  same windows are compared as data drift (PSI and Kolmogorov–Smirnov, Jensen–Shannon and
  chi-squared, Benjamini–Hochberg) in an `outputs` check; a descriptor that drifted sends one
  `prompt_drift` warning. The prompt settings add `trace_window_days` and `min_traces`, and `GET
  /api/v1/prompts/{name}/outputs` summarises each version's descriptors and scores.
- The web app's **Prompts** page, under Evaluate, with a red count of prompts whose last verdict is
  a major change or a regression. The list has a folder tree (a folder menu on phones), the source
  with a Langfuse badge for imported prompts, the latest version, labels, the last verdict and what
  links to each prompt, with search and filters for folder, source, verdict and tag kept in the URL.
- A prompt's page lists its versions with their label moves, static level and behavioural verdict;
  selecting two (`c` compares them) opens the diff. The Template tab shows chat messages,
  placeholders and `{{variables}}` with the model and parameters, and the resolved text of imported
  versions that store it; the Evaluations and traces tab lists prompt suites, linked runs and trace
  counts per version. Imported prompts are marked read-only and link to their connector.
- The diff page (`/prompts/{name}/diff?from=&to=`, where prompt change alerts link) sets two
  versions side by side, one block per message, with removed words struck through and added words
  underlined; phones get a unified diff. Beside it are the verdict's explanation and each check's
  level and findings, the model and parameter keys that differ, and per prompt suite every score's
  Δ, n, test, p, corrected p, rank-biserial r, minimum detectable effect, flipped items, the
  `insufficient` reason and the segments that changed.
- Settings → Connectors lists, adds and edits Langfuse connectors: secrets are write-only and shown
  as set or not set, the status shows the last sync, its counts and the next one, "Sync now" runs a
  sync, the log filters to conflicts, and the webhook URL can be copied with the steps to set it up
  in Langfuse.
- Settings → Prompts edits the grading thresholds, watched labels, alert level, behaviour alerts,
  baselines and per-prompt values (with each prompt's edit history as a guide to its thresholds).
  A save over a newer version is refused and offers to keep the changes or discard them.
- `prompt_drift` alerts name the prompt, the versions, the level and verdict, and link to the diff;
  `connector_failed` alerts link to the connectors. The command palette lists prompts and the new
  settings pages, and copies the `vigily prompts push` command.
- `GET /api/v1/prompts` answers `links`: per listed prompt, how many eval runs, other runs, prompt
  suites and traces link to it. `GET /api/v1/traces` takes `prompt` (`support/answer` or
  `support/answer@8`), and the Traces page shows it as a filter.
- A semantic prompt check, off until configured. With an embeddings provider in the prompt
  settings (`embeddings: {provider: "openai-compatible", url, model}`, any endpoint that speaks
  the OpenAI embeddings API, hosted or local), prompt verdicts add a `semantic` check: each version
  is split into messages and paragraphs (long ones into pieces under 200 words), changed chunks are
  embedded and aligned by cosine similarity, and the check reports the largest and the
  word-weighted mean distance with a level that counts toward the verdict's. Thresholds come from a
  per-model calibration on a built-in set of paraphrase and different-instruction pairs, or from
  the settings; without either, distances come without a level. Vectors are cached by text and
  model (`[prompts] embedding_cache`, 20 000 by default). A prompt opts out with
  `prompts.<name>.semantic = false`. The key is the stored secret `embeddings.api_key`; the
  provider's host passes the `[network]` internal-address check in server mode. A failing provider
  never fails a push.
- Slow drift. Each score's per-run means feed a one-sided CUSUM toward worse, against the suite's
  pinned runs or its first `window` runs (again after each alarm): σ is the reference runs' standard
  deviation, at least a quarter of the minimum effect; the allowance is half the minimum effect and
  the limit 5σ. When the newest run crosses the limit and did not drift by its own test, a
  `behaviour_drift` alert with `trend: true` and the estimated `change_point` goes out once per
  change, so a series of drops each under the minimum effect no longer slips through. Prompt suites
  get the same check across versions, and their alerts name the versions at the change point and
  the alarm. `GET /api/v1/suites/{key}` answers `trends` (the sums, change points and alarms to mark
  on a chart), `GET /api/v1/prompts/{name}/trends` the same per prompt suite, with a client method
  for it; webhook documents add `trend` and `change_run`.
- `GET /api/v1/prompts/settings/embeddings` (the provider, its key's state, the calibration and
  the cache) and `POST /api/v1/prompts/settings/embeddings/calibrate` (`admin`), with client
  methods, and `vigily prompts embeddings [--calibrate]`. `vigily prompts diff` shows the semantic
  row.

- Two guides: [Prompts](https://vigily.pages.dev/guides/prompts/) follows a prompt from its first
  push to a drift verdict, and [Connecting Langfuse](https://vigily.pages.dev/guides/langfuse/)
  covers keys, webhooks and imports. [What's new](https://vigily.pages.dev/guides/whats-new/) lists
  the upgrade notes for this release.

### Deprecated

- `[notifications] allow_private_networks` is now `[network] allow_private_networks`, since it
  also covers connector hosts. The old name still works; the engine logs a warning when it reads
  it.

### Fixed

- `vigily.configure(url=...)` now moves later spans to the new engine too. Tracing kept the
  engine it had found first; spans already queued still go to the engine they were meant for.
- A schedule linked to a prompt no longer skips a version that arrives while it runs. The version
  now waits in the schedule's pending slot and starts when the run ends; a later version takes the
  slot, and the one it replaced is marked `superseded` with the version that took its place. Its
  held static alert goes out at the next drift tick, saying it was not evaluated. Pending slots are
  stored, so they survive a restart, and a schedule queues at most one run per prompt however fast
  versions are pushed or imported. Before, such a version was recorded as started with no runs and
  its static alert went out at once.
- `vigily rules show` with no rules wrote `rules = []`, so appending a `[[rules]]` table made the
  file invalid. It now leaves the empty list out and writes a commented example.
- Deleting a prompt also removes what its linked schedules recorded per version, so a prompt
  created again under the same name starts its schedules for its new versions.

## [0.1.0-beta.2](https://github.com/sayef/vigily/releases/tag/v0.1.0-beta.2) - 2026-11-20

### Added

- Encrypted secrets for notification channels: values are stored in the repository encrypted with
  XChaCha20-Poly1305 under a key derived with BLAKE3 from `VIGILY_SECRET_KEY` (or
  `VIGILY_SECRET_KEY_FILE`), bound to the secret's name, and never returned by the API.
  `GET /api/v1/secrets` shows each secret's source, last four characters, who changed it and when;
  `PUT /api/v1/secrets/{name}` stores or (with an empty value) removes one. A local engine without
  the key generates `engines/<key>.secret-key` (0600); a server-mode engine refuses to store values
  without it (`409 secret_key_missing`).
- Key rotation: with `VIGILY_SECRET_KEY_PREVIOUS`, values stored under the old key are encrypted
  again with the new one at start; values no key opens are named in a startup warning and reported
  as `undecryptable`.
- Notification channels: Slack, Microsoft Teams and Discord incoming webhooks, generic webhooks
  and e-mail over SMTP (STARTTLS, TLS or none, with authentication), several of each, managed at
  `/api/v1/notifications/channels` with write-only secrets (`{"value"}` stored encrypted, or
  `{"env": "NAME"}` read from the engine's environment). Each kind gets a readable message: title,
  severity, what changed, the suite, run and schedule, the time in UTC and a link into the web app
  (`--public-url` / `VIGILY_PUBLIC_URL`, else the engine's address).
- Generic webhooks post a documented `vigily.alert/1` JSON document, signed with
  `X-Vigily-Signature: sha256=<HMAC-SHA256 of timestamp.body>` and `X-Vigily-Timestamp` when the
  channel has a signing key.
- A delivery worker: each alert goes once to each enabled channel marked default, with retries
  (exponential backoff and jitter), a rate limit per channel (`burst`, `per_minute`) and a delivery
  log (`GET /api/v1/alerts/{id}/deliveries`; `GET /api/v1/alerts` adds a summary per alert).
  Pending deliveries survive a restart. `POST /api/v1/notifications/channels/{id}/test` sends a
  test alert and reports what happened.
- Routing rules (`GET`/`PUT /api/v1/notifications/rules`): an ordered list matching alerts by
  kind, severity and glob patterns on the experiment, suite and schedule, each naming channels;
  alerts also go to the channels marked default unless a matching rule stops. Saves carry the
  version they were read at and answer 409 when the rules changed since. Drift alerts and failed
  schedules are all routed by them; alerts of a suite carry its `experiment` and `suite_name`.
- In server mode, webhook, Slack, Teams and Discord targets are resolved and refused when they
  point at loopback, private, link-local or unique-local addresses, unless `[notifications]
  allow_private_networks = true`; local engines allow any address.
- An audit trail of configuration changes (`GET /api/v1/audit`, admin): who changed which secret
  or channel, never the value. `GET /api/v1/info` lists the `secrets`, `audit` and `notifications`
  capabilities.
- Web app: Settings → Notifications lists the channels with their secrets' state, routing and
  last delivery, sends test alerts (showing the status code and error), adds and edits channels of
  every kind with write-only secret fields (keep, new value, environment variable, remove), deletes
  them after confirmation, and edits the routing rules (reorder, match fields, channels, stop),
  recovering from a concurrent save. Users without the admin scope see it read-only. The Alerts
  page shows each alert's experiment, suite and delivery summary, with the delivery log per
  channel.
- `vigily channels list|add|edit|remove|test`, `vigily rules list|show|set FILE` (TOML or JSON,
  with the version check) and `vigily secrets status`. Secret values are read from a prompt without
  echo or from standard input (`--stdin`), never from arguments.
- docs/guides/notifications.md: each channel kind's setup, webhook signature checks, routing rules,
  the encryption key and its rotation (also with Docker secrets), and internal-address refusal.

### Changed

- Storage is now [moraine](https://github.com/sayef/moraine) through kv0 0.1.0-beta.3: a repository
  is one moraine database of Delta Lake tables (Parquet files and a commit log) in a directory or
  an S3 bucket, instead of Lance datasets. vigily's HTTP API, SDK and stored model do not change.
- **Repositories written by 0.1.0-beta.1 and earlier cannot be opened.** The engine stops with a
  "not supported" error that names the location, says it is a repository of an earlier vigily and
  links the upgrade steps; the old repository is never modified. I chose not to ship a migration
  while vigily is in beta: keep what you need with the release that wrote it and start a new
  repository (docs/guides/storage.md, "Upgrading an earlier repository").
- Only the latest and tagged storage versions are readable. vigily tags every dataset version it
  commits, so the storage version an audit record cites stays readable; vigily reads no other old
  versions.
- S3 is built into every engine. Google Cloud Storage (`gs://`) and Azure Blob Storage (`az://`)
  are not supported by the storage engine yet and fail with "not supported"; the `gcs` and
  `azure` build features are kept and enable nothing for now. S3 credentials come from the
  `AWS_*` environment variables; AWS profiles and SSO sessions are no longer read.
- Building from source no longer needs `protoc`. Minimum Rust version 1.95.
- `vigily-core`: a new error variant, `Error::Unsupported`, for kv0's "not supported" errors,
  including the refusal of an earlier repository.

### Removed

- The one-time copy of the shared records table (`records.lance`) of earlier builds into
  per-table records, and its lock file `<repo>/.migrating`: no repository that can hold that
  table can be opened any more. `legacy_records_present` in the purge response is always false.

### Deprecated

- `[alerts] webhook` in vigily.toml: it keeps working as the read-only notification channel
  `config` (marked default, posting the `vigily.alert/1` document, whose `event` and `alert`
  fields are as before), and the engine notes the deprecation at start. Add a webhook channel
  instead: `vigily channels add NAME --kind webhook --default`.

## [0.1.0-beta.1](https://github.com/sayef/vigily/releases/tag/v0.1.0-beta.1) - 2026-11-15

The first published release, as betas (0.1.0-beta.N) before 0.1.0. Earlier builds were never
released; Changed, Deprecated and Removed describe what differs from them, mainly that the Python
SDK no longer writes storage in the training process but logs to the engine over HTTP (see
docs/guides/whats-new.md).

### Added

- `vigily-core`: runs, parameters and metric series behind a storage trait, with a kv0 and an
  in-memory backend; an incrementally refreshed catalog with per-series statistics; a run query
  language; min/max-envelope downsampling onto a shared x axis; group aggregation with interpolation.
- `vigily-server`: a JSON API (meta, runs, run detail and changes, chart data) and the embedded web
  app, answering on localhost only by default.
- `vigily` command: `up`, `runs` and `optimize`.
- Python SDK: `vigily.Run` (parameters, `track` with step, epoch, context and timestamp, tags,
  notes, `finish`, context manager, finish at exit) and `vigily.Repo` for reading back.
- Web app: runs table, metric explorer, run pages, experiments, command palette, keyboard shortcuts,
  light and dark themes.
- Run `kind` (`training`, `eval`, ...) and `target` reference, filterable as `kind:` and `target.<key>`.
- `vigily up` optimizes storage every 15 minutes in the background (`--no-optimize`).
- Runs whose process stopped (no heartbeat for 10 minutes) show as "No heartbeat" and can be marked
  aborted; runs that are not running can be deleted, with an undo window.
- `examples/demo.py` with 43 synthetic runs, and `bench/scale.py` and `bench/scale.sh` for scale tests.

- `vigily-engine`, the server as its own binary (`vigily up` runs it in the foreground), with
  `--state-dir`, `--detach`, `--idle-timeout` and `--check-config`. One engine serves a
  repository on a machine: it holds `engines/<key>.lock` in the state directory and writes its
  address, version and local token to `engines/<key>.json` (0600) while it runs; a second engine
  on the same repository exits with code 3 and names the first one's address. An engine started
  with `--detach` logs to `engines/<key>.log`, takes a free port when its own is taken and stops
  after 30 idle minutes.
- `/api/v1` routes for clients other than the web app: the runs list pages with `limit` and
  `offset`, answers `matched` and takes `fields=summary`; a run's parameters, series and the points
  of one series (with a time window; NaN and infinities as strings); dataset versions and a
  version's items as NDJSON; an eval run's results; `POST admin/purge` (with
  `legacy_records_present`, and a 409 `tag_blocks_purge` when a storage tag keeps deleted data) and
  `POST admin/optimize`; `POST traces/delete` for several traces, optionally erasing them; `POST
  schedules/{name}/run`, which answers 202 with the run's id at once; and `GET tracing/policy`.
  Admin routes accept only JSON from the server's own origin, like span ingest.
- A write path for clients over HTTP: `POST /api/v1/runs` creates a run with an id the client
  chooses (creating it again answers the existing run), `POST runs/{id}/resume`, `finish`,
  `results` and `features`, `POST datasets/{name}/versions` (with a required `Idempotency-Key`,
  remembered for 24 hours), `POST flush`, and `POST ingest`: ordered batches of operations with
  points in columns, as JSON or NDJSON, optionally gzip-compressed. A replayed batch is answered
  with its first report; a batch resent after an engine restart stores nothing twice because
  clients assign steps. A finished run's results and feature samples are always in storage before
  its status changes. Write bodies are limited to 32 MiB, ingest in flight to 256 MiB (then 503
  with `Retry-After`), and a write to a deleted run answers `run_deleted`. Any write counts as the
  run's heartbeat (at most one stored every two minutes), and new data shows up without waiting
  for the next catalog refresh.
- Sign-in. `vigily up` runs in local mode on a loopback address: a random token per repository,
  kept in a private file, opens the API, and the link it prints (`/?token=...`) stores it in an
  HttpOnly, SameSite=Strict cookie. On any other address (and in Docker) it runs in server mode and
  refuses to start without `VIGILY_ADMIN_TOKEN` (or `VIGILY_ADMIN_TOKEN_FILE`) unless given
  `--insecure-no-auth`. Admins create tokens with the scopes `read`, `ingest` and `admin`
  (`/api/v1/auth/tokens`), stored as SHA-256 hashes; the web app shows a sign-in page when needed.
  Cookie-authenticated writes must come from vigily's own origin. Scheduled commands get
  `VIGILY_URL` and a short-lived token; labels record who entered them. The SDK's span exporter
  sends `VIGILY_TOKEN` (or `vigily.tracing.configure(token=...)`).
- A typed Rust client for `/api/v1` in `vigily-api` (feature `client`), one method per route, with
  structured errors and gzip-compressed large request bodies, and `vigily_api::local::resolve`,
  which finds a repository's engine (`VIGILY_URL`, then its state file) or starts one in the
  background. `GET /api/v1/schedules` also answers each schedule's `retry_delay`.
- New commands: `vigily status`, `stop`, `open`, `env`, `tokens list|create|revoke` and
  `token rotate` (`POST /api/v1/auth/local-token/rotate`, admin), and global `--url` and `--token`
  options (`VIGILY_URL`, `VIGILY_TOKEN`) to use a team server.
- `vigily.configure(url, token, project, offline)`, `vigily.flush(timeout)`, `Repo(url=...)`,
  `Repo.results(run_id)` and `vigily.tracing.export(spans)` in the Python SDK; settings also from
  `VIGILY_URL`, `VIGILY_TOKEN`, `VIGILY_PROJECT`, `VIGILY_OFFLINE`, `VIGILY_EXIT_TIMEOUT`,
  `VIGILY_SPOOL_AFTER`, `VIGILY_SPOOL_MAX_MB` and `VIGILY_BUFFER_MB`.
- An offline spool: batches the SDK cannot send (after two minutes without the engine, at exit, or
  when the engine falls behind) go to gzip-compressed NDJSON files in `spool/<writer>/` under the
  state directory (0600, written atomically), and are sent in order once the engine answers, by the
  next process that reaches it, or with the new `vigily sync`. The spool has a size limit and never
  deletes data.
- `vigily-engine` platform wheels (`pip install 'vigily[local]'`): the engine binary alone, built by
  maturin (`bindings = "bin"`) for Linux x86_64 and arm64 (manylinux 2_28), Linux x86_64 with musl
  and macOS arm64 and x86_64, stripped, versioned like the workspace; the release workflow builds
  them (and, on pull requests that change how, only builds them) and has a `pypi-engine` job to
  publish them with trusted publishing, from its own `pypi-engine` environment.
- `bench/ingest.py` measures ingest through the SDK into an engine (track latency, points per
  second per process and engine-wide, engine CPU and memory, time until new points are readable),
  and `bench/compare.sh` compares an engine built from another commit with this checkout's; the
  Benchmarks workflow runs both.

- Datasets: content-addressed, immutable versions; `Dataset.create`, `from_jsonl`, `from_csv`, `add`.
- Evaluations: `evaluate()` with exact match, contains, regex, numeric, JSON schema and custom
  evaluators (including LLM-as-judge as user code); per-item results, human labels, run comparison
  and a JSON audit export.
- Scheduled evaluations from `vigily.toml`: cron with time zones, no overlap, missed-run policy,
  retries, timeouts, captured output; `vigily schedules [run NAME]`.
- Drift: behaviour drift (Mann–Whitney U, bootstrap interval, per-item regressions) and data drift
  (PSI, Kolmogorov–Smirnov, Jensen–Shannon, chi-squared) against rolling or pinned baselines.
- Alerts for drift and failed schedules, with an optional webhook.
- Web app: Datasets, Drift, Schedules and Alerts pages; Items and Audit tabs on eval runs; Compare.
- `examples/eval_demo.py`: 30 synthetic nights of two targets with injected drift.
- Evaluation records in one storage table per kind (results, labels, schedules, alerts, ...) and
  one per dataset, so a dataset version's tag keeps only that dataset. Repositories with the
  earlier shared records table are migrated once on open; the old table is kept for you to delete.
- `vigily runs purge [--force]`: erases deleted runs from storage and reports what it removed.
- `vigily up --optimize-every <duration>` and `--optimize-at-start`; the server returns memory to
  the system after each background optimize.

- LLM tracing. `vigily.trace(...)` (a context manager, `async with`, and a decorator) records nested
  spans through `contextvars`, with `span.set_usage(...)` and an opt-in `usage_from(response)` that
  reads common client responses without importing them. Spans are exported in batches from a
  background thread and sent on normal exit. The engine ingests them at
  `POST /api/v1/traces/ingest` and accepts OpenTelemetry OTLP/HTTP JSON at `POST /v1/traces`.
- Cost from a price table in `vigily.toml` (`[tracing.prices]`, per million input, output and
  cached input tokens, in a configured currency), computed when a span arrives. No prices are
  built in.
- Payload modes for traces, global or per project: `full`, `truncated` (the default, 4 KiB per
  field) or `metadata` (no inputs or outputs); a redaction hook (`vigily.tracing.set_redactor`).
  Traces linked to a run are deleted with it and erased by `vigily runs purge`, which now
  compacts first so deleted traces without a run are erased too; `vigily traces delete [--erase]`.
  Until a trace's project is known the strictest configured policy applies; truncated spans are
  capped at 64 KiB in total and 128 attributes.
- Purging compacts first inside the storage layer, so every caller erases trace rows moved under a
  run; an interrupted link of a trace to its run is repaired on the next read or ingest; the trace
  page says when a span's payload was limited because its project was not known yet.
- The ingest endpoints accept only `application/json` and refuse other origins, so a web page
  cannot post spans to a local server.
- Traces in the web app: a Traces page under Track with filters (run, model, status, time),
  latency, tokens and cost; a trace page with a span waterfall, the selected span's inputs, outputs
  and attributes, and token and cost totals; links from runs and evaluation items.
- The demo generator logs synthetic support-assistant traces.

- A redesigned web app: warm paper neutrals and ink rules, a sidebar grouped Track / Evaluate /
  Workspace with counts, a top bar with breadcrumbs and search, summary figures, dense tables with
  loss sparklines, and a solid ink selection bar. Light and dark themes; a drawer on phones.
- Compare runs (`/metrics/compare?runs=...`): selected runs keep their letters A, B, C, D, with a
  headline chart labelled at the line ends, a supporting chart and only the settings that differ.
- Drift suites show the score per run with its baseline band, a strip per score and the items that
  flipped from pass to fail. A Settings page shows the repository and the browser's preferences.
- The documentation site in the same paper design: a masthead over an ink rule, a home page that
  opens with the point and numbered figures, ruled sections, a margin column with the page contents,
  and a Copy page button.
- A documentation site (mkdocs-material) and brand assets (mark, wordmark, banners, social
  preview) built reproducibly by `assets/src/build.py`.
- Documentation: an HTTP API reference with the scope of every route, a guide to running a team
  server (tokens, TLS through a reverse proxy, backups), and a guide to upgrading from the builds
  where the SDK wrote storage itself.

### Changed

- The Python SDK is pure Python (one `py3-none-any` wheel of about 60 kB, no dependencies) and talks
  to the engine over `/api/v1` instead of writing storage in the process; the pyo3 extension and
  the `vigily-py` crate are gone, and the package moves to `python/vigily`. It finds the
  repository's engine like the command line, or starts `vigily-engine --detach` (install hint when
  it is missing). `Run()` never waits for the network: run ids (UUIDv7), steps and timestamps are
  assigned in the process, and a background thread sends an ordered log of operations in batches
  (every second, 20 000 points or 4 MiB; points in columns; gzip; `Idempotency-Key` per batch),
  retried with exponential backoff and full jitter, honouring `Retry-After`. `track()` waits up to
  five seconds when the engine falls behind, then the batches go to the spool; nothing is dropped
  without a message. Forked children log through their own sender; at exit the SDK finishes the
  runs it started and sends what is queued for up to 30 seconds. Spans share the sender; the
  redactor and the engine's payload policy (fetched per project) apply before a span is queued or
  spooled. `RunDeletedError` surfaces on the next call after the engine reported the deletion, and
  `Run.finish()` no longer waits for storage (`vigily.flush()` and `Repo` reads do).
- `vigily` is now a client of the engine: every command but `up` goes through the HTTP API, and the
  binary no longer contains storage code (`vigily-core` and kv0 are out of its dependency tree).
  Without `--url` it uses the repository's local engine, starting one in the background when none
  runs (not for a directory that does not exist). `vigily up` runs `vigily-engine` in the
  foreground with the same options and output. `vigily schedules` lists the engine's schedules
  (`--config` is gone; it is an option of `vigily up`), and `vigily schedules run` starts the run on
  the engine and follows it through its retries, exiting 1 unless it succeeds. Release archives
  and the Docker image contain both `vigily` and `vigily-engine`, and `scripts/install.sh` installs
  both; the `s3`, `gcs` and `azure` features move to the `vigily-server` crate.
- The HTTP API moves to `/api/v1`, with `GET /api/v1/info` (version, API version, mode and
  capabilities). Errors there are `{"error": {"code", "message", "position"?}}` with a stable code
  (`not_found`, `invalid_argument`, `conflict`, ...). The old `/api/*` paths keep working as
  deprecated aliases with a `Deprecation` header, a `Link` to the successor and the old flat error
  body; they are removed before 0.1.0. OpenTelemetry's `POST /v1/traces` is unchanged. The web app
  and the Python SDK's span exporter use `/api/v1`.
- Every API route except health, info and `auth/me` needs a token, including the deprecated
  `/api/*` aliases and OTLP's `/v1/traces`. `docker compose up` needs `VIGILY_ADMIN_TOKEN`.
- The JSON types of the HTTP API (the run model, every route's answer, evaluation, drift and trace
  types) move to a new crate, `vigily-api`, which depends on serde alone; `vigily-core` re-exports
  them. Schedules and suites answer with typed structures instead of ad-hoc JSON. Golden JSON
  files in `crates/vigily-api/tests/fixtures` pin the wire format; the web app sees the same JSON.
- The engine writes each ingested series batch with kv0's `Run::track_many` (one lock and one
  log append per batch instead of per point): about five times the points per second with eight
  SDK processes, at a tenth of the CPU time. After writes it commits buffered points (at most once
  a second) before refreshing the run list, so new points are readable within about a second.
  Finishing a run commits its points and status together, one storage commit per run instead of
  two.
- The engine stores every explicit `heartbeat` operation (implicit ones stay at one per two
  minutes), and `POST /api/v1/runs/{id}/resume` flushes the run first, so a run created a moment ago
  can be resumed.
- The server stops cleanly on SIGTERM as well as Ctrl-C (`docker stop`, service managers): open
  requests get 10 seconds, then open runs, storage and records are flushed.
- The local token moves to `engines/<key>.token` in the state directory, which defaults to
  `~/Library/Caches/vigily` on macOS (`~/.cache/vigily` elsewhere); a token kept by an earlier
  build under `tokens/` is moved there on the first start.
- The Docker image runs `vigily-engine --host 0.0.0.0 --mode server` (entry point `vigily-engine`)
  and checks `/api/v1/health`. `compose.yaml` keeps the data in the `vigily` volume only: the
  `VIGILY_DATA`, `VIGILY_UID`, `VIGILY_GID` and `VIGILY_SERVER_REPO` variables are gone, since
  scripts now log over HTTP (`VIGILY_URL` and `VIGILY_TOKEN`) instead of writing to a shared
  directory. It gives the engine 30 seconds to stop, and shows a `trainer` service logging from a
  second container. New guide: running a team server (tokens, TLS, backups).
- `examples/demo.py` sends its traces over HTTP (`vigily.tracing.export`); their example prices
  moved to `examples/vigily.toml`.
- Recursive replaces Atkinson Hyperlegible as vigily's typeface, in the app, the docs and the brand
  assets: Sans Linear for text and Mono Linear for run names, values, keys and code, from one
  self-hosted variable file (SIL OFL). Bold is 660 and headings track slightly tighter; the wordmark,
  banners, social card and screenshots are regenerated.

### Deprecated

- The `/api/*` routes of earlier builds answer as aliases of their `/api/v1` successors, with
  `Deprecation: true` and a `Link` header, and are removed before 0.1.0. `/v1/traces` (OTLP) stays.
- An SDK from before the engine/client split still writes storage directly next to a running engine,
  which picks up its runs; upgrade it so that the engine is the only writer.

### Removed

- The pyo3 extension and the `vigily-py` crate: the SDK is pure Python (see Changed).
- `vigily schedules --config`: the configuration is an option of `vigily up` and `vigily-engine`.
- The `VIGILY_DATA`, `VIGILY_UID`, `VIGILY_GID` and `VIGILY_SERVER_REPO` variables of `compose.yaml`.

### Fixed

- The SDK recorded the branch name as `__system__.git.commit`; it now records the commit hash
  (and the branch as `git.branch`).
- Web app edits (name, tags, notes, archive) on a running run are no longer reverted when the SDK
  finishes it: both sides re-read the run and change only their own fields.
- `evaluate()` stores results and features before marking the run finished; the drift monitor checks
  a run again when its results change, and one suite's error no longer stops the others.
- Scheduled commands that leave background processes no longer block completion or defeat the
  timeout; leftover processes are stopped.
- Schedule runs and their output are pruned (`keep_runs`, `keep_days`, `keep_output`).
- Behaviour drift pairs items with their own baseline means (Wilcoxon signed-rank) instead of
  pooling repeated baseline runs as independent samples.
- Linear-time query parsing (filters over 4 KiB are refused), no step overflow after the largest
  step, alert acknowledgements kept during webhook delivery, impossible cron expressions rejected,
  interrupted schedule runs marked as such.
- Runs table: each loss sparkline spans the run's own steps (still on one scale per experiment), so
  a live run is no longer squeezed into the first pixels by a long finished run; a training run
  without the metric says "No points yet" or "Not logged" instead of loading forever.
- Drift: a suite whose eval runs recorded no scores explains why instead of showing an endless
  placeholder, and the demo's evaluations are real `evaluate()` runs that form one scored suite.
- Web app polish: the sidebar footer keeps pre-release versions whole, header facts no longer split
  around inline code, names and states no longer break at hyphens in narrow tables, figure labels
  and notes wrap instead of truncating on phones, and the trace filters fit two per row on phones.
- Dark mode in the docs site: the code-block copy button and the breadcrumb separator had too
  little contrast, and some Material colours did not follow the brand tokens.
- The release workflow finds the tag of a release pull request merged with a merge commit
  (release-plz tags the pull request's own commit, the merge's second parent).
- A schedule run that had just finished could be read without its captured output: the output
  is now stored before the run's final status.
- `vigily.__version__` reports the PEP 440 form (`0.1.0b1`) in editable installs too, as built
  wheels do.
