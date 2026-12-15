// «Renombrador multimedia»: pick files or folders, identify them (TMDB /
// TheTVDB), review the proposed names and rename. Local renaming only.
import { AlertTriangle, ArrowRight, CheckCircle2, Clapperboard, FilePlus2, FolderPlus, History, KeyRound, RotateCcw, RotateCw, Search, Settings2, Sparkles, Trash2, Tv, Wand2 } from "lucide-react";
import { useCallback, useEffect, useMemo, useState } from "react";
import { useTranslation } from "react-i18next";
import { Button, Field, Input, Notice, Section, Sheet, Switch } from "../components/ui";
import type { FixTarget } from "../lib/errors";
import { formatBytes, pickPaths, renamer, type Candidate, type MediaKind, type RenameHistoryEntry, type RenameItem, type RenamerApi, type RenamerState, type RenameStatus, type ScanMode } from "../lib/ipc";

export const cx = (...c: (string | false | null | undefined)[]) => c.filter(Boolean).join(" ");

export const statusTone: Record<RenameStatus, string> = {
  ready: "bg-emerald-50 text-emerald-700 ring-emerald-200 dark:bg-emerald-950/40 dark:text-emerald-300 dark:ring-emerald-900/60",
  renamed: "bg-violet-50 text-violet-700 ring-violet-200 dark:bg-violet-950/40 dark:text-violet-300 dark:ring-violet-900/60",
  unchanged: "bg-field text-muted ring-line",
  needs_choice: "bg-amber-50 text-amber-800 ring-amber-200 dark:bg-amber-950/40 dark:text-amber-300 dark:ring-amber-900/60",
  unidentified: "bg-field text-muted ring-line",
  conflict: "bg-red-50 text-red-700 ring-red-200 dark:bg-red-950/40 dark:text-red-300 dark:ring-red-900/60",
  error: "bg-red-50 text-red-700 ring-red-200 dark:bg-red-950/40 dark:text-red-300 dark:ring-red-900/60",
};

/** Text for a backend problem code (`exists`, `missing_key:TMDB`, `network: …`). */
export function useProblem() {
  const { t } = useTranslation();
  return useCallback(
    (code: string | null | undefined): string | null => {
      if (!code) return null;
      const [head, ...rest] = code.split(":");
      const arg = rest.join(":").trim();
      if (head === "missing_key" || head === "invalid_key") return t(`renamer.problem.${head}`, { p: arg });
      if (head === "network") return t("renamer.problem.network");
      const key = `renamer.problem.${head}`;
      const text = t(key);
      return text === key ? t("renamer.problem.generic") : text;
    },
    [t],
  );
}

/** Most episodes one range may give (a typo like «1-8700» stays harmless). */
const MAX_EPISODES = 1000;

/** Episodes typed as numbers and ranges: «1, 2», «1-87», «1-3, 5». */
export function parseEpisodes(text: string): number[] {
  const out = new Set<number>();
  for (const part of text.split(/[,;\s]+/).filter(Boolean)) {
    const m = part.match(/^(\d+)(?:[-–](\d+))?$/);
    if (!m) continue;
    const a = parseInt(m[1]!, 10);
    const b = m[2] === undefined ? a : parseInt(m[2], 10);
    const [lo, hi] = a <= b ? [a, b] : [b, a];
    for (let e = lo; e <= hi && out.size < MAX_EPISODES; e++) out.add(e);
  }
  return [...out].sort((x, y) => x - y);
}

/** The inverse: consecutive episodes as ranges («1-87, 90»). */
export function formatEpisodes(eps: number[]): string {
  const sorted = [...new Set(eps)].sort((x, y) => x - y);
  const parts: string[] = [];
  for (let i = 0; i < sorted.length; ) {
    let j = i;
    while (j + 1 < sorted.length && sorted[j + 1] === sorted[j]! + 1) j++;
    parts.push(j - i >= 2 ? `${sorted[i]}-${sorted[j]}` : sorted.slice(i, j + 1).join(", "));
    i = j + 1;
  }
  return parts.join(", ");
}

export function errorText(e: unknown): string {
  return typeof e === "string" ? e : e instanceof Error ? e.message : String(e);
}

export function StatusBadge({ status }: { status: RenameStatus }) {
  const { t } = useTranslation();
  return <span className={cx("inline-flex shrink-0 items-center rounded-full px-2 py-0.5 text-[11px] font-medium ring-1", statusTone[status])}>{t(`renamer.status.${status}`)}</span>;
}

export function techLine(it: RenameItem): string {
  const d = it.details;
  const audio = d.audio.map((a) => [a.codec, a.channels, a.language].filter(Boolean).join(" ")).join(" · ");
  return [d.video_format, d.video_codec, d.hdr, audio].filter(Boolean).join(" · ");
}

export function matchLine(c: Candidate | null): string {
  if (!c) return "";
  const id = c.provider === "tvdb" ? `TheTVDB ${c.id}` : `TMDB ${c.id}`;
  return `${c.title}${c.year ? ` (${c.year})` : ""} · ${id}`;
}

export default function MediaRenamer({ onSettings, settingsVersion = 0 }: { onSettings?: (focus: FixTarget) => void; settingsVersion?: number }) {
  const { t } = useTranslation();
  const problem = useProblem();
  const [st, setSt] = useState<RenamerState | null>(null);
  const [mode, setMode] = useState<ScanMode>("auto");
  const [selected, setSelected] = useState<Set<number>>(new Set());
  const [filter, setFilter] = useState<"all" | "ready" | "attention">("all");
  const [busy, setBusy] = useState<string | null>(null);
  const [message, setMessage] = useState<{ tone: "good" | "bad" | "info"; text: string } | null>(null);
  const [openId, setOpenId] = useState<number | null>(null);
  const [historyOpen, setHistoryOpen] = useState(false);
  const [settings, setSettings] = useState(false);
  const [confirm, setConfirm] = useState<number[] | null>(null);

  // reloaded when the global settings close (the keys may have changed)
  useEffect(() => {
    renamer.state().then(setSt).catch((e) => setMessage({ tone: "bad", text: errorText(e) }));
  }, [settingsVersion]);

  const run = useCallback(
    async (label: string, f: () => Promise<RenamerState | void>) => {
      setBusy(label);
      setMessage(null);
      try {
        const s = await f();
        if (s) setSt(s);
      } catch (e) {
        setMessage({ tone: "bad", text: problem(errorText(e)) ?? errorText(e) });
      } finally {
        setBusy(null);
      }
    },
    [problem],
  );

  const items = st?.items ?? [];
  const shown = useMemo(
    () =>
      items.filter((i) =>
        filter === "all" ? true : filter === "ready" ? i.status === "ready" : ["needs_choice", "unidentified", "conflict", "error"].includes(i.status),
      ),
    [items, filter],
  );
  const readyIds = items.filter((i) => i.status === "ready").map((i) => i.id);
  const toRename = [...selected].filter((id) => readyIds.includes(id));
  const open = items.find((i) => i.id === openId) ?? null;

  // keep the selection to items that still exist
  useEffect(() => {
    setSelected((s) => new Set([...s].filter((id) => items.some((i) => i.id === id))));
  }, [items]);

  async function add(directory: boolean) {
    const paths = await pickPaths(directory).catch(() => null);
    if (!paths?.length) return;
    await run("scan", async () => {
      const s = await renamer.scan(paths, mode);
      // identify what was just added (and anything still unidentified)
      const ids = s.items.filter((i) => !i.chosen && i.status !== "renamed").map((i) => i.id);
      if (ids.length && (s.keys.tmdb || s.keys.tvdb)) {
        setSt(s);
        setBusy("identify");
        return renamer.identify(ids);
      }
      return s;
    });
  }

  async function doRename(ids: number[]) {
    setConfirm(null);
    await run("rename", async () => {
      const r = await renamer.rename(ids);
      const { renamed, skipped, failed } = r.report;
      setMessage({ tone: failed.length ? "bad" : "good", text: t("renamer.report", { ok: renamed, skip: skipped, fail: failed.length }) });
      setSelected(new Set());
      return r.state;
    });
  }

  async function doUndo() {
    await run("undo", async () => {
      const r = await renamer.undo();
      setMessage({ tone: r.report.failed.length ? "bad" : "info", text: t("renamer.undone", { n: r.report.renamed }) });
      return r.state;
    });
  }

  if (!st) return null;
  const noKeys = !st.keys.tmdb && !st.keys.tvdb;

  return (
    <div className="mx-auto flex w-full max-w-6xl flex-col gap-4 px-4 pt-5 pb-8 sm:px-6">
      <header className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0">
          <h1 className="text-lg font-semibold tracking-tight">{t("renamer.title")}</h1>
          <p className="text-[13px] text-muted">{t("renamer.subtitle")}</p>
        </div>
        <div className="flex items-center gap-1">
          <Button variant="ghost" icon={<History size={16} />} onClick={() => setHistoryOpen(true)}>
            {t("renamer.history.button")}
          </Button>
          <Button variant="ghost" icon={<Settings2 size={16} />} onClick={() => setSettings(true)}>
            {t("renamer.options.button")}
          </Button>
        </div>
      </header>

      {noKeys && (
        <Notice tone="warn" action={<Button variant="secondary" className="h-8 px-3 text-xs" icon={<KeyRound size={14} />} onClick={() => onSettings?.("metadata")}>{t("settings.title")}</Button>}>
          {t("renamer.problem.missing_key", { p: "TMDB / TheTVDB" })}
        </Notice>
      )}
      {!st.mediainfo_library && <Notice tone="info">{t("renamer.mediainfo.missing")}</Notice>}
      {message && <Notice tone={message.tone}>{message.text}</Notice>}

      <div className="flex flex-wrap items-center gap-2 rounded-2xl border border-line bg-card p-3 shadow-card">
        <Button variant="secondary" icon={<FilePlus2 size={16} />} loading={busy === "scan"} disabled={!!busy} onClick={() => add(false)}>
          {t("renamer.addFiles")}
        </Button>
        <Button variant="secondary" icon={<FolderPlus size={16} />} disabled={!!busy} onClick={() => add(true)}>
          {t("renamer.addFolder")}
        </Button>
        <label className="flex items-center gap-2 text-[13px] text-muted">
          {t("renamer.mode.label")}
          <select
            value={mode}
            onChange={(e) => setMode(e.target.value as ScanMode)}
            className="h-10 rounded-xl border border-line bg-field px-2 text-sm text-ink focus:border-violet-500 focus:outline-none"
          >
            <option value="auto">{t("renamer.mode.auto")}</option>
            <option value="movies">{t("renamer.mode.movies")}</option>
            <option value="tv">{t("renamer.mode.tv")}</option>
          </select>
        </label>
        <div className="mx-1 h-6 w-px bg-line" />
        <Button
          variant="secondary"
          icon={<Sparkles size={16} />}
          loading={busy === "identify"}
          disabled={!!busy || !items.length}
          onClick={() => run("identify", () => renamer.identify(items.filter((i) => !i.chosen).map((i) => i.id)))}
        >
          {t("renamer.identify")}
        </Button>
        <Button icon={<Wand2 size={16} />} loading={busy === "rename"} disabled={!!busy || !toRename.length} onClick={() => setConfirm(toRename)}>
          {toRename.length ? t("renamer.renameN", { n: toRename.length }) : t("renamer.rename")}
        </Button>
        <div className="ml-auto flex items-center gap-1">
          <Button variant="ghost" icon={<RotateCcw size={16} />} loading={busy === "undo"} disabled={!!busy || !st.can_undo} onClick={doUndo}>
            {t("renamer.undo")}
          </Button>
          <Button variant="ghost" icon={<Trash2 size={16} />} disabled={!!busy || !items.length} onClick={() => run("clear", renamer.clear)}>
            {t("renamer.clear")}
          </Button>
        </div>
      </div>

      {confirm && (
        <Notice
          tone="warn"
          action={
            <div className="flex shrink-0 gap-2">
              <Button variant="secondary" className="h-8 px-3 text-xs" onClick={() => setConfirm(null)}>
                {t("common.cancel")}
              </Button>
              <Button className="h-8 px-3 text-xs" onClick={() => doRename(confirm)}>
                {t("renamer.confirmYes")}
              </Button>
            </div>
          }
        >
          {t("renamer.confirm", { n: confirm.length })}
        </Notice>
      )}

      {items.length === 0 ? (
        <div className="flex flex-col items-center gap-2 rounded-2xl border border-dashed border-line px-6 py-16 text-center">
          <Clapperboard size={28} className="text-violet-500" />
          <p className="text-sm font-medium">{t("renamer.empty")}</p>
          <p className="max-w-md text-xs text-muted">{t("renamer.emptyHint")}</p>
        </div>
      ) : (
        <div className="overflow-hidden rounded-2xl border border-line bg-card shadow-card">
          <div className="flex flex-wrap items-center gap-3 border-b border-line px-4 py-2.5 text-xs">
            <div className="flex rounded-lg bg-field p-0.5">
              {(["all", "ready", "attention"] as const).map((f) => (
                <button
                  key={f}
                  type="button"
                  onClick={() => setFilter(f)}
                  className={cx("rounded-md px-2.5 py-1 font-medium", filter === f ? "bg-card text-ink shadow-sm" : "text-muted hover:text-ink")}
                >
                  {t(`renamer.filter.${f}`)}
                </button>
              ))}
            </div>
            <button type="button" className="font-medium text-violet-600 hover:underline dark:text-violet-400" onClick={() => setSelected(new Set(readyIds))}>
              {t("renamer.selectReady")}
            </button>
            <button type="button" className="text-muted hover:text-ink" onClick={() => setSelected(new Set())}>
              {t("renamer.selectNone")}
            </button>
            <span className="ml-auto text-muted">{t("renamer.selected", { n: selected.size })}</span>
          </div>
          <ul className="divide-y divide-line">
            {shown.map((it) => (
              <li key={it.id} className="flex items-start gap-3 px-4 py-3 hover:bg-field/60">
                <input
                  type="checkbox"
                  aria-label={it.original}
                  className="mt-1 h-4 w-4 accent-violet-600"
                  checked={selected.has(it.id)}
                  disabled={it.status !== "ready"}
                  onChange={(e) =>
                    setSelected((s) => {
                      const n = new Set(s);
                      if (e.target.checked) n.add(it.id);
                      else n.delete(it.id);
                      return n;
                    })
                  }
                />
                <button type="button" className="min-w-0 flex-1 text-left" onClick={() => setOpenId(it.id)}>
                  <div className="flex items-center gap-2">
                    {it.kind === "tv" ? <Tv size={14} className="shrink-0 text-muted" /> : <Clapperboard size={14} className="shrink-0 text-muted" />}
                    <span className="truncate text-[13px] text-muted" title={it.original}>
                      {it.original}
                    </span>
                    <StatusBadge status={it.status} />
                  </div>
                  <div className="mt-1 flex items-center gap-2">
                    <ArrowRight size={14} className="shrink-0 text-violet-500" />
                    <span className={cx("truncate text-sm font-medium", !it.proposed && "font-normal text-muted italic")} title={it.proposed ?? ""}>
                      {it.proposed ?? t("renamer.noProposal")}
                    </span>
                  </div>
                  <div className="mt-1 flex flex-wrap gap-x-3 text-[11px] text-muted">
                    {it.chosen && <span>{matchLine(it.chosen)}</span>}
                    {techLine(it) && <span>{techLine(it)}</span>}
                    {it.moves.length > 1 && <span>+{it.moves.length - 1}</span>}
                  </div>
                  {problem(it.problem) && (
                    <div className="mt-1 flex items-center gap-1 text-[12px] text-amber-700 dark:text-amber-300">
                      <AlertTriangle size={12} />
                      {problem(it.problem)}
                    </div>
                  )}
                </button>
              </li>
            ))}
          </ul>
        </div>
      )}

      <ItemSheet
        item={open}
        busy={busy}
        onClose={() => setOpenId(null)}
        run={run}
        onRename={(id) => {
          setOpenId(null);
          setConfirm([id]);
        }}
      />
      <HistoryPanel open={historyOpen} onClose={() => setHistoryOpen(false)} />
      <SettingsPanel open={settings} state={st} onClose={() => setSettings(false)} onState={setSt} />
    </div>
  );
}

export function ItemSheet({
  item,
  busy,
  onClose,
  run,
  onRename,
  api = renamer,
  action,
}: {
  item: RenameItem | null;
  busy: string | null;
  onClose: () => void;
  run: (label: string, f: () => Promise<RenamerState | void>) => Promise<void>;
  onRename: (id: number) => void;
  /** Commands to use (the «Subir» tab passes its own list). */
  api?: RenamerApi;
  /** Main button (default: rename this item). */
  action?: { label: string; icon: React.ReactNode };
}) {
  const { t } = useTranslation();
  const problem = useProblem();
  const [query, setQuery] = useState("");
  const [year, setYear] = useState("");
  const [kind, setKind] = useState<MediaKind>("movie");
  const [applyShow, setApplyShow] = useState(true);
  const [season, setSeason] = useState("");
  const [episodes, setEpisodes] = useState("");

  useEffect(() => {
    if (!item) return;
    setQuery(item.title);
    setYear(item.year ? String(item.year) : "");
    setKind(item.kind);
    setSeason(item.season >= 0 ? String(item.season) : "");
    setEpisodes(formatEpisodes(item.episodes));
  }, [item?.id]); // eslint-disable-line react-hooks/exhaustive-deps

  if (!item) return null;
  const d = item.details;

  async function choose(c: Candidate) {
    if (!item) return;
    await run("choose", async () => {
      let ids = [item.id];
      if (c.kind === "tv" && applyShow) {
        const s = await api.state();
        ids = s.items.filter((i) => i.kind === "tv" && i.title.toLowerCase() === item.title.toLowerCase() && i.year === item.year && i.status !== "renamed").map((i) => i.id);
        if (!ids.includes(item.id)) ids.push(item.id);
      }
      return api.choose(ids, c);
    });
  }

  return (
    <Sheet
      open
      onClose={onClose}
      title={t("renamer.detail.title")}
      footer={
        <div className="flex items-center justify-between gap-2">
          <Button variant="ghost" icon={<Trash2 size={16} />} onClick={() => run("remove", () => api.remove([item.id])).then(onClose)}>
            {t("renamer.remove")}
          </Button>
          <Button icon={action?.icon ?? <Wand2 size={16} />} disabled={item.status !== "ready" || !!busy} onClick={() => onRename(item.id)}>
            {action?.label ?? t("renamer.detail.renameThis")}
          </Button>
        </div>
      }
    >
      <div className="space-y-1">
        <div className="flex items-center gap-2">
          <StatusBadge status={item.status} />
          {problem(item.problem) && <span className="text-xs text-amber-700 dark:text-amber-300">{problem(item.problem)}</span>}
        </div>
        <p className="text-xs break-all text-muted">{item.folder}</p>
      </div>

      <Section title={t("renamer.detail.files")}>
        {item.moves.length ? (
          <ul className="space-y-2 text-[12px]">
            {item.moves.map((m) => (
              <li key={m.from} className="space-y-0.5">
                <div className="break-all text-muted">{m.from_name}</div>
                <div className="flex gap-1 break-all font-medium">
                  <ArrowRight size={12} className="mt-0.5 shrink-0 text-violet-500" />
                  {m.to_name}
                </div>
              </li>
            ))}
          </ul>
        ) : (
          <p className="break-all text-[12px] text-muted">{item.original}</p>
        )}
      </Section>

      <Section title={t("renamer.detail.match")}>
        <div className="flex items-center gap-2 text-[13px]">
          <span className="text-muted">{t("renamer.detail.kind")}</span>
          {(["movie", "tv"] as const).map((k) => (
            <button
              key={k}
              type="button"
              onClick={() => {
                setKind(k);
                if (k !== item.kind) run("kind", () => api.setKind(item.id, k));
              }}
              className={cx("rounded-lg px-2.5 py-1 font-medium", item.kind === k ? "bg-violet-600 text-white" : "bg-field text-muted hover:text-ink")}
            >
              {t(`renamer.${k}`)}
            </button>
          ))}
        </div>
        <p className="text-[13px]">
          {item.chosen ? (
            <>
              <span className="font-medium">{matchLine(item.chosen)}</span>{" "}
              <span className="text-muted">· {item.auto_chosen ? t("renamer.detail.auto") : t("renamer.detail.manual")}</span>
            </>
          ) : (
            <span className="text-muted">{t("renamer.detail.none")}</span>
          )}
        </p>
        <form
          className="flex gap-2"
          onSubmit={(e) => {
            e.preventDefault();
            run("search", () => api.search(item.id, kind, query, year ? Number(year) : null));
          }}
        >
          <Input value={query} onChange={(e) => setQuery(e.target.value)} placeholder={t("renamer.detail.searchPh")} aria-label={t("renamer.detail.search")} />
          <Input value={year} onChange={(e) => setYear(e.target.value.replace(/\D/g, "").slice(0, 4))} placeholder={t("renamer.detail.year")} className="w-20" inputMode="numeric" />
          <Button type="submit" variant="secondary" icon={<Search size={16} />} loading={busy === "search"} aria-label={t("renamer.detail.search")} />
        </form>
        {item.kind === "tv" && <Switch checked={applyShow} onChange={setApplyShow} label={t("renamer.detail.applyShow")} />}
        {item.candidates.length > 0 && (
          <ul className="space-y-1.5">
            {item.candidates.map((c) => {
              const isChosen = item.chosen?.id === c.id && item.chosen?.provider === c.provider;
              return (
                <li key={`${c.provider}-${c.id}`} className={cx("flex items-start gap-2 rounded-xl border p-2.5", isChosen ? "border-violet-500 bg-violet-50 dark:bg-violet-500/10" : "border-line")}>
                  <div className="min-w-0 flex-1">
                    <div className="text-[13px] font-medium">
                      {c.title}
                      {c.year ? <span className="text-muted"> ({c.year})</span> : null}
                    </div>
                    <div className="text-[11px] text-muted">
                      {c.original_title && c.original_title !== c.title ? `${c.original_title} · ` : ""}
                      {c.provider === "tvdb" ? "TheTVDB" : "TMDB"} {c.id} · {t("renamer.detail.score", { n: Math.round(c.score * 100) })}
                    </div>
                    {c.overview && <p className="mt-1 line-clamp-2 text-[11px] text-muted">{c.overview}</p>}
                  </div>
                  {isChosen ? (
                    <CheckCircle2 size={18} className="mt-1 shrink-0 text-violet-600" aria-label={t("renamer.detail.chosen")} />
                  ) : (
                    <Button variant="secondary" className="h-8 px-3 text-xs" disabled={!!busy} onClick={() => choose(c)}>
                      {t("renamer.detail.choose")}
                    </Button>
                  )}
                </li>
              );
            })}
          </ul>
        )}
      </Section>

      {item.kind === "tv" && (
        <Section title={`${t("renamer.detail.season")} / ${t("renamer.detail.episodes")}`}>
          <form
            className="flex items-end gap-2"
            onSubmit={(e) => {
              e.preventDefault();
              const eps = parseEpisodes(episodes);
              run("episode", () => api.setEpisode(item.id, parseInt(season || "-1", 10), eps));
            }}
          >
            <Field label={t("renamer.detail.season")} className="w-24">
              <Input value={season} onChange={(e) => setSeason(e.target.value.replace(/\D/g, "").slice(0, 4))} inputMode="numeric" />
            </Field>
            <Field label={t("renamer.detail.episodes")} hint={t("renamer.detail.episodesHint")} className="flex-1">
              <Input value={episodes} onChange={(e) => setEpisodes(e.target.value)} />
            </Field>
            <Button type="submit" variant="secondary" className="mb-5">
              {t("renamer.detail.setEpisode")}
            </Button>
          </form>
        </Section>
      )}

      <Section title={t("renamer.detail.technical")} aside={<span className="text-[11px] text-muted">{t(`renamer.detail.source.${d.source}`)}</span>}>
        {(d.source === "native" || d.source === "none") && <p className="text-[11px] text-muted">{t("renamer.detail.approximate")}</p>}
        <dl className="grid grid-cols-[auto_1fr] gap-x-4 gap-y-1 text-[12px]">
          <dt className="text-muted">Vídeo</dt>
          <dd>{[d.video_format, d.resolution, d.video_codec, d.hdr].filter(Boolean).join(" · ") || "—"}</dd>
          <dt className="text-muted">Audio</dt>
          <dd>{d.audio.map((a) => [a.codec, a.channels, a.language].filter(Boolean).join(" ")).join(" · ") || "—"}</dd>
          <dt className="text-muted">Tamaño</dt>
          <dd>{formatBytes(d.size)}</dd>
        </dl>
      </Section>
    </Sheet>
  );
}

function SettingsPanel({ open, state, onClose, onState }: { open: boolean; state: RenamerState; onClose: () => void; onState: (s: RenamerState) => void }) {
  const { t } = useTranslation();
  const opts = state.options;
  async function setOptions(o: Partial<RenamerState["options"]>) {
    onState(await renamer.setOptions({ ...opts, ...o }));
  }
  return (
    <Sheet open={open} onClose={onClose} title={t("renamer.options.button")}>
      <p className="text-xs text-muted">{t("renamer.options.keysMoved")}</p>
      <Section title={t("renamer.options.title")} icon={<Tv size={16} />}>
        <Switch checked={opts.tv_organize} onChange={(v) => setOptions({ tv_organize: v })} label={t("renamer.options.organize")} hint={t("renamer.options.organizeHint")} />
        {opts.tv_organize && (
          <Field label={t("renamer.options.root")}>
            <div className="flex items-center gap-2">
              <span className="min-w-0 flex-1 truncate text-[13px] text-muted" title={opts.tv_root ?? ""}>
                {opts.tv_root || t("renamer.options.none")}
              </span>
              <Button
                variant="secondary"
                icon={<FolderPlus size={16} />}
                onClick={async () => {
                  const p = await pickPaths(true, false).catch(() => null);
                  if (p?.[0]) await setOptions({ tv_root: p[0] });
                }}
              >
                {t("renamer.options.choose")}
              </Button>
            </div>
          </Field>
        )}
      </Section>
      <p className="text-[11px] break-all text-muted">{state.mediainfo_library ? t("renamer.mediainfo.found", { path: state.mediainfo_library, version: (state.mediainfo_version ?? "").replace("MediaInfoLib - ", "") }) : t("renamer.mediainfo.missing")}</p>
    </Sheet>
  );
}

function pathBasename(path: string): string {
  const parts = path.split(/[\\/]/).filter(Boolean);
  return parts[parts.length - 1] ?? path;
}

function HistoryPanel({ open, onClose }: { open: boolean; onClose: () => void }) {
  const { t, i18n } = useTranslation();
  const [entries, setEntries] = useState<RenameHistoryEntry[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      setEntries(await renamer.history(100));
    } catch (e) {
      setError(errorText(e));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (open) void load();
  }, [open, load]);

  return (
    <Sheet
      open={open}
      onClose={onClose}
      title={t("renamer.history.title")}
      footer={
        <div className="flex justify-end">
          <Button variant="secondary" icon={<RotateCw size={15} />} loading={loading} onClick={() => void load()}>
            {t("renamer.history.refresh")}
          </Button>
        </div>
      }
    >
      {error && <Notice tone="bad">{error}</Notice>}
      {!loading && !error && entries.length === 0 ? (
        <div className="flex flex-col items-center gap-2 rounded-2xl border border-dashed border-line px-5 py-12 text-center">
          <History size={24} className="text-muted" />
          <p className="text-sm font-medium">{t("renamer.history.empty")}</p>
          <p className="max-w-sm text-xs text-muted">{t("renamer.history.emptyHint")}</p>
        </div>
      ) : (
        <ul className="space-y-2.5">
          {entries.map((entry, idx) => {
            const isUndo = entry.action === "undo";
            const idLabel = entry.tvdb_id ? `TheTVDB ${entry.tvdb_id}` : entry.tmdb_id ? `TMDB ${entry.tmdb_id}` : null;
            const when = entry.timestamp
              ? new Date(entry.timestamp * 1000).toLocaleString(i18n.language, { dateStyle: "short", timeStyle: "short" })
              : "";
            return (
              <li key={`${entry.timestamp}-${entry.from}-${idx}`} className="space-y-1.5 rounded-xl border border-line bg-field/40 p-3 text-xs">
                <div className="flex flex-wrap items-center gap-2">
                  <span
                    className={cx(
                      "inline-flex items-center rounded-full px-2 py-0.5 text-[11px] font-medium ring-1",
                      isUndo
                        ? "bg-amber-50 text-amber-800 ring-amber-200 dark:bg-amber-950/40 dark:text-amber-300 dark:ring-amber-900/60"
                        : "bg-violet-50 text-violet-700 ring-violet-200 dark:bg-violet-950/40 dark:text-violet-300 dark:ring-violet-900/60",
                    )}
                  >
                    {t(isUndo ? "renamer.history.action.undo" : "renamer.history.action.rename")}
                  </span>
                  {entry.kind === "tv" ? <Tv size={13} className="text-muted" /> : <Clapperboard size={13} className="text-muted" />}
                  {idLabel && <span className="text-[11px] text-muted">{idLabel}</span>}
                  {when && <span className="ml-auto text-[11px] tabular-nums text-muted">{when}</span>}
                </div>
                <div className="space-y-0.5">
                  <div className="break-all text-muted" title={entry.from}>
                    {pathBasename(entry.from)}
                  </div>
                  <div className="flex items-start gap-1 break-all font-medium" title={entry.to}>
                    <ArrowRight size={12} className="mt-0.5 shrink-0 text-violet-500" />
                    <span>{pathBasename(entry.to)}</span>
                  </div>
                </div>
                {entry.warnings?.length > 0 && (
                  <div className="flex items-start gap-1 text-[11px] text-amber-700 dark:text-amber-300">
                    <AlertTriangle size={12} className="mt-0.5 shrink-0" />
                    <span>{entry.warnings.join(" · ")}</span>
                  </div>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </Sheet>
  );
}
