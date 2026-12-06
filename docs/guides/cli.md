# Command line

```text
vigily up                 serve the web app, the API, the schedules and the drift monitor
vigily status             whether an engine serves the repository, and where
vigily stop               stop the repository's local engine
vigily open               print the sign-in link and open it in a browser
vigily env                print VIGILY_URL and VIGILY_TOKEN as shell exports
vigily sync               send what the Python SDK left in its offline spool
vigily runs               list runs in a terminal, newest first
vigily runs purge         erase deleted runs (and deleted traces) from storage
vigily traces delete      delete traces by id; --erase also erases them
vigily schedules          list the engine's schedules, or run one now
vigily optimize           compact storage and build the metrics index
vigily tokens             list, create or revoke access tokens
vigily token rotate       replace the local engine's token
vigily channels           list, add, edit, remove or test notification channels
vigily rules              list, show or set the alert routing rules
vigily secrets status     the encryption key and the state of every secret
vigily prompts            list, push, show, label, diff prompt versions; history, calibration
vigily connectors         list, add, edit, show, sync, status or remove Langfuse connectors
```

`vigily` is a client: every command but `up` talks to the engine that serves the repository over
HTTP, and the binary contains no storage code. Global options:

| Option | Default | |
|---|---|---|
| `--repo`, `-r` | `VIGILY_REPO`, then `./.vigily` | A directory or an object-store URI such as `s3://bucket/prefix` |
| `--url` | `VIGILY_URL` | An engine's address, such as a team server; the repository's local engine is not used or started then |
| `--token` | `VIGILY_TOKEN` | The token to send; a local engine's own token by default |

Without `--url`, a command finds the repository's engine through its file in the
[state directory](#the-state-directory). When none runs, it starts one in the background
(`vigily-engine --detach`, found beside `vigily`, on `PATH`, or at `VIGILY_ENGINE`), waits for it
(at most 30 seconds) and uses it; that engine stops after 30 idle minutes. Commands that only read
or change an existing repository refuse to start an engine for a directory that does not exist:
`vigily runs` on an empty directory says there is no repository. `vigily status` and `vigily stop`
never start one.

Exit codes: 0 on success, 1 on an error (the engine's message is printed), 2 for bad options.

## vigily up

| Option | Default | |
|---|---|---|
| `--host` | `127.0.0.1` | Anything but a loopback address serves every host name |
| `--port`, `-p` | `7600` | Also `VIGILY_PORT` |
| `--config` | `./vigily.toml` if present | Schedules, alert webhook, drift thresholds; also `VIGILY_CONFIG` |
| `--optimize-every` | `15m` | How often storage is optimized in the background; at least `1m` |
| `--optimize-at-start` | off | Also optimize before serving: indexed charts from the first request, about 3 s slower start-up and more memory at once |
| `--no-optimize` | off | Never optimize in the background |
| `--mode` | `local` on a loopback address, else `server` | `local`: the repository's token; `server`: needs `VIGILY_ADMIN_TOKEN` and accepts scoped tokens |
| `--token-file` | `engines/<key>.token` in the state directory | Where local mode keeps its token; also `VIGILY_TOKEN_FILE` |
| `--insecure-no-auth` | off | Check no tokens at all, for an engine behind your own access control |

In local mode `vigily up` prints a link with the repository's token; opening it signs the browser
in. On localhost the server also checks the `Host` header against DNS rebinding. See
[Tokens](configuration.md#tokens) for both modes and scoped tokens. `VIGILY_LOG` sets the log
filter, for example `VIGILY_LOG=vigily_server=debug`.

One engine serves a repository on a machine: a second `vigily up` on the same repository exits
with code 3 and names the address the first one serves. Ctrl-C and SIGTERM (`kill`,
`docker stop`) let open requests finish and write out everything held in memory before exiting.

## vigily-engine

`vigily up` runs the engine in the foreground; the same server is also its own binary,
`vigily-engine`, with the flags of `vigily up` plus:

| Option | Default | |
|---|---|---|
| `--repo`, `-r` | `VIGILY_REPO`, then `./.vigily` | The repository |
| `--state-dir` | `VIGILY_STATE_DIR`, else `~/Library/Caches/vigily` on macOS and `~/.cache/vigily` elsewhere | Where engines note their address and keep their token and log |
| `--detach` | off | Start in the background, print the address once it answers, and return |
| `--idle-timeout` | `30m` with `--detach`, else never | Stop after this long without requests, runs that showed a sign of life in the last 10 minutes, or enabled schedules; `0s` never stops |
| `--check-config FILE` | | Check a configuration file and exit: 0 when valid, 1 with the problem |

A background engine takes any free port when its own is taken. Exit codes: 0 after a clean stop, 1
on an error, 2 for bad flags, 3 when another engine already serves the repository.

### The state directory

```text
engines/<key>.json    address, process id, version, mode and token of the running engine (0600)
engines/<key>.lock    held by the engine while it runs
engines/<key>.token   the repository's local token, the same each start (0600)
engines/<key>.log     output of an engine started with --detach
```

`<key>` is the first 16 hex digits of the SHA-256 of the repository's location (an absolute path
with symbolic links resolved, or the URI). The directory is created private (0700). The JSON file
is written once the engine listens and removed when it stops; a file whose lock nobody holds is
left over from a crash and ignored. A token kept by an earlier release under `tokens/` is moved
here on the first start.

## vigily runs

```bash
vigily runs "exp:cifar10 status:finished" --sort metric:min:loss[val] -n 10
```

The query is the same language as the web app's filter (see below). `--sort` takes `run:name`,
`param:<key>` or `metric:<last|min|max>:<metric>`; `--desc` reverses it.

## vigily runs purge

Erases runs deleted in the web app from storage, with their traces, prints what it removed, and
names any storage tag that blocks it (`--force` deletes such tags). It runs a full optimize first,
so traces deleted without a run and trace rows moved under a run are erased as well; on a large
repository that takes as long as `vigily optimize`, and it may overlap a running server's
background optimize (see [deleting and erasing](tracing.md#deleting-and-erasing)). Deleting only hides runs; see
[deleting is not erasing](storage.md#deleting-is-not-erasing-purge) for what purge does and does
not reach.

## vigily traces delete

```bash
vigily traces delete 4bf92f3577b34da6a3ce929d0e0e4736            # hide it
vigily traces delete 4bf92f3577b34da6a3ce929d0e0e4736 --erase    # and erase it from storage
```

Deletes traces by id, for traces not linked to a run (those go with their run). `--erase` then
compacts and purges as `vigily runs purge` does; see
[tracing and personal data](tracing.md#deleting-and-erasing).

## vigily schedules

```bash
vigily schedules                       # the engine's schedules, with the next fire time
vigily schedules run nightly-intents   # run one now on the engine and follow it
```

The schedules are those of the engine's configuration (`vigily up --config`). `run` starts the
schedule on the engine, with the same timeout, retries and output capture as a scheduled run,
prints each attempt as it ends, and exits 1 unless the last attempt succeeded. It needs an admin
token (a local engine's own token is one); see [the security model](scheduled-evals.md#security-model).

A schedule never overlaps itself, so `run` refuses while a run is in progress, including the delay
between a failed attempt and its retry, and says which:

```text
error: schedule nightly-intents is waiting to retry: attempt 1 failed (run 00001796522400000000-1-3f9c2a1e) and attempt 2 starts at 2026-12-06 02:07:00 UTC; start it again once that run ends
```

## vigily status, stop, open, env

`vigily status` prints the engine's address, version, mode, process and how it was started, and
exits 1 when no engine serves the repository. `vigily stop` sends the local engine SIGTERM and waits
until it has flushed and exited. `vigily open` prints the link that signs a browser in (with the
local token) and opens it when a desktop is available (`--no-browser` only prints it).
`vigily env` prints `export VIGILY_URL=...` and `export VIGILY_TOKEN=...` for scripts:

```bash
eval "$(vigily env)"
```

## vigily sync

When the Python SDK cannot reach its engine, it keeps batches in a spool in the
[state directory](#the-state-directory) (`spool/<writer>/`, gzip-compressed NDJSON readable by you
only) and sends them itself once the engine answers again. `vigily sync` sends what processes left
there when they exited, to the engine they were meant for: the repository's local engine (started
when needed), or the engine at `--url`:

```bash
vigily sync                                   # spooled for ./.vigily's engine
vigily --url https://vigily.example.com sync  # spooled for a team server (with VIGILY_TOKEN)
vigily sync --dry-run                         # list what would be sent
```

Files are sent in the order they were written and removed once the engine has taken them; every
batch keeps its writer and sequence number, so a batch the process had already sent is stored once.
Operations for runs deleted meanwhile are left out with a message. Spool directories of processes
that still run are skipped (they send their own), and those meant for other engines are listed. It
exits 1 when the engine cannot be reached or refuses a batch; the rest stays in the spool.

## vigily tokens, vigily token rotate

```bash
vigily tokens list
vigily tokens create nightly-evals --scope read --scope ingest --expires-in 90d
vigily tokens revoke 3f9c0d1e2a4b5c6d
vigily token rotate
```

Access tokens carry the scopes `read`, `ingest` and `admin` (see [Tokens](configuration.md#tokens));
`create` prints the token once. An SDK or script that logs runs needs `read` and `ingest`.
`token rotate` replaces a local engine's own token: the old link, cookie and exported
`VIGILY_TOKEN` stop working, and the new link is printed.

## vigily channels

```bash
vigily channels list
vigily channels add ml-alerts --kind slack --default          # asks for webhook_url, not shown
vigily channels add bridge --kind webhook --secret signing_key   # asks for url and signing_key
vigily channels add ml-alerts --kind slack --env webhook_url=SLACK_WEBHOOK_URL
printf '%s\n' "$URL" | vigily channels add ml-alerts --kind slack --stdin
vigily channels edit ml-alerts --per-minute 10 --default false
vigily channels edit bridge --secret url --remove-secret signing_key
vigily channels test ml-alerts
vigily channels remove bridge
```

Notification channels of the kinds `slack`, `teams`, `discord`, `webhook` and `email`
([Alert notifications](notifications.md) has the setup of each). Channels are named by id or name.
Secret values are never arguments: `add` asks for the required one without echo, `--secret FIELD`
asks for another, and `--stdin` reads them from standard input instead, one line per value in the
order `webhook_url` or `url`, `signing_key`, `password`. `--env FIELD=NAME` makes the engine read a
secret from its own environment variable instead of storing it. Output shows a secret only as its
state (`stored …abcd`, `env NAME`, `not set`). E-mail channels take `--host`, `--port`,
`--security starttls|tls|none`, `--username`, `--from` and `--to` (repeat it); every kind takes
`--burst` and `--per-minute`. `edit` changes only what it is given. `test` sends one test alert
and exits 1 when it fails, with the reason. Changing channels needs an admin token.

## vigily rules

```bash
vigily rules list
vigily rules show > rules.toml         # or --json
vigily rules set rules.toml            # TOML, or JSON for a .json file; - reads standard input
```

`show` writes the routing rules with their version and channel names; `set` replaces the rules
with a file's. With no rules yet, `show` writes the version and a commented example, so
`[[rules]]` tables can be appended to the file. When the file has a version and the rules were
saved since, nothing is saved and the command says so. See
[Routing rules](notifications.md#routing-rules).

## vigily secrets status

Prints where the encryption key comes from (`VIGILY_SECRET_KEY`, a key the local engine generated,
or none, with how to set one), whether a previous key is set for rotation, and each channel
secret's state, who changed it and when. Values are never printed; undecryptable ones are flagged
([The encryption key](notifications.md#the-encryption-key)).

## vigily prompts

```bash
vigily prompts list [--folder support] [--tag TAG]
vigily prompts push support/answer --file answer.toml [--label staging] [-m "Shorter answers"]
vigily prompts show support/answer [--version 3 | --label staging]
vigily prompts label support/answer 3 production
vigily prompts history support/answer
vigily prompts diff support/answer [FROM] [TO] [--json]
vigily prompts calibrate support/answer [--json]
vigily prompts embeddings [--calibrate] [--json]
```

The prompt registry ([Prompts](http-api.md#prompts) describes the model, and the
[prompts guide](prompts.md) shows it in use). `push` reads a version
from a `.toml` or `.json` file with `template` and, optionally, `model`, `params`, `config`,
`commit_message` and `tags`; `-m` replaces the file's commit message, and `--label` (repeat it)
points labels at the pushed version. A text prompt's template is a string; a chat prompt's is a
list of messages and placeholders:

```toml
model = "example-model"
commit_message = "Shorter answers"
tags = ["support"]

[params]
temperature = 0.2

[[template]]
role = "system"
content = "You answer questions about {{product}}. Keep answers under 80 words."

[[template]]
placeholder = "history"

[[template]]
role = "user"
content = "{{question}}"
```

When the file's content equals the newest version, `push` says so and makes no version; labels
still move to it. `show` prints the version labelled `production` (else the newest), with its
model, parameters, variables, author and template; `--label latest` is the newest version.
`label` moves a label and says where it pointed before. `history` lists the versions newest first
with their labels and the template lines each added and removed, then the label moves. For a
prompt with [linked schedules](scheduled-evals.md#schedules-that-evaluate-a-prompt), `push` adds
what they did for the version, such as `Linked schedules (first_version): No earlier version to
compare, so no linked schedule started.`, and `history` adds a LINKED column (`started`,
`pending`, `superseded by v4`, `first version` or `not started`). Pushing and
labelling need a token with `ingest`; reading needs `read`. A push may start the repository's
engine, like `vigily schedules`; the other commands need an existing repository.

`diff` prints a unified diff of the two templates (per message, three lines of context) and the
drift verdict: the summary, each check's level and evidence, and the explanation
([Prompt drift](http-api.md#prompt-drift) describes the checks). Without versions it compares the
newest version with the one `production` points at, else with the version before. Its exit code
gates CI:

| Exit code | Verdict |
|---|---|
| 0 | `unchanged`, `cosmetic` or `minor` |
| 3 | `moderate` |
| 4 | `major`, or a behavioural `regressed` |

```bash
vigily prompts push support/answer --file answer.toml --label staging
vigily prompts diff support/answer || [ $? -lt 4 ]   # fail the job on a major change only
```

When both versions were evaluated in a prompt suite, the table adds a `behaviour` row with each
score's means and verdict, and the summary states the evidence.

`calibrate` lists the token distance and text level of every step of the prompt's history, the
quantiles of the distances that changed the text, and the thresholds in force, so they can be set
from how the team edits (per prompt, in `PUT /api/v1/prompts/settings`).

With an embeddings provider configured, `diff` adds a `semantic` row: the mean and largest
distance, the section that moved most and the model. `embeddings` shows whether the semantic check
is on, the provider and model, the state of its key (never the key), the model's calibration, the
thresholds in force and the vector cache; `--calibrate` (admin) calibrates the model again first,
which calls the provider.

## vigily connectors

```bash
vigily connectors add team --public-key pk-lf-... [--host https://cloud.langfuse.com] \
    [--interval 5m] [--resolve true] [--prompt 'support/*'] [--webhook-secret] [--stdin] \
    [--import-traces true] [--import-scores true] [--import-payloads false] \
    [--import-project support-bot] [--max-requests-per-minute 20] [--disabled]
vigily connectors list
vigily connectors show team
vigily connectors sync team
vigily connectors status [team] [--conflicts] [-n 20]
vigily connectors edit team [--secret-key] [--webhook-secret | --remove-webhook-secret] \
    [--interval 10m] [--enable | --disable]
vigily connectors remove team [--delete-prompts]
```

Connectors import prompts from a Langfuse project ([Connectors](http-api.md#connectors) describes
the sync; [Connecting Langfuse](langfuse.md) is the guide). `add` asks for the project's secret key without echo, and for a webhook secret with
`--webhook-secret`; `--stdin` reads them from standard input instead, one line each, and
`--env secret_key=LANGFUSE_SECRET_KEY` lets the engine read the key from its own environment.
There is no flag that takes a secret value. `add` then runs the first sync and prints its counts,
so a wrong key or host shows at once; it exits 1 when that sync fails, with the connector added.
`--disabled` adds it switched off, without a sync. `--interval` takes seconds or `90s`, `5m`,
`1h`, `1d` (60 seconds to one day). Imported prompts are named `langfuse/team/<name>` and
are read-only. `sync` runs a sync now and prints its counts; it exits 1 when the sync fails.
`show` prints the settings, each secret's state (never its value), the webhook path to give
Langfuse, and the sync status. `status` prints the status and the newest log entries of one
connector or all of them (`--conflicts` shows what could not be imported), and exits 1 when one is
failing. `remove` keeps the imported prompts unless `--delete-prompts` is given.

`--import-traces true` also imports the generations that used the connector's prompts as traces,
and `--import-scores true` their scores; `--import-payloads true` asks for their inputs and outputs
too, which the engine stores as `--import-project`'s payload policy (or the strictest configured
one) allows. `--max-requests-per-minute` bounds the requests to Langfuse's rate-limited API, per
minute and per sync (20 by default; Langfuse Cloud's Hobby plan allows 30). `edit` changes only the
import settings it is given; `show` prints how far the import has come. Every command but
`list`, `show` and `status` needs an `admin` token.

## vigily optimize

Compacts the repository's tables and indexes metrics, on the engine. The engine does this on its
own every 15 minutes; run it by hand after a large backfill.

## The query language

| Query | Matches |
|---|---|
| `resnet` | a word in the name, experiment, tags or notes |
| `status:failed` | running, finished, failed or aborted |
| `lr<0.01 batch_size>=64` | parameters, by full dotted key or by their last part |
| `optimizer.name=adamw` | text, ignoring case |
| `loss[val]<0.3`, `loss[val].min<0.25` | a metric's last value, or `.min`, `.max`, `.count` |
| `duration>10m age<2d` | durations in s, m, h or d |
| `kind:eval target.model=clf-v2` | evaluation runs and their target |
| `tag:baseline -tag:old` | `-` or `not` negates |
| `exp:mnist or exp:cifar` | either side |

Errors name the position of the problem, and the web app shows them under the field.
