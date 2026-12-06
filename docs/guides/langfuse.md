# Connecting Langfuse

Teams that keep their prompts in [Langfuse](https://langfuse.com) do not have to move them to see
how a change affects their evaluations. A connector imports every prompt of a Langfuse project into
vigily's [prompt registry](prompts.md), keeps it current by polling and, if you set one up, by
webhook, and checks each new version and label move like a prompt pushed to vigily. Optionally it
also imports the generations that used those prompts, with their scores, so a label move in
production can be judged on production traffic.

The import only reads. Langfuse stays where prompts are edited; vigily never writes to it.

## Before you start

You need:

- **A Langfuse project's API keys.** In Langfuse, open the project's settings, then **API Keys**,
  and create a pair: a public key (`pk-lf-...`) and a secret key (`sk-lf-...`). The secret key is
  shown once. A key pair belongs to one project, so one connector imports one project.
- **An `admin` token** for the engine. Reading connectors and their status needs only `read`.
- **Somewhere to keep the secret key.** The engine stores it encrypted, like a notification
  channel's secrets: a laptop engine generates its own encryption key, and a team server needs
  `VIGILY_SECRET_KEY` ([Secrets](configuration.md#secrets)). A server that injects secrets as
  environment variables can let the engine read the key from its environment instead (below).

## Add a connector

```bash
vigily connectors add team --public-key pk-lf-1a2b3c4d
```

The command asks for the secret key without echo; in a script, `--stdin` reads it from standard
input. No flag takes a secret value, so the key never lands in shell history or a process listing:

```bash
printf '%s\n' "$LANGFUSE_SECRET_KEY" | vigily connectors add team --public-key pk-lf-1a2b3c4d --stdin
vigily connectors add team --public-key pk-lf-1a2b3c4d --env secret_key=LANGFUSE_SECRET_KEY
```

With `--env`, the engine stores only the variable's name and reads `LANGFUSE_SECRET_KEY` from its
own environment on every sync.

The name (`team` here) is fixed once the connector exists: it becomes the folder of the imported
prompts. Adding a connector syncs it at once and prints the result after `First sync:`, so a wrong
key or host shows up straight away. If that sync fails, the command exits with 1 but the connector
stays added: fix it with `vigily connectors edit team`. After that the engine syncs it every five
minutes, and `vigily connectors sync team` syncs it now and prints what it imported:

```text
$ vigily connectors sync team
team: full sync, 96 ms, 5 requests: 2 prompts, 2 new versions, 2 label changes, 0 deleted upstream, 1 new conflicts
```

### Which Langfuse

`--host` is the address of the Langfuse instance. It defaults to `https://cloud.langfuse.com`,
Langfuse Cloud's EU region. Other regions and self-hosted instances work the same way:

```bash
vigily connectors add team --public-key pk-lf-1a2b3c4d --host https://us.cloud.langfuse.com
vigily connectors add team --public-key pk-lf-1a2b3c4d --host https://langfuse.internal.example.com
```

A team server refuses hosts on loopback, private, link-local and unique-local addresses, the same
check that protects notification webhooks. When Langfuse runs on the server's own network, set
`allow_private_networks = true` under `[network]` in the engine's
[`vigily.toml`](configuration.md#vigilytoml). A laptop engine has no such check.

### Other settings

| Flag | Meaning | Default |
|---|---|---|
| `--interval` | How often to poll: 60 seconds to 24 hours, written `300`, `90s`, `5m`, `1h` or `1d` | `5m` |
| `--prompt` | Import only prompts whose Langfuse name matches this glob (`*` any characters, `?` one); repeat for several | every prompt |
| `--resolve true` | Also keep each version's resolved template, with prompt references inlined | `false` |
| `--disabled` | Add it switched off: it neither syncs, polls nor accepts webhooks | on |

`vigily connectors edit team` changes any of them later, and `--enable` or `--disable` switches the
connector on or off. Settings → Connectors in the web app does the same, and shows the status and
the log described below.

## What gets imported

Each Langfuse prompt becomes a read-only vigily prompt named `langfuse/<connector>/<name>`:
Langfuse's `support/answer` imported by the connector `team` is `langfuse/team/support/answer`.
The prefix keeps imported prompts apart from prompts pushed to vigily, and from those of another
connector, so two projects with a prompt of the same name never collide.

For each version vigily keeps:

- the version number, as in Langfuse (gaps stay where versions were deleted there);
- the template, as the author wrote it, with `{{variables}}`, chat messages and placeholders; with
  `--resolve true`, also the resolved template when it differs;
- `config.model` as the model; `temperature`, `max_tokens`, `top_p`, `stop`, `seed`,
  `response_format` and `tools` as parameters; the rest of `config` as it is;
- the commit message.

The prompt's labels and tags follow Langfuse's. Langfuse's own `latest` label is left out, since
`latest` always means the newest version in vigily. A label moved in Langfuse is a label move in
vigily too, recorded in the prompt's history by `langfuse:team`; a version deleted in Langfuse is
kept, marked as deleted upstream, and loses its labels.

Imported prompts are read-only: `vigily prompts push` and label changes answer
`409 prompt_imported`. Everything else works as for any prompt: their history, diffs, links to
runs and traces, and [prompt drift](prompts.md#prompt-drift). New versions and label moves that
arrive by import are checked the same way, so moving `production` in Langfuse can send a
`prompt_drift` alert in vigily. An evaluation links to an imported version by its vigily name:

```python
p = vigily.prompts.get("langfuse/team/support/answer")  # production, else the newest version
evaluate(ds, make_target(p), evaluators, prompt=p)
```

## Syncs, status and the conflict log

The engine polls each enabled connector once per interval. A poll reads the prompts updated since
the last successful sync, less five minutes, so a change made during a sync is not missed. Once a
day it reads every prompt, which also finds versions deleted in Langfuse. It fetches only the
versions it does not have, and syncing twice never stores a version twice. Failed requests are retried with back-off, and Langfuse's
`Retry-After` is honoured.

```bash
vigily connectors sync team       # sync now, and print what changed
vigily connectors show team       # settings, secret states, the webhook path and the status
vigily connectors status          # every connector, with its newest log entries
```

What cannot be imported cleanly is written to the connector's log once, as a conflict, and
skipped; the rest of the sync goes on:

- a Langfuse name or label that breaks vigily's naming rules (a name may hold letters, digits,
  `.`, `_`, `-` and `/`);
- a prompt type other than text or chat, or a message whose content is not text;
- a name already used by a prompt pushed to vigily, or imported by another connector;
- a version whose content changed in Langfuse after vigily stored it. Versions are immutable in
  vigily, so the first content stays.

```text
$ vigily connectors status team --conflicts
team (id c9849bda5499c782)
  state: ok
  last sync: 2026-12-06 09:26 UTC (full sync, 96 ms, 5 requests: 2 prompts, 2 new versions, 2 label changes, 0 deleted upstream, 1 new conflicts)
  last success: 2026-12-06 09:26 UTC
  next sync: 2026-12-06 09:31 UTC
  imported: 1 prompts now; 2 versions, 2 label changes, 0 deleted upstream, 1 conflicts in all
    2026-12-06 09:26 UTC warning ticket summary: not imported: as langfuse/team/ticket summary it breaks vigily's naming rules (...)
```

Here the Langfuse prompt `ticket summary` has a space in its name. Once it is renamed in Langfuse,
the next sync imports it.

### When syncs fail

A sync that fails leaves the connector `retrying`. After three failures in a row it is `failing`
and raises one `connector_failed` alert (critical) for that run of failures; a successful sync
returns it to `ok`, and a later run of failures raises a new alert. `vigily connectors status` exits 1
while a connector is failing, so a monitoring job can check it too.

The alert goes through the [routing rules](notifications.md#routing-rules) like any other. To send
connector failures to the people who run the server, match the kind in a rule:

```toml
[[rules]]
name = "Connector failures"
channels = ["ops"]
[rules.match]
kinds = ["connector_failed"]
```

Add it in Settings → Notifications, or to the rules file that `vigily rules show` writes and
`vigily rules set` reads.

Sync errors name the host's scheme, host and port, never a path or the key. A 401 or 403 is not
retried: check the key pair, and that it belongs to the project you mean.

## Webhooks

Polling alone keeps prompts current within the interval. A Langfuse prompt webhook brings a change
in within seconds:

1. Find the connector's webhook path with `vigily connectors show team` (or copy the full URL in
   Settings → Connectors). The URL is the engine's public address followed by that path, such as
   `https://vigily.example.com/api/v1/connectors/<id>/webhook`. Langfuse must be able to reach it;
   a laptop engine on `127.0.0.1` is not reachable from Langfuse Cloud.
2. In Langfuse, open **Prompts**, then **Automations**, and add a webhook for prompt versions with
   that URL.
3. Langfuse shows the webhook's signing secret. Store it as the connector's webhook secret:

   ```bash
   vigily connectors edit team --webhook-secret      # asks for the value without echo
   ```

The webhook route takes no vigily token, so the signature is what it trusts. Langfuse sends
`x-langfuse-signature: t=<unix seconds>,v1=<hex>`, where the hex is the HMAC-SHA256 of the
timestamp, a full stop and the raw request body, keyed with the signing secret. The engine:

- compares the signature in constant time, and answers `401 bad_signature` when it is missing or
  wrong;
- refuses timestamps more than five minutes from its own clock, so a captured request cannot be
  replayed later;
- remembers event ids for 24 hours, and starts nothing for an id it has seen;
- answers `403` while the connector has no webhook secret, and `409` while it is disabled.

A verified event only names the prompt to sync. The content always comes from the Langfuse API
with the connector's key, so even a replayed or reordered event cannot store stale content.

To check the setup without Langfuse, sign an event yourself. The script below uses the same rule
and a made-up secret; store that secret on a test connector first:

```python
import hashlib
import hmac
import json
import os
import time
import urllib.request

secret = os.environ["WEBHOOK_SECRET"]  # the connector's webhook secret
url = os.environ["WEBHOOK_URL"]  # the engine's address and the connector's webhook path
body = json.dumps(
    {
        "id": "evt-test-0001",
        "type": "prompt-version",
        "action": "updated",
        "prompt": {"name": "support/answer", "version": 2},
    }
).encode()
t = str(int(time.time()))
sig = hmac.new(secret.encode(), f"{t}.".encode() + body, hashlib.sha256).hexdigest()
request = urllib.request.Request(
    url,
    data=body,
    method="POST",
    headers={"content-type": "application/json", "x-langfuse-signature": f"t={t},v1={sig}"},
)
with urllib.request.urlopen(request) as response:
    print(response.status, response.read().decode())
```

```text
202 {"event":"evt-test-0001","prompt":"support/answer"}
```

The engine accepted the event and synced `support/answer`; the connector's log shows the webhook
and the sync (`vigily connectors status team`). A second run of the script answers
`200 {"event":"evt-test-0001","duplicate":true}` and starts nothing.

## Traces and scores

A connector can also import the generations that used its prompts, as traces, and the scores
Langfuse holds for them. Both are off by default:

```bash
vigily connectors edit team --import-traces true --import-scores true --import-project support-bot
```

With imports on, each polling or manual sync also reads Langfuse's generations (observations of
type `GENERATION`) since the last sync, and keeps those whose prompt the connector imports. Each
becomes a span of a trace with `source: langfuse`: its name, times, status, model, token usage,
cost (as the attribute `langfuse.cost`) and a link to the imported prompt version
(`langfuse/team/support/answer@8`). The scores whose trace was imported follow as
[trace scores](http-api.md#traces): numeric scores as numbers, boolean ones as 1 or 0, categorical
ones as categories. Comments are not imported.

**Payloads.** Inputs and outputs are not even requested unless `--import-payloads true` is set, so
by default imported traces hold metadata only. With payloads, the engine applies the
[payload policy](tracing.md#payload-modes) of the project named by `--import-project`: `full`,
`truncated` (4 KiB per field) or `metadata`. Without a project it applies the strictest policy
configured, as it does for any trace whose project it does not know. Output descriptors (below)
are computed before the policy cuts or drops an output, so they exist in every mode.

**Rate limits.** Langfuse rate-limits the observation and score endpoints by plan; Langfuse Cloud's
Hobby plan allows 30 requests a minute. `--max-requests-per-minute` (20 by default) spaces those
requests evenly and caps how many one sync sends; a larger import keeps its place and continues at
the next sync, which `vigily connectors show team` reports. Prompt requests are not rate-limited
and do not count.

**How far back.** The first import starts 30 days back. Each later window starts five minutes
before the previous one ended, for data Langfuse ingests late; generations and scores are keyed by
their Langfuse ids, so reading one twice stores it once.

### Production evidence

Imported generations name a prompt version and belong to no vigily run, so they are that version's
production traffic, like traces your application sends to vigily directly. When `production` (or
another watched label) moves from version 7 to version 8, the engine compares the traces of
version 7 from the seven days before the move with those of version 8 from the seven days after:

- **scores**, when no prompt suite evaluated both versions: each score by the Mann–Whitney U test,
  with an effect size, the smallest change the comparison could detect, and Benjamini–Hochberg
  across the scores. A score with fewer than 50 scored traces in either window is `insufficient`;
- **outputs**, whatever the evaluations say: the output descriptors (length in tokens, refusals,
  JSON and schema validity, tool calls and the tools called) compared like
  [data drift](drift.md#data-drift).

A regression in production scores sends a `prompt_drift` alert, and a shift in the outputs a
warning. A verdict from traffic is observational: the two windows may hold different users, days
of the week or campaigns, and its explanation says so. Treat it as a reason to look, and confirm
with an evaluation. [Production evidence](http-api.md#prompt-drift) gives the details, and
`trace_window_days` and `min_traces` in the [prompt settings](prompts.md#tuning) change the windows
and the fewest traces.

### Notes on the Langfuse API

- **Self-hosted fallbacks.** The import reads `GET /api/public/v2/observations` and
  `GET /api/public/v3/scores`. A self-hosted Langfuse older than v3 answers 404 there; the import
  then falls back to the older `GET /api/public/observations` and `GET /api/public/v2/scores`, and
  says so in the connector's log. Langfuse Cloud removed those deprecated endpoints on 2026-11-16,
  so the fallbacks only matter for self-hosted instances.
- **Latency.** Langfuse does not document the unit of an observation's `latency` and
  `timeToFirstToken` fields. vigily uses the timestamps instead (`endTime`, and
  `completionStartTime` for the time to the first token), and falls back to those fields, read as
  seconds, only when a timestamp is missing.

## Removing a connector

```bash
vigily connectors remove team                    # keeps the imported prompts
vigily connectors remove team --delete-prompts   # deletes them too
```

Removing a connector deletes its secrets, status and log. Its prompts stay unless you ask
otherwise; they remain read-only, with their history, verdicts and links. Imported traces are
traces like any other, deleted or erased with [`vigily traces delete`](cli.md).

## Security

- The secret key and the webhook secret are write-only: no answer, page, command output or log
  shows them, and only an `admin` token can set them. The key travels only to the connector's host,
  over HTTP Basic authentication.
- Langfuse prompts may be confidential. They are stored in the repository like prompts pushed to
  vigily, and alert messages never include template text.
- The semantic prompt check, when you configure an embeddings provider, sends the text of changed
  paragraphs to that provider, imported prompts included. A prompt can be kept out of it
  ([Semantic check](prompts.md#semantic)).

[SECURITY.md](https://github.com/sayef/vigily/blob/main/SECURITY.md) lists what vigily protects
and how to report a vulnerability.
