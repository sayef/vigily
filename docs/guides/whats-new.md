# What's new

## 0.1.0-beta.4: schedule and shutdown fixes

A small release on top of 0.1.0-beta.3.

- **The prompt page shows what linked schedules did** for each version: started, pending,
  superseded by a later version, first version or not started, with a link to the run.
- **Schedules never overlap themselves.** A manual start while a schedule waits to retry a failed
  attempt is refused with 409 and says when the next attempt starts, and a cron fire is skipped
  while a run started by hand or for a prompt version is still going.
- **A stop right after start is graceful.** The engine listens for SIGTERM before it reports ready,
  so a supervisor or `docker stop` that stops it at once no longer kills it.
- **Storage** moves to kv0 0.1.0-beta.4. Repositories open unchanged.

## 0.1.0-beta.3: prompts and prompt drift

vigily now keeps prompts next to the evaluations that measure them. A prompt registry holds
immutable versions and labels such as `production`, pushed from Python (`vigily.prompts.push`) or
the command line (`vigily prompts push`), and runs, evaluations and traces record the version they
used. Each new version, and each move of a watched label, gets a verdict:

- **how much changed**: structure (variables, messages, output format, tools), text (the share of
  words that changed), parameters (model, temperature, `max_tokens`) and, once you configure an
  embeddings provider, meaning;
- **whether it got worse**: the evaluations of both versions, compared item by item with the tests
  of behaviour drift, per segment such as language; and the production traces of both versions
  around a label move, their scores and output descriptors (length, refusals, JSON validity, tool
  calls).

`vigily prompts diff` prints a verdict and exits non-zero on a moderate or major change, so CI can
gate on it, and changes that matter send a `prompt_drift` alert. A schedule can name the prompt it
evaluates and then runs for each new version; while it is busy, the newest version waits its turn. Prompts kept in Langfuse are imported read-only
by a connector, with an optional import of their generations and scores. The web app has a
**Prompts** page, a side-by-side diff, and Settings → Connectors and → Prompts. See
[Prompts](prompts.md) and [Connecting Langfuse](langfuse.md).

Drift alerts are also fewer and better founded. A run's scores are judged together, corrected by
Benjamini–Hochberg; pass/fail scores use McNemar's test; a run whose comparison could not have
found a drop of the minimum effect is `insufficient` instead of stable; evaluators can declare a
score's direction, minimum effect and whether it is a gate; routing rules can wait for drift to
persist (`consecutive`); and a CUSUM finds slow drift that no single run shows. See
[Drift methods](drift.md).

What to do when upgrading:

- **Repositories open unchanged.** Repositories written by 0.1.0-beta.2 need no migration; prompts,
  connectors and verdicts are new records next to the existing ones.
- **Upgrade the `vigily` command with the engine.** This release adds the alert kinds
  `prompt_drift` and `connector_failed`. The `vigily` command of 0.1.0-beta.2 fails to read routing
  rules that name one of them (`vigily rules list` and `show`), and its typed Rust client fails to
  read an alert list that holds one. From this release on, clients read
  alert kinds they do not know as `unknown`, so later kinds will not break them; `vigily rules
  set` still refuses kinds it does not know. The Python SDK reads alerts as plain JSON and is not
  affected.
- **`[notifications] allow_private_networks` is now `[network] allow_private_networks`**, since it
  also covers connector hosts and the embeddings provider. The old name still works, and the engine
  logs a warning when it reads it; move the setting when convenient.
- **New fields in API answers are optional.** Drift verdicts, suites, features and alerts gain
  fields such as `p_adjusted`, `effect_size`, `mde`, `insufficient`, `trend` and `prompt`; every
  one may be absent, so a client written against 0.1.0-beta.2 keeps reading the answers it reads
  today. `GET /api/v1/info` lists the new capabilities `prompts` and `connectors`, and the error
  codes `prompt_imported` and `bad_signature` are new.
- **Expect fewer drift alerts.** With several scores per run, a chance result on one of them no
  longer raises an alert; `[drift] q` (0.10) sets the false discovery rate. Pass/fail scores move
  from the signed-rank test to McNemar's test, so their p-values change. Built-in evaluators now
  declare that higher is better; declare it for your own with `higher_is_better`.
- **Schedules keep five-field cron.** The cron library moved to croner 5, which accepts seconds and
  years by default; vigily keeps the five-field syntax it documents (minute, hour, day, month,
  weekday), and refuses a seconds or a year field as before. Nothing to change in `vigily.toml`.
- **The semantic prompt check is off.** No prompt text leaves the engine until an `admin` token
  names an embeddings provider in the prompt settings.

## 0.1.0-beta.2: alert notifications

Alerts now reach people where they work. Each engine keeps several named notification channels:
Slack, Microsoft Teams, Discord, a generic webhook (signed with HMAC-SHA256 so the receiver can
check it came from vigily) and e-mail over SMTP. Routing rules decide which alerts go to which
channels by kind, severity and experiment, suite or schedule name. Deliveries are retried, rate
limited per channel and logged per alert. Channels, rules and secrets are managed in the web app
(Settings → Notifications) and with `vigily channels`, `vigily rules` and `vigily secrets`.
See [Alert notifications](notifications.md).

Storage moved from Lance to [moraine](https://github.com/sayef/moraine), through kv0: a repository
is now one database of Delta Lake tables (Parquet files and a commit log) in a directory or an S3
bucket. Nothing changes in the web app, the API, the SDK or the command line.

What to do when upgrading:

- **Recreate your repositories.** This version cannot open a repository written by 0.1.0-beta.1 or
  earlier; the engine stops with an error that says so and leaves the old repository as it is. I
  chose not to ship a migration while vigily is in beta: keep what you need with the release that
  wrote it, then start with a new location. See
  [Upgrading an earlier repository](storage.md#upgrading-an-earlier-repository).
- **Object storage:** S3 works in every build. Google Cloud Storage and Azure are not supported
  until the storage engine adds them; stay on 0.1.0-beta.1 if a repository lives there. S3
  credentials come from the `AWS_*` environment variables, not from AWS profiles or SSO sessions.
- **Team servers:** set `VIGILY_SECRET_KEY` (or `VIGILY_SECRET_KEY_FILE`) before starting the new
  version. Channel secrets such as webhook URLs and SMTP passwords are stored encrypted with it; keep
  the key with your backups. Without it the engine still starts but refuses to store secret values.
  A laptop engine generates its own key.
- **`[alerts] webhook` in vigily.toml** keeps working as a read-only channel named `config`, but it
  is deprecated: add the same URL with `vigily channels add NAME --kind webhook` and remove the
  setting.
- **Webhook targets on internal addresses** are refused on a team server unless
  `[notifications] allow_private_networks = true` is set.

## 0.1.0-beta.1: one engine, thin clients
In 0.1.0-beta.1 one process, the engine (`vigily-engine`), owns a repository's storage. The web
app, the `vigily` command and the Python SDK are its clients and talk to it over HTTP. Before, the
SDK wrote to storage inside the training process, and `vigily up` served the same files. This page
lists what changes for each kind of user. Repositories open unchanged: there is no storage format
change and nothing to migrate.

### Python SDK

- **Install.** `pip install vigily` is now a pure-Python wheel of about 60 kB with no
  dependencies, instead of an 80 MB native extension. On a laptop, `pip install 'vigily[local]'`
  also installs the engine, which the SDK starts in the background when no engine serves the
  repository. Without it, install `vigily-engine` with the [install script](../getting-started.md)
  or point the SDK at a running engine.
- **Your code does not change.** `Run`, `Repo`, `Dataset`, `evaluate`, the evaluators, tracing and
  `log_features` keep their signatures. `Run(repo=...)` and `VIGILY_REPO` still pick the
  repository; the SDK finds or starts its engine.
- **Team servers.** `VIGILY_URL` and `VIGILY_TOKEN` (or `vigily.configure(url=..., token=...)`)
  send runs to an engine elsewhere, such as a [team server](team-server.md). The token needs the
  `read` and `ingest` scopes. No engine is started then.
- **Writes are sent in the background.** `Run()` and `track()` never wait for the network; steps
  and timestamps are assigned in your process. `Run.finish()` no longer waits for storage. Call
  `vigily.flush()` when another process must see the data right away; `Repo` reads flush first.
- **When the engine is unreachable,** the SDK retries and, after two minutes, keeps batches in a
  spool on disk; they are sent when the engine is back, or with `vigily sync`. At exit it finishes
  the runs it started and sends what is queued for up to 30 seconds (`VIGILY_EXIT_TIMEOUT`).
- **Deleted runs.** When a run is deleted in the web app while a script logs to it,
  `RunDeletedError` is raised by the next call after the engine reported it, not by the call that
  raced with the delete.
- **`__system__.git.commit`** now holds the commit hash; the branch is `__system__.git.branch`.

New: `vigily.configure(url, token, project, offline)`, `vigily.flush(timeout)`, `Repo(url=...)`,
`Repo.results(run_id)` and `vigily.tracing.export(spans)`. The environment variables are listed in
the [Python SDK guide](python-sdk.md).

### Command line

- **`vigily up` runs the engine** (`vigily-engine`) in the foreground with the same options. The
  release archive and the install script install both binaries.
- **Other commands are clients.** `vigily runs`, `optimize`, `schedules`, `traces delete` and
  `runs purge` use the repository's engine, starting one in the background when none runs, or the
  engine at `--url` (`VIGILY_URL`) with `--token` (`VIGILY_TOKEN`).
- **`vigily schedules`** lists the engine's schedules; `--config` moved to `vigily up`.
  `vigily schedules run NAME` starts the run on the engine and follows it until it is done.
- **New commands:** `vigily status`, `stop`, `open`, `env`, `sync`, `tokens list|create|revoke` and
  `token rotate`. See the [command line guide](cli.md).
- **Engines started in the background** stop after 30 idle minutes; `vigily up` never does. Their
  address, token and log live in the state directory (`~/.cache/vigily`, or
  `~/Library/Caches/vigily` on macOS; `VIGILY_STATE_DIR`).

### Sign-in and tokens

Every request now needs a token (except health, info and `auth/me`).

- **Local mode** (`vigily up` on `127.0.0.1`, the default): the engine keeps a random token per
  repository and prints a link that signs the browser in. `vigily env` prints `VIGILY_URL` and
  `VIGILY_TOKEN` for scripts that call the API.
- **Server mode** (any other address, and Docker): the engine refuses to start without
  `VIGILY_ADMIN_TOKEN`. Create tokens for people and scripts with `vigily tokens create NAME
  --scope read --scope ingest`; `ingest` alone cannot read. See [Tokens](configuration.md#tokens).

### Docker

- The image's entry point is `vigily-engine`, and its command `--host 0.0.0.0 --mode server`. If
  you passed arguments to the old `vigily up` entry point, pass engine options instead (for
  example `--config /data/vigily.toml`).
- `VIGILY_ADMIN_TOKEN` is required; the container exits without it.
- `compose.yaml` keeps the data in the `vigily` volume only. `VIGILY_DATA`, `VIGILY_UID`,
  `VIGILY_GID` and `VIGILY_SERVER_REPO` are gone: scripts no longer share a directory with the
  container but log over HTTP:

  ```bash
  docker compose exec vigily sh -c \
    'vigily --url http://127.0.0.1:7600 --token "$VIGILY_ADMIN_TOKEN" tokens create train --scope read --scope ingest'
  VIGILY_URL=http://localhost:7600 VIGILY_TOKEN=vgy_... python train.py
  ```

  If you kept the data in a directory with `VIGILY_DATA`, copy it into the volume once, with the
  engine stopped:

  ```bash
  docker run --rm -v "$PWD/vigily-data":/from:ro -v vigily_vigily:/data debian:bookworm-slim \
    sh -c 'cp -a /from/. /data/ && chown -R 10001:10001 /data'
  ```
- `docker stop` now shuts the engine down cleanly; Compose gives it 30 seconds.

### HTTP API clients

- **Routes move to `/api/v1`.** The old `/api/...` paths still answer as aliases, with a
  `Deprecation: true` header and a `Link` to the new path. **They will be removed before 0.1.0**;
  move to `/api/v1` now. OpenTelemetry's `POST /v1/traces` stays where it is.
- **Errors** on `/api/v1` are `{"error": {"code", "message", "position"?}}` with a stable `code`;
  the aliases keep the old `{"error": "..."}`.
- **Tokens** are required: `Authorization: Bearer <token>`.
- New routes cover everything the SDK and the CLI do, including writes (`POST /api/v1/ingest`),
  tokens and storage administration. The [HTTP API reference](http-api.md) lists them with their
  scopes.

### Older SDKs next to an engine

An SDK from an earlier development build still writes to storage directly. It can keep doing so next to a
running engine, which picks up its runs on the next refresh, but this is deprecated: upgrade the
SDK so that the engine is the only writer.
