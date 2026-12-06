import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Plus, Trash2 } from "lucide-react";
import { type FormEvent, useEffect, useMemo, useState } from "react";
import { Link, useSearchParams } from "react-router";
import { toast } from "sonner";
import { SettingsNav, sentence, useCanAdmin } from "@/components/notifications";
import { Insight, PageHeader, SectionHead } from "@/components/page";
import { levelLabel, PromptName, promptHref } from "@/components/prompts";
import { ErrorState } from "@/components/states";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { Tooltip } from "@/components/ui/tooltip";
import { ApiError, type BehaviourVerdict, type DriftLevel, evalApi, type PromptOverrides, promptApi, type PromptSettings, type Thresholds } from "@/lib/api";
import { useCrumbs } from "@/lib/crumbs";
import { ago, utc } from "@/lib/format";
import { useTitle } from "@/lib/hooks";
import { usePrompts } from "@/lib/queries";
import { cn } from "@/lib/utils";

const ALERT_LEVELS: [DriftLevel, string][] = [
  ["major", "Major changes only (critical)"],
  ["moderate", "Moderate and above (warning; critical for major)"],
  ["minor", "Minor and above"],
  ["cosmetic", "Every change, whitespace included"],
];
const NOTIFY: [BehaviourVerdict, string][] = [
  ["improved", "Improved"],
  ["no_change", "No change"],
  ["insufficient", "Insufficient evidence"],
];

/** The form's text fields; numbers stay text until saved so a half-typed value is not lost. */
interface ThresholdText {
  text_moderate: string;
  text_major: string;
  temperature: string;
}
interface OverrideDraft {
  name: string;
  thresholds: ThresholdText | null;
  watched_labels: string | null;
  alert_level: DriftLevel | "";
  notify_on: BehaviourVerdict[] | null;
  schedules: string;
}
interface Draft {
  version: number;
  thresholds: ThresholdText;
  watched_labels: string;
  alert_level: DriftLevel;
  notify_on: BehaviourVerdict[];
  cumulative_days: string;
  window: string;
  prompts: OverrideDraft[];
}

const tText = (t: Thresholds): ThresholdText => ({ text_moderate: String(t.text_moderate), text_major: String(t.text_major), temperature: String(t.temperature) });
const labelsText = (l: string[]) => l.join(", ");
const list = (s: string) =>
  s
    .split(/[\s,]+/)
    .map((x) => x.trim())
    .filter(Boolean);

function draftOf(s: PromptSettings): Draft {
  return {
    version: s.version,
    thresholds: tText(s.thresholds),
    watched_labels: labelsText(s.watched_labels),
    alert_level: s.alert_level,
    notify_on: s.notify_on ?? [],
    cumulative_days: String(s.cumulative_days),
    window: String(s.window),
    prompts: Object.entries(s.prompts ?? {}).map(([name, o]) => ({
      name,
      thresholds: o.thresholds ? tText(o.thresholds) : null,
      watched_labels: o.watched_labels ? labelsText(o.watched_labels) : null,
      alert_level: o.alert_level ?? "",
      notify_on: o.notify_on ?? null,
      schedules: (o.schedules ?? []).join(", "),
    })),
  };
}

const pct = (v: number | undefined) => (v === undefined ? "–" : `${Math.round(v * 1000) / 10}\u00a0%`);

const LABEL = /^[A-Za-z0-9._-]{1,64}$/;

function checkThresholds(t: ThresholdText, at: string): string | null {
  const m = Number(t.text_moderate);
  const j = Number(t.text_major);
  const temp = Number(t.temperature);
  if (![m, j, temp].every(Number.isFinite) || [t.text_moderate, t.text_major, t.temperature].some((x) => x.trim() === "")) return `${at}: every threshold is a number.`;
  if (!(m > 0 && m < j && j <= 1)) return `${at}: the moderate text threshold is above 0 and below the major one, which is at most 1.`;
  if (!(temp > 0)) return `${at}: the temperature step is above 0.`;
  return null;
}

function checkLabels(s: string, at: string): string | null {
  const ls = list(s);
  if (ls.length > 20) return `${at}: watch at most 20 labels.`;
  const bad = ls.find((l) => !LABEL.test(l) || l === "latest");
  if (bad) return bad === "latest" ? `${at}: latest always moves with each new version and cannot be watched.` : `${at}: “${bad}” is not a label (letters, digits, dots, dashes, underscores).`;
  return null;
}

/** What is wrong with the draft, as one sentence; null when it can be saved. */
function problemOf(d: Draft): string | null {
  const days = Number(d.cumulative_days);
  const w = Number(d.window);
  return (
    checkThresholds(d.thresholds, "Defaults") ??
    checkLabels(d.watched_labels, "Watched labels") ??
    (!Number.isInteger(days) || days < 1 || days > 365 ? "The cumulative baseline looks back 1 to 365 days." : null) ??
    (!Number.isInteger(w) || w < 1 || w > 100 ? "The behaviour baseline holds 1 to 100 runs." : null) ??
    d.prompts.reduce<string | null>(
      (e, o) => e ?? (o.thresholds ? checkThresholds(o.thresholds, o.name) : null) ?? (o.watched_labels !== null ? checkLabels(o.watched_labels, o.name) : null),
      null,
    )
  );
}

function settingsOf(d: Draft): PromptSettings {
  const t = (x: ThresholdText): Thresholds => ({ text_moderate: Number(x.text_moderate), text_major: Number(x.text_major), temperature: Number(x.temperature) });
  return {
    version: d.version,
    thresholds: t(d.thresholds),
    watched_labels: list(d.watched_labels),
    alert_level: d.alert_level,
    notify_on: d.notify_on,
    cumulative_days: Number(d.cumulative_days),
    window: Number(d.window),
    prompts: Object.fromEntries(
      d.prompts.map((o) => {
        const x: PromptOverrides = {};
        if (o.thresholds) x.thresholds = t(o.thresholds);
        if (o.watched_labels !== null) x.watched_labels = list(o.watched_labels);
        if (o.alert_level) x.alert_level = o.alert_level;
        if (o.notify_on) x.notify_on = o.notify_on;
        if (list(o.schedules).length) x.schedules = list(o.schedules);
        return [o.name, x];
      }),
    ),
  };
}

/** Settings → Prompts: how prompt changes are judged and when they send an alert. */
export function PromptSettingsPage() {
  useTitle("Prompt settings");
  useCrumbs([{ label: "Settings", to: "/settings" }, { label: "Prompts" }]);
  const q = useQuery({ queryKey: ["prompt-settings"], queryFn: ({ signal }) => promptApi.settings(signal) });
  if (q.isError) return <ErrorState error={q.error as Error} onRetry={() => q.refetch()} />;
  if (!q.data)
    return (
      <div className="px-4 pt-5 md:px-6">
        <SettingsNav />
        <Skeleton className="h-10 w-72" />
        <Skeleton className="mt-6 h-64 max-w-3xl" />
      </div>
    );
  return <SettingsForm settings={q.data} />;
}

function SettingsForm({ settings }: { settings: PromptSettings }) {
  const qc = useQueryClient();
  const { admin, known } = useCanAdmin();
  const [sp, setSp] = useSearchParams();
  const [d, setD] = useState<Draft>(() => draftOf(settings));
  const [tried, setTried] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [stale, setStale] = useState<string | null>(null);
  const prompts = usePrompts();
  const schedules = useQuery({ queryKey: ["schedules"], queryFn: ({ signal }) => evalApi.schedules(signal), staleTime: 60_000 });
  const problem = problemOf(d);
  const saved = useMemo(() => JSON.stringify(settingsOf(draftOf(settings))), [settings]);
  const dirty = JSON.stringify({ ...settingsOf(d), version: settings.version }) !== saved;

  // A link from a prompt's page (`?prompt=name`) opens its override, adding one when needed.
  const focus = sp.get("prompt");
  const [adding, setAdding] = useState(focus && !d.prompts.some((o) => o.name === focus) ? focus : "");
  useEffect(() => {
    if (focus) document.getElementById(`ov-${focus}`)?.scrollIntoView({ block: "center" });
  }, [focus]);

  // Leaving with unsaved changes asks first.
  useEffect(() => {
    if (!dirty) return;
    const on = (e: BeforeUnloadEvent) => e.preventDefault();
    window.addEventListener("beforeunload", on);
    return () => window.removeEventListener("beforeunload", on);
  }, [dirty]);

  const save = useMutation({
    mutationFn: (s: PromptSettings) => promptApi.setSettings(s),
    onSuccess: (s) => {
      qc.setQueryData(["prompt-settings"], s);
      setD(draftOf(s));
      setStale(null);
      setError(null);
      setTried(false);
      toast.success(`Prompt settings saved (version ${s.version})`);
    },
    onError: async (e) => {
      if (e instanceof ApiError && e.status === 409) {
        // Someone saved in between: keep this draft, and offer to apply it over their version.
        await qc.invalidateQueries({ queryKey: ["prompt-settings"] });
        setStale(sentence(e.message));
      } else setError(sentence((e as Error).message));
    },
  });
  const latest = qc.getQueryData<PromptSettings>(["prompt-settings"]) ?? settings;

  const submit = (e: FormEvent) => {
    e.preventDefault();
    setTried(true);
    setError(null);
    if (!problem) save.mutate(settingsOf(d));
  };
  const setT = (k: keyof ThresholdText, v: string) => setD((p) => ({ ...p, thresholds: { ...p.thresholds, [k]: v } }));
  const setO = (i: number, o: Partial<OverrideDraft>) => setD((p) => ({ ...p, prompts: p.prompts.map((x, j) => (j === i ? { ...x, ...o } : x)) }));
  const known_names = (prompts.data?.prompts ?? []).map((p) => p.name).filter((n) => !d.prompts.some((o) => o.name === n));
  const addOverride = () => {
    const name = adding.trim();
    if (!name || d.prompts.some((o) => o.name === name)) return;
    const fresh: OverrideDraft = { name, thresholds: null, watched_labels: null, alert_level: "", notify_on: null, schedules: "" };
    setD((p) => ({ ...p, prompts: [...p.prompts, fresh].sort((a, b) => a.name.localeCompare(b.name)) }));
    setAdding("");
    setSp((x) => (x.set("prompt", name), x), { replace: true });
  };
  const row = "grid gap-1.5 border-b py-3 sm:grid-cols-[220px_minmax(0,1fr)] sm:gap-6";
  const label = "pt-1.5 text-sm text-faint";
  const readOnly = !admin;

  return (
    <div className="px-4 pb-16 pt-5 md:px-6">
      <SettingsNav />
      <PageHeader title="Prompt settings">
        <span>How prompt changes are graded, which labels are watched and when a change sends an alert.</span>
        {settings.version > 0 && settings.updated_at && (
          <Tooltip content={utc(settings.updated_at)}>
            <span className="nums">
              Version <b>{settings.version}</b>
              {settings.changed_by && `, saved by ${settings.changed_by}`} {ago(settings.updated_at)}
            </span>
          </Tooltip>
        )}
      </PageHeader>
      {known && !admin && (
        <Insight tag="Read only" tone="plain">
          Your token can read these settings. Changing them needs a token with the admin scope.
        </Insight>
      )}
      {stale && (
        <Insight
          tag="Not saved"
          tone="bad"
          action={
            <span className="flex flex-wrap gap-x-4">
              <button type="button" className="min-h-6 underline underline-offset-4" onClick={() => (setD((p) => ({ ...p, version: latest.version })), setStale(null))}>
                Keep my changes over version {latest.version}
              </button>
              <button type="button" className="min-h-6 underline underline-offset-4" onClick={() => (setD(draftOf(latest)), setStale(null))}>
                Discard my changes
              </button>
            </span>
          }
        >
          {stale ? `Someone saved version ${latest.version} of the prompt settings while you edited them. Your changes are still in the form; save them over that version, or discard them to see it.` : null}
        </Insight>
      )}

      <form onSubmit={submit} className="max-w-3xl" noValidate>
        <fieldset disabled={readOnly} className="contents">
          <SectionHead id="grading-h" title="Grading" tools={<span>For every prompt without its own values.</span>} />
          <div className={row}>
            <span className={label} id="text-l">
              Text change
            </span>
            <div className="flex flex-col gap-1.5" role="group" aria-labelledby="text-l">
              <span className="flex flex-wrap items-center gap-x-3 gap-y-2 text-sm">
                <label htmlFor="t-mod" className="text-faint">
                  Moderate from
                </label>
                <Input id="t-mod" inputMode="decimal" value={d.thresholds.text_moderate} onChange={(e) => setT("text_moderate", e.target.value)} className="h-9 w-20 font-mono nums" />
                <label htmlFor="t-maj" className="text-faint">
                  major from
                </label>
                <Input id="t-maj" inputMode="decimal" value={d.thresholds.text_major} onChange={(e) => setT("text_major", e.target.value)} className="h-9 w-20 font-mono nums" />
              </span>
              <span className="text-sm text-faint">The share of a message&apos;s words that changed: 0.05 is one word in twenty. Any smaller edit is minor; whitespace or letter case only is cosmetic.</span>
            </div>
          </div>
          <div className={row}>
            <label htmlFor="t-temp" className={label}>
              Temperature step
            </label>
            <div className="flex flex-col gap-1.5">
              <Input id="t-temp" inputMode="decimal" value={d.thresholds.temperature} onChange={(e) => setT("temperature", e.target.value)} className="h-9 w-20 font-mono nums" />
              <span className="text-sm text-faint">A temperature change of at least this much, or to or from 0, is moderate. A changed model, response format or tools is always major.</span>
            </div>
          </div>

          <SectionHead id="watch-h" title="Watching and alerts" />
          <div className={row}>
            <label htmlFor="w-labels" className={label}>
              Watched labels
            </label>
            <div className="flex flex-col gap-1.5">
              <Input id="w-labels" value={d.watched_labels} onChange={(e) => setD((p) => ({ ...p, watched_labels: e.target.value }))} className="h-9 max-w-md font-mono" spellCheck={false} placeholder="production" />
              <span className="text-sm text-faint">Separated by commas. A move of these labels is checked, and new versions are compared with the version each points at.</span>
            </div>
          </div>
          <div className={row}>
            <label htmlFor="w-level" className={label}>
              Alert from
            </label>
            <div className="flex flex-col gap-1.5">
              <select id="w-level" value={d.alert_level} onChange={(e) => setD((p) => ({ ...p, alert_level: e.target.value as DriftLevel }))} className="h-9 max-w-md border border-input bg-card px-2.5 text-sm pointer-coarse:h-11">
                {ALERT_LEVELS.map(([l, t]) => (
                  <option key={l} value={l}>
                    {t}
                  </option>
                ))}
              </select>
              <span className="text-sm text-faint">The lowest static level that sends a prompt change alert. A behavioural regression always sends one.</span>
            </div>
          </div>
          <div className={row}>
            <span className={label} id="n-l">
              Also alert on
            </span>
            <NotifyBoxes value={d.notify_on} onChange={(v) => setD((p) => ({ ...p, notify_on: v }))} labelledBy="n-l" />
          </div>

          <SectionHead id="base-h" title="Baselines" />
          <div className={row}>
            <label htmlFor="b-days" className={label}>
              Cumulative baseline
            </label>
            <div className="flex flex-col gap-1.5">
              <span className="flex items-center gap-2 text-sm">
                <Input id="b-days" inputMode="numeric" value={d.cumulative_days} onChange={(e) => setD((p) => ({ ...p, cumulative_days: e.target.value }))} className="h-9 w-20 font-mono nums" />
                <span className="text-muted-foreground">days</span>
              </span>
              <span className="text-sm text-faint">
                Without an evaluated version, a new version is also compared with what production pointed at this long ago, so small edits that add up are seen.
              </span>
            </div>
          </div>
          <div className={row}>
            <label htmlFor="b-window" className={label}>
              Behaviour baseline
            </label>
            <div className="flex flex-col gap-1.5">
              <span className="flex items-center gap-2 text-sm">
                <Input id="b-window" inputMode="numeric" value={d.window} onChange={(e) => setD((p) => ({ ...p, window: e.target.value }))} className="h-9 w-20 font-mono nums" />
                <span className="text-muted-foreground">newest runs of the older version</span>
              </span>
            </div>
          </div>

          <SectionHead id="ov-h" title="Per prompt" tools={<span>{d.prompts.length ? `${d.prompts.length} with their own values` : "Every prompt uses the values above."}</span>} />
          {d.prompts.length > 0 && (
            <ul aria-labelledby="ov-h">
              {d.prompts.map((o, i) => (
                <OverrideEditor
                  key={o.name}
                  o={o}
                  defaults={d}
                  highlight={o.name === focus}
                  schedules={schedules.data?.schedules.map((s) => s.name) ?? []}
                  onChange={(x) => setO(i, x)}
                  onRemove={() => setD((p) => ({ ...p, prompts: p.prompts.filter((_, j) => j !== i) }))}
                />
              ))}
            </ul>
          )}
          {!readOnly && (
            <div className="flex flex-wrap items-center gap-2 border-b py-3">
              <label htmlFor="ov-add" className="sr-only">
                Prompt to give its own values
              </label>
              <Input
                id="ov-add"
                list="ov-names"
                value={adding}
                onChange={(e) => setAdding(e.target.value)}
                onKeyDown={(e) => e.key === "Enter" && (e.preventDefault(), addOverride())}
                placeholder="support/answer"
                className="h-9 max-w-sm flex-1 basis-56 font-mono"
                spellCheck={false}
                autoComplete="off"
              />
              <datalist id="ov-names">
                {known_names.map((n) => (
                  <option key={n} value={n} />
                ))}
              </datalist>
              <Button variant="outline" onClick={addOverride} disabled={!adding.trim() || d.prompts.some((o) => o.name === adding.trim())}>
                <Plus /> Give a prompt its own values
              </Button>
            </div>
          )}
        </fieldset>

        {!readOnly && (
          <div className={cn("flex flex-col gap-2 border-t bg-background py-4", dirty && "sticky bottom-0")}>
            {((tried && problem) || error) && (
              <p role="alert" className="text-sm text-danger">
                {(tried && problem) || error}
              </p>
            )}
            <div className="flex flex-wrap items-center gap-2">
              <Button type="submit" variant="brand" loading={save.isPending} disabled={!dirty}>
                Save the settings
              </Button>
              <Button variant="ghost" disabled={!dirty} onClick={() => (setD(draftOf(latest)), setTried(false), setError(null))}>
                Discard changes
              </Button>
              {dirty && <span className="text-sm text-faint">Unsaved changes</span>}
            </div>
          </div>
        )}
      </form>
    </div>
  );
}

function NotifyBoxes({ value, onChange, labelledBy, disabled }: { value: BehaviourVerdict[]; onChange: (v: BehaviourVerdict[]) => void; labelledBy: string; disabled?: boolean }) {
  return (
    <div className="flex flex-col gap-1" role="group" aria-labelledby={labelledBy}>
      {NOTIFY.map(([v, l]) => (
        <label key={v} className="inline-flex min-h-6 items-center gap-2 text-base pointer-coarse:min-h-11">
          <input type="checkbox" disabled={disabled} checked={value.includes(v)} onChange={(e) => onChange(e.target.checked ? [...value, v] : value.filter((x) => x !== v))} />
          {l}
        </label>
      ))}
    </div>
  );
}

/** One prompt's own values: each part either follows the defaults or is set here. */
function OverrideEditor({
  o,
  defaults,
  highlight,
  schedules,
  onChange,
  onRemove,
}: {
  o: OverrideDraft;
  defaults: Draft;
  highlight: boolean;
  schedules: string[];
  onChange: (o: Partial<OverrideDraft>) => void;
  onRemove: () => void;
}) {
  const cal = useQuery({ queryKey: ["prompt", o.name, "calibration"], queryFn: ({ signal }) => promptApi.calibration(o.name, signal), staleTime: 60_000, retry: false });
  const id = `ov-${o.name}`;
  const own = "inline-flex min-h-6 items-center gap-2 text-sm pointer-coarse:min-h-11";
  const unknown = list(o.schedules).filter((s) => schedules.length && !schedules.includes(s));
  return (
    <li id={id} className={cn("border-b py-3", highlight && "bg-muted shadow-[inset_3px_0_0_var(--rule)] px-3")}>
      <div className="flex flex-wrap items-baseline justify-between gap-2">
        <Link to={promptHref(o.name)} className="inline-flex min-h-6 items-center underline-offset-4 hover:underline">
          <PromptName name={o.name} />
        </Link>
        <Button variant="ghost" size="sm" onClick={onRemove} aria-label={`Remove the values of ${o.name}`}>
          <Trash2 /> Use the defaults
        </Button>
      </div>
      <div className="mt-2 grid gap-3 sm:grid-cols-2">
        <div className="flex flex-col gap-1.5">
          <label className={own}>
            <input
              type="checkbox"
              checked={!!o.thresholds}
              onChange={(e) => onChange({ thresholds: e.target.checked ? { ...defaults.thresholds } : null })}
            />
            Own thresholds
          </label>
          {o.thresholds ? (
            <span className="flex flex-wrap items-center gap-2 text-sm">
              <Input aria-label={`${o.name}: moderate text threshold`} inputMode="decimal" value={o.thresholds.text_moderate} onChange={(e) => onChange({ thresholds: { ...o.thresholds!, text_moderate: e.target.value } })} className="h-9 w-[4.5rem] font-mono nums" />
              <Input aria-label={`${o.name}: major text threshold`} inputMode="decimal" value={o.thresholds.text_major} onChange={(e) => onChange({ thresholds: { ...o.thresholds!, text_major: e.target.value } })} className="h-9 w-[4.5rem] font-mono nums" />
              <Input aria-label={`${o.name}: temperature step`} inputMode="decimal" value={o.thresholds.temperature} onChange={(e) => onChange({ thresholds: { ...o.thresholds!, temperature: e.target.value } })} className="h-9 w-[4.5rem] font-mono nums" />
              <span className="basis-full text-xs text-faint">Moderate and major text, then the temperature step.</span>
            </span>
          ) : (
            <span className="text-sm text-faint nums">
              Defaults: {defaults.thresholds.text_moderate} and {defaults.thresholds.text_major}, temperature {defaults.thresholds.temperature}
            </span>
          )}
          {cal.data && Object.keys(cal.data.quantiles).length > 0 && (
            <span className="text-xs text-faint nums">
              Its edits so far changed {pct(cal.data.quantiles.p50)} of the words at the median, {pct(cal.data.quantiles.p90)} at the 90th percentile and {pct(cal.data.quantiles.max)} at most.
            </span>
          )}
        </div>
        <div className="flex flex-col gap-1.5">
          <label className={own}>
            <input type="checkbox" checked={o.watched_labels !== null} onChange={(e) => onChange({ watched_labels: e.target.checked ? defaults.watched_labels : null })} />
            Own watched labels
          </label>
          {o.watched_labels !== null ? (
            <Input aria-label={`${o.name}: watched labels`} value={o.watched_labels} onChange={(e) => onChange({ watched_labels: e.target.value })} className="h-9 font-mono" spellCheck={false} />
          ) : (
            <span className="font-mono text-sm text-faint">{defaults.watched_labels || "none"}</span>
          )}
        </div>
        <div className="flex flex-col gap-1.5">
          <label htmlFor={`${id}-level`} className="text-sm">
            Alert from
          </label>
          <select id={`${id}-level`} value={o.alert_level} onChange={(e) => onChange({ alert_level: e.target.value as DriftLevel | "" })} className="h-9 border border-input bg-card px-2.5 text-sm pointer-coarse:h-11">
            <option value="">The default ({levelLabel(defaults.alert_level).toLowerCase()})</option>
            {ALERT_LEVELS.map(([l]) => (
              <option key={l} value={l}>
                {levelLabel(l)}
              </option>
            ))}
          </select>
        </div>
        <div className="flex flex-col gap-1.5">
          <label className={own} id={`${id}-n`}>
            <input type="checkbox" checked={o.notify_on !== null} onChange={(e) => onChange({ notify_on: e.target.checked ? [...defaults.notify_on] : null })} />
            Own behaviour alerts
          </label>
          {o.notify_on !== null && <NotifyBoxes value={o.notify_on} onChange={(v) => onChange({ notify_on: v })} labelledBy={`${id}-n`} />}
        </div>
        <div className="flex flex-col gap-1.5 sm:col-span-2">
          <label htmlFor={`${id}-sched`} className="text-sm">
            Linked schedules
          </label>
          <Input id={`${id}-sched`} value={o.schedules} onChange={(e) => onChange({ schedules: e.target.value })} placeholder={schedules[0] ?? "nightly-eval"} className="h-9 max-w-md font-mono" spellCheck={false} aria-describedby={`${id}-sched-help`} />
          <span id={`${id}-sched-help`} className={cn("text-xs", unknown.length ? "text-danger" : "text-faint")}>
            {unknown.length
              ? `No schedule named ${unknown.join(", ")} in the server's configuration.`
              : `Started once with VIGILY_PROMPT=${o.name}@N for each new version or watched label move.${schedules.length ? ` Configured: ${schedules.join(", ")}.` : ""}`}
          </span>
        </div>
      </div>
    </li>
  );
}
