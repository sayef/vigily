import { Search } from "lucide-react";
import { useEffect, useMemo, useRef, useState } from "react";
import { Link, useSearchParams } from "react-router";
import { Insight, PageHeader } from "@/components/page";
import { diffHref, LabelChip, LevelTag, needsLook, pairLabel, PromptName, promptHref, SourceBadge, VerdictTag } from "@/components/prompts";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { Tooltip } from "@/components/ui/tooltip";
import type { LinkCounts, Prompt } from "@/lib/api";
import { ago, integer, utc } from "@/lib/format";
import { useDebounced, useTitle } from "@/lib/hooks";
import { usePrompts } from "@/lib/queries";
import { cn, typing } from "@/lib/utils";

const VERDICTS: [string, string][] = [
  ["", "Any verdict"],
  ["look", "Major or regressed"],
  ["major", "Major change"],
  ["moderate", "Moderate change"],
  ["minor", "Minor or smaller"],
  ["regressed", "Regressed"],
  ["improved", "Improved"],
  ["none", "Not checked yet"],
];

function verdictMatches(p: Prompt, f: string): boolean {
  const d = p.drift;
  switch (f) {
    case "":
      return true;
    case "look":
      return needsLook(d);
    case "major":
    case "moderate":
      return d?.level === f;
    case "minor":
      return !!d && ["minor", "cosmetic", "unchanged"].includes(d.level);
    case "regressed":
    case "improved":
      return d?.behaviour === f;
    case "none":
      return !d;
    default:
      return true;
  }
}

/** Every folder (`support/`, `support/billing/`) with the number of prompts under it. */
function foldersOf(prompts: Prompt[]): [string, number][] {
  const n = new Map<string, number>();
  for (const p of prompts) {
    const parts = p.name.split("/").slice(0, -1);
    for (let i = 1; i <= parts.length; i++) {
      const f = `${parts.slice(0, i).join("/")}/`;
      n.set(f, (n.get(f) ?? 0) + 1);
    }
  }
  return [...n.entries()].sort(([a], [b]) => a.localeCompare(b));
}

const select = "h-9 max-w-full border border-input bg-card px-2.5 text-sm pointer-coarse:h-11 max-sm:min-w-0 max-sm:flex-1 max-sm:basis-[calc(50%-0.3125rem)]";

/** `/prompts`: every prompt with its folder, source, versions, labels, last verdict and links. */
export function PromptsPage() {
  useTitle("Prompts");
  const [sp, setSp] = useSearchParams();
  const q = usePrompts();
  const folder = sp.get("folder") ?? "";
  const source = sp.get("source") ?? "";
  const verdict = sp.get("verdict") ?? "";
  const tag = sp.get("tag") ?? "";
  const text = sp.get("q") ?? "";
  const set = (k: string, v: string) => setSp((p) => (v ? p.set(k, v) : p.delete(k), p), { replace: true });
  const clear = () => setSp(new URLSearchParams(), { replace: true });

  // The search box writes to the URL a moment after typing stops.
  const [typed, setTyped] = useState(text);
  const debounced = useDebounced(typed.trim(), 200);
  useEffect(() => {
    if (debounced !== text) set("q", debounced);
    // Only the debounced text drives this.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [debounced]);
  const search = useRef<HTMLInputElement>(null);
  useEffect(() => {
    const on = (e: KeyboardEvent) => {
      if (e.key === "/" && !typing(e) && !e.metaKey && !e.ctrlKey && !document.querySelector("[role=dialog]")) {
        e.preventDefault();
        search.current?.focus();
      }
    };
    window.addEventListener("keydown", on);
    return () => window.removeEventListener("keydown", on);
  }, []);

  const all = useMemo(() => q.data?.prompts ?? [], [q.data]);
  const links = q.data?.links ?? {};
  const folders = useMemo(() => foldersOf(all), [all]);
  const tags = useMemo(() => [...new Set(all.flatMap((p) => p.tags))].sort(), [all]);
  const needle = text.toLowerCase();
  const shown = all.filter(
    (p) =>
      (!folder || p.name.startsWith(folder)) &&
      (!source || p.source === source) &&
      (!tag || p.tags.includes(tag)) &&
      verdictMatches(p, verdict) &&
      (!needle || p.name.toLowerCase().includes(needle) || p.tags.some((t) => t.toLowerCase().includes(needle))),
  );
  const filtered = !!(folder || source || verdict || tag || text);
  const bad = all.filter((p) => needsLook(p.drift));
  const imported = all.filter((p) => p.source === "langfuse").length;

  if (q.isError) return <ErrorState error={q.error as Error} onRetry={() => q.refetch()} />;
  if (q.data && all.length === 0) return <EmptyPrompts />;

  return (
    <div className="px-4 pb-16 pt-5 md:px-6">
      <PageHeader title="Prompts">
        {q.data ? (
          <>
            <span>
              <b>{integer(all.length)}</b> {all.length === 1 ? "prompt" : "prompts"}
            </span>
            {imported > 0 && (
              <span>
                <b>{integer(imported)}</b> from Langfuse
              </span>
            )}
            <span>
              <b className={bad.length ? "text-danger!" : undefined}>{bad.length}</b> with a major change or a regression
            </span>
          </>
        ) : (
          " "
        )}
      </PageHeader>
      {bad.length > 0 && bad[0].drift && (
        <Insight tag="Needs a look" tone="bad" action={<Link to={diffHref(bad[0].name, bad[0].drift.from, bad[0].drift.to)}>Open the diff</Link>}>
          {bad[0].drift.summary}
          {bad.length > 1 && <span className="text-muted-foreground"> And {bad.length - 1} more.</span>}
        </Insight>
      )}

      <div className="mt-4 grid gap-x-6 lg:grid-cols-[13rem_minmax(0,1fr)]">
        <FolderTree folders={folders} total={all.length} current={folder} loading={!q.data} />
        <div className="min-w-0">
          <div className="flex flex-wrap items-center gap-2.5 border-b pb-2.5" role="search" aria-label="Filter prompts">
            <label className="relative min-w-[12rem] flex-1 basis-56 max-sm:basis-full">
              <span className="sr-only">Find a prompt by name or tag</span>
              <Search className="pointer-events-none absolute left-2.5 top-1/2 size-4 -translate-y-1/2 text-faint" aria-hidden />
              <Input
                ref={search}
                value={typed}
                onChange={(e) => setTyped(e.target.value)}
                onKeyDown={(e) => e.key === "Escape" && (setTyped(""), e.currentTarget.blur())}
                placeholder="Find a name or tag…"
                className="h-9 pl-8"
                spellCheck={false}
              />
            </label>
            <select aria-label="Folder" className={cn(select, "lg:hidden")} value={folder} onChange={(e) => set("folder", e.target.value)}>
              <option value="">All folders</option>
              {folders.map(([f, n]) => (
                <option key={f} value={f}>
                  {f} ({n})
                </option>
              ))}
            </select>
            <select aria-label="Source" className={cn(select, "w-36")} value={source} onChange={(e) => set("source", e.target.value)}>
              <option value="">Any source</option>
              <option value="vigily">vigily</option>
              <option value="langfuse">Langfuse</option>
            </select>
            <select aria-label="Last verdict" className={cn(select, "w-48")} value={verdict} onChange={(e) => set("verdict", e.target.value)}>
              {VERDICTS.map(([v, l]) => (
                <option key={v} value={v}>
                  {l}
                </option>
              ))}
            </select>
            {tags.length > 0 && (
              <select aria-label="Tag" className={cn(select, "w-36")} value={tag} onChange={(e) => set("tag", e.target.value)}>
                <option value="">Any tag</option>
                {tags.map((t) => (
                  <option key={t} value={t}>
                    {t}
                  </option>
                ))}
              </select>
            )}
            {filtered && (
              <Button variant="ghost" onClick={() => (setTyped(""), clear())}>
                Clear filters
              </Button>
            )}
          </div>
          {!q.data ? (
            <div className="flex flex-col gap-2 pt-3" aria-busy>
              {Array.from({ length: 5 }, (_, i) => (
                <Skeleton key={i} className="h-12" />
              ))}
            </div>
          ) : shown.length === 0 ? (
            <div className="max-w-lg py-10">
              <p className="text-base">No prompts match these filters.</p>
              <Button className="mt-3" onClick={() => (setTyped(""), clear())}>
                Clear the filters
              </Button>
            </div>
          ) : (
            <PromptTable prompts={shown} links={links} />
          )}
          {q.data && shown.length > 0 && filtered && (
            <p className="pt-3 text-sm text-faint nums" aria-live="polite">
              {shown.length} of {all.length} prompts match.
            </p>
          )}
        </div>
      </div>
    </div>
  );
}

function FolderTree({ folders, total, current, loading }: { folders: [string, number][]; total: number; current: string; loading: boolean }) {
  const [sp] = useSearchParams();
  const href = (f: string) => {
    const p = new URLSearchParams(sp);
    if (f) p.set("folder", f);
    else p.delete("folder");
    const s = p.toString();
    return s ? `/prompts?${s}` : "/prompts";
  };
  const item = (active: boolean) =>
    cn(
      "flex min-h-8 items-center justify-between gap-2 border-l-[3px] py-1 pl-2.5 pr-1 text-sm pointer-coarse:min-h-11",
      active ? "border-rule bg-muted font-bold text-foreground" : "border-transparent text-muted-foreground hover:bg-hover hover:text-foreground",
    );
  return (
    <nav aria-label="Folders" className="hidden lg:block">
      <h2 className="mb-1.5 text-[11px] font-bold uppercase tracking-[0.1em] text-faint">Folders</h2>
      {loading ? (
        <Skeleton className="h-32" />
      ) : (
        <ul>
          <li>
            <Link to={href("")} className={item(!current)} aria-current={!current ? "page" : undefined}>
              All prompts <span className="font-mono text-xs font-normal text-faint nums">{total}</span>
            </Link>
          </li>
          {folders.map(([f, n]) => {
            const depth = f.split("/").length - 2;
            const name = f.split("/").slice(-2, -1)[0];
            return (
              <li key={f}>
                <Link to={href(f)} className={item(current === f)} style={{ paddingLeft: `${10 + depth * 12}px` }} aria-current={current === f ? "page" : undefined} title={f}>
                  <span className="min-w-0 truncate font-mono text-[12.5px]">{name}/</span>
                  <span className="font-mono text-xs font-normal text-faint nums">{n}</span>
                </Link>
              </li>
            );
          })}
        </ul>
      )}
    </nav>
  );
}

const GRID = "md:grid md:grid-cols-[minmax(0,2.4fr)_5.5rem_3.5rem_minmax(0,1.3fr)_minmax(0,1.7fr)_minmax(0,1fr)] md:items-start md:gap-x-4";

function PromptTable({ prompts, links }: { prompts: Prompt[]; links: Record<string, LinkCounts> }) {
  return (
    <div role="table" aria-label="Prompts" className="text-base">
      <div role="row" className={cn(GRID, "hidden border-b py-2 pl-2.5 text-[11px] font-bold uppercase tracking-[0.1em] text-faint md:grid")}>
        <span role="columnheader">Prompt</span>
        <span role="columnheader">Source</span>
        <span role="columnheader" className="text-right">
          Latest
        </span>
        <span role="columnheader">Labels</span>
        <span role="columnheader">Last verdict</span>
        <span role="columnheader">Linked</span>
      </div>
      {prompts.map((p) => (
        <PromptRow key={p.name} p={p} links={links[p.name]} />
      ))}
    </div>
  );
}

function linkText(l: LinkCounts | undefined): string {
  if (!l) return "";
  return [
    l.suites && `${l.suites} ${l.suites === 1 ? "suite" : "suites"}`,
    l.eval_runs && `${l.eval_runs} eval ${l.eval_runs === 1 ? "run" : "runs"}`,
    l.runs && `${l.runs} other ${l.runs === 1 ? "run" : "runs"}`,
    l.traces && `${integer(l.traces)} ${l.traces === 1 ? "trace" : "traces"}`,
  ]
    .filter(Boolean)
    .join(", ");
}

function PromptRow({ p, links }: { p: Prompt; links: LinkCounts | undefined }) {
  const d = p.drift;
  const bad = needsLook(d);
  const labels = Object.entries(p.labels).sort(([a], [b]) => (a === "production" ? -1 : b === "production" ? 1 : a.localeCompare(b)));
  const linked = linkText(links);
  return (
    <div role="row" className={cn("border-b py-2.5 pl-2.5 hover:bg-hover max-md:flex max-md:flex-col max-md:gap-1", GRID, bad && "shadow-[inset_3px_0_0_var(--danger)]")}>
      <span role="cell" className="flex min-w-0 flex-col">
        <Link to={promptHref(p.name)} className="inline-flex min-h-6 min-w-0 items-center text-[13.5px] underline-offset-4 hover:underline pointer-coarse:min-h-11">
          <PromptName name={p.name} />
        </Link>
        <span className="text-xs text-faint">
          {p.kind === "chat" ? "Chat" : "Text"}
          {p.tags.length > 0 && <>, tagged {p.tags.join(", ")}</>}
          {", "}
          <Tooltip content={utc(p.updated_at)}>
            <span>changed {ago(p.updated_at)}</span>
          </Tooltip>
        </span>
      </span>
      <span role="cell" className="flex items-center md:min-h-6">
        <span className="sr-only">Source: </span>
        <SourceBadge source={p.source} />
      </span>
      <span role="cell" className="font-mono text-[13px] nums md:min-h-6 md:pt-0.5 md:text-right max-md:hidden">
        v{p.latest_version}
      </span>
      <span role="cell" className="flex min-w-0 flex-wrap items-center gap-1 md:min-h-6">
        <span className="font-mono text-[13px] nums md:hidden">v{p.latest_version} latest</span>
        {labels.length ? labels.map(([l, v]) => <LabelChip key={l} label={l} version={v} />) : <span className="text-sm text-faint max-md:hidden">No labels</span>}
      </span>
      <span role="cell" className="min-w-0">
        {d ? (
          <Link to={diffHref(p.name, d.from, d.to)} className="group flex min-h-6 flex-col pointer-coarse:min-h-11" aria-label={`Last verdict: ${d.summary}`}>
            <span className="flex flex-wrap items-center gap-x-3">
              <LevelTag level={d.level} />
              <VerdictTag verdict={d.behaviour} />
            </span>
            <span className="text-xs text-faint group-hover:text-foreground group-hover:underline">
              v{d.from} to v{d.to}, against {pairLabel(d.pair)}
            </span>
          </Link>
        ) : (
          <span className="text-sm text-faint">Not checked yet</span>
        )}
      </span>
      <span role="cell" className="text-sm text-muted-foreground md:pt-0.5">
        {linked || <span className="text-faint">Nothing linked</span>}
      </span>
    </div>
  );
}

function EmptyPrompts() {
  return (
    <div className="px-4 pb-16 pt-5 md:px-6">
      <PageHeader title="Prompts">
        <span>Versioned prompts, their labels and how each change moved your evaluations.</span>
      </PageHeader>
      <div className="max-w-2xl py-6">
        <h2 className="text-lg font-bold">No prompts yet</h2>
        <p className="mt-1 text-base text-muted-foreground">
          Push a prompt from Python or the command line. Each push with new content makes a version; labels such as <code className="font-mono text-foreground">production</code> point at one. vigily
          then compares each new version with the one before and with the version its labels left.
        </p>
        <pre className="mt-4 overflow-x-auto bg-muted p-4 font-mono text-sm leading-relaxed">
          <code>{`import vigily

vigily.prompts.push(
    "support/answer",
    template=[{"role": "system", "content": "Answer briefly."},
              {"role": "user", "content": "{{question}}"}],
    model="example-model", labels=["staging"],
)`}</code>
        </pre>
        <p className="mt-4 text-sm text-muted-foreground">
          Or run <code className="bg-muted px-1 font-mono text-foreground">vigily prompts push support/answer --file answer.toml</code>. Prompts kept in Langfuse can be imported read-only from{" "}
          <Link to="/settings/connectors" className="inline-flex min-h-6 items-center font-semibold text-foreground underline underline-offset-4">
            Settings, Connectors
          </Link>
          .
        </p>
      </div>
    </div>
  );
}
