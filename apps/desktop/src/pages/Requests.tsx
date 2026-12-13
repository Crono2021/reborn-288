// «Peticiones»: what people asked for on the request site. An uploader
// takes a request («En curso», so nobody else repeats it), lets it go or
// marks it done. Uploads from «Subir» are reported by the worker, and the
// site closes the requests they answer by itself.
import { Clapperboard, Hand, ListChecks, RefreshCw, Search, Tv, Undo2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import type { TFunction } from "i18next";
import { Button, Notice } from "../components/ui";
import { requests, type RequestItem, type RequestQuery } from "../lib/ipc";
import { cx, errorText } from "./MediaRenamer";

type Show = "open" | "in_progress" | "done";
type Kind = "" | "movie" | "series";

const statusTone: Record<RequestItem["status"], string> = {
  pending: "bg-field text-muted ring-line",
  approved: "bg-sky-50 text-sky-700 ring-sky-200 dark:bg-sky-950/40 dark:text-sky-300 dark:ring-sky-900/60",
  in_progress: "bg-violet-50 text-violet-700 ring-violet-200 dark:bg-violet-950/40 dark:text-violet-300 dark:ring-violet-900/60",
  rejected: "bg-red-50 text-red-700 ring-red-200 dark:bg-red-950/40 dark:text-red-300 dark:ring-red-900/60",
  done: "bg-emerald-50 text-emerald-700 ring-emerald-200 dark:bg-emerald-950/40 dark:text-emerald-300 dark:ring-emerald-900/60",
};

/** Text for an error code from the request site («requests_…[: detail]»). */
export function useRequestsError() {
  const { t } = useTranslation();
  return useCallback(
    (e: unknown) => {
      const code = errorText(e).split(":")[0]!.trim();
      const key = `requests.error.${code}`;
      const text = t(key);
      return text === key ? errorText(e) : text;
    },
    [t],
  );
}

/** «Temporada 2», «T2 E5», «Serie completa» or nothing for a film. */
export function requestScope(r: RequestItem, t: TFunction): string | null {
  if (r.type === "movie") return null;
  if (r.season === null) return t("requests.whole");
  if (r.episode === null) return t("requests.season", { s: r.season });
  return t("requests.episode", { s: r.season, e: r.episode });
}

export default function Requests() {
  const { t } = useTranslation();
  const errorOf = useRequestsError();
  const [me, setMe] = useState<string | null>(null);
  const [show, setShow] = useState<Show>("open");
  const [kind, setKind] = useState<Kind>("");
  const [text, setText] = useState("");
  const [q, setQ] = useState("");
  const [mineOnly, setMineOnly] = useState(false);
  const [items, setItems] = useState<RequestItem[]>([]);
  const [total, setTotal] = useState(0);
  const [loading, setLoading] = useState(false);
  const [busyId, setBusyId] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);

  // the search waits until typing stops
  useEffect(() => {
    const h = setTimeout(() => setQ(text.trim()), 350);
    return () => clearTimeout(h);
  }, [text]);

  const query = useCallback((offset: number): RequestQuery => ({ status: show, kind: kind || undefined, q: q || undefined, offset }), [show, kind, q]);

  const load = useCallback(async () => {
    setLoading(true);
    try {
      const page = await requests.list(query(0));
      setItems(page.items);
      setTotal(page.total);
      setError(null);
    } catch (e) {
      setItems([]);
      setTotal(0);
      setError(errorOf(e));
    } finally {
      setLoading(false);
    }
  }, [query, errorOf]);

  useEffect(() => {
    requests.me().then((m) => setMe(m.label)).catch(() => setMe(null));
  }, []);
  useEffect(() => {
    load();
  }, [load]);

  async function more() {
    setLoading(true);
    try {
      const page = await requests.list(query(items.length));
      setItems((old) => [...old, ...page.items.filter((x) => !old.some((o) => o.id === x.id))]);
      setTotal(page.total);
    } catch (e) {
      setError(errorOf(e));
    } finally {
      setLoading(false);
    }
  }

  async function set(r: RequestItem, status: "in_progress" | "approved" | "done") {
    setBusyId(r.id);
    try {
      await requests.setStatus(r.id, status);
      setError(null);
      await load();
    } catch (e) {
      setError(errorOf(e));
      await load();
    } finally {
      setBusyId(null);
    }
  }

  const shown = mineOnly ? items.filter((r) => r.mine) : items;

  return (
    <div className="mx-auto flex w-full max-w-6xl flex-col gap-4 px-4 pt-5 pb-8 sm:px-6">
      <header className="flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0">
          <h1 className="text-lg font-semibold tracking-tight">{t("requests.title")}</h1>
          <p className="text-[13px] text-muted">{t("requests.subtitle")}</p>
        </div>
        {me && <span className="text-[13px] text-muted">{t("requests.you", { nick: me })}</span>}
      </header>

      {error && <Notice tone="bad">{error}</Notice>}

      <div className="flex flex-wrap items-center gap-2 rounded-2xl border border-line bg-card p-3 shadow-card">
        <div className="flex rounded-xl bg-field p-0.5" role="tablist">
          {(["open", "in_progress", "done"] as Show[]).map((s) => (
            <button
              key={s}
              type="button"
              role="tab"
              aria-selected={show === s}
              onClick={() => setShow(s)}
              className={cx("rounded-lg px-3 py-1.5 text-[13px] font-medium", show === s ? "bg-card text-ink shadow-sm" : "text-muted hover:text-ink")}
            >
              {t(`requests.show.${s}`)}
            </button>
          ))}
        </div>
        <select
          value={kind}
          onChange={(e) => setKind(e.target.value as Kind)}
          aria-label={t("requests.all")}
          className="h-10 rounded-xl border border-line bg-field px-2 text-sm text-ink focus:border-violet-500 focus:outline-none"
        >
          <option value="">{t("requests.all")}</option>
          <option value="movie">{t("requests.movies")}</option>
          <option value="series">{t("requests.series")}</option>
        </select>
        <label className="relative min-w-48 flex-1">
          <Search size={15} className="pointer-events-none absolute top-1/2 left-3 -translate-y-1/2 text-muted" />
          <input
            value={text}
            onChange={(e) => setText(e.target.value)}
            placeholder={t("requests.search")}
            aria-label={t("requests.search")}
            className="h-10 w-full rounded-xl border border-line bg-field pr-3 pl-9 text-sm text-ink focus:border-violet-500 focus:outline-none"
          />
        </label>
        <label className="flex items-center gap-2 text-[13px] text-muted">
          <input type="checkbox" className="h-4 w-4 accent-violet-600" checked={mineOnly} onChange={(e) => setMineOnly(e.target.checked)} />
          {t("requests.mineOnly")}
        </label>
        <Button variant="ghost" icon={<RefreshCw size={16} />} loading={loading} onClick={load} aria-label={t("requests.refresh")} title={t("requests.refresh")} />
      </div>

      <div className="rounded-2xl border border-line bg-card shadow-card">
        {shown.length === 0 ? (
          <p className="px-4 py-8 text-center text-sm text-muted">{loading ? "…" : t("requests.empty")}</p>
        ) : (
          <ul className="divide-y divide-line">
            {shown.map((r) => {
              const scope = requestScope(r, t);
              const open = r.status !== "done" && r.status !== "rejected";
              const taken = r.status === "in_progress";
              return (
                <li key={r.id} className="flex items-center gap-3 px-4 py-3">
                  {r.poster?.startsWith("https://image.tmdb.org/") ? (
                    <img src={r.poster} alt="" referrerPolicy="no-referrer" loading="lazy" className="h-14 w-10 shrink-0 rounded-md bg-field object-cover" />
                  ) : (
                    <div className="flex h-14 w-10 shrink-0 items-center justify-center rounded-md bg-field text-muted">
                      {r.type === "series" ? <Tv size={16} /> : <Clapperboard size={16} />}
                    </div>
                  )}
                  <div className="min-w-0 flex-1">
                    <div className="flex items-center gap-2">
                      <span className="truncate text-sm font-medium" title={r.title ?? undefined}>
                        {r.title ?? `TMDB ${r.tmdb_id}`}
                        {r.year ? <span className="font-normal text-muted"> ({r.year})</span> : null}
                      </span>
                      <span className={cx("inline-flex shrink-0 items-center rounded-full px-2 py-0.5 text-[11px] font-medium ring-1", statusTone[r.status])}>
                        {t(`requests.status.${r.status}`)}
                      </span>
                    </div>
                    <div className="mt-1 flex flex-wrap gap-x-3 text-[11px] text-muted">
                      {scope && <span className="font-medium text-ink/80">{scope}</span>}
                      <span>{t("requests.votes", { n: r.votes })}</span>
                      {r.handled_by && <span>{r.mine ? t("requests.byYou") : t("requests.by", { who: r.handled_by })}</span>}
                      {r.source && <span>{t("requests.imported", { source: r.source })}</span>}
                      {r.note && <span className="truncate" title={r.note}>{r.note}</span>}
                    </div>
                  </div>
                  {open && !taken && (
                    <Button variant="secondary" className="h-8 px-3 text-xs" icon={<Hand size={14} />} loading={busyId === r.id} disabled={busyId !== null} onClick={() => set(r, "in_progress")}>
                      {t("requests.take")}
                    </Button>
                  )}
                  {taken && r.mine && (
                    <>
                      <Button variant="ghost" className="h-8 px-3 text-xs" icon={<Undo2 size={14} />} disabled={busyId !== null} onClick={() => set(r, "approved")}>
                        {t("requests.release")}
                      </Button>
                      <Button variant="secondary" className="h-8 px-3 text-xs" icon={<ListChecks size={14} />} loading={busyId === r.id} disabled={busyId !== null} onClick={() => set(r, "done")}>
                        {t("requests.markDone")}
                      </Button>
                    </>
                  )}
                </li>
              );
            })}
          </ul>
        )}
        {items.length < total && !mineOnly && (
          <div className="border-t border-line px-4 py-3 text-center">
            <Button variant="ghost" className="h-8 px-3 text-xs" loading={loading} onClick={more}>
              {t("requests.more")} · {t("requests.total", { n: total })}
            </Button>
          </div>
        )}
      </div>
    </div>
  );
}
