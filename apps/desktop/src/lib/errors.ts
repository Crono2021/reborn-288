// Turns backend error text into a short, human message plus where to fix it.
// The original text is kept for a "details" disclosure, never shown first.

export type FixTarget = "alldebrid" | "source" | "destination" | "token" | "checker" | "metadata" | null;
export interface Friendly {
  key: string;
  fix: FixTarget;
}

const has = (m: string, ...needles: (string | RegExp)[]) =>
  needles.some((n) => (typeof n === "string" ? m.toLowerCase().includes(n.toLowerCase()) : n.test(m)));

/** `side`: which account the error came from when the caller knows it. */
export function explain(raw: unknown, side?: "source" | "destination" | "coordinator"): Friendly {
  const m = String((raw as { message?: string })?.message ?? raw ?? "");
  if (m === "no_keyring") return { key: "noKeyring", fix: null };
  if (has(m, "nick required", "nick_required")) return { key: "nickRequired", fix: "token" };
  if (has(m, "AUTH_BAD_APIKEY", "apikey", "api key")) return { key: "alldebridKey", fix: "alldebrid" };
  if (has(m, "premium", "AUTH_USER_BANNED", "MUST_BE_PREMIUM")) return { key: "alldebridPremium", fix: "alldebrid" };
  if (has(m, "too many connections", "connection limit")) return { key: "tooManyConnections", fix: side === "source" ? "source" : "destination" };
  if (has(m, "posting not permitted")) return { key: "cannotPost", fix: "destination" };
  if (has(m, "authentication failed", /\b48[12]\b/)) return { key: "usenetLogin", fix: side === "source" ? "source" : "destination" };
  if (has(m, "unauthorized", "invalid token", "enrollment", /\b40[13]\b/)) return { key: "token", fix: "token" };
  if (has(m, "consent")) return { key: "consent", fix: null };
  if (has(m, "invalid proxy", "proxy url", "proxy port", "proxy scheme", "proxy username", "proxy password")) return { key: "badProxy", fix: null };
  if (has(m, "proxy unreachable", "proxy check failed", "socks")) return { key: "proxyUnreachable", fix: null };
  if (has(m, "invalid host", "dns", "failed to lookup", "nodename")) return { key: "badHost", fix: side === "coordinator" ? "token" : side === "source" ? "source" : "destination" };
  if (has(m, "timed out", "network error", "connection refused", "unreachable", "tls error", "error sending request"))
    return { key: "unreachable", fix: side === "coordinator" ? "token" : side === "source" ? "source" : side === "destination" ? "destination" : null };
  if (has(m, "content no longer available", "article missing", "link unavailable")) return { key: "contentGone", fix: null };
  if (has(m, "connections must be", "share of connections")) return { key: "badConnections", fix: null };
  if (has(m, "newsgroup")) return { key: "badGroup", fix: "destination" };
  return { key: "generic", fix: null };
}

/** Same as `explain` for the worker's last recorded error (it has a kind). */
export function explainStatus(kind: string, message: string): Friendly {
  const side = kind === "source" || kind === "source_changed" ? "source" : kind === "usenet" ? "destination" : kind === "coordinator" ? "coordinator" : undefined;
  const f = explain(message, side);
  if (f.key === "generic" && kind === "source_changed") return { key: "sourceChanged", fix: null };
  return f;
}
