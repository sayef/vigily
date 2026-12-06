# Security policy

## Supported versions

vigily is pre-1.0. Security fixes go into the latest release.

## Reporting a vulnerability

Please do not open a public issue. Report vulnerabilities privately through
[GitHub security advisories](https://github.com/sayef/vigily/security/advisories/new).

Include what you found, how to reproduce it and what you think the impact is. We will acknowledge the
report within five working days and keep you informed until it is resolved. We credit reporters in the
advisory unless you prefer otherwise.

## Scope

- Every API request needs a token, except health, info and `auth/me`. In local mode (the default
  on `127.0.0.1`) that is a random per-repository token kept in a file readable only by its owner;
  vigily also rejects requests whose `Host` header is not a loopback name, so a web page cannot
  read the API through DNS rebinding. In server mode (any other address) it needs
  `VIGILY_ADMIN_TOKEN` from the environment, or `--insecure-no-auth`, and accepts tokens with the
  scopes `read`, `ingest` and `admin`, stored as SHA-256 hashes. The browser keeps its token in an
  HttpOnly, SameSite=Strict cookie, and a change made with the cookie must come from vigily's own
  origin. Put TLS in front of a server-mode engine.
- With the `admin` scope the API can change a run's name, experiment, notes, tags and archived flag,
  add human labels to eval results, set drift baselines, acknowledge alerts, manage notification
  channels, rules and secrets, manage Langfuse connectors and the prompt settings (which name the
  embeddings provider), and delete runs, traces, channels and prompts (`purge` then erases deleted
  data from storage). `read` tokens cannot change anything; `ingest` tokens can log new data, push
  prompt versions and move prompt labels, which may start the schedules linked to a prompt but never
  changes what they run.
- Scheduled commands run as the user that runs vigily, with its permissions and environment. They
  come only from the server's configuration file; the API cannot create or change them, and only an
  `admin` token can start one now. A schedule linked to a prompt also starts once per new version
  or watched label move of that prompt, so whoever can push it (an `ingest` token) or edit it in a
  connected Langfuse project can start that schedule; its command and environment stay the
  configuration's, with `VIGILY_PROMPT` naming the version.
  Processes they leave behind are stopped when they exit or time out (see DESIGN.md for the limits).
- Prompt pushes and label moves, from `ingest` tokens or connector imports, can start a schedule
  linked to the prompt, but they cannot pile up runs: while the schedule is busy, a push only
  queues the version in that schedule's pending slot, which holds at most one version per prompt
  (a newer change replaces it). So pushes queue at most one pending run per linked schedule.
- Command output (up to 64 KiB per stream) is kept for the newest runs and shown in the web app; it
  may contain secrets a command prints. With `--insecure-no-auth`, vigily warns at start that it
  serves without sign-in.
- Notification channels (Slack, Teams, Discord, webhooks, e-mail) receive alert titles and
  details, which name targets, scores and schedules, and a link into the web app. Their secrets
  (webhook URLs, signing keys, SMTP passwords) are write-only: they are stored in the repository
  encrypted with XChaCha20-Poly1305 under a key derived from `VIGILY_SECRET_KEY`, each bound to its
  name, or read from the engine's environment when sending; no API answer, page, command output or
  log shows a value, and delivery errors name only the target's scheme, host and port. The
  `vigily` command reads values from a prompt without echo or from standard input, never from
  arguments. A server-mode engine refuses to store values without the key, and refuses webhook
  targets on loopback, private, link-local and unique-local addresses unless
  `[network] allow_private_networks` (formerly under `[notifications]`) is set. Changes to
  channels, secrets and routing rules are recorded with who made them. See
  docs/guides/notifications.md.
- Langfuse connectors hold a project's secret key and, optionally, a webhook signing secret. Both
  are stored like channel secrets (encrypted, write-only, never in answers, logs or command
  output) or read from the engine's environment, and only an `admin` token can set them. The key
  travels only to the connector's host, over HTTP Basic authentication; sync errors name the
  host's scheme, host and port, never a path or the key. In server mode the host passes the same
  internal-address check as webhooks: it is resolved, every address is checked, requests go to the
  checked addresses only, and redirects are not followed. The webhook route takes no token, so it trusts a call only
  when `x-langfuse-signature` carries an HMAC-SHA256 of the timestamp and raw body under the
  connector's webhook secret, compared in constant time, with a timestamp within five minutes; it
  refuses everything when no secret is stored. Event ids are kept for 24 hours and a repeated one
  starts nothing. A verified event only names a prompt to sync; the content always comes from the
  Langfuse API, so a replayed or forged-but-signed event cannot plant content. Imported prompts are
  read-only in vigily. Langfuse prompts may be confidential: they are stored in the repository like
  prompts pushed to vigily, and alert messages never include template text.
- A connector can also import the generations that used its prompts, and their scores; both are off
  by default. Imported traces pass the same ingest as traces sent to vigily, including the payload
  policy of the project the connector names (else the strictest configured policy), and their
  inputs and outputs are not even requested from Langfuse unless the connector's `payloads` import
  is on. Categorical scores in `metadata` mode keep only identifier-like values. Imported traces are
  deleted and erased like any other.
- Prompts leave the server only through a configured embeddings provider. The semantic prompt
  check is off by default (`embeddings.provider = "none"`); until an `admin` token names a provider,
  its address and a model in the prompt settings, no prompt text is sent anywhere. With one, the
  normalised text of changed paragraphs, and once per model a built-in set of synthetic
  calibration sentences, go to that address only; a prompt can be kept out with
  `prompts.<name>.semantic = false`. The provider's key is a stored secret
  (`embeddings.api_key`), write-only like channel secrets and sent only as a bearer token to that
  address. In server mode the provider's host passes the same internal-address check as webhooks.
  Errors name the host, never prompt text or the key, and the cache keeps vectors, not text.
- The repository is trusted: vigily reads whatever kv0 reads at the configured location, with
  the credentials of the process.
- The Python SDK records the Python version, platform, CPU count, vigily version and git branch and
  commit of the training process. It does not record user names, host names, paths or environment
  variables.
