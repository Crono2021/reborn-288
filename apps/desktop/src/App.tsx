import { Settings2 } from "lucide-react";
import { useCallback, useEffect, useState } from "react";
import { useTranslation } from "react-i18next";
import { Button, Card, Field, Logo, PasswordInput } from "./components/ui";
import UpdateButton from "./components/UpdateButton";
import type { FixTarget } from "./lib/errors";
import { ipc, isWeb, onAuthenticationRequired, webLogin, webLogout, webSession, type Overview } from "./lib/ipc";
import Dashboard from "./pages/Dashboard";
import MediaRenamer from "./pages/MediaRenamer";
import Requests from "./pages/Requests";
import SettingsSheet from "./pages/SettingsSheet";
import Upload from "./pages/Upload";
import Setup from "./pages/Setup";

type Tab = "collaborate" | "upload" | "requests" | "renamer";

/** Top tab bar: the collaboration flow, uploading your own files and the
 * independent media renamer, plus the global settings. */
function Tabs({
  tab,
  onTab,
  onLogout,
  showLogout,
  ov,
  onRecheck,
  onSettings,
}: {
  tab: Tab;
  onTab: (t: Tab) => void;
  onLogout: () => void;
  showLogout: boolean;
  ov: Overview;
  onRecheck: () => void;
  onSettings: () => void;
}) {
  const { t } = useTranslation();
  const tabs: Tab[] = isWeb() ? ["collaborate"] : ["collaborate", "upload", "requests", "renamer"];
  return (
    <nav className="sticky top-0 z-30 border-b border-line bg-card/90 backdrop-blur">
      <div className="mx-auto flex w-full max-w-6xl items-center gap-1 px-4 py-1.5 sm:px-6" role="tablist">
        {tabs.map((k) => (
          <button
            key={k}
            type="button"
            role="tab"
            aria-selected={tab === k}
            onClick={() => onTab(k)}
            className={
              "rounded-lg px-3 py-1.5 text-[13px] font-medium transition-colors " +
              (tab === k ? "bg-violet-600 text-white" : "text-muted hover:bg-field hover:text-ink")
            }
          >
            {t(`renamer.tabs.${k}`)}
          </button>
        ))}
        <div className="ml-auto flex items-center gap-2">
          <UpdateButton status={ov.update_status} version={ov.app_version} onUpdated={onRecheck} />
          <Button variant="ghost" className="h-8 px-3 text-xs" icon={<Settings2 size={15} />} onClick={onSettings}>
            {t("settings.title")}
          </Button>
          {isWeb() && showLogout && <Button variant="ghost" className="h-8 px-3 text-xs" onClick={onLogout}>{t("web.logout")}</Button>}
        </div>
      </div>
    </nav>
  );
}

export default function App() {
  const { i18n, t } = useTranslation();
  const [tab, setTab] = useState<Tab>("collaborate");
  const [ov, setOv] = useState<Overview | null>(null);
  const [setup, setSetup] = useState(false);
  const [settings, setSettings] = useState<{ open: boolean; focus: FixTarget }>({ open: false, focus: null });
  // bumped when the settings close, so pages reload what may have changed
  const [settingsVersion, setSettingsVersion] = useState(0);
  const [auth, setAuth] = useState<"checking" | "login" | "authenticated" | "unavailable">(isWeb() ? "checking" : "authenticated");
  const [loginError, setLoginError] = useState("");
  const [password, setPassword] = useState("");
  const [loginBusy, setLoginBusy] = useState(false);
  const [passwordRequired, setPasswordRequired] = useState(false);
  const showLogin = useCallback(() => {
    setOv(null);
    setLoginError("");
    setSettings({ open: false, focus: null });
    setAuth("login");
  }, []);
  const connect = useCallback(async () => {
    setAuth("checking");
    try {
      const session = await webSession(true);
      setPasswordRequired(!!session.passwordRequired);
      setAuth(session.authenticated === false ? "login" : "authenticated");
    } catch {
      setAuth("unavailable");
    }
  }, []);
  const refresh = useCallback(async () => {
    const o = await ipc.overview();
    setOv(o);
    if (o.language && i18n.language !== o.language) i18n.changeLanguage(o.language);
    return o;
  }, [i18n]);
  useEffect(() => {
    if (!isWeb()) return;
    const unsubscribe = onAuthenticationRequired(showLogin);
    void connect();
    return unsubscribe;
  }, [connect, showLogin]);
  useEffect(() => {
    if (auth !== "authenticated") return;
    let active = true;
    refresh().then((o) => {
      if (!active) return;
      const hasDisabledTransferAccount = o.coordinator_joined && o.usenet_accounts?.some(
        (a) => a.enabled === false && a.role !== null && a.role !== "checker",
      );
      setSetup(!o.setup_complete && !hasDisabledTransferAccount);
    }).catch(() => {});
    const i = setInterval(() => { if (active) refresh().catch(() => {}); }, 2000);
    return () => { active = false; clearInterval(i); };
  }, [auth, refresh]);
  // Joining from the settings can complete the setup.
  useEffect(() => {
    if (ov?.setup_complete && setup) setSetup(false);
  }, [ov?.setup_complete, setup]);
  // Leaving the coordinator (from the settings) brings the setup back.
  useEffect(() => {
    if (ov && !ov.coordinator_joined && !setup) {
      setSettings({ open: false, focus: null });
      setSetup(true);
    }
  }, [ov, setup]);

  async function logIn(e: React.FormEvent) {
    e.preventDefault();
    setLoginBusy(true);
    setLoginError("");
    try {
      const session = await webLogin(password);
      setPassword("");
      setPasswordRequired(!!session.passwordRequired);
      setAuth("authenticated");
    } catch (error) {
      setLoginError(String(error));
    } finally {
      setLoginBusy(false);
    }
  }

  async function logOut() {
    try {
      await webLogout();
      showLogin();
    } catch {
      await connect();
    }
  }

  if (auth === "checking") return null;
  if (auth === "unavailable") return (
    <div className="flex min-h-screen items-center justify-center px-4 py-8">
      <Card className="space-y-4 p-6">
        <p role="alert">{t("web.connectionFailed")}</p>
        <Button onClick={connect}>{t("web.recheck")}</Button>
      </Card>
    </div>
  );
  if (auth === "login") return (
    <div className="flex min-h-screen items-center justify-center px-4 py-8">
      <Card className="w-full max-w-sm space-y-5 p-6">
        <div className="flex flex-col items-center text-center"><Logo size={40} /><h1 className="mt-4 text-xl font-semibold">{t("web.login")}</h1><p className="mt-1 text-sm text-muted">{t("web.loginText")}</p></div>
        <form className="space-y-4" onSubmit={logIn}>
          <Field label={t("web.password")}><PasswordInput autoFocus autoComplete="current-password" value={password} onChange={(e) => setPassword(e.target.value)} /></Field>
          {loginError && <p role="alert" className="text-sm text-red-600">{loginError}</p>}
          <Button type="submit" loading={loginBusy} disabled={!password} className="w-full">{t("web.enter")}</Button>
        </form>
      </Card>
    </div>
  );
  if (!ov) return null;
  const openSettings = (focus: FixTarget = null) => setSettings({ open: true, focus });
  const closeSettings = () => {
    setSettings({ open: false, focus: null });
    setSettingsVersion((v) => v + 1);
    refresh().catch(() => {});
  };
  let body;
  if (tab === "renamer" && !isWeb()) body = <MediaRenamer onSettings={openSettings} settingsVersion={settingsVersion} />;
  else if (tab === "upload" && !isWeb()) body = <Upload ov={ov} onSettings={openSettings} settingsVersion={settingsVersion} />;
  else if (tab === "requests" && !isWeb()) body = <Requests />;
  else if (setup)
    body = (
      <Setup
        ov={ov}
        onRecheck={refresh}
        onDone={async () => {
          await refresh();
          setSetup(false);
        }}
      />
    );
  else body = <Dashboard ov={ov} onSettings={(focus) => openSettings(focus ?? null)} onChanged={refresh} />;
  return (
    <>
      <Tabs tab={tab} onTab={setTab} showLogout={passwordRequired} onLogout={logOut} ov={ov} onRecheck={refresh} onSettings={() => openSettings()} />
      {body}
      <SettingsSheet ov={ov} open={settings.open} focus={settings.focus} onRecheck={refresh} onClose={closeSettings} />
    </>
  );
}
