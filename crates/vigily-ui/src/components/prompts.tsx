import { Fragment } from "react";
import type { BehaviourVerdict, ChatEntry, DriftLevel, PromptSource, Template } from "@/lib/api";
import { num } from "@/lib/format";
import { cn } from "@/lib/utils";

/** The app's address of a prompt: its name as one path segment (`support%2Fanswer`). */
export const promptHref = (name: string, tab?: string) => `/prompts/${encodeURIComponent(name)}${tab ? `?tab=${tab}` : ""}`;

/** The diff of two versions; the address alerts link to. */
export const diffHref = (name: string, from: number, to: number) => `/prompts/${encodeURIComponent(name)}/diff?from=${from}&to=${to}`;

/** Traces filtered to a prompt, or to one version of it. */
export const tracesHref = (name: string, version?: number) => `/traces?prompt=${encodeURIComponent(version ? `${name}@${version}` : name)}`;

/** `support/answer` → folder `support/`, leaf `answer`. */
export function splitName(name: string): { folder: string; leaf: string } {
  const i = name.lastIndexOf("/");
  return i < 0 ? { folder: "", leaf: name } : { folder: name.slice(0, i + 1), leaf: name.slice(i + 1) };
}

/** A prompt name in the code face: the folder faint, the last part in ink. Long names wrap at slashes. */
export function PromptName({ name, className, strong = true }: { name: string; className?: string; strong?: boolean }) {
  const { folder, leaf } = splitName(name);
  return (
    <span className={cn("min-w-0 font-mono [overflow-wrap:anywhere]", className)} translate="no">
      {folder && <span className="font-normal text-faint">{folder}</span>}
      <span className={strong ? "font-semibold text-foreground" : undefined}>{leaf}</span>
    </span>
  );
}

const LEVEL: Record<DriftLevel, { label: string; className: string; mark: "solid" | "hollow" | null }> = {
  major: { label: "Major", className: "font-semibold text-danger", mark: "solid" },
  moderate: { label: "Moderate", className: "font-semibold text-warning", mark: "solid" },
  minor: { label: "Minor", className: "text-foreground", mark: "hollow" },
  cosmetic: { label: "Cosmetic", className: "text-muted-foreground", mark: null },
  unchanged: { label: "Unchanged", className: "text-muted-foreground", mark: null },
};

export const levelLabel = (l: DriftLevel) => LEVEL[l]?.label ?? l;

/** A static drift level as a word with a square; colour repeats the word (red for major only). */
export function LevelTag({ level, className, prefix }: { level: DriftLevel | undefined | null; className?: string; prefix?: string }) {
  if (!level) return <span className={cn("text-sm text-faint", className)}>Not checked</span>;
  const l = LEVEL[level] ?? { label: level, className: "text-muted-foreground", mark: null };
  return (
    <span className={cn("inline-flex items-center gap-1.5 whitespace-nowrap text-sm", l.className, className)}>
      {l.mark === "solid" && <span className="inline-block size-2 shrink-0 bg-current" aria-hidden />}
      {l.mark === "hollow" && <span className="inline-block size-2 shrink-0 border border-current" aria-hidden />}
      {prefix && <span className="sr-only">{prefix}</span>}
      {l.label}
    </span>
  );
}

const VERDICT: Record<BehaviourVerdict, { label: string; className: string; mark: boolean }> = {
  regressed: { label: "Regressed", className: "font-semibold text-danger", mark: true },
  improved: { label: "Improved", className: "font-semibold text-brand", mark: false },
  no_change: { label: "No change", className: "text-muted-foreground", mark: false },
  insufficient: { label: "Insufficient evidence", className: "text-muted-foreground", mark: false },
};

export const verdictLabel = (v: BehaviourVerdict) => VERDICT[v]?.label ?? v;

/** A behavioural verdict as a word: red for a regression, ink blue for an improvement. */
export function VerdictTag({ verdict, className, empty }: { verdict: BehaviourVerdict | undefined | null; className?: string; empty?: string }) {
  if (!verdict) return empty ? <span className={cn("text-sm text-faint", className)}>{empty}</span> : null;
  const v = VERDICT[verdict] ?? { label: verdict, className: "text-muted-foreground", mark: false };
  return (
    <span className={cn("inline-flex items-center gap-1.5 whitespace-nowrap text-sm", v.className, className)}>
      {v.mark && <span className="inline-block size-2 shrink-0 bg-current" aria-hidden />}
      {v.label}
    </span>
  );
}

/** Whether a verdict needs a look: a major change or a regression. */
export const needsLook = (d: { level: DriftLevel; behaviour?: BehaviourVerdict } | undefined) => !!d && (d.level === "major" || d.behaviour === "regressed");

/** Where a prompt comes from: vigily as plain text, Langfuse as a bordered badge. */
export function SourceBadge({ source, className }: { source: PromptSource; className?: string }) {
  if (source === "langfuse")
    return (
      <span className={cn("inline-flex h-5 shrink-0 items-center border border-input px-1.5 text-xs font-semibold text-foreground", className)} translate="no">
        Langfuse
      </span>
    );
  return (
    <span className={cn("text-sm text-muted-foreground", className)} translate="no">
      vigily
    </span>
  );
}

/** A label and, optionally, the version it points at: `production v7`. */
export function LabelChip({ label, version, className }: { label: string; version?: number; className?: string }) {
  return (
    <span className={cn("inline-flex h-5 max-w-full shrink-0 items-center gap-1 bg-muted px-1.5 font-mono text-xs text-foreground", className)} translate="no">
      <span className="truncate">{label}</span>
      {version !== undefined && <span className="text-faint nums">v{version}</span>}
    </span>
  );
}

/** Why two versions were compared, in words. */
export function pairLabel(pair: string): string {
  if (pair === "previous") return "the previous version";
  if (pair === "cumulative") return "the last evaluated version";
  if (pair === "request") return "a chosen version";
  if (pair.startsWith("label:")) return `${pair.slice(6)}`;
  return pair;
}

const VAR = /\{\{[ \t]*[A-Za-z_][A-Za-z0-9_.-]*[ \t]*\}\}/g;

/** Text with each `{{variable}}` set as a token in the code face. */
export function WithVariables({ text }: { text: string }) {
  const parts: React.ReactNode[] = [];
  let last = 0;
  for (const m of text.matchAll(VAR)) {
    if (m.index > last) parts.push(text.slice(last, m.index));
    parts.push(
      <span key={m.index} className="bg-cell px-0.5 font-mono text-[0.95em] text-foreground" translate="no">
        {m[0]}
      </span>,
    );
    last = m.index + m[0].length;
  }
  if (last < text.length) parts.push(text.slice(last));
  return <>{parts}</>;
}

const isPlaceholder = (e: ChatEntry): e is { placeholder: string } => "placeholder" in e;

/** A template as written: one block per chat message, placeholders as bands, variables as tokens. */
export function TemplateView({ template, label }: { template: Template; label?: string }) {
  if (typeof template === "string")
    return (
      <section aria-label={label ?? "Template"} className="border-b">
        <MessageBody text={template} />
      </section>
    );
  let users = 0;
  return (
    <ol aria-label={label ?? "Messages"} className="border-b">
      {template.map((e, i) => {
        if (isPlaceholder(e))
          return (
            <li key={i} className="border-t bg-muted px-3 py-2.5 text-sm first:border-t-0">
              <span className="text-[11px] font-bold uppercase tracking-[0.1em] text-faint">Placeholder</span>{" "}
              <span className="ml-2 font-mono text-foreground" translate="no">
                {e.placeholder}
              </span>
              <span className="ml-2 text-muted-foreground">The caller inserts a list of messages here.</span>
            </li>
          );
        const n = e.role === "user" ? ++users : 0;
        return (
          <li key={i} className="border-t first:border-t-0">
            <p className="px-3 pt-2.5 text-[11px] font-bold uppercase tracking-[0.1em] text-faint">
              {e.role}
              {n > 1 && <span className="normal-case tracking-normal"> #{n}</span>}
            </p>
            <MessageBody text={e.content} />
          </li>
        );
      })}
    </ol>
  );
}

function MessageBody({ text }: { text: string }) {
  if (!text) return <p className="px-3 py-2.5 text-sm text-faint">Empty</p>;
  return (
    <p className="max-w-[80ch] whitespace-pre-wrap px-3 pb-3 pt-1.5 text-base leading-relaxed [overflow-wrap:anywhere]">
      {text.split("\n").map((line, i) => (
        <Fragment key={i}>
          {i > 0 && "\n"}
          <WithVariables text={line} />
        </Fragment>
      ))}
    </p>
  );
}

/** A p-value: four decimals, or scientific below 0.0001. */
export const pValue = (p: number | null | undefined) => (p === null || p === undefined ? "–" : p < 1e-4 ? p.toExponential(1) : p.toFixed(4));

/** A signed difference with a true minus sign. */
export const signed = (v: number) => `${v > 0 ? "+" : v < 0 ? "−" : "±"}${num(Math.abs(v))}`;
