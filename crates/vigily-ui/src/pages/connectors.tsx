import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Copy, Plus, RefreshCw, Trash2 } from "lucide-react";
import { type FormEvent, useState } from "react";
import { Link, useNavigate, useParams, useSearchParams } from "react-router";
import { toast } from "sonner";
import { SettingsNav, sentence, useCanAdmin } from "@/components/notifications";
import { Insight, PageHeader, SectionHead, ToolSwitch } from "@/components/page";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Dialog, DialogClose, DialogContent, DialogDescription, DialogTitle } from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { Tooltip } from "@/components/ui/tooltip";
import { type Connector, connectorApi, type ConnectorFields, type ConnectorLogEntry, type ConnectorState, type SecretInput, type SecretsStatus, type SyncCounts, type SyncReport } from "@/lib/api";
import { useCrumbs } from "@/lib/crumbs";
import { ago, duration, integer, until, utc } from "@/lib/format";
import { useTitle } from "@/lib/hooks";
import { cn } from "@/lib/utils";
import { ENV_NAME, initialSecret, SecretField, type SecretDraft, secretInput } from "@/pages/channel";
import { useSecrets } from "@/pages/notifications";

const STATE: Record<ConnectorState, { label: string; className: string; mark?: boolean }> = {
  never: { label: "Not synced yet", className: "text-muted-foreground" },
  ok: { label: "OK", className: "font-semibold text-brand" },
  retrying: { label: "Retrying", className: "font-semibold text-warning" },
  failing: { label: "Failing", className: "font-semibold text-danger", mark: true },
  disabled: { label: "Disabled", className: "text-muted-foreground" },
};

/** A connector's state as a word; red with a square when failing. */
export function StateWord({ state, className }: { state: ConnectorState; className?: string }) {
  const s = STATE[state] ?? { label: state, className: "text-muted-foreground" };
  return (
    <span className={cn("inline-flex items-center gap-1.5 whitespace-nowrap text-sm", s.className, className)}>
      {s.mark && <span className="inline-block size-2 bg-current" aria-hidden />}
      {s.label}
    </span>
  );
}

/** A server message as the end of a sentence: with its full stop. */
const period = (s: string) => (/[.!?]$/.test(s.trim()) ? s.trim() : `${s.trim()}.`);

const HOSTS: [string, string][] = [
  ["https://cloud.langfuse.com", "Langfuse Cloud, EU"],
  ["https://us.cloud.langfuse.com", "Langfuse Cloud, US"],
  ["https://jp.cloud.langfuse.com", "Langfuse Cloud, Japan"],
  ["https://hipaa.cloud.langfuse.com", "Langfuse Cloud, HIPAA"],
];
const hostLabel = (h: string) => HOSTS.find(([u]) => u === h)?.[1] ?? h;

/** "3 prompts listed, 5 new versions, 2 label changes, 1 conflict". */
function countsText(c: SyncCounts, listed = true): string {
  const part = (n: number, one: string, many: string) => `${integer(n)} ${n === 1 ? one : many}`;
  return [
    listed && part(c.prompts, "prompt listed", "prompts listed"),
    part(c.versions, "new version", "new versions"),
    part(c.labels, "label change", "label changes"),
    c.deleted > 0 && part(c.deleted, "version deleted upstream", "versions deleted upstream"),
    part(c.conflicts, "conflict", "conflicts"),
  ]
    .filter(Boolean)
    .join(", ");
}

function useSync(c: Connector) {
  const qc = useQueryClient();
  return useMutation({
    mutationFn: () => connectorApi.sync(c.id),
    onSuccess: (r) => {
      void qc.invalidateQueries({ queryKey: ["connectors"] });
      void qc.invalidateQueries({ queryKey: ["connector", c.id] });
      void qc.invalidateQueries({ queryKey: ["prompts"] });
      if (r.ok) toast.success(`${c.name} synced: ${countsText(r.counts)}`);
      else toast.error(`${c.name} did not sync: ${r.error ?? "unknown error"}`);
    },
    onError: (e) => toast.error((e as Error).message),
  });
}

// ---------------------------------------------------------------------------------------------
// Settings → Connectors

/** Settings → Connectors: where prompts are imported from. */
export function ConnectorsPage() {
  useTitle("Connectors");
  useCrumbs([{ label: "Settings", to: "/settings" }, { label: "Connectors" }]);
  const { admin, known } = useCanAdmin();
  const q = useQuery({ queryKey: ["connectors"], queryFn: ({ signal }) => connectorApi.list(signal), refetchInterval: 15_000 });
  if (q.isError) return <ErrorState error={q.error as Error} onRetry={() => q.refetch()} />;
  const list = q.data?.connectors;
  const failing = list?.filter((c) => c.status.state === "failing") ?? [];
  return (
    <div className="px-4 pb-16 pt-5 md:px-6">
      <SettingsNav />
      <PageHeader
        title="Connectors"
        actions={
          admin &&
          !!list?.length && (
            <Button asChild variant="brand">
              <Link to="/settings/connectors/new">
                <Plus /> Add a connector
              </Link>
            </Button>
          )
        }
      >
        {list ? (
          <>
            <span>
              <b>{list.length}</b> {list.length === 1 ? "connector" : "connectors"}
            </span>
            <span>
              <b>{integer(list.reduce((s, c) => s + c.status.prompts, 0))}</b> imported prompts
            </span>
            <span>Imported prompts are read-only in vigily.</span>
          </>
        ) : (
          " "
        )}
      </PageHeader>
      {failing.length > 0 && (
        <Insight tag="Failing" tone="bad" action={<Link to={`/settings/connectors/${encodeURIComponent(failing[0].id)}`}>Open {failing[0].name}</Link>}>
          {failing.map((c) => c.name).join(", ")} failed {failing.length === 1 ? "its" : "their"} last syncs: {period(failing[0].status.last_error ?? "see the log")}
        </Insight>
      )}
      {known && !admin && (
        <Insight tag="Read only" tone="plain">
          Your token can read connectors. Adding, changing and syncing them needs a token with the admin scope.
        </Insight>
      )}
      <SectionHead id="conn-h" title="Langfuse" tools={list && list.length > 0 && <span>Each connector syncs on its interval, and at once when Langfuse sends a webhook.</span>} />
      {!list ? (
        <div className="mt-3 flex flex-col gap-2">
          {Array.from({ length: 2 }, (_, i) => (
            <Skeleton key={i} className="h-12" />
          ))}
        </div>
      ) : list.length === 0 ? (
        <div className="max-w-2xl py-6">
          <p className="font-semibold">No connectors yet.</p>
          <p className="mt-1 text-base text-muted-foreground">
            A connector imports the prompts of one Langfuse project, every version and the labels that point at them, so vigily can check each change for drift and link it to your
            evaluations. Imported prompts are read-only here and are named under <code className="font-mono text-foreground">langfuse/&lt;connector&gt;/</code>.
          </p>
          {admin ? (
            <Button asChild variant="brand" className="mt-4">
              <Link to="/settings/connectors/new">
                <Plus /> Add a Langfuse connector
              </Link>
            </Button>
          ) : (
            <p className="mt-3 text-sm text-muted-foreground">
              An admin can add one here or with <code className="bg-muted px-1 font-mono text-foreground">vigily connectors add</code>.
            </p>
          )}
        </div>
      ) : (
        <ConnectorList list={list} admin={admin} />
      )}
    </div>
  );
}

const GRID = "md:grid md:grid-cols-[minmax(0,1.4fr)_minmax(0,1.2fr)_minmax(0,1fr)_minmax(0,1.6fr)_7rem] md:items-center md:gap-x-4";

function ConnectorList({ list, admin }: { list: Connector[]; admin: boolean }) {
  return (
    <div role="table" aria-labelledby="conn-h" className="text-base">
      <div role="row" className={cn(GRID, "hidden border-b py-2 text-[11px] font-bold uppercase tracking-[0.1em] text-faint md:grid")}>
        <span role="columnheader">Connector</span>
        <span role="columnheader">Host</span>
        <span role="columnheader">State</span>
        <span role="columnheader">Last sync</span>
        <span role="columnheader" className="sr-only">
          Actions
        </span>
      </div>
      {list.map((c) => (
        <ConnectorRow key={c.id} c={c} admin={admin} />
      ))}
    </div>
  );
}

function ConnectorRow({ c, admin }: { c: Connector; admin: boolean }) {
  const sync = useSync(c);
  const last = c.status.last_sync;
  return (
    <div role="row" className={cn(GRID, "flex flex-wrap items-baseline gap-x-3 gap-y-1 border-b py-2.5")}>
      <span role="cell" className="flex min-w-0 basis-full flex-col md:basis-auto">
        <Link to={`/settings/connectors/${encodeURIComponent(c.id)}`} className="inline-flex min-h-6 items-center font-mono font-semibold underline-offset-4 hover:underline pointer-coarse:min-h-11">
          {c.name}
        </Link>
        <span className="text-xs text-faint">
          {integer(c.status.prompts)} prompts in <span className="font-mono">{c.folder}/</span>
        </span>
      </span>
      <span role="cell" className="min-w-0 truncate text-sm text-muted-foreground" title={c.settings.host}>
        {hostLabel(c.settings.host)}
      </span>
      <span role="cell">
        <StateWord state={c.status.state} />
      </span>
      <span role="cell" className="min-w-0 text-sm text-muted-foreground">
        {last ? (
          <Tooltip content={utc(last.finished_at)}>
            <span>
              {last.ok ? "Synced" : "Failed"} {ago(last.finished_at)}
              {c.status.next_sync_at && c.enabled && <span className="text-faint">, next {until(c.status.next_sync_at)}</span>}
            </span>
          </Tooltip>
        ) : (
          <span className="text-faint">Never</span>
        )}
      </span>
      <span role="cell" className="flex justify-end max-md:basis-full max-md:justify-start">
        {admin && (
          <Button size="sm" variant="outline" loading={sync.isPending} disabled={!c.enabled} onClick={() => sync.mutate()} aria-label={`Sync ${c.name} now`}>
            {!sync.isPending && <RefreshCw />} Sync now
          </Button>
        )}
      </span>
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// One connector: add, edit, status, webhook, log

interface Draft {
  name: string;
  enabled: boolean;
  hostChoice: string;
  host: string;
  public_key: string;
  interval: string;
  resolve: boolean;
  prompts: string;
  secrets: Record<string, SecretDraft>;
}

const SECRETS: [string, boolean][] = [
  ["secret_key", true],
  ["webhook_secret", false],
];

function draftOf(c: Connector | undefined, canStore: boolean): Draft {
  const host = c?.settings.host ?? HOSTS[0][0];
  const known = HOSTS.some(([h]) => h === host);
  return {
    name: c?.name ?? "",
    enabled: c?.enabled ?? true,
    hostChoice: known ? host : "custom",
    host: known ? "" : host,
    public_key: c?.settings.public_key ?? "",
    interval: String(c?.settings.interval ?? 300),
    resolve: c?.settings.resolve ?? false,
    prompts: (c?.settings.prompts ?? []).join("\n"),
    secrets: Object.fromEntries(SECRETS.map(([f]) => [f, initialSecret(c?.secrets[f], canStore)])),
  };
}

const NAME = /^[A-Za-z0-9._-]{1,64}$/;

function problemOf(d: Draft, isNew: boolean): { field: string; message: string } | null {
  if (isNew && (!NAME.test(d.name.trim()) || d.name.trim() === "." || d.name.trim() === ".."))
    return { field: "cn-name", message: "The name is 1 to 64 letters, digits, dots, dashes or underscores; it becomes the folder of the imported prompts." };
  if (d.hostChoice === "custom" && !/^https?:\/\/[^/?#\s]+(\/[^?#\s]*)?$/.test(d.host.trim())) return { field: "cn-host", message: "Enter the address of your Langfuse, such as https://langfuse.example.com." };
  if (!d.public_key.trim()) return { field: "cn-pk", message: "Enter the project's public key (pk-lf-…)." };
  const n = Number(d.interval);
  if (!Number.isInteger(n) || n < 60 || n > 86_400) return { field: "cn-interval", message: "The interval is a whole number of seconds from 60 to 86 400." };
  for (const [f, required] of SECRETS) {
    const s = d.secrets[f];
    const label = f === "secret_key" ? "Secret key" : "Webhook secret";
    if (s.mode === "env" && !ENV_NAME.test(s.env.trim())) return { field: f, message: `${label}: an environment variable name has letters, digits and underscores, and does not start with a digit.` };
    if (s.mode === "value" && !s.value && required && isNew) return { field: f, message: `${label}: enter the project's secret key (sk-lf-…), or name an environment variable.` };
  }
  return null;
}

function fieldsOf(d: Draft): ConnectorFields {
  const secrets = Object.fromEntries(
    Object.entries(d.secrets)
      .map(([f, s]) => [f, secretInput(s)] as const)
      .filter(([, v]) => v !== undefined),
  ) as Record<string, SecretInput>;
  return {
    enabled: d.enabled,
    host: d.hostChoice === "custom" ? d.host.trim().replace(/\/+$/, "") : d.hostChoice,
    public_key: d.public_key.trim(),
    interval: Number(d.interval),
    resolve: d.resolve,
    prompts: d.prompts
      .split(/[\n,]/)
      .map((x) => x.trim())
      .filter(Boolean),
    secrets,
  };
}

/** Add a connector (`/settings/connectors/new`) or show and change one. */
export function ConnectorPage() {
  const { id } = useParams();
  const isNew = id === undefined;
  const c = useQuery({ queryKey: ["connector", id], queryFn: ({ signal }) => connectorApi.get(id!, signal), enabled: !isNew, refetchInterval: 15_000 });
  const secrets = useSecrets();
  const title = isNew ? "Add a Langfuse connector" : (c.data?.name ?? "Connector");
  useTitle(title);
  useCrumbs([{ label: "Settings", to: "/settings" }, { label: "Connectors", to: "/settings/connectors" }, { label: title, mono: !isNew }]);
  if (c.isError) return <ErrorState error={c.error as Error} onRetry={() => c.refetch()} />;
  if (secrets.isError) return <ErrorState error={secrets.error as Error} onRetry={() => secrets.refetch()} />;
  if ((!isNew && !c.data) || !secrets.data)
    return (
      <div className="px-4 pt-5 md:px-6">
        <Skeleton className="h-10 w-72" />
        <Skeleton className="mt-6 h-64 max-w-3xl" />
      </div>
    );
  return <ConnectorView key={c.data?.updated_at ?? "new"} c={c.data} secrets={secrets.data} />;
}

function ConnectorView({ c, secrets }: { c: Connector | undefined; secrets: SecretsStatus }) {
  const isNew = !c;
  const nav = useNavigate();
  const qc = useQueryClient();
  const { admin } = useCanAdmin();
  const readOnly = !admin;
  const [d, setD] = useState<Draft>(() => draftOf(c, secrets.can_store));
  const [tried, setTried] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [confirm, setConfirm] = useState(false);
  const [dropPrompts, setDropPrompts] = useState<"keep" | "delete">("keep");
  const set = <K extends keyof Draft>(k: K, v: Draft[K]) => setD((p) => ({ ...p, [k]: v }));
  const problem = problemOf(d, isNew);
  const dirty = isNew || JSON.stringify(d) !== JSON.stringify(draftOf(c, secrets.can_store));

  const save = useMutation({
    mutationFn: () => (c ? connectorApi.update(c.id, fieldsOf(d)) : connectorApi.create({ ...fieldsOf(d), name: d.name.trim(), kind: "langfuse", public_key: d.public_key.trim() })),
    onSuccess: (x) => {
      void qc.invalidateQueries({ queryKey: ["connectors"] });
      void qc.invalidateQueries({ queryKey: ["secrets"] });
      qc.setQueryData(["connector", x.id], x);
      toast.success(isNew ? `Connector ${x.name} added; its first sync starts now` : `Connector ${x.name} saved`);
      if (isNew) nav(`/settings/connectors/${encodeURIComponent(x.id)}`, { replace: true });
    },
    onError: (e) => setError((e as Error).message),
  });
  const remove = useMutation({
    mutationFn: () => connectorApi.remove(c!.id, dropPrompts),
    onSuccess: (r) => {
      void qc.invalidateQueries({ queryKey: ["connectors"] });
      void qc.invalidateQueries({ queryKey: ["prompts"] });
      toast.success(`Connector ${c!.name} deleted${r.prompts_deleted ? `, with ${r.prompts_deleted} imported prompts` : ""}`);
      nav("/settings/connectors");
    },
    onError: (e) => {
      setConfirm(false);
      setError((e as Error).message);
    },
  });

  const submit = (e: FormEvent) => {
    e.preventDefault();
    setTried(true);
    setError(null);
    if (problem) {
      document.getElementById(problem.field)?.focus();
      return;
    }
    save.mutate();
  };
  const row = "grid gap-1.5 border-b py-3 sm:grid-cols-[200px_minmax(0,1fr)] sm:gap-6";
  const label = "pt-1.5 text-sm text-faint";
  const s = c?.status;

  return (
    <div className="px-4 pb-16 pt-5 md:px-6">
      <SettingsNav />
      <PageHeader
        title={isNew ? "Add a Langfuse connector" : <span className="font-mono">{c.name}</span>}
        actions={c && admin && <ConnectorActions c={c} onDelete={() => setConfirm(true)} />}
      >
        {c && (
          <>
            <span>Langfuse</span>
            <span>{hostLabel(c.settings.host)}</span>
            <span>
              imports into <b className="font-mono">{c.folder}/</b>
            </span>
            <span className="nums">{c.changed_by ? `Changed by ${c.changed_by} ${ago(c.updated_at)}` : `Updated ${ago(c.updated_at)}`}</span>
          </>
        )}
        {isNew && <span>Imports the prompts of one Langfuse project, read-only.</span>}
      </PageHeader>
      {s?.state === "failing" && (
        <Insight tag="Failing" tone="bad">
          {s.failures} syncs in a row failed{s.last_error ? `: ${period(s.last_error)}` : "."} Check the host and keys below, then sync again.
        </Insight>
      )}
      {s?.state === "retrying" && (
        <Insight tag="Retrying" tone="plain">
          The last sync failed{s.last_error ? `: ${period(s.last_error)}` : "."} The next one tries again{s.next_sync_at ? ` ${until(s.next_sync_at)}` : ""}.
        </Insight>
      )}
      {c && !c.enabled && (
        <Insight tag="Disabled" tone="plain">
          This connector neither polls nor accepts webhooks. Its prompts stay in vigily.
        </Insight>
      )}
      {!admin && (
        <Insight tag="Read only" tone="plain">
          Changing connectors needs a token with the admin scope.
        </Insight>
      )}

      {c && <StatusSection c={c} />}

      <form onSubmit={submit} className="max-w-3xl" noValidate>
        <SectionHead title="Connection" />
        <fieldset disabled={readOnly} className="contents">
          <div className={row}>
            <label htmlFor="cn-name" className={label}>
              Name
            </label>
            <div className="flex flex-col gap-1">
              {isNew ? (
                <Input id="cn-name" value={d.name} onChange={(e) => set("name", e.target.value)} placeholder="team" className="h-9 max-w-xs font-mono" autoComplete="off" spellCheck={false} aria-describedby="cn-name-help" />
              ) : (
                <span id="cn-name" className="pt-1.5 font-mono">
                  {c.name}
                </span>
              )}
              <span id="cn-name-help" className="text-sm text-faint">
                {isNew ? (
                  <>
                    Imported prompts are named <span className="font-mono">langfuse/{d.name.trim() || "<name>"}/&lt;prompt&gt;</span>, so the name cannot change later.
                  </>
                ) : (
                  "Part of the imported prompts' names, so it cannot change."
                )}
              </span>
            </div>
          </div>
          <div className={row}>
            <span className={label}>Syncing</span>
            <label className="inline-flex min-h-6 items-center gap-2 text-base pointer-coarse:min-h-11">
              <input type="checkbox" checked={d.enabled} onChange={(e) => set("enabled", e.target.checked)} />
              Enabled: poll on the interval and accept webhooks
            </label>
          </div>
          <div className={row}>
            <label htmlFor="cn-host-choice" className={label}>
              Host
            </label>
            <div className="flex flex-col gap-2">
              <select id="cn-host-choice" value={d.hostChoice} onChange={(e) => set("hostChoice", e.target.value)} className="h-9 max-w-md border border-input bg-card px-2.5 text-sm pointer-coarse:h-11">
                {HOSTS.map(([h, l]) => (
                  <option key={h} value={h}>
                    {l} ({h.replace("https://", "")})
                  </option>
                ))}
                <option value="custom">Self-hosted</option>
              </select>
              {d.hostChoice === "custom" && (
                <Input id="cn-host" aria-label="Self-hosted address" value={d.host} onChange={(e) => set("host", e.target.value)} placeholder="https://langfuse.example.com" className="h-9 max-w-md font-mono" spellCheck={false} inputMode="url" />
              )}
              <span className="text-sm text-faint">The EU region is the default. A server-mode engine refuses private addresses unless [network] allow_private_networks is set.</span>
            </div>
          </div>
          <div className={row}>
            <label htmlFor="cn-pk" className={label}>
              Public key
            </label>
            <Input id="cn-pk" value={d.public_key} onChange={(e) => set("public_key", e.target.value)} placeholder="pk-lf-…" className="h-9 max-w-md font-mono" autoComplete="off" spellCheck={false} />
          </div>
          <div id="secret_key" tabIndex={-1} className="contents">
            <SecretField
              field="secret_key"
              required
              state={c?.secrets.secret_key}
              draft={d.secrets.secret_key}
              onChange={(x) => setD((p) => ({ ...p, secrets: { ...p.secrets, secret_key: x } }))}
              status={secrets}
              isNew={isNew}
              readOnly={readOnly}
              rowClass={row}
              labelClass={label}
            />
          </div>
          <div className={row}>
            <label htmlFor="cn-interval" className={label}>
              Interval
            </label>
            <div className="flex flex-col gap-1">
              <span className="flex items-center gap-2">
                <Input id="cn-interval" inputMode="numeric" value={d.interval} onChange={(e) => set("interval", e.target.value)} className="h-9 w-28 font-mono nums" />
                <span className="text-sm text-muted-foreground">seconds{Number(d.interval) >= 60 && Number.isFinite(Number(d.interval)) && <>, every {duration(Number(d.interval))}</>}</span>
              </span>
              <span className="text-sm text-faint">60 to 86 400. Langfuse Cloud does not rate-limit the prompt endpoints.</span>
            </div>
          </div>
          <div className={row}>
            <span className={label}>Prompt references</span>
            <label className="inline-flex min-h-6 items-start gap-2 text-base pointer-coarse:min-h-11">
              <input type="checkbox" checked={d.resolve} onChange={(e) => set("resolve", e.target.checked)} className="mt-1" />
              <span>
                Also store each version with references resolved
                <span className="block text-sm text-faint">The diff always shows the text as written; with this on, the drift checks compare the resolved text.</span>
              </span>
            </label>
          </div>
          <div className={row}>
            <label htmlFor="cn-prompts" className={label}>
              Prompts
            </label>
            <div className="flex max-w-md flex-col gap-1">
              <textarea
                id="cn-prompts"
                value={d.prompts}
                onChange={(e) => set("prompts", e.target.value)}
                rows={3}
                placeholder={"support/*\nonboarding/welcome"}
                spellCheck={false}
                aria-describedby="cn-prompts-help"
                className="w-full border border-input bg-card px-2.5 py-1.5 font-mono text-sm disabled:cursor-not-allowed disabled:border-border disabled:bg-transparent"
              />
              <span id="cn-prompts-help" className="text-sm text-faint">
                One Langfuse name pattern per line: <span className="font-mono">*</span> matches any characters, <span className="font-mono">?</span> one. Empty imports every prompt.
              </span>
            </div>
          </div>
        </fieldset>

        <SectionHead title="Webhook" tools={<span>Optional: changes arrive in seconds instead of at the next poll.</span>} />
        <WebhookSteps c={c} />
        <fieldset disabled={readOnly} className="contents">
          <div id="webhook_secret" tabIndex={-1} className="contents">
            <SecretField
              field="webhook_secret"
              required={false}
              state={c?.secrets.webhook_secret}
              draft={d.secrets.webhook_secret}
              onChange={(x) => setD((p) => ({ ...p, secrets: { ...p.secrets, webhook_secret: x } }))}
              status={secrets}
              isNew={isNew}
              readOnly={readOnly}
              rowClass={row}
              labelClass={label}
            />
          </div>
        </fieldset>

        {!readOnly && (
          <div className="flex flex-col gap-2 py-4">
            {((tried && problem) || error) && (
              <p role="alert" className="text-sm text-danger">
                {(tried && problem?.message) || (error && sentence(error))}
              </p>
            )}
            <div className="flex flex-wrap gap-2">
              <Button type="submit" variant="brand" loading={save.isPending} disabled={!dirty}>
                {isNew ? "Add the connector" : "Save changes"}
              </Button>
              <Button asChild variant="ghost">
                <Link to="/settings/connectors">Cancel</Link>
              </Button>
            </div>
          </div>
        )}
      </form>

      {c && <LogSection c={c} />}

      {c && (
        <Dialog open={confirm} onOpenChange={setConfirm}>
          <DialogContent className="max-w-md border border-foreground p-5">
            <DialogTitle className="text-lg font-semibold">Delete {c.name}?</DialogTitle>
            <DialogDescription className="mt-2 text-sm text-muted-foreground">Its secrets, status and log are deleted. Langfuse is not changed. This cannot be undone.</DialogDescription>
            <fieldset className="mt-4 flex flex-col gap-1 text-base">
              <legend className="mb-1 text-sm text-faint">Its {integer(c.status.prompts)} imported prompts</legend>
              <label className="inline-flex min-h-6 items-center gap-2 pointer-coarse:min-h-11">
                <input type="radio" name="drop" checked={dropPrompts === "keep"} onChange={() => setDropPrompts("keep")} />
                Keep them, read-only, with their history
              </label>
              <label className="inline-flex min-h-6 items-center gap-2 pointer-coarse:min-h-11">
                <input type="radio" name="drop" checked={dropPrompts === "delete"} onChange={() => setDropPrompts("delete")} />
                Delete them and their drift verdicts
              </label>
            </fieldset>
            <div className="mt-5 flex justify-end gap-2">
              <DialogClose asChild>
                <Button variant="secondary">Cancel</Button>
              </DialogClose>
              <Button variant="danger" loading={remove.isPending} onClick={() => remove.mutate()}>
                <Trash2 /> Delete the connector
              </Button>
            </div>
          </DialogContent>
        </Dialog>
      )}
    </div>
  );
}

function ConnectorActions({ c, onDelete }: { c: Connector; onDelete: () => void }) {
  const sync = useSync(c);
  return (
    <>
      <Tooltip content={c.enabled ? "Read every prompt changed since the last sync" : "Enable the connector to sync it"}>
        <span className="inline-flex">
          <Button variant="outline" loading={sync.isPending} disabled={!c.enabled} onClick={() => sync.mutate()}>
            {!sync.isPending && <RefreshCw />} Sync now
          </Button>
        </span>
      </Tooltip>
      <Button variant="outline" onClick={onDelete}>
        <Trash2 /> Delete
      </Button>
    </>
  );
}

function SyncLine({ r }: { r: SyncReport }) {
  return (
    <span className="flex flex-col">
      <span>
        <span className={cn("font-semibold", r.ok ? "text-foreground" : "text-danger")}>{r.ok ? "Succeeded" : "Failed"}</span>{" "}
        <Tooltip content={utc(r.finished_at)}>
          <span className="text-muted-foreground">{ago(r.finished_at)}</span>
        </Tooltip>
        <span className="text-faint">
          , {r.trigger === "poll" ? "on the interval" : r.trigger === "manual" ? "started by hand" : `from a webhook${r.prompt ? ` for ${r.prompt}` : ""}`}, {r.full ? "every prompt" : "changes only"}, {integer(r.requests)}{" "}
          {r.requests === 1 ? "request" : "requests"} in {duration((r.finished_at - r.started_at) / 1e6)}
        </span>
      </span>
      {r.ok ? <span className="text-sm text-muted-foreground">{sentence(countsText(r.counts))}.</span> : r.error && <span className="break-words text-sm text-danger">{period(sentence(r.error))}</span>}
    </span>
  );
}

function StatusSection({ c }: { c: Connector }) {
  const s = c.status;
  const row = "grid gap-1 border-b py-2.5 sm:grid-cols-[200px_minmax(0,1fr)] sm:gap-6";
  return (
    <section aria-labelledby="status-h" className="max-w-3xl">
      <SectionHead id="status-h" title="Status" />
      <dl className="text-base">
        <div className={row}>
          <dt className="text-sm text-faint">State</dt>
          <dd className="flex flex-wrap items-center gap-x-3">
            <StateWord state={s.state} />
            {s.failures > 0 && (
              <span className="text-sm text-muted-foreground nums">
                {s.failures} failed {s.failures === 1 ? "sync" : "syncs"} in a row
              </span>
            )}
          </dd>
        </div>
        <div className={row}>
          <dt className="text-sm text-faint">Last sync</dt>
          <dd>{s.last_sync ? <SyncLine r={s.last_sync} /> : <span className="text-faint">None yet</span>}</dd>
        </div>
        <div className={row}>
          <dt className="text-sm text-faint">Next sync</dt>
          <dd className="nums">
            {c.enabled && s.next_sync_at ? (
              <Tooltip content={utc(s.next_sync_at)}>
                <span>{until(s.next_sync_at) === "now" ? "Due now" : sentence(until(s.next_sync_at))}</span>
              </Tooltip>
            ) : (
              <span className="text-faint">None while disabled</span>
            )}
          </dd>
        </div>
        <div className={row}>
          <dt className="text-sm text-faint">Imported</dt>
          <dd>
            <Link to={`/prompts?folder=${encodeURIComponent(`${c.folder}/`)}`} className="inline-flex min-h-6 items-center font-semibold underline underline-offset-4">
              {integer(s.prompts)} {s.prompts === 1 ? "prompt" : "prompts"}
            </Link>
            <span className="block text-sm text-muted-foreground">All syncs: {countsText(s.totals, false)}.</span>
          </dd>
        </div>
      </dl>
    </section>
  );
}

function WebhookSteps({ c }: { c: Connector | undefined }) {
  const url = c ? `${window.location.origin}${c.webhook_path}` : null;
  const copy = async () => {
    if (!url) return;
    try {
      await navigator.clipboard.writeText(url);
      toast.success("Webhook URL copied");
    } catch {
      toast.error("Could not copy; select the address and copy it by hand.");
    }
  };
  return (
    <div className="border-b py-3">
      {url ? (
        <div className="flex flex-wrap items-center gap-2">
          <code className="min-w-0 flex-1 basis-72 border bg-card px-2.5 py-1.5 font-mono text-[13px] [overflow-wrap:anywhere]" translate="no">
            {url}
          </code>
          <Button variant="outline" onClick={copy}>
            <Copy /> Copy the URL
          </Button>
        </div>
      ) : (
        <p className="text-sm text-muted-foreground">The address appears once the connector is added.</p>
      )}
      <ol className="mt-3 list-decimal space-y-1 pl-5 text-sm text-muted-foreground marker:text-faint">
        <li>In Langfuse, open Prompts, then Automations, and add a webhook for prompt versions.</li>
        <li>Use this URL. If Langfuse cannot reach this address, put the engine&apos;s public address in front of the path; polling keeps working without a webhook.</li>
        <li>Copy the signing secret Langfuse shows and store it below as the webhook secret. Calls without a valid signature are refused.</li>
      </ol>
    </div>
  );
}

const LOG_KINDS: [ConnectorLogEntry["kind"] | "all", string][] = [
  ["all", "All"],
  ["conflict", "Conflicts"],
  ["sync", "Syncs"],
  ["webhook", "Webhooks"],
];

function LogSection({ c }: { c: Connector }) {
  const [sp, setSp] = useSearchParams();
  const kind = (LOG_KINDS.find(([k]) => k === sp.get("log"))?.[0] ?? "all") as ConnectorLogEntry["kind"] | "all";
  const q = useQuery({ queryKey: ["connector", c.id, "log", kind], queryFn: ({ signal }) => connectorApi.log(c.id, kind === "all" ? null : kind, signal), refetchInterval: 15_000 });
  return (
    <section aria-labelledby="log-h">
      <SectionHead
        id="log-h"
        title="Log"
        tools={<ToolSwitch label="Log entries" options={LOG_KINDS} value={kind} onChange={(k) => setSp((p) => (k === "all" ? p.delete("log") : p.set("log", k), p), { replace: true })} />}
      />
      {kind === "conflict" && (
        <div className="border-b py-2.5">
          <p className="max-w-prose text-sm text-muted-foreground">
            What could not be imported cleanly is logged once and skipped: names vigily does not accept, other prompt types, names already in use, and versions whose content changed at the source.
          </p>
        </div>
      )}
      {q.isError ? (
        <ErrorState error={q.error as Error} onRetry={() => q.refetch()} className="flex flex-col items-start gap-3 py-6" />
      ) : !q.data ? (
        <Skeleton className="mt-3 h-24" />
      ) : q.data.entries.length === 0 ? (
        <p className="py-4 text-base text-muted-foreground">{kind === "conflict" ? "No conflicts: every prompt imported cleanly." : "Nothing logged yet."}</p>
      ) : (
        <ol className="text-sm">
          {q.data.entries.map((e, i) => (
            <li key={i} className="grid gap-x-4 gap-y-0.5 border-b py-2 sm:grid-cols-[7.5rem_5.5rem_minmax(0,1fr)]">
              <Tooltip content={utc(e.at)}>
                <span className="text-faint nums">{ago(e.at)}</span>
              </Tooltip>
              <span className={cn("font-semibold", e.level === "error" ? "text-danger" : e.level === "warning" ? "text-warning" : "text-muted-foreground")}>
                {e.kind === "conflict" ? "Conflict" : e.kind === "webhook" ? "Webhook" : "Sync"}
                {e.level === "error" && <span className="font-normal">, error</span>}
              </span>
              <span className="min-w-0 break-words">
                {e.prompt && (
                  <span className="mr-2 font-mono" translate="no">
                    {e.prompt}
                    {e.version !== undefined && `@${e.version}`}
                  </span>
                )}
                {sentence(e.message)}
              </span>
            </li>
          ))}
        </ol>
      )}
    </section>
  );
}
