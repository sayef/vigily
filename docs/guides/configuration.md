# Configuration and vigily.toml

Most of vigily needs no configuration: the SDK and the server agree on a repository location, and
the server serves it. A `vigily.toml` adds schedules, drift thresholds and notification settings.

## Environment variables

| Variable | Used by | Meaning |
|---|---|---|
| `VIGILY_REPO` | SDK, CLI, engine | The repository: a directory or an `s3://` URI. Default `.vigily` |
| `VIGILY_PORT` | `vigily up`, `vigily-engine` | The port, default 7600 (a free one for engines the SDK or CLI start) |
| `VIGILY_CONFIG` | `vigily up`, `vigily-engine` | The configuration file |
| `VIGILY_LOG` | CLI | Log filter, for example `info` or `vigily_server=debug` |
| `VIGILY_ADMIN_TOKEN` | `vigily-engine --mode server`, Docker | The admin token (at least 16 characters); required in server mode, never stored |
| `VIGILY_ADMIN_TOKEN_FILE` | `vigily-engine --mode server`, Docker | A file holding the admin token, instead of `VIGILY_ADMIN_TOKEN` (Docker secrets) |
| `VIGILY_SECRET_KEY` | `vigily-engine`, Docker | The key stored secrets (webhook URLs, signing keys, SMTP passwords) are encrypted with (at least 16 characters); see [Secrets](#secrets) |
| `VIGILY_SECRET_KEY_PREVIOUS` | `vigily-engine`, Docker | The key before the current one, while rotating; values stored under it are encrypted again with `VIGILY_SECRET_KEY` at start |
| `VIGILY_SECRET_KEY_FILE`, `VIGILY_SECRET_KEY_PREVIOUS_FILE` | `vigily-engine`, Docker | Files holding those keys instead (Docker secrets) |
| `VIGILY_PUBLIC_URL` | `vigily-engine` | The address people open the web app at (`--public-url`), for links in alert notifications; the engine's own address by default |
| `VIGILY_TOKEN_FILE` | `vigily up`, `vigily-engine` | Where the local token is kept; default `engines/<key>.token` in the state directory |
| `VIGILY_STATE_DIR` | `vigily up`, `vigily-engine` | vigily's state directory (engine addresses, local tokens, logs); default `~/Library/Caches/vigily` on macOS and `~/.cache/vigily` elsewhere |
| `VIGILY_URL`, `VIGILY_TOKEN` | CLI, SDK, scheduled commands | An engine's address and the token to send; the CLI and the SDK then use that engine instead of the repository's local one. Set by the scheduler for its commands |
| `VIGILY_ENGINE` | CLI, SDK | The `vigily-engine` binary to start, when it is neither beside `vigily` nor on `PATH` |
| `VIGILY_SCHEDULE`, `VIGILY_SCHEDULE_RUN`, `VIGILY_SCHEDULED_FOR` | scheduled commands | Set by the scheduler; runs the command logs link back to the schedule run |

The SDK also reads `VIGILY_PROJECT`, `VIGILY_OFFLINE`, `VIGILY_EXIT_TIMEOUT`, `VIGILY_SPOOL_AFTER`,
`VIGILY_SPOOL_MAX_MB` and `VIGILY_BUFFER_MB` ([Python SDK](python-sdk.md)).

In the Docker image `VIGILY_REPO` is `/data/repo` and `VIGILY_PORT` is 7600; the engine reads
`/data/vigily.toml` when it exists. `compose.yaml` keeps `/data` in the `vigily` volume and reads
these from your shell or a `.env` file:

| Variable | Meaning |
|---|---|
| `VIGILY_ADMIN_TOKEN` | Required: the admin token; `docker compose up` refuses to start without it |
| `VIGILY_IMAGE` | The image, default `ghcr.io/sayef/vigily:latest`; `compose.dev.yaml` builds `vigily:local` |
| `VIGILY_HOST_PORT` | The port published on `127.0.0.1`, default 7600 |
| `VIGILY_SECRET_KEY`, `VIGILY_SECRET_KEY_PREVIOUS` | Optional: the key stored secrets are encrypted with, and the one before it while rotating ([Secrets](#secrets)) |
| `VIGILY_LOG` | As above |

To keep the repository on object storage, set `VIGILY_REPO` to an `s3://` URI
in the service's `environment`. Scripts log to the container with `VIGILY_URL` and `VIGILY_TOKEN`
([Running a team server](team-server.md)).

## Tokens

Every API request needs a token, except `GET /api/v1/health`, `/api/v1/info` and
`/api/v1/auth/me` and the web app's own files. `vigily up` runs in one of two modes.

**Local mode** (the default on `127.0.0.1`): one user on this machine. vigily keeps a random
128-bit token per repository in a file only you can read (`--token-file`, default
`engines/<key>.token` in the [state directory](cli.md#the-state-directory)), the same one each
start, and prints a link with it:

```text
Open http://127.0.0.1:7600/?token=... (Ctrl-C to stop)
```

Opening the link once stores the token in an HttpOnly, SameSite=Strict cookie and loads the page
without it. Scripts send it as `Authorization: Bearer <token>`; the SDK's span exporter reads it
from `VIGILY_TOKEN`. vigily still answers only requests addressed to `localhost`, `127.0.0.1` or
`[::1]`, against DNS rebinding. A request that uses the cookie to change something must come from
vigily's own pages (its `Origin` must match); a bearer token needs no such check.

**Server mode** (the default on any other address, or `--mode server`): a shared engine. It refuses
to start without `VIGILY_ADMIN_TOKEN` (or `VIGILY_ADMIN_TOKEN_FILE`), which opens everything and is
read from the environment only. `--insecure-no-auth` starts without any checks instead, for an
engine behind your own access control. People sign in on the web app with a token
(`POST /api/v1/auth/session`; the cookie is `Secure` behind HTTPS, also when a proxy sets
`X-Forwarded-Proto: https`).

Further tokens carry scopes, and are created by an admin:

| Scope | Allows |
|---|---|
| `read` | Every read: runs, charts, datasets, results, schedules, drift, alerts, traces |
| `ingest` | Writing: runs and points (`/api/v1/ingest`), results, features, dataset commits, spans (also OTLP at `/v1/traces`) |
| `admin` | Everything, including edits in the web app (names, tags, labels, baselines, alerts), deleting runs and traces, starting schedules, storage administration and tokens |

A script that logs runs and reads them back needs `read` and `ingest`.

```bash
curl -s -X POST http://vigily.example/api/v1/auth/tokens \
  -H "Authorization: Bearer $VIGILY_ADMIN_TOKEN" -H 'Content-Type: application/json' \
  -d '{"name": "nightly-evals", "scopes": ["read", "ingest"]}'
```

The answer holds the token (`vgy_...`) once; vigily stores only its SHA-256, as a record
`auth/token/<id>` in the repository, with its name, scopes, creation time, who created it, when it
was last used and an optional `expires_at` (UTC microseconds). `GET /api/v1/auth/tokens` lists
them and `DELETE /api/v1/auth/tokens/<id>` revokes one. Labels record who entered them (`local`,
`admin` or `token:<name>`), and the audit export shows it.

Scheduled commands get `VIGILY_URL` and, when the engine checks tokens, a `VIGILY_TOKEN` with the
`read` and `ingest` scopes that is held in memory, expires with the attempt and is revoked when the
command exits.

## Secrets

Notification channels need secrets: webhook URLs, signing keys, SMTP passwords. vigily stores them
encrypted in the repository, as records `secret/<name>`, and never returns a value: the API and the
web app show only where a secret comes from (`stored`, `env:<NAME>` or `none`), its last four
characters, who changed it and when.

Each value is encrypted with XChaCha20-Poly1305 under a 256-bit key derived with BLAKE3 from
`VIGILY_SECRET_KEY`, with a random nonce per value and the secret's name bound to it, so a value
copied to another name does not decrypt.

- **Local mode** without `VIGILY_SECRET_KEY`: the engine generates a key in
  `engines/<key>.secret-key` in the state directory (0600), so storing secrets needs no setup.
  When `VIGILY_SECRET_KEY` is set later, that file's key still opens what it encrypted.
- **Server mode** needs `VIGILY_SECRET_KEY` (or `VIGILY_SECRET_KEY_FILE`) to store values; without
  it, storing is refused with `409 secret_key_missing`, and channels can read secrets from the
  engine's environment instead (`env:NAME`).

```bash
echo "VIGILY_SECRET_KEY=$(openssl rand -hex 32)" >> .env   # keep it with the admin token
```

**Rotating the key.** Start the engine with the new key in `VIGILY_SECRET_KEY` and the old one in
`VIGILY_SECRET_KEY_PREVIOUS`. At start, every value the old key opens is encrypted again with the new
one; after that start the old key can go. Values that neither key opens are named in a warning at
start and shown as `undecryptable` until they are stored again.

`vigily secrets status` (or `GET /api/v1/secrets`) shows the key's status and the state of every
secret; `PUT /api/v1/secrets/<name>` with `{"value": "..."}` stores one, and an empty value removes
it. Channel secrets are set with the channel, in the web app or with `vigily channels add|edit`,
which ask for values without echo ([Alert notifications](notifications.md#secrets)). Every change to
a secret is in the audit trail (`GET /api/v1/audit`, admin) with who made it, never the value.

## vigily.toml

`vigily up` reads `./vigily.toml` when it exists, or the file given with `--config`. Relative paths
in it resolve against the file's directory. Unknown keys are errors, so a typo does not silently
disable a setting.

```toml
[[schedule]]
name = "nightly-intents"                 # unique; letters, digits, -, _ and .
description = "Score both intent classifiers on the latest dataset"
cron = "0 2 * * *"                       # minute hour day month weekday
timezone = "Europe/Berlin"               # IANA name; default UTC
command = ["uv", "run", "--no-sync", "python", "evals/nightly.py"]
workdir = "."                            # relative to this file
env = { EVAL_SAMPLE = "500" }            # added to the server's environment
timeout = "15m"                          # default 1h
retries = 1                              # default 0
retry_delay = "2m"                       # default 1m
missed = "run_once"                      # or "skip" (default): runs missed while the server was down
enabled = true
keep_runs = 200                          # newest runs kept for this schedule
keep_days = 90                           # and none older than this
keep_output = 50                         # captured output kept for the newest runs
prompt = "support/answer"                # optional: also started once per new version of the prompt

[alerts]
webhook = "https://hooks.example.com/vigily"   # deprecated: a read-only webhook channel

[network]
allow_private_networks = false           # server mode: allow webhooks, connectors and the embeddings provider at internal addresses

[prompts]
embedding_cache = 20000                  # vectors the semantic prompt check keeps, least recently used out first

[drift]
alpha = 0.01                             # each score's own p-value must be below this
min_effect = 0.02                        # smallest drop that counts, unless the evaluator declares one
q = 0.10                                 # false discovery rate across a run's scores and features
segment_by = ["language"]                # item metadata keys every score is also compared by

[tracing]                                # see the LLM tracing guide
payloads = "truncated"                   # "full", "truncated" (default) or "metadata"
max_field_bytes = 4096                   # per field in truncated mode
currency = "EUR"                         # of the price table; default USD

[tracing.prices."example-large"]         # an example, not real prices: per million tokens
input = 2.50
output = 10.00
cached_input = 1.25                      # default: the input price

[tracing.projects.support-bot]           # per project (the run's experiment)
payloads = "metadata"
```

Durations take `s`, `m`, `h` and `d`. Cron expressions are evaluated in the schedule's time zone
and stored in UTC, so a 02:00 schedule stays at 02:00 local time across daylight-saving changes;
an expression that can never fire (such as 30 February) is rejected at start.

`[alerts] webhook` still works, but is deprecated: the engine serves it as the read-only
notification channel `config` (a webhook channel marked default, posting the `vigily.alert/1`
[document](http-api.md#the-webhook-document), whose `event` and `alert` fields keep their earlier
meaning), and says so at start. Add a webhook channel instead (`vigily channels add NAME --kind
webhook --default`), and remove the line. [Alert notifications](notifications.md) covers channels
and routing rules.

`[network] allow_private_networks`: an engine in server mode resolves each Slack, Teams,
Discord and webhook target, each connector's host and the embeddings provider's host, and refuses to connect when it points at a loopback, private (10/8,
172.16/12, 192.168/16), shared (100.64/10), link-local (169.254/16, fe80::/10) or unique-local
(fc00::/7) address, so channels made through the API cannot reach the engine's own network. It
then connects to the addresses it checked and follows no redirects. Set this to `true` when
alerts go to internal services, a connector reads a self-hosted Langfuse on an internal network, or
the semantic prompt check uses an embeddings server on the engine's own network.
A local engine allows any address, and so does `[alerts] webhook`, which only the operator can set.
The setting was called `[notifications] allow_private_networks` in earlier releases; that name
still works, and the engine logs a warning asking to move it.

`[prompts] embedding_cache` (100 to 10 000 000, default 20 000) caps the embedding vectors the
[semantic prompt check](http-api.md#prompt-drift) caches, every model together; above it the least
recently used go first. The provider itself is set in the prompt settings, not in this file.

See [scheduled evaluations](scheduled-evals.md) for what a schedule may run and how it is contained,
and [drift methods](drift.md) for what `alpha`, `min_effect` and `q` control.
