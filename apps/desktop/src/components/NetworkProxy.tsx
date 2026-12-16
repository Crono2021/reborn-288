// Optional per-provider HTTP/SOCKS5 proxy settings (AllDebrid and direct HTTPS
// links). Usenet (NNTP) and the coordinator always connect directly.
import { ShieldCheck, Trash2 } from "lucide-react";
import { useTranslation } from "react-i18next";
import EnvSecretHelp from "./EnvSecretHelp";
import { Button, Field, Input, More, Notice, PasswordInput, Switch } from "./ui";
import type { NetworkSettings, ProviderProxy, ProxyCheck, ProxyProvider } from "../lib/ipc";

export interface ProviderProxyDraft {
  enabled: boolean;
  url: string;
  username: string;
  pass: string;
  clearPass: boolean;
}

export interface NetworkDraft {
  enabled: boolean;
  alldebrid: ProviderProxyDraft;
  direct: ProviderProxyDraft;
}

function providerDraft(p?: ProviderProxy | null): ProviderProxyDraft {
  return {
    enabled: Boolean(p?.enabled),
    url: p?.url ?? "",
    username: p?.username ?? "",
    pass: "",
    clearPass: false,
  };
}

export function networkDraft(net?: NetworkSettings | null): NetworkDraft {
  return {
    enabled: Boolean(net?.enabled),
    alldebrid: providerDraft(net?.alldebrid),
    direct: providerDraft(net?.direct),
  };
}

function providerSettings(d: ProviderProxyDraft): ProviderProxy {
  const url = d.url.trim();
  const username = d.username.trim();
  return {
    enabled: d.enabled,
    url: url || null,
    username: username || null,
  };
}

export function networkSettings(d: NetworkDraft): NetworkSettings {
  return {
    enabled: d.enabled,
    alldebrid: providerSettings(d.alldebrid),
    direct: providerSettings(d.direct),
  };
}

export function networkEditable(d: NetworkDraft) {
  const pick = (p: ProviderProxyDraft) => ({
    enabled: p.enabled,
    url: p.url.trim(),
    username: p.username.trim(),
    pass: p.pass,
    clearPass: p.clearPass,
  });
  return { enabled: d.enabled, alldebrid: pick(d.alldebrid), direct: pick(d.direct) };
}

function isValidProxyUrl(raw: string): boolean {
  if (!raw || /\s/.test(raw)) return false;
  try {
    const u = new URL(raw);
    if (!["socks5h:", "socks5:", "http:", "https:"].includes(u.protocol)) return false;
    if (u.username || u.password) return false;
    if (!u.hostname) return false;
    if (u.port === "0") return false;
    if (u.search || u.hash || (u.pathname && u.pathname !== "/")) return false;
    return true;
  } catch {
    return false;
  }
}

export function networkProblem(d: NetworkDraft): string | null {
  for (const key of ["alldebrid", "direct"] as const) {
    const p = d[key];
    const url = p.url.trim();
    if (url && !isValidProxyUrl(url)) return "network.urlInvalid";
    if (d.enabled && p.enabled && !url) return "network.urlRequired";
    if (p.pass.trim() && !p.username.trim()) return "network.passNeedsUser";
  }
  return null;
}

const PROVIDERS: { key: ProxyProvider; envName: string }[] = [
  { key: "alldebrid", envName: "REBORN_PROXY_ALLDEBRID_PASSWORD_FILE" },
  { key: "direct", envName: "REBORN_PROXY_DIRECT_PASSWORD_FILE" },
];

export function NetworkProxy({
  value,
  onChange,
  onToggleMaster,
  onTest,
  checks,
  savedPasswords,
  testing,
  busy,
  headless,
  onRecheck,
}: {
  value: NetworkDraft;
  onChange: (next: NetworkDraft) => void;
  onToggleMaster: (enabled: boolean) => void;
  onTest: (provider: ProxyProvider) => void;
  checks: Partial<Record<ProxyProvider, ProxyCheck>>;
  savedPasswords: { alldebrid: boolean; direct: boolean };
  testing: ProxyProvider | null;
  busy: boolean;
  headless: boolean;
  onRecheck: () => Promise<unknown>;
}) {
  const { t } = useTranslation();

  function updateProvider(provider: ProxyProvider, patch: Partial<ProviderProxyDraft>) {
    onChange({ ...value, [provider]: { ...value[provider], ...patch } });
  }

  return (
    <div className="space-y-4">
      <Switch
        checked={value.enabled}
        onChange={onToggleMaster}
        disabled={busy}
        label={t("network.enable")}
        hint={t("network.enableHint")}
      />

      {value.enabled && (
        <div className="fade-in space-y-3">
          <Notice tone="info">
            <span className="flex items-start gap-2">
              <ShieldCheck size={15} className="mt-0.5 shrink-0" />
              <span>{t("network.leakHint")}</span>
            </span>
          </Notice>

          {PROVIDERS.map(({ key, envName }) => {
            const p = value[key];
            const check = checks[key];
            const hasSavedPass = savedPasswords[key] && !p.clearPass;
            const loc = check
              ? [check.city, check.country].filter(Boolean).join(", ")
              : "";
            const locSuffix = loc ? ` (${loc})` : "";
            return (
              <div key={key} className="space-y-3 rounded-xl border border-line bg-field/40 p-3.5">
                <div className="flex items-start justify-between gap-2">
                  <div className="min-w-0 flex-1">
                    <Switch
                      checked={p.enabled}
                      onChange={(enabled) => updateProvider(key, { enabled })}
                      disabled={busy}
                      label={t(`network.providers.${key}`)}
                      hint={t(`network.providers.${key}Hint`)}
                    />
                  </div>
                </div>

                {p.enabled && (
                  <div className="space-y-3 pt-1">
                    <Field label={t("network.url")} hint={t("network.urlHint")}>
                      <Input
                        value={p.url}
                        onChange={(e) => updateProvider(key, { url: e.target.value })}
                        placeholder={t("network.urlPh")}
                        spellCheck={false}
                        autoComplete="off"
                        disabled={busy}
                      />
                    </Field>

                    <More label={t("network.auth")} defaultOpen={Boolean(p.username || hasSavedPass)}>
                      <Field label={t("network.user")}>
                        <Input
                          value={p.username}
                          onChange={(e) => updateProvider(key, { username: e.target.value })}
                          autoComplete="off"
                          spellCheck={false}
                          disabled={busy}
                        />
                      </Field>
                      {headless ? (
                        <EnvSecretHelp name={envName} onRecheck={onRecheck} />
                      ) : (
                        <Field label={t("network.pass")}>
                          <div className="flex gap-2">
                            <div className="flex-1">
                              <PasswordInput
                                value={p.pass}
                                onChange={(e) => updateProvider(key, { pass: e.target.value, clearPass: false })}
                                placeholder={hasSavedPass ? t("network.passKept") : ""}
                                disabled={busy}
                              />
                            </div>
                            {hasSavedPass && (
                              <Button
                                type="button"
                                variant="ghost"
                                disabled={busy}
                                aria-label={t("network.clearPass")}
                                title={t("network.clearPass")}
                                onClick={() => updateProvider(key, { pass: "", clearPass: true })}
                                icon={<Trash2 size={16} />}
                              />
                            )}
                          </div>
                        </Field>
                      )}
                    </More>
                  </div>
                )}

                <div className="flex flex-wrap items-center justify-between gap-2 pt-1">
                  <Button
                    type="button"
                    variant="secondary"
                    className="h-8 px-3 text-xs"
                    loading={testing === key}
                    disabled={busy}
                    onClick={() => onTest(key)}
                  >
                    {t("network.test")}
                  </Button>
                  {check && (
                    <span className="text-xs text-emerald-700 dark:text-emerald-400">
                      {t(check.via_proxy ? "network.checkProxyOk" : "network.checkDirectOk", {
                        ip: check.public_ip,
                        loc: locSuffix,
                        ms: check.latency_ms,
                      })}
                      {check.mullvad_exit_ip ? t("network.mullvadYes") : ""}
                    </span>
                  )}
                </div>
              </div>
            );
          })}
        </div>
      )}
    </div>
  );
}
