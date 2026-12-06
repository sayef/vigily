import { useQuery } from "@tanstack/react-query";
import { ArrowLeftRight } from "lucide-react";
import { Fragment } from "react";
import { Link, useNavigate, useParams, useSearchParams } from "react-router";
import { jsonText } from "@/components/evals";
import { Caption, Insight, PageHeader, SectionHead } from "@/components/page";
import { LevelTag, levelLabel, needsLook, pairLabel, pValue, PromptName, promptHref, signed, VerdictTag, WithVariables } from "@/components/prompts";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import { Tooltip } from "@/components/ui/tooltip";
import { type DiffBlock, type DiffLine, type DiffSpan, type DriftCheck, type Finding, type Json, promptApi, type PromptDrift, type PromptVersion } from "@/lib/api";
import { useCrumbs } from "@/lib/crumbs";
import { integer, num, utc } from "@/lib/format";
import { useMediaQuery, useTitle } from "@/lib/hooks";
import { cn } from "@/lib/utils";

type Behaviour = Extract<DriftCheck, { check: "behaviour" }>;
const isBehaviour = (c: DriftCheck): c is Behaviour => c.check === "behaviour";

/** `/prompts/:name/diff?from=&to=`: the verdict of two versions and their side-by-side diff. */
export function PromptDiffPage() {
  const name = useParams().name ?? "";
  const [sp] = useSearchParams();
  const navigate = useNavigate();
  const from = Number(sp.get("from")) || null;
  const to = Number(sp.get("to")) || null;
  const versions = useQuery({ queryKey: ["prompt", name, "versions"], queryFn: ({ signal }) => promptApi.versions(name, signal) });
  const diff = useQuery({ queryKey: ["prompt", name, "diff", from, to], queryFn: ({ signal }) => promptApi.diff(name, from, to, signal), staleTime: 10_000 });
  const d = diff.data;
  const title = d ? `${name} v${d.from} to v${d.to}` : name;
  useTitle(title);
  useCrumbs([{ label: "Prompts", to: "/prompts" }, { label: name, to: promptHref(name), mono: true }, { label: d ? `v${d.from} to v${d.to}` : "Diff" }]);
  const go = (f: number, t: number) => navigate(`/prompts/${encodeURIComponent(name)}/diff?from=${f}&to=${t}`, { replace: true });

  if (diff.isError) return <ErrorState error={diff.error as Error} onRetry={() => diff.refetch()} />;
  const list = versions.data?.versions ?? [];
  const behaviour = d?.checks.filter(isBehaviour) ?? [];

  return (
    <div className="px-4 pb-16 pt-5 md:px-6">
      <PageHeader
        title={<PromptName name={name} />}
        actions={
          d &&
          list.length > 1 && (
            <div className="flex flex-wrap items-center gap-2" role="group" aria-label="Versions compared">
              <VersionSelect label="Older version" value={d.from} options={list.map((v) => v.version)} onChange={(v) => go(v, d.to)} />
              <Tooltip content="Swap the two versions">
                <Button variant="outline" size="icon" aria-label="Swap the two versions" onClick={() => go(d.to, d.from)}>
                  <ArrowLeftRight />
                </Button>
              </Tooltip>
              <VersionSelect label="Newer version" value={d.to} options={list.map((v) => v.version)} onChange={(v) => go(d.from, v)} />
            </div>
          )
        }
      >
        {d ? (
          <>
            <span>
              <b className="font-mono">v{d.from}</b> to <b className="font-mono">v{d.to}</b>
            </span>
            <span>compared as {pairLabel(d.pair)}</span>
            <span className="inline-flex items-center gap-1.5">
              level <LevelTag level={d.level} />
            </span>
            {d.behaviour && (
              <span className="inline-flex items-center gap-1.5">
                behaviour <VerdictTag verdict={d.behaviour} />
              </span>
            )}
            <Tooltip content={`Thresholds digest ${d.config_digest}`}>
              <span className="nums">Checked {utc(d.computed_at)}</span>
            </Tooltip>
          </>
        ) : (
          <Skeleton className="h-4 w-72" />
        )}
      </PageHeader>
      {d && (
        <Insight tag={needsLook(d) ? (d.behaviour === "regressed" ? "Regressed" : "Major change") : d.behaviour === "improved" ? "Improved" : levelLabel(d.level)} tone={needsLook(d) ? "bad" : d.behaviour === "improved" ? "good" : "plain"}>
          {d.summary}
        </Insight>
      )}
      {!d ? (
        <div className="flex flex-col gap-3 pt-6" aria-busy>
          <Skeleton className="h-6 w-64" />
          <Skeleton className="h-48" />
        </div>
      ) : (
        <>
          <div className="grid gap-x-8 xl:grid-cols-[minmax(0,1fr)_22rem]">
            <div className="min-w-0 xl:order-1">
              <SectionHead id="diff-h" title="Changes" />
              <Blocks d={d} />
              <ParameterDiff name={name} from={d.from} to={d.to} />
            </div>
            <aside aria-label="Verdict" className="min-w-0 xl:order-2">
              <Verdict d={d} />
            </aside>
          </div>
          {behaviour.map((b) => (
            <BehaviourEvidence key={b.suite} b={b} from={d.from} to={d.to} />
          ))}
          {behaviour.length === 0 && (
            <>
              <SectionHead title="Behaviour" />
              <p className="max-w-prose py-3 text-base text-muted-foreground">
                Not evaluated yet: no prompt suite has finished runs of both v{d.from} and v{d.to}. Evaluate both versions on the same dataset with{" "}
                <code className="bg-muted px-1 font-mono text-foreground">vigily.evaluate(..., prompt=...)</code>, or link a schedule to this prompt, and the verdict adds the evidence.
              </p>
            </>
          )}
        </>
      )}
    </div>
  );
}

function VersionSelect({ label, value, options, onChange }: { label: string; value: number; options: number[]; onChange: (v: number) => void }) {
  return (
    <select aria-label={label} value={value} onChange={(e) => onChange(Number(e.target.value))} className="h-9 border border-input bg-card px-2.5 font-mono text-sm pointer-coarse:h-11">
      {options.map((v) => (
        <option key={v} value={v}>
          v{v}
        </option>
      ))}
    </select>
  );
}

// ---------------------------------------------------------------------------------------------
// The verdict: each check's level and evidence, and the explanation lines.

const FINDING: Record<string, string> = {
  kind_changed: "Kind changed",
  variable_removed: "Variable removed",
  variable_renamed: "Variable renamed",
  variable_added: "Variable added",
  placeholder_added: "Placeholder added",
  placeholder_removed: "Placeholder removed",
  system_added: "System message added",
  system_removed: "System message removed",
  messages_changed: "Messages added, removed or reordered",
  response_format_changed: "Response format changed",
  tools_changed: "Tools changed",
  format_phrase_added: "Output-format instruction added",
  format_phrase_removed: "Output-format instruction removed",
  few_shot_count_changed: "Number of few-shot examples changed",
  few_shot_changed: "Few-shot examples edited",
  model: "Model",
  temperature: "Temperature",
  max_tokens: "Maximum tokens",
};

const value = (v: Json | undefined) => (v === undefined ? "not set" : typeof v === "number" ? num(v) : jsonText(v) || "empty");

function FindingLine({ f }: { f: Finding }) {
  const what = f.key && !FINDING[f.what] ? f.key : (FINDING[f.what] ?? f.what);
  return (
    <li className="flex flex-wrap items-baseline gap-x-2 py-0.5">
      <LevelTag level={f.level} className="w-[5.5rem] text-xs" />
      <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
        {f.what === "param" || f.what === "config" ? <span className="font-mono">{f.key}</span> : what}
        {f.detail && (
          <>
            : <span className="font-mono">{f.detail}</span>
          </>
        )}
        {(f.from !== undefined || f.to !== undefined) && (
          <span className="font-mono text-muted-foreground">
            {" "}
            {value(f.from)} → {value(f.to)}
          </span>
        )}
      </span>
    </li>
  );
}

function Verdict({ d }: { d: PromptDrift }) {
  const statics = d.checks.filter((c) => !isBehaviour(c));
  const head = "text-[15px] font-bold";
  return (
    <div>
      <SectionHead title="Verdict" />
      {d.explanation.length > 0 && (
        <ul className="list-disc border-b py-3 pl-5 text-base marker:text-faint">
          {d.explanation.map((l, i) => (
            <li key={i} className="py-0.5">
              {l}
            </li>
          ))}
        </ul>
      )}
      <dl>
        {statics.map((c, i) => (
          <div key={`${c.check}-${i}`} className="border-b py-2.5">
            <dt className="flex items-baseline justify-between gap-3">
              <span className={head}>{c.check === "structural" ? "Structure" : c.check === "text" ? "Text" : c.check === "parameters" ? "Model and parameters" : c.check}</span>
              {"level" in c && <LevelTag level={c.level} />}
            </dt>
            <dd className="mt-1 text-sm">
              <CheckEvidence c={c} />
            </dd>
          </div>
        ))}
        {d.checks.filter(isBehaviour).map((b) => (
          <div key={b.suite} className="border-b py-2.5">
            <dt className="flex items-baseline justify-between gap-3">
              <span className={head}>Behaviour</span>
              <VerdictTag verdict={b.verdict} />
            </dt>
            <dd className="mt-1 text-sm text-muted-foreground">
              {b.experiment ?? "No experiment"} on {b.dataset ?? "no dataset"}: {b.scores.length} {b.scores.length === 1 ? "score" : "scores"}
              {b.segments?.length ? `, ${b.segments.length} ${b.segments.length === 1 ? "segment" : "segments"} changed` : ""}. Details below.
            </dd>
          </div>
        ))}
      </dl>
      <p className="pt-2 text-xs text-faint">Levels sort and explain a change; they do not say whether the new version is better. Behaviour does.</p>
    </div>
  );
}

function CheckEvidence({ c }: { c: DriftCheck }) {
  if (c.check === "structural" || c.check === "parameters") {
    const findings = (c as { findings: Finding[] }).findings ?? [];
    if (!findings.length) return <span className="text-faint">{c.check === "structural" ? "Same messages, variables and output format." : "Same model and parameters."}</span>;
    return (
      <ul>
        {findings.map((f, i) => (
          <FindingLine key={i} f={f} />
        ))}
      </ul>
    );
  }
  if (c.check === "text") {
    const t = c as Extract<DriftCheck, { check: "text" }>;
    if (!t.messages?.length && t.token_distance === 0) return <span className="text-faint">The text is the same.</span>;
    return (
      <div>
        <p className="text-muted-foreground nums">
          {Math.round(t.token_distance * 1000) / 10}&nbsp;% of the words changed{t.message ? ` in ${t.message}` : ""}, {integer(t.changed_lines)} {t.changed_lines === 1 ? "line" : "lines"} added or removed.
        </p>
        {(t.messages?.length ?? 0) > 1 && (
          <ul className="mt-1">
            {t.messages!.map((m) => (
              <li key={m.message} className="flex flex-wrap items-baseline gap-x-2 py-0.5">
                <LevelTag level={m.level} className="w-[5.5rem] text-xs" />
                <span className="font-mono">{m.message}</span>
                <span className="text-muted-foreground nums">{Math.round(m.token_distance * 1000) / 10}&nbsp;%</span>
              </li>
            ))}
          </ul>
        )}
      </div>
    );
  }
  return <span className="text-faint">A check this version of the app does not describe.</span>;
}

// ---------------------------------------------------------------------------------------------
// Behaviour: per-score Δ, tests, corrected p, effect size, power, and segments.

const TEST: Record<string, string> = {
  "wilcoxon signed-rank": "Wilcoxon (Pratt)",
  "mcnemar mid-p": "McNemar mid-p",
  "mcnemar z": "McNemar z",
  "mann-whitney u": "Mann–Whitney U",
};

function BehaviourEvidence({ b, from, to }: { b: Behaviour; from: number; to: number }) {
  const head = "border-b px-3 py-2 text-left text-[11px] font-bold uppercase tracking-[0.1em] text-faint whitespace-nowrap";
  const r = "border-b px-3 py-2 text-right font-mono text-[13px] nums whitespace-nowrap";
  const tip = (label: string, t: string, right = true) => (
    <th scope="col" className={cn(head, right && "text-right")}>
      <Tooltip content={t}>
        <span tabIndex={0} className="cursor-help underline decoration-dotted underline-offset-4">
          {label}
        </span>
      </Tooltip>
    </th>
  );
  return (
    <section aria-label={`Behaviour on ${b.dataset ?? "the dataset"}`}>
      <SectionHead
        title={
          b.source === "traces" ? (
            <>Behaviour: production traces</>
          ) : (
            <>
              Behaviour: <span className="font-mono">{b.experiment ?? "no experiment"}</span> <span className="font-normal text-faint">on</span> <span className="font-mono">{b.dataset ?? "no dataset"}</span>
            </>
          )
        }
        tools={<VerdictTag verdict={b.verdict} />}
      />
      {b.source === "traces" ? (
        <p className="py-2.5 text-sm text-muted-foreground">
          Production traces of v{from} before {b.windows?.label ?? "the label"} moved ({b.windows?.n_from ?? 0} scored) against those of v{to} after it ({b.windows?.n_to ?? 0} scored
          {b.windows?.complete ? "" : ", window still open"}), by the Mann–Whitney U test. Scores are corrected for each other (Benjamini–Hochberg). Observational: traffic may differ between the windows.
        </p>
      ) : (
        <p className="py-2.5 text-sm text-muted-foreground">
          The newest finished run of v{to} (
          <Link to={`/runs/${b.to_run ?? ""}?tab=items`} className="inline-flex min-h-6 items-center font-mono underline underline-offset-4 hover:text-foreground">
            {(b.to_run ?? "").slice(0, 8)}
          </Link>
          ) against {(b.from_runs?.length ?? 0) === 1 ? "the run" : `the ${b.from_runs?.length ?? 0} newest runs`} of v{from}, item by item. Scores are corrected for each other (Benjamini–Hochberg).
        </p>
      )}
      <div className="overflow-x-auto">
        <table className="w-full min-w-[60rem] border-collapse text-sm">
          <caption className="sr-only">Each score of v{to} against v{from}</caption>
          <thead>
            <tr>
              <th scope="col" className={head}>
                Score
              </th>
              <th scope="col" className={cn(head, "text-right")}>
                v{from}
              </th>
              <th scope="col" className={cn(head, "text-right")}>
                v{to}
              </th>
              {tip("Δ", `v${to} minus v${from}, over the matched items`)}
              {tip("n", "Matched items")}
              <th scope="col" className={head}>
                Test
              </th>
              {tip("p", "One-sided, in the direction the score moved")}
              {tip("p adj.", "p after correcting for the comparison's other scores (Benjamini–Hochberg)")}
              {tip("r", "Matched-pairs rank-biserial effect size, from −1 (every item fell) to 1 (every item rose)")}
              {tip("MDE", "Minimum detectable effect: the smallest change this comparison finds with 80 % power at α = 0.05")}
              {tip("Min effect", "The smallest change that counts for this score")}
              {tip("Flipped", "Items that passed and now fail, and items that failed and now pass")}
              <th scope="col" className={head}>
                Verdict
              </th>
            </tr>
          </thead>
          <tbody>
            {b.scores.map((s) => {
              const segs = (b.segments ?? []).filter((x) => x.score === s.score);
              return (
                <Fragment key={s.score}>
                  <tr className="align-top hover:bg-hover">
                    <th scope="row" className="border-b px-3 py-2 text-left font-normal">
                      <span className="font-mono text-[13px]">{s.score}</span>
                      <span className="block text-xs text-faint">{s.higher_is_better ? "Higher is better" : "Lower is better"}</span>
                    </th>
                    <td className={r}>{num(s.from)}</td>
                    <td className={r}>{num(s.to)}</td>
                    <td className={cn(r, s.verdict === "regressed" && "font-bold text-danger", s.verdict === "improved" && "font-bold text-brand")}>{signed(s.delta)}</td>
                    <td className={r}>{integer(s.n)}</td>
                    <td className="whitespace-nowrap border-b px-3 py-2 text-muted-foreground">{s.test ? (TEST[s.test] ?? s.test) : "–"}</td>
                    <td className={r}>{pValue(s.p)}</td>
                    <td className={r}>{pValue(s.p_adjusted)}</td>
                    <td className={r}>{s.rank_biserial === undefined ? "–" : num(s.rank_biserial)}</td>
                    <td className={cn(r, s.verdict === "insufficient" && s.mde !== undefined && s.mde > s.min_effect && "font-bold text-foreground")}>{s.mde === undefined ? "–" : num(s.mde)}</td>
                    <td className={r}>{num(s.min_effect)}</td>
                    <td className={r}>
                      <span aria-label={`${s.regressions} regressed, ${s.fixed} fixed`}>
                        −{s.regressions} +{s.fixed}
                      </span>
                    </td>
                    <td className="border-b px-3 py-2">
                      <VerdictTag verdict={s.verdict} />
                    </td>
                  </tr>
                  {s.verdict === "insufficient" && (
                    <tr>
                      <td colSpan={13} className="border-b px-3 pb-2 pt-0 text-sm text-muted-foreground">
                        {s.note ? `${s.note.charAt(0).toUpperCase()}${s.note.slice(1)}.` : "Too little evidence to call it unchanged."}
                        {s.mde !== undefined && ` With ${integer(s.n)} items, a drop smaller than ${num(s.mde)} could go unseen.`}
                      </td>
                    </tr>
                  )}
                  {segs.map((g) => (
                    <tr key={`${g.key}=${g.value}`} className="align-top text-muted-foreground hover:bg-hover">
                      <th scope="row" className="border-b py-2 pl-7 pr-3 text-left font-normal">
                        <span className="font-mono text-[13px] text-foreground">
                          {g.key}={g.value}
                        </span>
                        <span className="block text-xs text-faint">Segment</span>
                      </th>
                      <td className={r}>{num(g.from)}</td>
                      <td className={r}>{num(g.to)}</td>
                      <td className={cn(r, g.verdict === "regressed" && "font-bold text-danger", g.verdict === "improved" && "font-bold text-brand")}>{signed(g.delta)}</td>
                      <td className={r}>{integer(g.n)}</td>
                      <td className="border-b px-3 py-2" />
                      <td className={r}>{pValue(g.p)}</td>
                      <td className={r}>{pValue(g.p_adjusted)}</td>
                      <td className={r}>{g.rank_biserial === undefined ? "–" : num(g.rank_biserial)}</td>
                      <td className={r} />
                      <td className={r} />
                      <td className={r} />
                      <td className="border-b px-3 py-2">
                        <VerdictTag verdict={g.verdict} />
                      </td>
                    </tr>
                  ))}
                </Fragment>
              );
            })}
          </tbody>
        </table>
      </div>
    </section>
  );
}

// ---------------------------------------------------------------------------------------------
// The diff: side by side on wide screens, unified on phones. Removed words are struck through and
// added words underlined, as a copy editor marks a proof; whitespace-only changes are dimmed.

const blank = (s: DiffSpan) => s.changed && s.text.trim() === "";

function Spans({ spans, side }: { spans: DiffSpan[]; side: "old" | "new" | "both" }) {
  return (
    <>
      {spans.map((s, i) => {
        if (!s.changed || side === "both") return <WithVariables key={i} text={s.text} />;
        if (blank(s)) return <span key={i} className="bg-muted text-faint">{s.text}</span>;
        // Spaces around the changed words stay unmarked, so a mark covers words only.
        const [, lead, core, trail] = /^(\s*)([\s\S]*?)(\s*)$/.exec(s.text)!;
        const Tag = side === "old" ? "del" : "ins";
        return (
          <Fragment key={i}>
            {lead}
            <Tag className={cn("bg-cell text-foreground no-underline", side === "old" ? "line-through decoration-[1.5px]" : "underline decoration-2 underline-offset-[3px]")}>
              <WithVariables text={core} />
            </Tag>
            {trail}
          </Fragment>
        );
      })}
    </>
  );
}

/** Pairs each removed line with an added one, so a changed line sits beside its new form. */
function rowsOf(lines: DiffLine[]): [DiffLine | null, DiffLine | null][] {
  const rows: [DiffLine | null, DiffLine | null][] = [];
  let i = 0;
  while (i < lines.length) {
    if (lines[i].tag === "equal") {
      rows.push([lines[i], lines[i]]);
      i++;
      continue;
    }
    const del: DiffLine[] = [];
    const ins: DiffLine[] = [];
    while (i < lines.length && lines[i].tag !== "equal") {
      (lines[i].tag === "delete" ? del : ins).push(lines[i]);
      i++;
    }
    for (let k = 0; k < Math.max(del.length, ins.length); k++) rows.push([del[k] ?? null, ins[k] ?? null]);
  }
  return rows;
}

function blockTitle(b: DiffBlock, from: number, to: number) {
  // Placeholders have no role, so whether a block was added or removed comes from its lines.
  if (b.lines.length && b.lines.every((l) => l.tag === "insert")) return `added in v${to}`;
  if (b.lines.length && b.lines.every((l) => l.tag === "delete")) return `removed in v${to} (was in v${from})`;
  if (!b.from_role || !b.to_role) return null;
  if (b.from_role !== b.to_role) return `role ${b.from_role} → ${b.to_role}`;
  return null;
}

function Blocks({ d }: { d: PromptDrift }) {
  const wide = useMediaQuery("(min-width: 768px)");
  const blocks = d.blocks ?? [];
  if (!blocks.length) return <p className="py-4 text-base text-muted-foreground">The two templates are the same.</p>;
  const cell = "min-w-0 whitespace-pre-wrap px-2 py-0.5 font-mono text-[13px] leading-[1.6] [overflow-wrap:anywhere]";
  const lineNo = "select-none px-1.5 py-0.5 text-right font-mono text-xs leading-[1.6] text-faint nums";
  return (
    <figure className="pt-3">
      {blocks.map((b, bi) => {
        const note = blockTitle(b, d.from, d.to);
        const rows = rowsOf(b.lines);
        return (
          <section key={bi} aria-label={`Message ${b.message}`} className="mb-4 border">
            <h3 className="flex flex-wrap items-baseline gap-x-3 border-b bg-sidebar px-3 py-1.5">
              <span className="text-[11px] font-bold uppercase tracking-[0.1em] text-faint">{b.message}</span>
              {note && <span className="text-sm font-semibold">{note}</span>}
            </h3>
            {wide ? (
              <div className="grid grid-cols-[2.25rem_minmax(0,1fr)_2.25rem_minmax(0,1fr)]" role="table" aria-label={`${b.message}: v${d.from} on the left, v${d.to} on the right`}>
                <div role="row" className="contents">
                  <span role="columnheader" className="border-b">
                    <span className="sr-only">Line in v{d.from}</span>
                  </span>
                  <span role="columnheader" className="border-b px-2 py-1 text-xs font-semibold text-faint">
                    v{d.from}
                  </span>
                  <span role="columnheader" className="border-b border-l">
                    <span className="sr-only">Line in v{d.to}</span>
                  </span>
                  <span role="columnheader" className="border-b px-2 py-1 text-xs font-semibold text-faint">
                    v{d.to}
                  </span>
                </div>
                {rows.map(([o, n], i) => {
                  return (
                    <div role="row" key={i} className="contents">
                      <span role="cell" className={cn(lineNo, o && o.tag !== "equal" && "bg-muted")}>
                        {o?.old ?? ""}
                      </span>
                      <span role="cell" className={cn(cell, o && o.tag !== "equal" && "bg-muted", !o && "bg-background")}>
                        {o ? <Spans spans={o.spans} side={o.tag === "equal" ? "both" : "old"} /> : <span className="sr-only">No line</span>}
                      </span>
                      <span role="cell" className={cn(lineNo, "border-l", n && n.tag !== "equal" && "bg-muted")}>
                        {n?.new ?? ""}
                      </span>
                      <span role="cell" className={cn(cell, n && n.tag !== "equal" && "bg-muted", !n && "bg-background")}>
                        {n ? <Spans spans={n.spans} side={n.tag === "equal" ? "both" : "new"} /> : <span className="sr-only">No line</span>}
                      </span>
                    </div>
                  );
                })}
              </div>
            ) : (
              <ol aria-label={`${b.message}, unified`}>
                {b.lines.map((l, i) => (
                  <li key={i} className={cn("grid grid-cols-[1.5rem_minmax(0,1fr)]", l.tag !== "equal" && "bg-muted")}>
                    <span className="select-none py-0.5 text-center font-mono text-[13px] leading-[1.6] text-faint" aria-label={l.tag === "delete" ? `Removed, line ${l.old}` : l.tag === "insert" ? `Added, line ${l.new}` : undefined}>
                      {l.tag === "delete" ? "−" : l.tag === "insert" ? "+" : ""}
                    </span>
                    <span className={cell}>
                      <Spans spans={l.spans} side={l.tag === "equal" ? "both" : l.tag === "delete" ? "old" : "new"} />
                    </span>
                  </li>
                ))}
              </ol>
            )}
          </section>
        );
      })}
      <Caption n={1}>
        {wide ? `v${d.from} on the left, v${d.to} on the right.` : `v${d.from} and v${d.to} in one column; − marks a line of v${d.from}, + a line of v${d.to}.`} Struck words were removed and underlined
        words added; whitespace changes are shaded only.
      </Caption>
    </figure>
  );
}

// ---------------------------------------------------------------------------------------------
// Model, parameters and configuration: only the keys that differ.

function differing(a: PromptVersion, b: PromptVersion): [string, Json | undefined, Json | undefined][] {
  const out: [string, Json | undefined, Json | undefined][] = [];
  if ((a.model ?? null) !== (b.model ?? null)) out.push(["model", a.model, b.model]);
  for (const [prefix, x, y] of [
    ["", a.params ?? {}, b.params ?? {}],
    ["config.", a.config ?? {}, b.config ?? {}],
  ] as const) {
    for (const k of [...new Set([...Object.keys(x), ...Object.keys(y)])].sort())
      if (JSON.stringify(x[k]) !== JSON.stringify(y[k])) out.push([`${prefix}${k}`, x[k], y[k]]);
  }
  return out;
}

function ParameterDiff({ name, from, to }: { name: string; from: number; to: number }) {
  const a = useQuery({ queryKey: ["prompt", name, "version", from], queryFn: ({ signal }) => promptApi.version(name, from, signal), staleTime: Infinity });
  const b = useQuery({ queryKey: ["prompt", name, "version", to], queryFn: ({ signal }) => promptApi.version(name, to, signal), staleTime: Infinity });
  const head = "border-b px-3 py-2 text-left text-[11px] font-bold uppercase tracking-[0.1em] text-faint";
  const cell = "border-b px-3 py-2 font-mono text-[13px] [overflow-wrap:anywhere] align-top";
  const rows = a.data && b.data ? differing(a.data, b.data) : null;
  return (
    <>
      <SectionHead id="params-h" title="Model and parameters" tools={<span>Only the keys that differ.</span>} />
      {a.isError || b.isError ? (
        <p className="py-3 text-sm text-danger">{((a.error ?? b.error) as Error).message}</p>
      ) : !rows ? (
        <Skeleton className="mt-3 h-16" />
      ) : rows.length === 0 ? (
        <p className="py-3 text-base text-muted-foreground">The model and every parameter are the same in both versions.</p>
      ) : (
        <table className="w-full table-fixed border-collapse text-sm" aria-labelledby="params-h">
          <thead>
            <tr>
              <th scope="col" className={cn(head, "w-[34%]")}>
                Key
              </th>
              <th scope="col" className={head}>
                v{from}
              </th>
              <th scope="col" className={head}>
                v{to}
              </th>
            </tr>
          </thead>
          <tbody>
            {rows.map(([k, x, y]) => (
              <tr key={k}>
                <th scope="row" className={cn(cell, "text-left font-normal text-muted-foreground")}>
                  {k}
                </th>
                <td className={cell}>{x === undefined ? <span className="font-sans text-faint">Not set</span> : value(x)}</td>
                <td className={cn(cell, "font-semibold")}>{y === undefined ? <span className="font-sans font-normal text-faint">Not set</span> : value(y)}</td>
              </tr>
            ))}
          </tbody>
        </table>
      )}
    </>
  );
}
