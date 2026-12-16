// Development-only IPC mock (VITE_MOCK=1) to preview and test the UI in a
// normal browser. Never included in production builds.
//
// URL flags: `?setup` starts in the setup; `?state=paused|problem|waiting|
// resting|stopped|outside|quota|cap` forces a dashboard state; `?fail=destination`
// makes the destination check fail with a login error; `?rank=low` puts you
// below the top 50 of the ranking.
import { mockIPC, mockWindows } from "@tauri-apps/api/mocks";
import { roleDownloads, roleUploads, type DirectDownloadProgress, type WorkerConfig } from "./ipc";

export function installMocks() {
  mockWindows("main");
  const q = new URLSearchParams(location.search);
  const forced = q.get("state");
  let joined = !q.has("setup");
  let coordUrl = "https://coord.example";
  let sourceOk = joined && !q.has("direct");
  let destOk = joined;
  let paused = forced === "paused";
  let running = forced !== "stopped" && forced !== "problem";
  let up = 0;
  const upBy: Record<string, number> = {};
  let down = 0;
  let sinceReset = forced === "cap" ? 500e9 : 120e9;
  const nicks = ["marta_ul", "kiko88", null, "n0va", "lince", "pixel", "otto", null, "rayo", "bea_up"];
  const ranking = Array.from({ length: 50 }, (_, i) => ({
    position: i + 1, nick: i === 1 && q.get("rank") !== "low" ? "zeta" : (nicks[i % nicks.length] && `${nicks[i % nicks.length]}${i >= 10 ? i : ""}`),
    you: i === 1 && q.get("rank") !== "low", bytes_uploaded: Math.round(42e12 / (i + 1)), jobs_completed: Math.max(1, 270 - i * 5),
  }));
  if (q.get("rank") === "low") ranking.push({ position: 63, nick: "zeta", you: true, bytes_uploaded: 0.4e12, jobs_completed: 4 });
  const inHours = (h: number) => new Date(Date.now() + h * 3600e3).toISOString();
  const availability = () =>
    forced === "resting" ? { state: "resting", until: inHours(0.5) }
      : forced === "outside" ? { state: "outside_schedule", next_start: inHours(5) }
      : forced === "quota" ? { state: "quota_reached", resets_at: inHours(7) }
      : forced === "cap" && sinceReset > 0 ? { state: "upload_cap_reached", limit: 500e9 }
      : { state: "available" };
  const cfg: WorkerConfig = {
    version: 1, language: "es",
    usenet_profiles: joined
      ? [{ name: "destino", host: "news.vipernews.com", port: 563, tls: true, username: "demo", max_connections: 40, usage_percent: 75, newsgroups: ["alt.binaries.flowed"], segment_size: 716800, ca_pem: null, role: "upload" },
         { name: "subida2", host: "news.newshosting.com", port: 563, tls: true, username: "demo3", max_connections: 30, usage_percent: 50, newsgroups: ["alt.binaries.flowed"], segment_size: 716800, ca_pem: null, role: "both" },
         { name: "origen", host: "news.usenetexpress.com", port: 563, tls: true, username: "demo4", max_connections: 20, usage_percent: 50, newsgroups: [], segment_size: 716800, ca_pem: null, role: "download" },
         { name: "comprobador", host: "news.eweka.nl", port: 563, tls: true, username: "demo2", max_connections: 20, usage_percent: 50, newsgroups: [], segment_size: 716800, ca_pem: null, role: "checker" }]
      : [],
    active_usenet_profile: joined ? "destino" : null,
    limits: { download: 0, upload: 0, buffer_budget: 67108864, max_concurrent_jobs: 1 },
    schedule: forced === "cap" ? { stop_after_upload: 500e9 } : {}, coordinator: { enabled: joined, url: joined ? "https://coord.example" : null, worker_id: joined ? "w1" : null, consent_at: null },
    output_dir: null, nick: "zeta", source: joined ? "alldebrid" : null, source_usenet_profile: null,
  };
  // «Renombrador multimedia»: a small in-memory session with sample items;
  // the «Subir» tab has its own list (`scope: "upload"`).
  const mr = renamerMock();
  const mrUpload = renamerMock(true);
  const uploadsMock = uploadMock(mrUpload, () => joined, q.get("upload"));
  const t0 = Date.now();
  mockIPC((cmd, args) => {
    if (cmd.startsWith("mr_") || cmd === "plugin:dialog|open") {
      const a = (args ?? {}) as Record<string, unknown>;
      return (a.scope === "upload" ? mrUpload : mr)(cmd, a);
    }
    if (cmd.startsWith("up_")) return uploadsMock(cmd, (args ?? {}) as Record<string, unknown>);
    if (cmd.startsWith("rq_")) return requestsMock(cmd, (args ?? {}) as Record<string, unknown>, () => joined, q.get("requests"));
    const el = (Date.now() - t0) / 1000;
    const now = Math.floor(Date.now() / 1000);
    switch (cmd) {
      case "overview": {
        const { usenet_profiles: profiles, checker } = cfg;
        const enabled = profiles.filter((p) => p.enabled !== false);
        const destination = destOk && enabled.some((p) => roleUploads(p.role) || (!p.role && p.name === cfg.active_usenet_profile));
        const checkerProfile = enabled.find((p) => checker
          ? p.name === checker.profile && (roleDownloads(p.role) || p.role === "checker")
          : p.role === "checker");
        const active = running && destination && !paused && (!forced || (forced === "cap" && sinceReset === 0));
        // per-account split of what is posted (by connections, with drift)
        const posters = enabled.filter((p) => roleUploads(p.role));
        const conns = (p: (typeof profiles)[number]) => Math.max(1, Math.floor((p.max_connections * p.usage_percent) / 100));
        if (active) {
          const step = 38e6 * 2 + Math.sin(el) * 3e6;
          const weights = posters.map((p, i) => conns(p) * (1 + 0.25 * Math.sin(el / 3 + i * 2)));
          const sum = weights.reduce((a, b) => a + b, 0) || 1;
          posters.forEach((p, i) => { upBy[p.name] = (upBy[p.name] ?? 0) + (step * weights[i]) / sum; });
          up += step;
          down += 40e6 * 2;
        }
        const total = 4.7e9;
        return {
          alldebrid_configured: sourceOk, proxy_passwords_configured: { alldebrid: false, direct: false }, source: cfg.source, source_configured: sourceOk, destination_configured: destination, coordinator_joined: joined,
          upload_from_link: sourceOk, upload_from_nzb: destination,
          keyring_available: true, coordinator_url: joined ? coordUrl : null, default_coordinator_url: "https://coord.example",
          worker_running: running && destination, worker_error: forced === "problem" ? "worker: usenet: authentication failed (481): Authentication failed" : null,
          worker_job: active ? { total_bytes: total, total_segments: 6556, bytes_downloaded: 0, bytes_uploaded: 0, bytes_confirmed: Math.min(total, 1.9e9 + el * 76e6), segments_confirmed: 0, segments_skipped: 0, post_retries: 0, connections_open: 30 } : null,
          current_file: active ? "Sintel.2010.2160p.mkv" : null,
          availability: availability(),
          usage: { downloaded_today: 31.2e9, uploaded_today: 32.9e9 + up, active_secs_today: 3600, break_until: null, manual_pause: paused, uploaded_since_reset: sinceReset + up },
          language: cfg.language, setup_complete: joined && sourceOk && destination,
          bytes_down_total: down, bytes_up_total: up,
          connections_open: active ? 30 : 0, connections_max: 30,
          app_version: "0.1.34", update_available: null, update_required_version: null,
          checker_profile: checkerProfile?.name ?? null,
          usenet_accounts: profiles.map((p) => ({
            name: p.name, host: p.host, role: p.role ?? null, enabled: p.enabled !== false, connections: conns(p), ready: true,
            bytes_up_total: Math.round(upBy[p.name] ?? 0),
          })),
          status: {
            last_error: null, coordinator_last_contact: now - 20, coordinator_unreachable_since: null, lease_expires_at: now + 240,
            network: null, network_at: null, premium: true, premium_until: now + 40 * 86400, premium_checked_at: now,
          },
        };
      }
      case "network_community":
        return joined
          ? {
              enabled: true, generated_at: now, upload_bytes_per_sec: 155e6 + Math.round(Math.sin(el / 5) * 4e6),
              total_bytes_uploaded: 151.5e12, total_jobs_completed: 1284, catalog: { done: 1284, active: 10, pending: 402 }, online_count: 6, online: [],
              ranking,
              recent: [],
            }
          : null;
      case "get_config": return structuredClone(cfg);
      case "save_config": Object.assign(cfg, (args as { config: object }).config); return null;
      case "set_secret": return null;
      case "check_network_proxy": {
        const provider = ((args as { provider?: string })?.provider ?? "alldebrid") as "alldebrid" | "direct";
        const net = cfg.network;
        const p = provider === "direct" ? net?.direct : net?.alldebrid;
        const via = Boolean(net?.enabled && p?.enabled && p?.url);
        return via
          ? { provider, via_proxy: true, proxy_url: p?.url ?? null, public_ip: "185.213.154.68", mullvad_exit_ip: true, country: "Spain", city: "Madrid", latency_ms: 38 }
          : { provider, via_proxy: false, proxy_url: null, public_ip: "203.0.113.42", mullvad_exit_ip: false, country: "Spain", city: "Madrid", latency_ms: 19 };
      }
      case "check_alldebrid": sourceOk = true; return { username: "demo", premium: true, premium_until: now + 86400 * 40 };
      case "check_usenet": {
        const role = (args as { role?: string }).role;
        if (role === "destination" && q.get("fail") === "destination") throw "usenet: authentication failed (481): Authentication failed";
        if (role === "source") sourceOk = true;
        else destOk = true;
        return { connected: true, authenticated: true, posting_allowed: true };
      }
      case "set_manual_pause": paused = (args as { paused: boolean }).paused; return null;
      case "reset_upload_cap": sinceReset = 0; up = 0; return null;
      case "coordinator_join": joined = true; running = true; return "w1";
      case "coordinator_set_url": {
        const url = (args as { url: string }).url;
        if (url.includes("otro")) throw "coordinator: unauthorized (401)";
        coordUrl = url;
        return null;
      }
      case "coordinator_leave": joined = false; running = false; return null;
      case "worker_start": running = true; return null;
      case "worker_stop": running = false; return null;
      default: return null;
    }
  });
}

function renamerMock(upload = false) {
  type Item = Record<string, unknown> & { id: number; status: string; proposed: string | null; original: string };
  const det = (v: string, a: string) => ({ source: "native", video_format: v, resolution: v === "2160p" ? "3840x2160" : "1920x1080", video_codec: "h265", hdr: v === "2160p" ? "HDR10" : "", audio: [{ codec: a, channels: "6ch", language: "spa" }], size: 4.2e9 });
  const cand = (id: string, title: string, year: number, score: number, kind = "movie") => ({ provider: kind === "tv" ? "tvdb" : "tmdb", kind, id, title, original_title: title, year, overview: "", has_poster: true, score, tmdb_id: kind === "tv" ? "" : id, tvdb_id: kind === "tv" ? id : "", release_date: `${year}-01-01` });
  const sample = (): Item[] => [
    { id: 1, kind: "movie", folder: "/Users/demo/Descargas", original: "Dune.Part.Two.2024.2160p.UHD.mkv", proposed: "Dune Parte dos (2024)/Dune Parte dos (2024) 2160p HDR10 EAC3.mkv", moves: [{ from: "/a/1", to: "/b/1", from_name: "Dune.Part.Two.2024.2160p.UHD.mkv", to_name: "Dune Parte dos (2024)/Dune Parte dos (2024) 2160p HDR10 EAC3.mkv" }], title: "Dune Part Two", year: 2024, season: -1, episodes: [], details: det("2160p", "EAC3"), candidates: [cand("693134", "Dune: Parte dos", 2024, 1)], chosen: cand("693134", "Dune: Parte dos", 2024, 1), auto_chosen: true, status: "ready", problem: null },
    { id: 2, kind: "movie", folder: "/Users/demo/Descargas", original: "Alien.mkv", proposed: null, moves: [], title: "Alien", year: 0, season: -1, episodes: [], details: det("1080p", "DTS"), candidates: [cand("348", "Alien, el octavo pasajero", 1979, 0.89), cand("8077", "Alien³", 1992, 0.85)], chosen: null, auto_chosen: false, status: "needs_choice", problem: null },
    { id: 3, kind: "tv", folder: "/Users/demo/Series/The Bear", original: "The.Bear.S02E03.1080p.mkv", proposed: "The Bear - S02E03 - Sundae.mkv", moves: [{ from: "/a/3", to: "/b/3", from_name: "The.Bear.S02E03.1080p.mkv", to_name: "The Bear - S02E03 - Sundae.mkv" }], title: "The Bear", year: 0, season: 2, episodes: [3], details: det("1080p", "EAC3"), candidates: [cand("412", "The Bear", 2022, 1, "tv")], chosen: cand("412", "The Bear", 2022, 1, "tv"), auto_chosen: true, status: "ready", problem: null },
    { id: 4, kind: "movie", folder: "/Users/demo/Descargas", original: "Alien.1979.mkv", proposed: "Alien, el octavo pasajero (1979)/Alien, el octavo pasajero (1979) 1080p DTS.mkv", moves: [], title: "Alien", year: 1979, season: -1, episodes: [], details: det("1080p", "DTS"), candidates: [], chosen: cand("348", "Alien, el octavo pasajero", 1979, 1), auto_chosen: true, status: "conflict", problem: "exists" },
  ];
  let items: Item[] = [];
  const options = { tv_organize: false, tv_root: null as string | null };
  const keys = { tmdb: true, tvdb: false, tvdb_pin: false };
  let undo: Item[] = [];
  const history: Record<string, unknown>[] = [
    {
      timestamp: Math.floor(Date.now() / 1000) - 3600,
      action: "rename",
      kind: "movie",
      from: "/Users/demo/Descargas/Interstellar.2014.2160p.mkv",
      to: "/Users/demo/Descargas/Interstellar (2014) 2160p HDR10 DTS.mkv",
      tmdb_id: "157336",
      tvdb_id: null,
      match_source: "filename",
      warnings: [],
    },
  ];
  const state = () => structuredClone({ items, options, can_undo: undo.length > 0, keys, mediainfo_library: null, mediainfo_version: null });
  return (cmd: string, a: Record<string, unknown>) => {
    switch (cmd) {
      // `localStorage["mock.dialog"]` (a JSON list) picks other paths
      case "plugin:dialog|open": return JSON.parse(localStorage.getItem("mock.dialog") ?? '["/Users/demo/Descargas"]');
      case "mr_scan":
        if (!items.length) {
          items = sample();
          // «Subir»: a file whose audio language is unknown must be typed in
          if (upload)
            items.push({ id: 5, kind: "movie", folder: "/Users/demo/Descargas", original: "Colision.2026.2160p.mkv", proposed: "Colisión (2026) [tmdbid=1571955] 4k HDR10 [Atmos] [6ch] (h265).mkv", moves: [], title: "Colisión", year: 2026, season: -1, episodes: [], details: { ...det("2160p", "EAC3"), audio: [{ codec: "EAC3", channels: "6ch", language: "" }] }, candidates: [], chosen: cand("1571955", "Colisión", 2026, 1), auto_chosen: true, status: "error", problem: "no_language" });
        }
        return state();
      case "mr_clear": items = []; undo = []; return state();
      case "mr_remove": items = items.filter((i) => !(a.ids as number[]).includes(i.id)); return state();
      case "mr_choose": {
        const c = a.candidate as Record<string, unknown>;
        for (const i of items) if ((a.ids as number[]).includes(i.id)) Object.assign(i, { chosen: c, auto_chosen: false, status: "ready", proposed: `${c.title} (${c.year})/${c.title} (${c.year}) 1080p DTS.mkv` });
        return state();
      }
      case "mr_set_languages": {
        const langs = a.languages as string[];
        const i = items.find((x) => x.id === a.id);
        if (i && langs.length) Object.assign(i, { status: "ready", problem: null, details: { ...(i.details as object), audio: langs.map((l) => ({ codec: "", channels: "", language: l })) } });
        return state();
      }
      case "mr_set_kind": { const i = items.find((x) => x.id === a.id); if (i) Object.assign(i, { kind: a.kind, chosen: null, status: "unidentified", proposed: null }); return state(); }
      case "mr_set_options": Object.assign(options, a.options); return state();
      case "mr_set_key": (keys as Record<string, boolean>)[a.kind as string] = !!(a.value as string).trim(); return state();
      case "mr_rename": {
        const ids = a.ids as number[];
        const now = Math.floor(Date.now() / 1000);
        undo = structuredClone(items.filter((i) => ids.includes(i.id) && i.status === "ready"));
        for (const i of items) {
          if (ids.includes(i.id) && i.status === "ready") {
            const toName = (i.proposed ?? "").split("/").pop() ?? i.original;
            history.unshift({
              timestamp: now,
              action: "rename",
              kind: i.kind,
              from: `${i.folder}/${i.original}`,
              to: `${i.folder}/${toName}`,
              tmdb_id: (i.chosen as { tmdb_id?: string } | null)?.tmdb_id || null,
              tvdb_id: (i.chosen as { tvdb_id?: string } | null)?.tvdb_id || null,
              match_source: "filename",
              warnings: [],
            });
            Object.assign(i, { status: "renamed", original: toName });
          }
        }
        return { report: { renamed: undo.length, skipped: 0, failed: [] }, state: state() };
      }
      case "mr_undo": {
        const n = undo.length;
        const now = Math.floor(Date.now() / 1000);
        for (const u of undo) {
          const cur = items.find((i) => i.id === u.id);
          if (cur) {
            history.unshift({
              timestamp: now,
              action: "undo",
              kind: u.kind,
              from: `${u.folder}/${cur.original}`,
              to: `${u.folder}/${u.original}`,
              tmdb_id: (u.chosen as { tmdb_id?: string } | null)?.tmdb_id || null,
              tvdb_id: (u.chosen as { tvdb_id?: string } | null)?.tvdb_id || null,
              match_source: null,
              warnings: [],
            });
          }
        }
        items = items.map((i) => undo.find((u) => i.id === u.id) ?? i);
        undo = [];
        return { report: { renamed: n, skipped: 0, failed: [] }, state: state() };
      }
      case "mr_history": return structuredClone(history.slice(0, Number(a?.limit ?? 100)));
      // «Subir» from an AllDebrid link or an NZB (mock only: see uploadMock)
      case "mock_add_remote": {
        const origin = a.origin as "alldebrid" | "nzb" | "disk";
        const id = Math.max(0, ...items.map((i) => i.id)) + 1;
        const archive = (a.archive as "rar" | "split" | undefined) ?? undefined;
        const added: Item[] = origin === "disk"
          ? [{ id, kind: "movie", origin, archive, folder: "Dune.Part.Two.2024.1080p", original: "Dune.Part.Two.2024.1080p.mkv", proposed: "Dune Parte dos (2024) 1080p EAC3.mkv", moves: [{ from: "Dune.Part.Two.2024.1080p/Dune.Part.Two.2024.1080p.mkv", to: "/b/d", from_name: "Dune.Part.Two.2024.1080p.mkv", to_name: "Dune Parte dos (2024) 1080p EAC3.mkv" }], title: "Dune: Parte dos", year: 2024, season: -1, episodes: [], details: { ...det("1080p", "EAC3"), size: 14.2e9 }, candidates: [cand("693134", "Dune: Parte dos", 2024, 1)], chosen: cand("693134", "Dune: Parte dos", 2024, 1), auto_chosen: true, status: "ready", problem: null }]
          : origin === "alldebrid"
          ? [{ id, kind: "movie", origin, folder: "Oppenheimer.2023.2160p.UHD.BluRay", original: "Oppenheimer.2023.2160p.UHD.BluRay.mkv", proposed: "Oppenheimer (2023) 2160p HDR10 DTS-HD MA.mkv", moves: [{ from: "Oppenheimer.2023.2160p.UHD.BluRay/Oppenheimer.2023.2160p.UHD.BluRay.mkv", to: "/b/o", from_name: "Oppenheimer.2023.2160p.UHD.BluRay.mkv", to_name: "Oppenheimer (2023) 2160p HDR10 DTS-HD MA.mkv" }], title: "Oppenheimer", year: 2023, season: -1, episodes: [], details: { ...det("2160p", "DTS-HD MA"), size: 61.3e9 }, candidates: [cand("872585", "Oppenheimer", 2023, 1)], chosen: cand("872585", "Oppenheimer", 2023, 1), auto_chosen: true, status: "ready", problem: null }]
          : [{ id, kind: "movie", origin, folder: "", original: "a8f3k2j1h9q7.mkv", proposed: "Perfect Days (2023) 1080p EAC3.mkv", moves: [{ from: "a8f3k2j1h9q7.mkv", to: "/b/p", from_name: "a8f3k2j1h9q7.mkv", to_name: "Perfect Days (2023) 1080p EAC3.mkv" }], title: "Perfect Days", year: 2023, season: -1, episodes: [], details: { ...det("1080p", "EAC3"), size: 7.9e9, container_title: "Perfect Days (2023)" }, match_source: "container_title", candidates: [cand("976893", "Perfect Days", 2023, 1)], chosen: cand("976893", "Perfect Days", 2023, 1), auto_chosen: true, status: "ready", problem: null }];
        const archives = a.archives as number;
        if (archive) for (const it of added) it.archive = archive;
        if (a.needsLanguage) for (const it of added) Object.assign(it, { status: "error", problem: "no_language" });
        if (!a.none) items.push(...added);
        const added_ids = a.none ? [] : added.map((item) => item.id);
        return { added: added_ids.length, added_ids, archives, locked: (a.locked as number) ?? 0, state: state() };
      }
      default: return state();
    }
  };
}

/** «Subir»: uploads advance at ~400 MB/s after a short wait in the queue. */
function uploadMock(mr: (cmd: string, a: Record<string, unknown>) => unknown, joined: () => boolean, scenario: string | null) {
  type Up = { id: string; title: string; account: string | null; files: { name: string; folder: string[]; size: number }[]; total_bytes: number; started: number; cancelled: boolean; created_at: number; duplicate: boolean; pausedAt?: number; origin?: string | null };
  let list: Up[] = [];
  let n = 0;
  const downloads = new Map<string, () => void>();
  const view = (u: Up) => {
    const el = ((u.pausedAt ?? Date.now()) - u.started) / 1000;
    const sent = u.duplicate ? 0 : Math.max(0, Math.min(u.total_bytes, (el - 2) * 400e6));
    const state = u.duplicate ? "duplicate" : u.cancelled ? "cancelled" : el < 2 ? "queued" : sent >= u.total_bytes ? "done" : "running";
    const coordinator = state === "done" && joined() ? scenario === "fallback" ? "unsupported" : scenario === "send-failed" ? "failed" : "submitted" : null;
    return {
      id: u.id, title: u.title, account: u.account, files: u.files, total_bytes: u.total_bytes, state, origin: u.origin ?? null,
      progress: { total_bytes: u.total_bytes, total_segments: 0, bytes_downloaded: sent, bytes_uploaded: sent, bytes_confirmed: sent, segments_confirmed: 0, segments_skipped: 0, post_retries: 0, connections_open: state === "running" ? 30 : 0 },
      nzb_available: state === "done" && coordinator !== "submitted",
      manifest_path: state === "done" ? `/Users/demo/Library/Application Support/reborn/nzb/${u.title}.manifest.json` : null,
      paused: u.pausedAt != null && (state === "queued" || state === "running"),
      coordinator, error: null, warnings: state === "done" && scenario === "fallback" ? ["duplicate_check_unsupported"] : state === "done" && scenario === "check-failed" ? ["duplicate_check_failed"] : [], created_at: u.created_at, finished_at: state === "done" || state === "duplicate" ? u.created_at : null,
    };
  };
  return (cmd: string, a: Record<string, unknown>) => {
    switch (cmd) {
      case "up_cancel_direct_download": {
        const cancel = downloads.get(String(a.downloadId));
        cancel?.();
        return !!cancel;
      }
      case "up_start": {
        const st = mr("mr_state", {}) as { items: { id: number; kind: string; status: string; proposed: string | null; title: string; chosen: { title: string; year: number } | null; details: { size: number }; origin?: string }[] };
        const started: number[] = [];
        const failed: [number, string][] = [];
        for (const id of a.ids as number[]) {
          const it = st.items.find((i) => i.id === id);
          if (!it || it.status !== "ready" || !it.proposed) { failed.push([id, "not_ready"]); continue; }
          const name = it.proposed.split("/").pop()!;
          const stem = name.replace(/\.[^.]+$/, "");
          const show = it.chosen ? `${it.chosen.title} (${it.chosen.year}) [tvdbid=412]` : it.title;
          const folder = it.kind === "tv" ? [show, "Temporada 2 1080p"] : [];
          list.push({ id: `u${++n}`, title: it.kind === "tv" ? `${show} - ${stem}` : stem, account: typeof a.account === "string" ? a.account : null, files: [{ name, folder, size: it.details.size }], total_bytes: it.details.size, started: scenario === "duplicate" ? Date.now() - 10_000 : Date.now(), cancelled: false, created_at: Math.floor(Date.now() / 1000), duplicate: scenario === "duplicate", origin: it.origin ?? null });
          started.push(id);
        }
        return { started, failed, state: mr("mr_remove", { ids: started }) };
      }
      case "up_list": return list.map(view).reverse();
      case "up_nzb": return list.some((u) => u.id === a.id) ? "<?xml version=\"1.0\"?><nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\"></nzb>" : null;
      case "up_pause": {
        const u = list.find((x) => x.id === a.id);
        if (!u || !["queued", "running"].includes(view(u).state)) return false;
        if (a.paused && u.pausedAt == null) u.pausedAt = Date.now();
        if (!a.paused && u.pausedAt != null) { u.started += Date.now() - u.pausedAt; u.pausedAt = undefined; }
        return true;
      }
      case "up_cancel": { const u = list.find((x) => x.id === a.id); if (u) u.cancelled = true; return !!u; }
      case "up_fresh": {
        const u = list.find((x) => x.id === a.id);
        if (!u || ["queued", "running"].includes(view(u).state)) throw "already_uploading";
        list.push({ ...u, id: `u${++n}`, started: Date.now(), cancelled: false, created_at: Math.floor(Date.now() / 1000), duplicate: false, pausedAt: undefined });
        return list[list.length - 1].id;
      }
      case "up_dismiss": { const before = list.length; list = list.filter((x) => x.id !== a.id || ["queued", "running"].includes(view(x).state)); return list.length !== before; }
      // a link with "rar" holds a .rar set; "lock" an encrypted one (password
      // "pw"); "7z" only an archive that cannot be read; "bad" is not supported
      case "up_add_link": {
        const link = String(a.link);
        const origin = a.direct ? "direct" : "alldebrid";
        if (a.direct) {
          if (/direct-invalid/i.test(link)) throw "direct_link_invalid";
          if (/direct-page/i.test(link)) throw "direct_link_not_file";
          if (/direct-size/i.test(link)) throw "direct_size_unknown";
          if (/direct-missing/i.test(link)) throw "direct_link_missing";
          if (/direct-ranges/i.test(link)) {
            if (!a.allowDownload) throw "direct_ranges_required";
            const download = a.download as { id: string; progress: { onmessage: (value: DirectDownloadProgress) => void } } | undefined;
            return new Promise((resolve, reject) => {
              const total_bytes = 66_000_000_000;
              let downloaded_bytes = 0;
              const tick = setInterval(() => {
                downloaded_bytes = Math.min(downloaded_bytes + 4_000_000_000, total_bytes);
                download?.progress.onmessage({ downloaded_bytes, total_bytes, bytes_per_second: 10_000_000_000 });
                if (downloaded_bytes < total_bytes) return;
                clearInterval(tick);
                if (download) downloads.delete(download.id);
                const locked = link.includes("direct-ranges-lock") && a.password !== "pw";
                const streamed = link.split(/\s+/).some((url) => /\.mkv$/i.test(url))
                  ? mr("mock_add_remote", { origin: "direct", archives: 0 }) as { added: number; added_ids: number[] }
                  : { added: 0, added_ids: [] };
                const saved = mr("mock_add_remote", {
                  origin: "disk", archive: link.includes("direct-ranges.zip") ? "zip" : "rar", archives: 0,
                  locked: locked ? 1 : 0, none: locked, needsLanguage: link.includes("direct-ranges-review"),
                }) as { added: number; added_ids: number[]; state: unknown };
                resolve({
                  ...saved,
                  added: streamed.added + saved.added,
                  added_ids: [...streamed.added_ids, ...saved.added_ids],
                  downloaded_ids: saved.added_ids,
                  downloaded_path: locked ? "/mock/downloads/direct-ranges-lock/" : "/mock/downloads/direct-ranges/",
                });
              }, 400);
              if (download) downloads.set(download.id, () => {
                clearInterval(tick);
                downloads.delete(download.id);
                reject("download_cancelled");
              });
            });
          }
        }
        if (link.includes("bad")) throw a.direct ? "direct_link_invalid" : "unsupported_link";
        // Scenario for the manual-upload UI: first link alone reports a
        // missing RAR volume; adding both fictional links completes the set.
        if (link.includes("mock-incomplete-part1")) {
          const complete = link.includes("mock-incomplete-part2");
          const result = mr("mock_add_remote", { origin, archive: "rar", archives: 0, none: !complete }) as { state: unknown; added: number; archives: number; locked?: number };
          return new Promise((ok) => setTimeout(() => ok(complete ? result : { ...result, incomplete: ["Viaje por el Caribe.part1.rar"] }), 900));
        }
        const lockedOut = link.includes("lock") && a.password !== "pw";
        const archive = a.direct && link.includes(".001") ? "split" : /zip/i.test(link) ? "zip" : /rar|lock/i.test(link) ? "rar" : undefined;
        const none = lockedOut || link.includes("7z");
        return new Promise((ok) => setTimeout(() => ok(mr("mock_add_remote", { origin, archive, archives: link.includes("7z") ? 1 : 0, locked: lockedOut ? 1 : 0, none })), 900));
      }
      // like the real NZBs with a password: RAR volumes opened with it
      // one named "COMPLETE" is a full disc: only an .iso inside
      case "up_add_nzb": {
        const disc = (a.paths as string[]).some((p) => p.includes("COMPLETE"));
        if (disc) return new Promise((ok) => setTimeout(() => ok({ ...(mr("mock_add_remote", { origin: "nzb", archives: 0, none: true }) as object), skipped: ["Movie.2026.COMPLETE.UHD.BLURAY.iso"] }), 900));
        return new Promise((ok) => setTimeout(() => ok(mr("mock_add_remote", { origin: "nzb", archive: "rar", archives: 0 })), 900));
      }
      // archives under the dropped paths: a path with "rar" or "001" holds a
      // set; one with "lock" is encrypted (password "pw")
      case "up_add_archives": {
        const paths = (a.paths as string[]).join(" ");
        if (!/rar|001|lock/.test(paths)) return mr("mock_add_remote", { origin: "disk", archives: 0, none: true });
        const lockedOut = paths.includes("lock") && a.password !== "pw";
        return new Promise((ok) => setTimeout(() => ok(mr("mock_add_remote", { origin: "disk", archive: paths.includes("001") ? "split" : "rar", archives: 0, locked: lockedOut ? 1 : 0, none: lockedOut })), 600));
      }
      default: return null;
    }
  };
}

/** «Peticiones»: a few requests; `?requests=unauthorized` acts as an unknown worker. */
function requestsMock(cmd: string, a: Record<string, unknown>, joined: () => boolean, scenario: string | null) {
  const st = requestsState;
  if (!joined()) throw "requests_not_joined";
  if (scenario === "unauthorized") throw "requests_unauthorized";
  switch (cmd) {
    case "rq_me": return { label: "zeta", uploader: true };
    case "rq_list": {
      const q = a.query as { status?: string; kind?: string; q?: string; tmdb?: number[]; offset?: number };
      const statuses = q.status === "done" ? ["done"] : q.status === "in_progress" ? ["in_progress"] : ["pending", "approved", "in_progress"];
      const items = st.items
        .filter((r) => statuses.includes(r.status))
        .filter((r) => !q.kind || r.type === q.kind)
        .filter((r) => !q.q || (r.title ?? "").toLowerCase().includes(q.q.toLowerCase()))
        .filter((r) => !q.tmdb?.length || q.tmdb.includes(r.tmdb_id))
        .sort((x, y) => y.votes - x.votes);
      return structuredClone({ total: items.length, items: items.slice(q.offset ?? 0, (q.offset ?? 0) + 200) });
    }
    case "rq_set_status": {
      const r = st.items.find((x) => x.id === a.id);
      if (!r) throw "requests_not_found";
      if (r.status === "in_progress" && !r.mine) throw "requests_taken";
      r.status = a.status as typeof r.status;
      r.mine = a.status === "in_progress";
      r.handled_by = a.status === "approved" ? null : "zeta";
      return null;
    }
    default: return null;
  }
}

const requestsState = (() => {
  const now = Math.floor(Date.now() / 1000);
  type R = { id: number; type: "movie" | "series"; tmdb_id: number; season: number | null; episode: number | null; status: "pending" | "approved" | "in_progress" | "done"; votes: number; title: string; year: number; poster: string | null; note: string | null; handled_by: string | null; source: string | null; mine: boolean; created_at: number; updated_at: number };
  const r = (id: number, type: R["type"], tmdb_id: number, title: string, year: number, votes: number, extra: Partial<R> = {}): R => ({
    id, type, tmdb_id, season: null, episode: null, status: "pending", votes, title, year, poster: null, note: null, handled_by: null, source: null, mine: false, created_at: now - id * 3600, updated_at: now - id * 600, ...extra,
  });
  return {
    items: [
      r(1, "movie", 693134, "Dune: Parte dos", 2024, 14, { status: "approved" }),
      r(2, "series", 136315, "The Bear", 2022, 9, { season: 3 }),
      r(3, "movie", 348, "Alien, el octavo pasajero", 1979, 6, { status: "in_progress", handled_by: "kiko88" }),
      r(4, "series", 1399, "Juego de tronos", 2011, 4, { season: 2, episode: 5, status: "in_progress", handled_by: "zeta", mine: true }),
      r(5, "movie", 603, "Matrix", 1999, 0, { source: "Moria", note: "Enlaces caídos" }),
      r(6, "movie", 27205, "Origen", 2010, 3, { status: "done", handled_by: "n0va" }),
    ],
  };
})();
