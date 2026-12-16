// Global settings (top bar, every tab): Usenet and AllDebrid accounts, coordinator,
// metadata keys, transfers and replica checks.
import { CalendarClock, CloudDownload, Globe, Server, ShieldCheck, SlidersHorizontal, Users } from "lucide-react";
import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { CoordinatorJoin } from "../components/CoordinatorJoin";
import EnvSecretHelp from "../components/EnvSecretHelp";
import { MetadataKeys } from "../components/MetadataKeys";
import { NetworkProxy, networkDraft, networkEditable, networkProblem, networkSettings, type NetworkDraft } from "../components/NetworkProxy";
import { ScheduleForm, browserZone, scheduleDraft, schedulePolicy, type ScheduleDraft } from "../components/ScheduleForm";
import { accountsFrom, accountsProblem, profilesFrom, UsenetAccounts, type AccountDraft } from "../components/UsenetAccounts";
import { draftFrom } from "../components/UsenetForm";
import { Button, Field, Input, More, Notice, PasswordInput, Section, Sheet } from "../components/ui";
import { explain, type FixTarget } from "../lib/errors";
import { ipc, isWeb, normalizeNick, roleDownloads, roleUploads, type Overview, type ProxyCheck, type ProxyProvider, type WorkerConfig } from "../lib/ipc";

function readableAccounts(config: WorkerConfig) {
  return accountsFrom(config).filter((a) => a.enabled && (roleDownloads(a.role) || a.role === "checker"));
}

function uploadLimitMBs(config: WorkerConfig) {
  return Math.round((config.limits.upload / 1e6) * 10) / 10;
}

function accountEdits(accounts: AccountDraft[]) {
  return accounts.map(({ name, role, draft }) => ({ name, role, draft }));
}

export default function SettingsSheet({ ov, open, focus, onClose, onRecheck }: { ov: Overview; open: boolean; focus: FixTarget; onClose: () => void; onRecheck: () => Promise<unknown> }) {
  const { t, i18n } = useTranslation();
  const [cfg, setCfg] = useState<WorkerConfig | null>(null);
  const [apiKey, setApiKey] = useState("");
  const [accounts, setAccounts] = useState<AccountDraft[]>([]);
  const [nick, setNick] = useState("");
  const [upMBs, setUpMBs] = useState(0);
  const [schedule, setSchedule] = useState<ScheduleDraft>(scheduleDraft(null));
  const [network, setNetwork] = useState<NetworkDraft>(networkDraft(null));
  const [proxyChecks, setProxyChecks] = useState<Partial<Record<ProxyProvider, ProxyCheck>>>({});
  const [testingProxy, setTestingProxy] = useState<ProxyProvider | null>(null);
  const [savedProxyPass, setSavedProxyPass] = useState<{ alldebrid: boolean; direct: boolean }>({ alldebrid: false, direct: false });
  const [sinceReset, setSinceReset] = useState(0);
  const [language, setLanguage] = useState("es");
  const [busy, setBusy] = useState(false);
  const [msg, setMsg] = useState<{ tone: "good" | "bad" | "warn"; text: string } | null>(null);
  const [confirmLeave, setConfirmLeave] = useState(false);
  const [newUrl, setNewUrl] = useState<string | null>(null);
  const [confirmClose, setConfirmClose] = useState(false);
  const headless = isWeb() && !ov.keyring_available;
  const usenetRef = useRef<HTMLDivElement>(null);
  const networkRef = useRef<HTMLDivElement>(null);
  const refs = { alldebrid: useRef<HTMLDivElement>(null), source: usenetRef, destination: usenetRef, token: useRef<HTMLDivElement>(null), metadata: useRef<HTMLDivElement>(null), checker: useRef<HTMLDivElement>(null) };

  useEffect(() => {
    if (!open) {
      setCfg(null);
      return;
    }
    setMsg(null);
    setApiKey("");
    setProxyChecks({});
    setSavedProxyPass(ov.proxy_passwords_configured ?? { alldebrid: false, direct: false });
    setConfirmLeave(false);
    setConfirmClose(false);
    let active = true;
    ipc.getConfig().then((c) => {
      if (!active) return;
      setCfg(c);
      setAccounts(accountsFrom(c));
      setNick(c.nick ?? "");
      setUpMBs(uploadLimitMBs(c));
      setSchedule(scheduleDraft(c.schedule));
      setNetwork(networkDraft(c.network));
      setLanguage(c.language);
    });
    return () => { active = false; };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);

  useEffect(() => {
    if (open && ov.proxy_passwords_configured) setSavedProxyPass(ov.proxy_passwords_configured);
  }, [open, ov.proxy_passwords_configured]);

  useEffect(() => {
    if (open) setSinceReset(ov.usage.uploaded_since_reset ?? 0);
  }, [open, ov.usage.uploaded_since_reset]);

  useEffect(() => {
    if (open && focus && cfg) refs[focus].current?.scrollIntoView({ behavior: "smooth", block: "start" });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, focus, cfg]);

  if (!cfg) return null;
  const checkerAccounts = readableAccounts(cfg);
  const checkerProfile = cfg.checker ? cfg.checker.profile : cfg.usenet_profiles.find((p) => p.role === "checker")?.name ?? null;
  const checkerUnavailable = checkerProfile !== null && !checkerAccounts.some((a) => a.name === checkerProfile);
  const savedAccountNames = new Set(cfg.usenet_profiles.map((p) => p.name));
  // Compare the editable form after applying its display defaults. The backend
  // config also contains legacy fields and values the form rounds for display.
  const nonNetworkChanges = (!headless && apiKey.trim() !== "")
    || nick !== (cfg.nick ?? "")
    || language !== cfg.language
    || upMBs !== uploadLimitMBs(cfg)
    || JSON.stringify(schedule) !== JSON.stringify(scheduleDraft(cfg.schedule))
    || JSON.stringify(accountEdits(accounts)) !== JSON.stringify(accountEdits(accountsFrom(cfg)));
  const networkChanged = JSON.stringify(networkEditable(network)) !== JSON.stringify(networkEditable(networkDraft(cfg.network)));
  const hasChanges = nonNetworkChanges || networkChanged;
  const askingToClose = confirmClose && hasChanges;

  function requestClose() {
    if (busy) return;
    if (hasChanges) setConfirmClose(!askingToClose);
    else onClose();
  }

  function build(): WorkerConfig {
    const { profiles, active, source: src } = profilesFrom(accounts, cfg!);
    const checker = cfg!.checker;
    const checkerRemoved = checker?.profile && !profiles.some(
      (p) => p.name === checker.profile && (roleDownloads(p.role) || p.role === "checker"),
    );
    return {
      ...cfg!,
      language,
      nick: normalizeNick(nick) ?? null,
      usenet_profiles: profiles,
      active_usenet_profile: active,
      source_usenet_profile: src,
      checker: checkerRemoved ? { profile: null } : checker,
      limits: { ...cfg!.limits, upload: Math.max(0, Math.round(upMBs * 1e6)) },
      schedule: schedulePolicy(cfg!.schedule, schedule),
      network: networkSettings(network),
    };
  }

  async function storeProxySecrets() {
    if (headless) return;
    const nextSaved = { ...savedProxyPass };
    for (const provider of ["alldebrid", "direct"] as const) {
      const p = network[provider];
      try {
        if (p.clearPass) {
          await ipc.setSecret("proxy", "", provider);
          nextSaved[provider] = false;
        } else if (p.pass.trim()) {
          await ipc.setSecret("proxy", p.pass, provider);
          nextSaved[provider] = true;
        }
      } catch (e) {
        if (String(e) !== "no_keyring") throw e;
        if (p.pass.trim()) nextSaved[provider] = true;
        setMsg({ tone: "warn", text: t("err.noKeyring") });
      }
    }
    setSavedProxyPass(nextSaved);
  }

  async function storeSecrets() {
    if (headless) return;
    const put = async (kind: "alldebrid" | "usenet", v: string, p?: string) => {
      try {
        await ipc.setSecret(kind, v, p);
      } catch (e) {
        if (String(e) !== "no_keyring") throw e;
        setMsg({ tone: "warn", text: t("err.noKeyring") });
      }
    };
    if (apiKey.trim()) await put("alldebrid", apiKey);
    for (const a of accounts) if (a.draft.pass) await put("usenet", a.draft.pass, a.name);
    await storeProxySecrets();
  }

  /** Reflect the saved values while preserving edits made during the request. */
  function applySavedConfig(next: WorkerConfig) {
    setCfg(next);
    setApiKey((value) => value === apiKey ? "" : value);
    setNick((value) => value === nick ? next.nick ?? "" : value);
    setUpMBs((value) => value === upMBs ? uploadLimitMBs(next) : value);
    setSchedule((value) => value === schedule ? scheduleDraft(next.schedule) : value);
    setNetwork((value) => value === network ? networkDraft(next.network) : value);
    setAccounts((drafts) => drafts.map((a) => {
      const submitted = accounts.find((p) => p.name === a.name);
      const saved = next.usenet_profiles.find((p) => p.name === a.name);
      return saved && a.draft === submitted?.draft ? { ...a, kept: true, draft: draftFrom(saved) } : a;
    }));
  }

  function validateAccounts() {
    const problem = accountsProblem(accounts, headless);
    if (!problem) return true;
    usenetRef.current?.scrollIntoView({ behavior: "smooth", block: "start" });
    setMsg({ tone: "bad", text: t(problem) });
    return false;
  }

  function validateNetwork(draft = network) {
    const problem = networkProblem(draft);
    if (!problem) return true;
    networkRef.current?.scrollIntoView({ behavior: "smooth", block: "start" });
    setMsg({ tone: "bad", text: t(problem) });
    return false;
  }

  async function toggleNetworkMaster(enabled: boolean) {
    const nextDraft: NetworkDraft = { ...network, enabled };
    setNetwork(nextDraft);
    setProxyChecks({});
    // Toggle immediately without restarting the worker when there are no
    // pending network edits and the resulting configuration is valid.
    if (!networkChanged && networkProblem(nextDraft) === null) {
      if (busy) return;
      setBusy(true);
      setMsg(null);
      try {
        const current = await ipc.getConfig();
        const next: WorkerConfig = { ...current, network: networkSettings(nextDraft) };
        await ipc.saveConfig(next, false);
        setCfg(next);
        setNetwork(networkDraft(next.network));
        setMsg({ tone: "good", text: t(enabled ? "network.enabledSaved" : "network.disabledSaved") });
      } catch (e) {
        await ipc.getConfig().then((c) => { setCfg(c); setNetwork(networkDraft(c.network)); }).catch(() => {});
        setMsg({ tone: "bad", text: t(`err.${explain(e).key}`) });
      } finally {
        setBusy(false);
      }
    }
  }

  async function testProxy(provider: ProxyProvider) {
    if (busy || !validateNetwork()) return;
    setBusy(true);
    setTestingProxy(provider);
    setMsg(null);
    try {
      const current = await ipc.getConfig();
      const next: WorkerConfig = { ...current, network: networkSettings(network) };
      await storeProxySecrets();
      await ipc.saveConfig(next, false);
      setCfg((prev) => prev ? { ...prev, network: next.network } : next);
      setNetwork(networkDraft(next.network));
      const res = await ipc.checkNetworkProxy(provider);
      setProxyChecks((prev) => ({ ...prev, [provider]: res }));
      setMsg({ tone: "good", text: t("settings.testOk") });
    } catch (e) {
      setProxyChecks((prev) => {
        const copy = { ...prev };
        delete copy[provider];
        return copy;
      });
      setMsg({ tone: "bad", text: t(`err.${explain(e).key}`) });
    } finally {
      setTestingProxy(null);
      setBusy(false);
    }
  }

  async function saveImmediate(change: (current: WorkerConfig) => WorkerConfig | null, message: string) {
    if (busy) return;
    setBusy(true);
    setMsg(null);
    function syncSavedConfig(current: WorkerConfig) {
      setCfg(current);
      const saved = new Map(current.usenet_profiles.map((p) => [p.name, p.enabled !== false]));
      setAccounts((drafts) => drafts.map((a) => ({ ...a, enabled: saved.get(a.name) ?? a.enabled })));
    }
    try {
      const current = await ipc.getConfig();
      const next = change(current);
      if (!next) {
        syncSavedConfig(current);
        setMsg({ tone: "bad", text: t("accounts.unavailable") });
        return;
      }
      await ipc.saveConfig(next, true);
      syncSavedConfig(next);
      setMsg({ tone: "good", text: message });
    } catch (e) {
      // Reload the saved settings if restarting the worker failed after the write.
      await ipc.getConfig().then(syncSavedConfig).catch(() => {});
      setMsg({ tone: "bad", text: t(`err.${explain(e).key}`) });
    } finally {
      setBusy(false);
    }
    void onRecheck().catch(() => {});
  }

  function setAccountEnabled(name: string, enabled: boolean) {
    return saveImmediate((current) => current.usenet_profiles.some((p) => p.name === name)
      ? { ...current, usenet_profiles: current.usenet_profiles.map((p) => p.name === name ? { ...p, enabled } : p) }
      : null, t(enabled ? "accounts.enabledSaved" : "accounts.disabledSaved"));
  }

  function setChecker(profile: string | null) {
    return saveImmediate((current) => profile === null || readableAccounts(current).some((a) => a.name === profile)
      ? { ...current, checker: { profile } }
      : null, t(profile === null ? "checker.disabledSaved" : "checker.saved"));
  }

  async function save(closeAfter = false) {
    if (busy) return;
    if (normalizeNick(nick) === undefined) {
      setConfirmClose(false);
      return setMsg({ tone: "bad", text: t("err.nick") });
    }
    // No anonymous collaborators: a joined worker cannot drop its nick.
    if (normalizeNick(nick) === null && ov.coordinator_joined) {
      setConfirmClose(false);
      return setMsg({ tone: "bad", text: t("err.nickMissing") });
    }
    if (!validateAccounts() || !validateNetwork()) {
      setConfirmClose(false);
      return;
    }
    setBusy(true);
    setMsg(null);
    try {
      const next = build();
      await storeSecrets();
      await ipc.saveConfig(next, nonNetworkChanges);
      applySavedConfig(next);
      if (language !== i18n.language) i18n.changeLanguage(language);
      if (closeAfter) onClose();
      else setMsg((m) => m ?? { tone: "good", text: t("settings.saved") });
    } catch (e) {
      setConfirmClose(false);
      setMsg({ tone: "bad", text: t(`err.${explain(e).key}`) });
    } finally {
      setBusy(false);
    }
  }

  /** Saves first (the backend tests what is stored), then tests. */
  async function test(target: "alldebrid" | AccountDraft) {
    const side = target === "alldebrid" || !roleUploads(target.role) ? "source" : "destination";
    if (target !== "alldebrid" && !validateAccounts()) return;
    if (!validateNetwork()) return;
    setBusy(true);
    setMsg(null);
    try {
      const next = build();
      await storeSecrets();
      const previousRoles = new Map(accountsFrom(cfg!).map((a) => [a.name, a.role]));
      const changedAccounts = previousRoles.size !== next.usenet_profiles.length
        || next.usenet_profiles.some((p) => previousRoles.get(p.name) !== p.role);
      await ipc.saveConfig(next, changedAccounts || (target !== "alldebrid" && target.role === "checker"));
      applySavedConfig(next);
      if (target === "alldebrid") await ipc.checkAlldebrid();
      else {
        const r = await ipc.checkUsenet(side, target.name);
        if (roleUploads(target.role) && r.posting_allowed === false) return setMsg({ tone: "bad", text: t("err.cannotPost") });
      }
      setMsg({ tone: "good", text: t("settings.testOk") });
    } catch (e) {
      setMsg({ tone: "bad", text: t(`err.${explain(e, side).key}`) });
    } finally {
      setBusy(false);
    }
  }

  async function resetCap() {
    setBusy(true);
    setMsg(null);
    try {
      await ipc.resetUploadCap();
      setSinceReset(0);
      setMsg({ tone: "good", text: t("settings.resetDone") });
    } catch (e) {
      setMsg({ tone: "bad", text: t(`err.${explain(e).key}`) });
    } finally {
      setBusy(false);
    }
  }

  async function changeUrl() {
    if (newUrl === null) return;
    setBusy(true);
    setMsg(null);
    try {
      await ipc.setCoordinatorUrl(newUrl.trim());
      setNewUrl(null);
      setMsg({ tone: "good", text: t("settings.urlChanged") });
      void onRecheck().catch(() => {});
    } catch (e) {
      const key = explain(e).key;
      // The token is fine: it is the new address that does not know it.
      setMsg({ tone: "bad", text: key === "token" ? t("settings.urlRejected") : t(`err.${key}`) });
    } finally {
      setBusy(false);
    }
  }

  async function leave() {
    setBusy(true);
    try {
      await ipc.leave();
      onClose();
    } finally {
      setBusy(false);
    }
  }

  return (
    <Sheet
      open={open}
      onClose={requestClose}
      title={t("settings.title")}
      footer={(msg || hasChanges) && (
        <div className="space-y-2">
          {msg && <Notice tone={msg.tone}>{msg.text}</Notice>}
          {askingToClose ? (
            <div className="space-y-2" role="group" aria-label={t("settings.unsaved")}>
              <Notice tone="warn">{t("settings.unsaved")}</Notice>
              <div className="flex flex-wrap justify-end gap-2">
                <Button variant="ghost" className="px-3" autoFocus onClick={() => setConfirmClose(false)} disabled={busy}>{t("settings.keepEditing")}</Button>
                <Button variant="secondary" className="px-3" onClick={onClose} disabled={busy}>{t("settings.discard")}</Button>
                <Button className="px-3" onClick={() => save(true)} loading={busy}>{t("settings.saveAndClose")}</Button>
              </div>
            </div>
          ) : hasChanges && (
            <Button onClick={() => save()} loading={busy} className="w-full">
              {t("settings.save")}
            </Button>
          )}
        </div>
      )}
    >
      <div className="space-y-5" inert={askingToClose}>
        <div ref={usenetRef}>
          <Section title={t("accounts.title")} icon={<Server size={16} />}>
            <p className="text-xs text-muted">{t("accounts.text")}</p>
            <UsenetAccounts value={accounts} onChange={setAccounts} onTest={(a) => test(a)} onToggle={setAccountEnabled} savedNames={savedAccountNames} busy={busy} headless={headless} onRecheck={onRecheck} />
          </Section>
        </div>

        <div ref={refs.alldebrid}>
          <Section title="AllDebrid" icon={<CloudDownload size={16} />} aside={<TestButton onClick={() => test("alldebrid")} disabled={busy} />}>
            {headless ? <EnvSecretHelp name="REBORN_ALLDEBRID_API_KEY_FILE" onRecheck={onRecheck} /> :
              <Field label={t("settings.apikey")}><PasswordInput value={apiKey} onChange={(e) => setApiKey(e.target.value)} placeholder={ov.alldebrid_configured ? t("settings.apikeyKept") : ""} /></Field>}
          </Section>
        </div>

        <div ref={networkRef}>
          <Section title={t("network.title")} icon={<Globe size={16} />}>
            <NetworkProxy
              value={network}
              onChange={(next) => { setNetwork(next); setProxyChecks({}); }}
              onToggleMaster={toggleNetworkMaster}
              onTest={testProxy}
              checks={proxyChecks}
              savedPasswords={savedProxyPass}
              testing={testingProxy}
              busy={busy}
              headless={headless}
              onRecheck={onRecheck}
            />
          </Section>
        </div>

        <div ref={refs.token}>
          <Section title={t("settings.uploader")} icon={<Users size={16} />}>
            {headless && ov.coordinator_joined && <EnvSecretHelp name="REBORN_COORDINATOR_TOKEN_FILE" onRecheck={onRecheck} coordinator />}
            <Field label={t("settings.nick")} hint={t("setup.token.nickHint")}>
              <Input value={nick} onChange={(e) => setNick(e.target.value)} placeholder="@" maxLength={33} />
            </Field>
            {!ov.coordinator_joined ? (
              <CoordinatorJoin ov={ov} nick={nick} headless={headless} onJoined={onRecheck} />
            ) : (
            <>
            <div className="flex flex-wrap items-center justify-between gap-3 text-sm">
              <span className="min-w-0 max-w-full">
                <span className="block text-xs text-muted">{t("settings.coordinator")}</span>
                <span className="block truncate font-medium">{ov.coordinator_url ?? "—"}</span>
              </span>
              {!confirmLeave && newUrl === null && (
                <div className="ml-auto flex shrink-0 gap-2">
                  <Button variant="secondary" className="h-8 px-3 text-xs" onClick={() => setNewUrl(ov.coordinator_url ?? "https://")}>
                    {t("settings.changeUrl")}
                  </Button>
                  <Button variant="danger" className="h-8 px-3 text-xs" onClick={() => setConfirmLeave(true)}>
                    {t("settings.leave")}
                  </Button>
                </div>
              )}
            </div>
            {newUrl !== null && (
              <Field label={t("settings.newUrl")} hint={t("settings.newUrlHint")}>
                <div className="flex gap-2">
                  <Input value={newUrl} onChange={(e) => setNewUrl(e.target.value)} placeholder="https://" autoFocus />
                  <Button variant="ghost" className="h-10 shrink-0 px-2 text-xs" onClick={() => setNewUrl(null)}>
                    {t("common.cancel")}
                  </Button>
                  <Button className="h-10 shrink-0 px-3 text-xs" onClick={changeUrl} loading={busy} disabled={!/^https?:\/\/./.test(newUrl.trim()) || newUrl.trim() === ov.coordinator_url}>
                    {t("settings.changeUrlYes")}
                  </Button>
                </div>
              </Field>
            )}
            {confirmLeave && (
              <Notice
                tone="warn"
                action={
                  <div className="flex shrink-0 gap-2">
                    <Button variant="ghost" className="h-8 px-2 text-xs" onClick={() => setConfirmLeave(false)}>
                      {t("common.cancel")}
                    </Button>
                    <Button variant="danger" className="h-8 px-3 text-xs" onClick={leave} loading={busy}>
                      {t("settings.leaveYes")}
                    </Button>
                  </div>
                }
              >
                {t("settings.leaveConfirm")}
              </Notice>
            )}
            </>
            )}
          </Section>
        </div>

        {!isWeb() && (
          <div ref={refs.metadata}>
            <MetadataKeys open={open} />
          </div>
        )}

        <Section title={t("settings.schedule")} icon={<CalendarClock size={16} />}>
          <ScheduleForm value={schedule} onChange={setSchedule} timezone={cfg.schedule?.timezone ?? browserZone()} uploadedSinceReset={sinceReset} onResetCap={resetCap} busy={busy} />
        </Section>

        <Section title={t("settings.general")} icon={<SlidersHorizontal size={16} />}>
          <Field label={t("settings.uploadLimit")} hint={t("settings.uploadLimitHint")}>
            <Input type="number" min={0} step={0.5} value={upMBs} onChange={(e) => setUpMBs(Number(e.target.value))} />
          </Field>
          <Field label={t("settings.language")}>
            <div className="grid grid-cols-2 gap-2">
              {(["es", "en"] as const).map((l) => (
                <button
                  key={l}
                  onClick={() => setLanguage(l)}
                  className={`h-10 rounded-xl border text-sm font-medium ${language === l ? "border-violet-500 bg-violet-50 text-violet-700 dark:bg-violet-500/10 dark:text-violet-300" : "border-line bg-card text-muted"}`}
                >
                  {l === "es" ? "Español" : "English"}
                </button>
              ))}
            </div>
          </Field>
          <More label={t("settings.advanced")}>
            <p className="text-xs text-muted">{t("settings.version", { v: ov.app_version })}</p>
          </More>
        </Section>
        <div ref={refs.checker}>
          <Section title={t("checker.tab")} icon={<ShieldCheck size={16} />}>
            <Field label={t("checker.account")} hint={t("checker.help")}>
              <select aria-label={t("checker.account")} value={checkerProfile ?? ""} onChange={(e) => setChecker(e.target.value || null)} disabled={busy} className="h-10 w-full rounded-xl border border-line bg-field px-3 text-sm text-ink focus:border-violet-500 focus:outline-none">
                <option value="">{t("checker.disabled")}</option>
                {checkerUnavailable && <option value={checkerProfile} disabled>{t("checker.unavailable", { account: checkerProfile })}</option>}
                {checkerAccounts.map((a) => (
                  <option key={a.name} value={a.name}>{a.draft.host.trim() || a.name}{a.draft.user.trim() ? ` · ${a.draft.user.trim()}` : ""}</option>
                ))}
              </select>
            </Field>
          </Section>
        </div>
      </div>
    </Sheet>
  );
}

function TestButton({ onClick, disabled }: { onClick: () => void; disabled?: boolean }) {
  const { t } = useTranslation();
  return (
    <Button variant="ghost" className="h-7 px-2.5 text-xs" onClick={onClick} disabled={disabled}>
      {t("settings.test")}
    </Button>
  );
}
