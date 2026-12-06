import { useQuery } from "@tanstack/react-query";
import { GitCompare } from "lucide-react";
import { useEffect, useMemo } from "react";
import { Link, useNavigate, useParams, useSearchParams } from "react-router";
import { jsonText } from "@/components/evals";
import { Insight, PageHeader, SectionHead, ToolSwitch } from "@/components/page";
import { diffHref, LabelChip, LevelTag, needsLook, PromptName, SourceBadge, tracesHref, TemplateView, VerdictTag, WithVariables } from "@/components/prompts";
import { ErrorState } from "@/components/states";
import { StatusBadge } from "@/components/status";
import { Button } from "@/components/ui/button";
import { Kbd } from "@/components/ui/kbd";
import { Skeleton } from "@/components/ui/skeleton";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Tooltip } from "@/components/ui/tooltip";
import { ApiError, type Json, type Prompt, promptApi, type PromptDrift, type LinkedState, type LinkedVersion, type PromptEvent, type PromptLinks, type PromptVersion, type PromptVersionSummary } from "@/lib/api";
import { useCrumbs } from "@/lib/crumbs";
import { ago, integer, num, utc } from "@/lib/format";
import { useTitle } from "@/lib/hooks";
import { cn, typing } from "@/lib/utils";

const TABS = ["versions", "template", "links"] as const;
type Tab = (typeof TABS)[number];

/** The version a label points at, else the newest: what callers get by default. */
export function defaultVersion(p: Prompt): number {
  return p.labels.production ?? p.latest_version;
}

/** `/prompts/:name`: the versions and their label moves, the template, and what links to it. */
export function PromptPage() {
  const name = useParams().name ?? "";
  const [sp, setSp] = useSearchParams();
  const tab: Tab = (TABS as readonly string[]).includes(sp.get("tab") ?? "") ? (sp.get("tab") as Tab) : "versions";
  useTitle(name);
  useCrumbs([{ label: "Prompts", to: "/prompts" }, { label: name, mono: true }]);
  const versions = useQuery({ queryKey: ["prompt", name, "versions"], queryFn: ({ signal }) => promptApi.versions(name, signal), refetchInterval: 30_000 });
  const links = useQuery({ queryKey: ["prompt", name, "links"], queryFn: ({ signal }) => promptApi.links(name, signal), refetchInterval: 60_000 });

  if (versions.isError) {
    const e = versions.error as Error;
    if (e instanceof ApiError && e.status === 404) return <MissingPrompt name={name} />;
    return <ErrorState error={e} onRetry={() => versions.refetch()} />;
  }
  const p = versions.data?.prompt;
  const suites = links.data?.suites.length ?? 0;
  const labels = p ? Object.entries(p.labels).sort(([a], [b]) => (a === "production" ? -1 : b === "production" ? 1 : a.localeCompare(b))) : [];
  const d = p?.drift;

  return (
    <div className="px-4 pb-16 pt-5 md:px-6">
      <PageHeader
        title={<PromptName name={name} />}
        actions={
          d && (
            <Button asChild variant="outline">
              <Link to={diffHref(name, d.from, d.to)}>
                <GitCompare /> Open the last diff
              </Link>
            </Button>
          )
        }
      >
        {p ? (
          <>
            <span>
              <b>{p.latest_version}</b> {p.latest_version === 1 ? "version" : "versions"}
            </span>
            {labels.map(([l, v]) => (
              <span key={l}>
                {l} <b className="font-mono">v{v}</b>
              </span>
            ))}
            <span>
              latest <b className="font-mono">v{p.latest_version}</b>
            </span>
            <span className="inline-flex items-center gap-1.5">
              source <SourceBadge source={p.source} />
            </span>
            <span>
              <b>{links.data ? suites : "–"}</b> prompt {suites === 1 ? "suite" : "suites"}
            </span>
            <span>{p.kind === "chat" ? "Chat prompt" : "Text prompt"}</span>
          </>
        ) : (
          <Skeleton className="h-4 w-80" />
        )}
      </PageHeader>
      {d && (
        <Insight
          tag={needsLook(d) ? (d.behaviour === "regressed" ? "Regressed" : "Major change") : d.behaviour === "improved" ? "Improved" : "Last change"}
          tone={needsLook(d) ? "bad" : d.behaviour === "improved" ? "good" : "plain"}
          action={<Link to={diffHref(name, d.from, d.to)}>Open the diff</Link>}
        >
          {d.summary}
        </Insight>
      )}
      {p?.source === "langfuse" && (
        <Insight tag="Read only" tone="plain" action={p.connector && <Link to={`/settings/connectors/${encodeURIComponent(p.connector)}`}>Open the connector</Link>}>
          Imported from Langfuse. Versions and labels change there and arrive with the next sync; vigily keeps them as they were imported.
        </Insight>
      )}

      <Tabs value={tab} onValueChange={(t) => setSp((x) => (t === "versions" ? x.delete("tab") : x.set("tab", t), x), { replace: true })} className="mt-4">
        <TabsList aria-label="Prompt sections">
          <TabsTrigger value="versions">Versions</TabsTrigger>
          <TabsTrigger value="template">Template</TabsTrigger>
          <TabsTrigger value="links">Evaluations and traces</TabsTrigger>
        </TabsList>
        <TabsContent value="versions" className="outline-none">
          {versions.data ? <Versions name={name} prompt={versions.data.prompt} versions={versions.data.versions} links={links.data} /> : <ListSkeleton />}
        </TabsContent>
        <TabsContent value="template" className="outline-none">
          {p ? <TemplateTab prompt={p} versions={versions.data!.versions} /> : <ListSkeleton />}
        </TabsContent>
        <TabsContent value="links" className="outline-none">
          {links.isError ? (
            <ErrorState error={links.error as Error} onRetry={() => links.refetch()} className="flex flex-col items-start gap-3 py-6" />
          ) : links.data ? (
            <LinksTab name={name} links={links.data} />
          ) : (
            <ListSkeleton />
          )}
        </TabsContent>
      </Tabs>
    </div>
  );
}

function ListSkeleton() {
  return (
    <div className="flex flex-col gap-2 pt-4" aria-busy>
      {Array.from({ length: 4 }, (_, i) => (
        <Skeleton key={i} className="h-14" />
      ))}
    </div>
  );
}

function MissingPrompt({ name }: { name: string }) {
  return (
    <div className="px-4 pt-5 md:px-6">
      <PageHeader title={<PromptName name={name} />} />
      <div className="max-w-xl py-6">
        <p className="font-semibold">No prompt has this name.</p>
        <p className="mt-1 text-base text-muted-foreground">It may have been deleted, or the address was cut short. Names hold their folders, such as support/answer.</p>
        <Button asChild className="mt-4">
          <Link to="/prompts">Go to prompts</Link>
        </Button>
      </div>
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// Versions

/** What happened to one version's labels, newest first, as short sentences. */
function labelMoves(events: PromptEvent[], v: number): { text: string; at: number; who: string }[] {
  return events
    .filter((e) => e.version === v && e.action !== "created")
    .map((e) => ({
      at: e.at,
      who: e.principal,
      text:
        e.action === "labelled"
          ? `${e.label} set here${e.previous ? ` (moved from v${e.previous})` : ""}`
          : e.action === "unlabelled"
            ? `${e.label} removed`
            : "Deleted at the source",
    }));
}

const parseSel = (s: string | null) =>
  (s ?? "")
    .split(",")
    .map(Number)
    .filter((n) => Number.isInteger(n) && n > 0)
    .slice(0, 2);

function Versions({ name, prompt, versions, links }: { name: string; prompt: Prompt; versions: PromptVersionSummary[]; links: PromptLinks | undefined }) {
  const [sp, setSp] = useSearchParams();
  const navigate = useNavigate();
  const events = useQuery({ queryKey: ["prompt", name, "events"], queryFn: ({ signal }) => promptApi.events(name, signal), refetchInterval: 30_000 });
  const drift = useQuery({ queryKey: ["prompt", name, "drift"], queryFn: ({ signal }) => promptApi.drift(name, signal), refetchInterval: 30_000 });
  const selected = useMemo(() => parseSel(sp.get("sel")), [sp]);
  const toggle = (v: number) => {
    // Read the address itself: two quick toggles can come before the page renders the first.
    const now = parseSel(new URLSearchParams(window.location.search).get("sel"));
    const next = now.includes(v) ? now.filter((x) => x !== v) : [...now, v].slice(-2);
    setSp((p) => (next.length ? p.set("sel", next.join(",")) : p.delete("sel"), p), { replace: true });
  };
  const pair = useMemo(() => (selected.length === 2 ? ([Math.min(...selected), Math.max(...selected)] as const) : null), [selected]);
  useEffect(() => {
    const on = (e: KeyboardEvent) => {
      if (typing(e) || e.metaKey || e.ctrlKey || e.altKey || document.querySelector("[role=dialog]")) return;
      const now = parseSel(new URLSearchParams(window.location.search).get("sel"));
      if (e.key === "c" && now.length === 2) {
        e.preventDefault();
        navigate(diffHref(name, Math.min(...now), Math.max(...now)));
      } else if (e.key === "Escape" && selected.length) setSp((p) => (p.delete("sel"), p), { replace: true });
    };
    window.addEventListener("keydown", on);
    return () => window.removeEventListener("keydown", on);
  }, [name, navigate, selected.length, setSp]);

  // The behavioural verdict of each version against the one before (or any pair that has one).
  const behaviour = new Map<number, PromptDrift>();
  for (const d of drift.data?.verdicts ?? []) if (d.behaviour && (!behaviour.has(d.to) || d.pair === "previous")) behaviour.set(d.to, d);
  const counts = new Map((links?.versions ?? []).map((v) => [v.version, v]));
  const deleted = new Set(prompt.upstream_deleted ?? []);

  return (
    <div>
      <SectionHead
        id="versions-h"
        title="Versions"
        tools={
          <span>Newest first. Select two versions to compare them.</span>
        }
      />
      {pair && (
        <div className="inverse sticky top-0 z-10 flex flex-wrap items-center gap-x-4 gap-y-2 px-3 py-2 text-sm" role="region" aria-label="Selected versions">
          <span className="font-semibold">
            v{pair[0]} and v{pair[1]} selected
          </span>
          <span className="hidden items-center gap-1.5 sm:inline-flex">
            <Kbd>c</Kbd> compare <Kbd>Esc</Kbd> clear
          </span>
          <span className="ml-auto flex gap-2">
            <Button size="sm" variant="ghost" onClick={() => setSp((p) => (p.delete("sel"), p), { replace: true })}>
              Clear
            </Button>
            <Button asChild size="sm" variant="secondary">
              <Link to={diffHref(name, pair[0], pair[1])}>
                Compare v{pair[0]} and v{pair[1]}
              </Link>
            </Button>
          </span>
        </div>
      )}
      <ol aria-labelledby="versions-h">
        {versions.map((v, i) => {
          const prev = versions[i + 1]?.version;
          const b = behaviour.get(v.version);
          const moves = labelMoves(events.data?.events ?? [], v.version);
          const c = counts.get(v.version);
          const checked = selected.includes(v.version);
          const gone = v.upstream_deleted || deleted.has(v.version);
          return (
            <li
              key={v.version}
              className={cn(
                "grid grid-cols-[4.5rem_minmax(0,1fr)] gap-x-3 gap-y-1.5 border-b py-3 md:grid-cols-[4.5rem_minmax(0,1fr)_minmax(12rem,auto)]",
                checked && "bg-muted shadow-[inset_3px_0_0_var(--rule)]",
              )}
            >
              <label className="flex min-h-6 items-start gap-2 pl-1 pt-0.5 pointer-coarse:min-h-11">
                <input type="checkbox" checked={checked} onChange={() => toggle(v.version)} aria-label={`Select v${v.version} to compare`} className="mt-1" />
                <span className="font-mono text-[15px] font-bold nums">v{v.version}</span>
              </label>
              <div className="min-w-0">
                <p className="flex flex-wrap items-center gap-x-2 gap-y-1">
                  <span className={cn("min-w-0 [overflow-wrap:anywhere]", v.commit_message ? "font-semibold" : "text-faint")}>{v.commit_message || "No commit message"}</span>
                  {v.labels.map((l) => (
                    <LabelChip key={l} label={l} />
                  ))}
                  {v.version === prompt.latest_version && <LabelChip label="latest" className="bg-transparent text-faint" />}
                  {gone && <span className="text-sm font-semibold text-warning">Deleted at the source</span>}
                </p>
                <p className="mt-0.5 flex flex-wrap gap-x-3 text-sm text-faint">
                  {v.author && <span>by {v.author}</span>}
                  <Tooltip content={utc(v.created_at)}>
                    <span>{ago(v.created_at)}</span>
                  </Tooltip>
                  {v.model && <span className="font-mono text-[12.5px]">{v.model}</span>}
                  {v.changes && (
                    <span className="font-mono text-[12.5px] nums" aria-label={`${v.changes.added} lines added, ${v.changes.removed} removed against v${v.changes.from}`}>
                      +{v.changes.added} −{v.changes.removed}
                    </span>
                  )}
                  {c && (c.eval_runs > 0 || c.traces > 0) && (
                    <span>{[c.eval_runs && `${c.eval_runs} eval ${c.eval_runs === 1 ? "run" : "runs"}`, c.traces && `${integer(c.traces)} traces`].filter(Boolean).join(", ")}</span>
                  )}
                </p>
                {v.linked && <LinkedLine linked={v.linked} />}
                {moves.length > 0 && (
                  <ul className="mt-1 text-sm text-muted-foreground">
                    {moves.map((m, j) => (
                      <li key={j}>
                        {m.text}
                        <span className="text-faint">
                          {" "}
                          by {m.who},{" "}
                          <Tooltip content={utc(m.at)}>
                            <span>{ago(m.at)}</span>
                          </Tooltip>
                        </span>
                      </li>
                    ))}
                  </ul>
                )}
              </div>
              <div className="col-start-2 flex flex-wrap items-center gap-x-3 gap-y-1 md:col-start-3 md:flex-col md:items-end md:text-right">
                {prev ? (
                  <>
                    <span className="flex flex-wrap items-center gap-x-3 md:justify-end">
                      <LevelTag level={v.drift} prefix="Against the previous version: " />
                      <VerdictTag verdict={b?.behaviour} />
                    </span>
                    <Link to={diffHref(name, b && b.to === v.version && b.pair !== "previous" ? b.from : prev, v.version)} className="inline-flex min-h-6 items-center text-sm underline underline-offset-4 hover:text-foreground pointer-coarse:min-h-11">
                      Diff with v{b && b.to === v.version && b.pair !== "previous" ? b.from : prev}
                    </Link>
                  </>
                ) : (
                  <span className="text-sm text-faint">First version</span>
                )}
              </div>
            </li>
          );
        })}
      </ol>
      {events.isError && <p className="py-3 text-sm text-danger">Label history could not be loaded: {(events.error as Error).message}</p>}
    </div>
  );
}

const LINKED: Record<LinkedState, string> = {
  started: "started",
  pending: "pending",
  superseded: "superseded",
  first_version: "first version",
  not_started: "not started",
};

const linkedText = (state: LinkedState, by?: number) => (state === "superseded" && by ? `superseded by v${by}` : LINKED[state] ?? state);

/** What the prompt's linked schedules did for one version: the state, each schedule (linked to
 * its run when one started) and the engine's note. */
function LinkedLine({ linked }: { linked: LinkedVersion }) {
  const overall = linkedText(linked.state, linked.superseded_by);
  const link = "inline-flex min-h-6 items-center font-mono text-[12.5px] underline-offset-4 hover:text-foreground pointer-coarse:min-h-11";
  return (
    <div className="mt-1 text-sm">
      <p className="flex flex-wrap items-baseline gap-x-2">
        <span className="text-faint">Linked schedules</span>
        <span className={cn("font-semibold", linked.state === "not_started" && "text-warning")}>{overall}</span>
        {linked.schedules.map((x, i) => {
          const own = linkedText(x.state, x.superseded_by);
          return (
            <span key={x.schedule} className="inline-flex items-baseline gap-x-1.5">
              {x.run ? (
                <Tooltip content={`Open run ${x.run}`}>
                  <Link to={`/schedules/${encodeURIComponent(x.schedule)}?run=${encodeURIComponent(x.run)}`} className={cn(link, "underline")}>
                    {x.schedule}
                  </Link>
                </Tooltip>
              ) : (
                <Link to={`/schedules/${encodeURIComponent(x.schedule)}`} className={cn(link, "hover:underline")}>
                  {x.schedule}
                </Link>
              )}
              {own !== overall && <span className="text-muted-foreground">{own}</span>}
              {i < linked.schedules.length - 1 && <span className="-ml-1.5 text-faint">,</span>}
            </span>
          );
        })}
      </p>
      {linked.note && <p className="text-muted-foreground [overflow-wrap:anywhere]">{linked.note}</p>}
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// Template

function TemplateTab({ prompt, versions }: { prompt: Prompt; versions: PromptVersionSummary[] }) {
  const [sp, setSp] = useSearchParams();
  const asked = Number(sp.get("v"));
  const v = versions.some((x) => x.version === asked) ? asked : defaultVersion(prompt);
  const view = sp.get("view") === "resolved" ? "resolved" : "raw";
  const q = useQuery({ queryKey: ["prompt", prompt.name, "version", v], queryFn: ({ signal }) => promptApi.version(prompt.name, v, signal), staleTime: Infinity });
  const labelsOf = (n: number) => Object.entries(prompt.labels).filter(([, x]) => x === n).map(([l]) => l);
  return (
    <div>
      <SectionHead
        id="tpl-h"
        title="Template"
        tools={
          <label className="flex items-center gap-2">
            <span>Version</span>
            <select
              className="h-9 border border-input bg-card px-2.5 font-mono text-sm pointer-coarse:h-11"
              value={v}
              onChange={(e) => setSp((p) => (p.set("v", e.target.value), p), { replace: true })}
            >
              {versions.map((x) => (
                <option key={x.version} value={x.version}>
                  v{x.version}
                  {[...labelsOf(x.version), x.version === prompt.latest_version ? "latest" : ""].filter(Boolean).map((l) => ` · ${l}`).join("")}
                </option>
              ))}
            </select>
          </label>
        }
      />
      {q.isError ? (
        <ErrorState error={q.error as Error} onRetry={() => q.refetch()} className="flex flex-col items-start gap-3 py-6" />
      ) : !q.data ? (
        <ListSkeleton />
      ) : (
        <VersionDetail v={q.data} view={view} onView={(x) => setSp((p) => (x === "raw" ? p.delete("view") : p.set("view", x), p), { replace: true })} />
      )}
    </div>
  );
}

function VersionDetail({ v, view, onView }: { v: PromptVersion; view: "raw" | "resolved"; onView: (v: "raw" | "resolved") => void }) {
  const row = "grid gap-1 border-b py-2.5 sm:grid-cols-[8.5rem_minmax(0,1fr)] sm:gap-4";
  const params: [string, Json][] = [...Object.entries(v.params ?? {}), ...Object.entries(v.config ?? {}).map(([k, x]) => [`config.${k}`, x] as [string, Json])];
  const placeholders = typeof v.template === "string" ? [] : v.template.flatMap((e) => ("placeholder" in e ? [e.placeholder] : []));
  return (
    <div className="grid gap-x-8 xl:grid-cols-[minmax(0,1fr)_22rem]">
      <div className="min-w-0">
        {v.resolved && (
          <div className="flex flex-wrap items-baseline gap-x-4 gap-y-1 border-b py-2.5 text-sm text-muted-foreground">
            <ToolSwitch
              label="Template text"
              options={[
                ["raw", "As written"],
                ["resolved", "With references resolved"],
              ]}
              value={view}
              onChange={onView}
            />
            <span>Langfuse prompt references are inlined in the resolved text; the checks compare it.</span>
          </div>
        )}
        <TemplateView template={view === "resolved" && v.resolved ? v.resolved : v.template} label={`Template of v${v.version}`} />
      </div>
      <aside aria-label="Version details" className="min-w-0">
        <h3 className="border-b-[1.5px] border-rule pb-2 pt-5 text-[15px] font-bold xl:pt-3">Model and parameters</h3>
        <dl className="text-sm">
          <div className={row}>
            <dt className="text-faint">Model</dt>
            <dd className="font-mono [overflow-wrap:anywhere]">{v.model ?? <span className="font-sans text-faint">Not set</span>}</dd>
          </div>
          {params.map(([k, x]) => (
            <div key={k} className={row}>
              <dt className="font-mono text-faint [overflow-wrap:anywhere]">{k}</dt>
              <dd className="whitespace-pre-wrap font-mono nums [overflow-wrap:anywhere]">{typeof x === "number" ? num(x) : jsonText(x, typeof x === "object")}</dd>
            </div>
          ))}
          {params.length === 0 && (
            <div className={row}>
              <dt className="text-faint">Parameters</dt>
              <dd className="text-faint">None set</dd>
            </div>
          )}
        </dl>
        <h3 className="border-b-[1.5px] border-rule pb-2 pt-5 text-[15px] font-bold">This version</h3>
        <dl className="text-sm">
          <div className={row}>
            <dt className="text-faint">Variables</dt>
            <dd className="flex flex-wrap gap-1">{v.variables.length ? v.variables.map((x) => <WithVariables key={x} text={`{{${x}}}`} />) : <span className="text-faint">None</span>}</dd>
          </div>
          {placeholders.length > 0 && (
            <div className={row}>
              <dt className="text-faint">Placeholders</dt>
              <dd className="font-mono">{placeholders.join(", ")}</dd>
            </div>
          )}
          <div className={row}>
            <dt className="text-faint">Created</dt>
            <dd className="nums">
              {utc(v.created_at)}
              {v.author && <span className="text-faint"> by {v.author}</span>}
            </dd>
          </div>
          {v.upstream && (
            <div className={row}>
              <dt className="text-faint">Imported</dt>
              <dd>
                Langfuse version <span className="font-mono">{v.upstream.version}</span>
                {v.upstream_deleted && <span className="block font-semibold text-warning">Deleted at the source; kept for history.</span>}
              </dd>
            </div>
          )}
          <div className={row}>
            <dt className="text-faint">Content hash</dt>
            <dd className="font-mono text-[12.5px] [overflow-wrap:anywhere]" translate="no">
              {v.content_hash}
            </dd>
          </div>
        </dl>
      </aside>
    </div>
  );
}

// ---------------------------------------------------------------------------------------------
// Evaluations, runs and traces

function LinksTab({ name, links }: { name: string; links: PromptLinks }) {
  const traces = links.versions.filter((v) => v.traces > 0);
  const totalTraces = traces.reduce((s, v) => s + v.traces, 0);
  const head = "border-b px-3 py-2 text-left text-[11px] font-bold uppercase tracking-[0.1em] text-faint whitespace-nowrap";
  const cell = "border-b px-3 py-2";
  return (
    <div>
      <SectionHead id="suites-h" title="Prompt suites" tools={<span>Eval runs that share an experiment, a dataset and this prompt.</span>} />
      {links.suites.length === 0 ? (
        <p className="max-w-prose py-4 text-base text-muted-foreground">
          No evaluations yet. Pass the version to <code className="bg-muted px-1 font-mono text-foreground">vigily.evaluate(..., prompt=p)</code>; once two versions are evaluated on the same dataset,
          their verdict compares them item by item.
        </p>
      ) : (
        links.suites.map((s) => (
          <section key={s.key} aria-label={`Suite ${s.experiment ?? ""} on ${s.dataset ?? ""}`} className="pt-3">
            <h3 className="text-[15px] font-bold">
              <span className="font-mono">{s.experiment ?? "No experiment"}</span>
              <span className="font-normal text-faint"> on </span>
              <span className="font-mono">{s.dataset ?? "no dataset"}</span>
            </h3>
            <p className="text-sm text-faint">
              Versions {s.versions.map((v) => `v${v}`).join(", ")}, {s.runs.length} {s.runs.length === 1 ? "run" : "runs"}
            </p>
            <div className="mt-2 overflow-x-auto">
              <table className="w-full min-w-[34rem] border-collapse text-sm">
                <thead>
                  <tr>
                    <th scope="col" className={head}>
                      Run
                    </th>
                    <th scope="col" className={cn(head, "text-right")}>
                      Version
                    </th>
                    {s.scores.map((sc) => (
                      <th key={sc} scope="col" className={cn(head, "text-right font-mono normal-case tracking-normal")}>
                        {sc}
                      </th>
                    ))}
                    <th scope="col" className={head}>
                      Status
                    </th>
                    <th scope="col" className={cn(head, "text-right")}>
                      Created
                    </th>
                  </tr>
                </thead>
                <tbody>
                  {[...s.runs].reverse().map((r) => (
                    <tr key={r.run_id} className="hover:bg-hover">
                      <th scope="row" className={cn(cell, "text-left font-normal")}>
                        <Link to={`/runs/${r.run_id}?tab=items`} className="inline-flex min-h-6 items-center font-mono text-[13px] underline-offset-4 hover:underline">
                          {r.name}
                        </Link>
                      </th>
                      <td className={cn(cell, "text-right font-mono nums")}>v{r.version}</td>
                      {s.scores.map((sc) => (
                        <td key={sc} className={cn(cell, "text-right font-mono nums")}>
                          {num(r.scores[sc])}
                        </td>
                      ))}
                      <td className={cell}>
                        <StatusBadge status={r.status} />
                      </td>
                      <td className={cn(cell, "text-right text-muted-foreground")}>
                        <Tooltip content={utc(r.created_at)}>
                          <span>{ago(r.created_at)}</span>
                        </Tooltip>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </section>
        ))
      )}

      <SectionHead id="runs-h" title="Linked runs" tools={<span>Runs whose __prompt__ parameter names a version.</span>} />
      {links.runs.length === 0 ? (
        <p className="py-4 text-base text-muted-foreground">No runs link to this prompt.</p>
      ) : (
        <div className="overflow-x-auto">
          <table className="w-full min-w-[34rem] border-collapse text-sm" aria-labelledby="runs-h">
            <thead>
              <tr>
                <th scope="col" className={head}>
                  Run
                </th>
                <th scope="col" className={head}>
                  Kind
                </th>
                <th scope="col" className={cn(head, "text-right")}>
                  Version
                </th>
                <th scope="col" className={head}>
                  Status
                </th>
                <th scope="col" className={cn(head, "text-right")}>
                  Created
                </th>
              </tr>
            </thead>
            <tbody>
              {links.runs.map((r) => (
                <tr key={r.run_id} className="hover:bg-hover">
                  <th scope="row" className={cn(cell, "text-left font-normal")}>
                    <Link to={`/runs/${r.run_id}`} className="inline-flex min-h-6 items-center font-mono text-[13px] underline-offset-4 hover:underline">
                      {r.name}
                    </Link>
                    {r.experiment && <span className="block text-xs text-faint">{r.experiment}</span>}
                  </th>
                  <td className={cell}>{r.kind === "eval" ? "Evaluation" : r.kind === "training" ? "Training" : r.kind}</td>
                  <td className={cn(cell, "text-right font-mono nums")}>v{r.version}</td>
                  <td className={cell}>
                    <StatusBadge status={r.status} />
                  </td>
                  <td className={cn(cell, "text-right text-muted-foreground")}>
                    <Tooltip content={utc(r.created_at)}>
                      <span>{ago(r.created_at)}</span>
                    </Tooltip>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      <SectionHead
        id="traces-h"
        title="Traces"
        tools={
          totalTraces > 0 && (
            <Link to={tracesHref(name)} className="inline-flex min-h-6 items-center font-semibold text-foreground underline underline-offset-4">
              Open all {integer(totalTraces)} in Traces
            </Link>
          )
        }
      />
      {traces.length === 0 ? (
        <p className="max-w-prose py-4 text-base text-muted-foreground">
          No traces name this prompt. Spans link through <code className="bg-muted px-1 font-mono text-foreground">vigily.prompt.name</code> and{" "}
          <code className="bg-muted px-1 font-mono text-foreground">vigily.prompt.version</code>, or Langfuse&apos;s prompt attributes.
        </p>
      ) : (
        <ul aria-labelledby="traces-h" className="text-base">
          {traces.map((v) => (
            <li key={v.version} className="flex flex-wrap items-baseline justify-between gap-x-4 border-b py-2">
              <span>
                <span className="font-mono font-semibold nums">v{v.version}</span>
                <span className="ml-3 text-muted-foreground nums">
                  {integer(v.traces)} {v.traces === 1 ? "trace" : "traces"}
                </span>
              </span>
              <Link to={tracesHref(name, v.version)} className="inline-flex min-h-6 items-center text-sm underline underline-offset-4 pointer-coarse:min-h-11">
                Show the traces of v{v.version}
              </Link>
            </li>
          ))}
        </ul>
      )}
      <p className="pt-4 text-sm text-faint">
        Drift thresholds, watched labels and linked schedules for this prompt are in{" "}
        <Link to={`/settings/prompts?prompt=${encodeURIComponent(name)}`} className="inline-flex min-h-6 items-center underline underline-offset-4 hover:text-foreground">
          Settings, Prompts
        </Link>
        .
      </p>
    </div>
  );
}
