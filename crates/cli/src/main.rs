//! `reborn` — command line for advanced users and headless servers.
//!
//! Secrets are never accepted as command-line arguments (they would end up
//! in shell history and process lists): they are read with a hidden prompt
//! or from `REBORN_*` / `REBORN_*_FILE` environment variables.

use clap::{Parser, Subcommand};
use reborn_core::{ByteRate, ByteSize, Secret};
use reborn_obfuscate::{ObfuscationProfile, ObfuscationSeed};
use reborn_transfer::TransferControl;
use reborn_worker::secrets::{EnvSecretStore, LayeredStore, SecretStore, names};
use reborn_worker::{Paths, UsenetProfile, WorkerConfig, WorkerContext, coordinated, runner};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "web")]
mod web;

#[derive(Parser)]
#[command(
    name = "reborn",
    version,
    about = "Transfer authorized files from AllDebrid to Usenet by streaming"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Configure accounts (credentials go to the system keyring).
    Setup {
        #[command(subcommand)]
        what: Setup,
    },
    /// Validate AllDebrid and Usenet connections (never posts).
    Check,
    /// Transfer the files behind one or more links and write NZB + manifest.
    Transfer {
        links: Vec<String>,
        /// No effect: files are always published under random names (D29).
        /// Still accepted so existing scripts keep working.
        #[arg(long, hide = true)]
        random_names: bool,
        /// e.g. "10 MB/s", "80 Mbps" (overrides the saved setting).
        #[arg(long)]
        max_download: Option<ByteRate>,
        #[arg(long)]
        max_upload: Option<ByteRate>,
        /// Output directory for NZB and manifest files.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Automatic resumptions after network errors.
        #[arg(long, default_value_t = 5)]
        attempts: u32,
        /// Obfuscation profile: `strong` (per-article headers, default) or `standard` (per-job).
        #[arg(long)]
        obfuscate: Option<ObfuscationProfile>,
        /// Disable in-place MKV metadata sanitization for this transfer.
        #[arg(long, conflicts_with = "sanitize_media")]
        no_sanitize_media: bool,
        /// Enable in-place MKV metadata sanitization for this transfer.
        #[arg(long)]
        sanitize_media: bool,
        /// PAR 2.0 redundancy percentage (0 to disable, default 5).
        #[arg(long)]
        par2: Option<u8>,
        /// Maximum RAM for streaming PAR 2.0 recovery buffers (e.g. "128 MiB").
        #[arg(long)]
        par2_max_ram: Option<ByteSize>,
    },
    /// Sanitize container metadata (MKV/WebM) in streaming without re-encoding
    /// or altering tracks, subtitles, fonts or seek offsets. Useful outside Usenet.
    Obfuscate {
        /// Input file to sanitize.
        input: PathBuf,
        /// Output file path (or directory when --random-name is set).
        #[arg(long)]
        out: PathBuf,
        /// Write to a random 128-bit base32 filename inside --out (keeps extension).
        #[arg(long)]
        random_name: bool,
    },
    /// Download (rebuild) files from an NZB and verify them.
    Download {
        nzb: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Restore original names after downloading a random-name NZB.
    Restore { manifest: PathBuf, dir: PathBuf },
    /// Rescue missing segments of one or more NZBs (or directories of NZBs) by
    /// fetching only the articles missing on `--to` from `--from` and
    /// re-posting them with their exact original Message-IDs.
    Rescue {
        /// One or more `.nzb` files or directories containing `.nzb` files.
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Configured Usenet profile name to read missing articles from.
        #[arg(long)]
        from: String,
        /// Configured Usenet profile name to check and re-post missing articles to.
        #[arg(long)]
        to: String,
        /// Parallel NNTP connections (defaults to the smaller profile limit, max 8).
        #[arg(long)]
        connections: Option<usize>,
        /// Override destination newsgroup(s) (comma-separated); defaults to the NZB's groups.
        #[arg(long, value_delimiter = ',')]
        group: Option<Vec<String>>,
        /// Refuse to re-post if more than this many segments are missing (`0` = unlimited).
        #[arg(long, default_value_t = reborn_transfer::rescue::DEFAULT_MAX_RESCUE_SEGMENTS)]
        max_segments: usize,
        /// Only check destination and source availability; never fetch bodies or POST.
        #[arg(long)]
        dry_run: bool,
        /// Skip the post-upload `STAT` check on `--to` that verifies Message-ID preservation.
        #[arg(long)]
        no_verify: bool,
    },
    /// Diagnose a link: resolve it with AllDebrid and stream it into memory
    /// (nothing is written to disk, nothing is posted) measuring speed,
    /// SHA-256, peak memory and HTTP Range support.
    Probe {
        link: String,
        /// Download every file completely (default: first 512 MB of each).
        #[arg(long)]
        full: bool,
        /// Download at most this many MB per file (ignored with --full).
        #[arg(long, default_value_t = 512)]
        limit_mb: u64,
    },
    /// Show configuration (no secrets) and current availability.
    Status,
    /// Collaborate with a coordinator (join / leave).
    Coordinator {
        #[command(subcommand)]
        what: CoordCmd,
    },
    /// Run as a coordinated worker: pull jobs until Ctrl-C.
    Worker,
    /// Serve the desktop interface in a browser and run the worker locally.
    Web {
        /// Local address to listen on. Non-loopback requires a web password.
        #[arg(long, default_value = "127.0.0.1:8484")]
        listen: std::net::SocketAddr,
        /// File containing the web password.
        #[arg(long, env = "REBORN_WEB_PASSWORD_FILE")]
        password_file: Option<PathBuf>,
        /// Accept this additional Host authority (repeat for more hosts).
        #[arg(long)]
        allowed_host: Vec<String>,
        /// Require HTTPS for the session cookie when behind a TLS proxy.
        #[arg(long)]
        secure_cookie: bool,
    },
    /// Change resource limits.
    Limits {
        #[arg(long)]
        download: Option<ByteRate>,
        #[arg(long)]
        upload: Option<ByteRate>,
        #[arg(long)]
        buffer: Option<ByteSize>,
    },
    /// Check for updates or apply a signed release update immediately.
    Update {
        /// Only check if a newer version is available without installing.
        #[arg(long)]
        check: bool,
        #[command(subcommand)]
        action: Option<UpdateAction>,
    },
    /// Show or configure allowed hours, days, daily quotas, breaks and total upload cap.
    Schedule {
        #[command(subcommand)]
        what: Option<ScheduleCmd>,
    },
}

#[derive(Subcommand)]
enum UpdateAction {
    /// Generate an Ed25519 signing keypair for GitHub Releases.
    Keygen,
    /// Sign a release artifact SHA-256 (reads REBORN_SIGNING_KEY from env).
    Sign {
        #[arg(long)]
        target: String,
        #[arg(long)]
        version: String,
        #[arg(long)]
        sha256: String,
        /// Archive member filename (switches to domain-separated archive signing).
        #[arg(long)]
        member: Option<String>,
    },
}

#[derive(Debug, Clone, Copy)]
struct OptionalByteSize(Option<ByteSize>);

impl std::str::FromStr for OptionalByteSize {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let t = s.trim();
        if t.eq_ignore_ascii_case("none")
            || t.eq_ignore_ascii_case("off")
            || t.eq_ignore_ascii_case("unlimited")
            || t == "0"
        {
            return Ok(Self(None));
        }
        let sz: ByteSize = t.parse().map_err(|e| format!("{e}"))?;
        Ok(Self((sz.0 > 0).then_some(sz)))
    }
}

#[derive(Subcommand)]
enum ScheduleCmd {
    /// Show current schedule rules, usage counters and availability.
    Show,
    /// Update schedule, quotas, total upload cap or breaks.
    Set {
        /// Allowed local time range (`HH:MM-HH:MM`, repeatable; may cross midnight).
        #[arg(long, conflicts_with = "clear_windows")]
        window: Vec<reborn_worker::schedule::TimeWindow>,
        /// Allow all hours of the day.
        #[arg(long)]
        clear_windows: bool,
        /// Allowed weekdays (comma-separated: mon,tue,wed,thu,fri,sat,sun).
        #[arg(long, value_delimiter = ',', conflicts_with = "clear_days")]
        days: Option<Vec<reborn_worker::schedule::Day>>,
        /// Allow every day of the week.
        #[arg(long)]
        clear_days: bool,
        /// IANA time zone (e.g. `Europe/Madrid`).
        #[arg(long, conflicts_with = "clear_timezone")]
        timezone: Option<String>,
        /// Use the system time zone.
        #[arg(long)]
        clear_timezone: bool,
        /// Daily upload limit (e.g. `"200 GB"`, or `none` to clear).
        #[arg(long)]
        daily_upload: Option<OptionalByteSize>,
        /// Daily download limit (e.g. `"500 GB"`, or `none` to clear).
        #[arg(long)]
        daily_download: Option<OptionalByteSize>,
        /// Stop after uploading this much since the last reset (e.g. `"2 TB"`, or `none` to clear).
        #[arg(long)]
        stop_after_upload: Option<OptionalByteSize>,
        /// Maximum active minutes per day (`0` to clear).
        #[arg(long)]
        max_active_minutes: Option<u32>,
        /// Break after every job, in minutes (`0` to clear).
        #[arg(long)]
        break_after_job: Option<u32>,
        /// Break after transferring this much (download + upload; e.g. `"50 GB"`, or `none` to clear).
        #[arg(long)]
        break_after_bytes: Option<OptionalByteSize>,
        /// Break after this many minutes of continuous activity (`0` to clear).
        #[arg(long)]
        break_after_active: Option<u32>,
        /// Duration of volume/activity breaks, in minutes (`0` to clear).
        #[arg(long)]
        break_minutes: Option<u32>,
    },
    /// Reset the total upload counter (`uploaded_since_reset`) back to zero.
    ResetCap,
    /// End an active rest break immediately.
    SkipBreak,
    /// Remove all schedule, quota, cap and break rules.
    Clear,
}

#[derive(Subcommand)]
enum CoordCmd {
    /// Join with an enrollment token or an existing worker token from the environment.
    Join {
        url: String,
        #[arg(long, default_value = "worker")]
        name: String,
        /// Skip the interactive consent question (for unattended setups).
        #[arg(long)]
        i_consent: bool,
        /// Replace an existing coordinator.token file when enrolling without a keyring.
        #[arg(long)]
        force: bool,
    },
    /// Change the coordinator address (e.g. a new domain) keeping this
    /// worker's token: it is checked against the new address first.
    Url { url: String },
    /// Leave coordinated mode and clear any token stored in the keyring.
    Leave,
    /// Show or set the nick other collaborators see on Home (anything you
    /// like, e.g. your Telegram handle without @). Without a value: show it.
    Nick {
        nick: Option<String>,
        /// Remove the nick (only when not collaborating: a nick is required).
        #[arg(long, conflicts_with = "nick")]
        clear: bool,
    },
}

#[derive(Subcommand)]
enum Setup {
    /// Store and validate the AllDebrid API key (get it at alldebrid.com/apikeys).
    Alldebrid,
    /// Add or replace a Usenet profile (up to 5 transfer accounts and one checker).
    Usenet {
        /// Profile name (defaults to 'main' or 'comprobador' for a checker).
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        host: String,
        #[arg(long, default_value_t = 563)]
        port: u16,
        /// Disable TLS (only allowed for localhost).
        #[arg(long)]
        no_tls: bool,
        #[arg(long)]
        user: Option<String>,
        // Default (D30): a regular binaries group where most posts are
        // obfuscated; `alt.binaries.test` is meant for tests.
        /// Newsgroup you are authorized to post to.
        #[arg(long, default_value = "alt.binaries.flowed")]
        group: String,
        /// Connections your account allows.
        #[arg(long, default_value_t = 8)]
        connections: usize,
        /// Share of those connections reborn may use, in percent.
        #[arg(long, default_value_t = reborn_worker::config::DEFAULT_USAGE_PERCENT)]
        usage_percent: u8,
        #[arg(long, default_value = "700 KiB")]
        segment_size: ByteSize,
        /// Account use. A checker only verifies replicas on Omicron.
        #[arg(long, value_enum, default_value_t = RoleArg::Upload)]
        role: RoleArg,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum RoleArg {
    Upload,
    Download,
    Both,
    Checker,
}

impl From<RoleArg> for reborn_worker::config::UsenetRole {
    fn from(r: RoleArg) -> Self {
        match r {
            RoleArg::Upload => Self::Upload,
            RoleArg::Download => Self::Download,
            RoleArg::Both => Self::Both,
            RoleArg::Checker => Self::Checker,
        }
    }
}

fn prompt_secret(label: &str) -> Result<Secret, String> {
    let v = rpassword::prompt_password(format!("{label}: "))
        .map_err(|e| format!("cannot read input: {e}"))?;
    let v = v.trim().to_string();
    if v.is_empty() {
        return Err("empty value".into());
    }
    Ok(Secret::new(v))
}

fn save_secret(store: &LayeredStore, name: &str, value: &Secret) -> Result<(), String> {
    match store.set(name, value) {
        Ok(()) => Ok(()),
        Err(e) => Err(format!(
            "{e}\nNo secure keyring is available. Provide it instead via the environment variable {} \
             (or {}_FILE pointing to a file readable only by you).",
            reborn_worker::secrets::EnvSecretStore::var_name(name),
            reborn_worker::secrets::EnvSecretStore::var_name(name)
        )),
    }
}

async fn enroll_coordinator(
    ctx: &mut WorkerContext,
    secrets: &LayeredStore,
    url: &str,
    name: &str,
    token: &Secret,
    force: bool,
) -> Result<(), String> {
    let token_file = if secrets.keyring_available() {
        None
    } else {
        let path = ctx
            .paths
            .config_file
            .with_file_name(names::COORDINATOR_TOKEN);
        Some(std::path::absolute(path).map_err(|e| e.to_string())?)
    };
    let id = match &token_file {
        Some(path) => {
            coordinated::join_to_token_file(ctx, url, token, name, true, path, force).await
        }
        None => coordinated::join(ctx, url, token, name, true).await,
    }
    .map_err(|e| e.to_string())?;
    if let Err(e) = ctx.config.save(&ctx.paths.config_file) {
        let recovery = match &token_file {
            Some(path) => format!(
                "The worker token was saved in {}. Fix the configuration path, set \
                 REBORN_COORDINATOR_TOKEN_FILE to that file and run join again.",
                path.display()
            ),
            None => "The worker token was saved in the keyring. To enroll again, revoke this \
                     worker in the coordinator panel and ask for a new enrollment token."
                .to_string(),
        };
        return Err(format!(
            "Worker {id} registered and the enrollment token was used, but saving worker.json failed: {}. {recovery}",
            reborn_core::redact(&e.to_string())
        ));
    }
    println!("✓ Registered as worker {id}.");
    if let Some(path) = token_file {
        println!(
            "Sin llavero: credencial guardada en {path}. Arranca el worker con REBORN_COORDINATOR_TOKEN_FILE={path}",
            path = path.display()
        );
    } else {
        println!("Start it with `reborn worker`.");
    }
    Ok(())
}

async fn run(cli: Cli) -> Result<(), String> {
    if !matches!(cli.cmd, Cmd::Worker | Cmd::Web { .. }) {
        reborn_updater::cleanup_old_binary();
    }
    if let Cmd::Update { check, action } = &cli.cmd {
        return run_update(*check, action.as_ref()).await;
    }
    if let Cmd::Web {
        listen,
        password_file,
        allowed_host,
        secure_cookie,
    } = &cli.cmd
    {
        #[cfg(feature = "web")]
        {
            return web::serve(
                *listen,
                password_file.as_deref(),
                allowed_host,
                *secure_cookie,
            )
            .await;
        }
        #[cfg(not(feature = "web"))]
        {
            let _ = (listen, password_file, allowed_host, secure_cookie);
            return Err("web support is not included in this binary; rebuild with `cargo build -p reborn-cli --features web`".into());
        }
    }
    let paths = Paths::resolve().map_err(|e| e.to_string())?;
    let mut config = WorkerConfig::load(&paths.config_file).map_err(|e| e.to_string())?;
    let secrets = Arc::new(LayeredStore::system());
    let e2s = |e: reborn_worker::WorkerError| e.to_string();

    match cli.cmd {
        Cmd::Setup {
            what: Setup::Alldebrid,
        } => {
            println!(
                "Create an API key at https://alldebrid.com/apikeys and paste it below (input is hidden)."
            );
            let key = prompt_secret("AllDebrid API key")?;
            secrets
                .session
                .set(names::ALLDEBRID_API_KEY, &key)
                .map_err(|e| e.to_string())?;
            let ctx =
                WorkerContext::open(paths.clone(), config.clone(), secrets.clone()).map_err(e2s)?;
            let acc = runner::check_alldebrid(&ctx).await.map_err(e2s)?;
            save_secret(&secrets, names::ALLDEBRID_API_KEY, &key)?;
            println!(
                "✓ AllDebrid account '{}' (premium: {}) saved in the {}.",
                acc.username,
                acc.is_premium,
                secrets.describe()
            );
        }
        Cmd::Setup {
            what:
                Setup::Usenet {
                    name,
                    host,
                    port,
                    no_tls,
                    user,
                    group,
                    connections,
                    usage_percent,
                    segment_size,
                    role,
                },
        } => {
            let role = reborn_worker::config::UsenetRole::from(role);
            let checker = role == reborn_worker::config::UsenetRole::Checker;
            let name = name.unwrap_or_else(|| if checker { "comprobador" } else { "main" }.into());
            let profile = UsenetProfile {
                name: name.clone(),
                host,
                port,
                tls: !no_tls,
                username: user.clone(),
                max_connections: connections,
                usage_percent,
                newsgroups: if checker { vec![] } else { vec![group] },
                segment_size,
                ca_pem: None,
                role: Some(role),
                enabled: true,
            };
            // Older entries without a role keep the one they had.
            let inferred: Vec<_> = config
                .usenet_profiles
                .iter()
                .map(|p| config.role_of(p))
                .collect();
            for (p, r) in config.usenet_profiles.iter_mut().zip(inferred) {
                p.role = p.role.or(r);
            }
            config.usenet_profiles.retain(|p| p.name != name);
            config.usenet_profiles.push(profile);
            if role.uploads() {
                config.active_usenet_profile = Some(name.clone());
            }
            if checker {
                config.checker = Some(reborn_worker::config::CheckerSettings {
                    profile: Some(name.clone()),
                });
                if config.active_usenet_profile.as_ref() == Some(&name) {
                    config.active_usenet_profile = None;
                }
                if config.source_usenet_profile.as_ref() == Some(&name) {
                    config.source_usenet_profile = None;
                }
            }
            if role.downloads()
                && config
                    .source_usenet_profile
                    .as_ref()
                    .is_none_or(|s| !config.usenet_profiles.iter().any(|p| &p.name == s))
            {
                config.source_usenet_profile = Some(name.clone());
            }
            config.validate().map_err(|e| e.to_string())?;
            // A password already given through the environment
            // (`REBORN_USENET_<NAME>_PASSWORD[_FILE]`) is used as is: not
            // asked for and not copied to the keyring.
            let from_env = secrets
                .env
                .get(&names::usenet_password(&name))
                .map_err(|e| e.to_string())?
                .is_some();
            let pass = if user.is_some() && !from_env {
                Some(prompt_secret("Usenet password")?)
            } else {
                None
            };
            if let Some(p) = &pass {
                secrets
                    .session
                    .set(&names::usenet_password(&name), p)
                    .map_err(|e| e.to_string())?;
            }
            let ctx =
                WorkerContext::open(paths.clone(), config.clone(), secrets.clone()).map_err(e2s)?;
            let saved = ctx
                .config
                .usenet_profiles
                .iter()
                .find(|p| p.name == name)
                .expect("profile just added");
            let chk = runner::check_usenet_profile(&ctx, saved)
                .await
                .map_err(e2s)?;
            println!(
                "✓ Connected{}.",
                if chk.authenticated {
                    " and authenticated"
                } else {
                    ""
                }
            );
            if role.uploads() {
                match chk.posting_allowed {
                    Some(true) => println!("✓ The server reports that posting is allowed."),
                    Some(false) => println!(
                        "✗ The server reports that posting is NOT allowed for this account."
                    ),
                    None => println!(
                        "? The server does not say whether posting is allowed; only a real post would tell."
                    ),
                }
            }
            if let Some(p) = &pass {
                save_secret(&secrets, &names::usenet_password(&name), p)?;
            }
            config.save(&paths.config_file).map_err(|e| e.to_string())?;
            ctx.refresh_usenet_fingerprint(&name).await;
            println!("Profile '{name}' saved.");
        }
        Cmd::Check => {
            let ctx = WorkerContext::open(paths, config, secrets).map_err(e2s)?;
            match runner::check_alldebrid(&ctx).await {
                Ok(a) => println!("AllDebrid: ✓ {} (premium: {})", a.username, a.is_premium),
                Err(e) => println!("AllDebrid: ✗ {e}"),
            }
            match runner::check_usenet(&ctx).await {
                Ok(c) => println!(
                    "Usenet:    ✓ authenticated={} posting={:?}",
                    c.authenticated, c.posting_allowed
                ),
                Err(e) => println!("Usenet:    ✗ {e}"),
            }
        }
        Cmd::Probe {
            link,
            full,
            limit_mb,
        } => {
            let ctx = WorkerContext::open(paths, config, secrets).map_err(e2s)?;
            probe(&ctx, &link, full, limit_mb).await?;
        }
        Cmd::Status => {
            println!("Config file: {}", paths.config_file.display());
            println!("Data dir:    {}", paths.data_dir.display());
            println!("Secrets:     {}", secrets.describe());
            println!("{}", serde_json::to_string_pretty(&config).unwrap());
            let ctx = WorkerContext::open(paths, config, secrets).map_err(e2s)?;
            println!(
                "Availability: {}",
                serde_json::to_string(&ctx.availability().await).unwrap()
            );
        }
        Cmd::Coordinator {
            what:
                CoordCmd::Join {
                    url,
                    name,
                    i_consent,
                    force,
                },
        } => {
            println!(
                "Joining a coordinator lets its administrator send you links to transfer with YOUR"
            );
            println!(
                "AllDebrid and Usenet accounts and bandwidth. It never receives your credentials,"
            );
            println!(
                "cannot read your files and cannot raise your limits. You can leave at any time."
            );
            let consent = i_consent || {
                eprint!("Do you agree? [y/N] ");
                let mut a = String::new();
                std::io::stdin()
                    .read_line(&mut a)
                    .map_err(|e| e.to_string())?;
                matches!(a.trim(), "y" | "Y" | "s" | "S" | "yes" | "si" | "sí")
            };
            if !consent {
                return Err("consent not given; nothing changed".into());
            }
            let mut ctx =
                WorkerContext::open(paths.clone(), config, secrets.clone()).map_err(e2s)?;
            if EnvSecretStore::is_configured(names::COORDINATOR_TOKEN) {
                let token = secrets
                    .env
                    .get(names::COORDINATOR_TOKEN)
                    .map_err(|e| reborn_core::redact(&e.to_string()))?
                    .ok_or("set REBORN_COORDINATOR_TOKEN or REBORN_COORDINATOR_TOKEN_FILE with your worker token (wkr_…)")?;
                coordinated::join_with_worker_token(&mut ctx, &url, token, consent)
                    .await
                    .map_err(e2s)?;
                ctx.config
                    .save(&paths.config_file)
                    .map_err(|e| e.to_string())?;
                println!(
                    "✓ Worker token verified. Start with `reborn worker` using the same token configuration."
                );
            } else {
                let token = prompt_secret("Enrollment token")?;
                enroll_coordinator(&mut ctx, &secrets, &url, &name, &token, force).await?;
            }
        }
        Cmd::Coordinator {
            what: CoordCmd::Url { url },
        } => {
            let mut ctx = WorkerContext::open(paths.clone(), config, secrets).map_err(e2s)?;
            reborn_worker::coordinated::change_url(&mut ctx, &url)
                .await
                .map_err(e2s)?;
            ctx.config
                .save(&paths.config_file)
                .map_err(|e| e.to_string())?;
            println!("✓ Coordinator address changed; the worker token was kept.");
        }
        Cmd::Coordinator {
            what: CoordCmd::Leave,
        } => {
            let mut ctx = WorkerContext::open(paths.clone(), config, secrets).map_err(e2s)?;
            reborn_worker::coordinated::leave(&mut ctx).map_err(e2s)?;
            ctx.config
                .save(&paths.config_file)
                .map_err(|e| e.to_string())?;
            println!("✓ Left coordinated mode.");
        }
        Cmd::Coordinator {
            what: CoordCmd::Nick { nick, clear },
        } => {
            if nick.is_none() && !clear {
                match &config.nick {
                    Some(n) => println!("{n}"),
                    None => println!("(no nick: set one to collaborate)"),
                }
                return Ok(());
            }
            if clear && config.coordinator.enabled && config.coordinator.url.is_some() {
                return Err(
                    "a nick is required while collaborating; change it instead of clearing it"
                        .into(),
                );
            }
            let mut config = config;
            config.nick = if clear {
                None
            } else {
                reborn_protocol::normalize_nick(nick.as_deref().unwrap_or(""))
                    .map_err(|e| e.to_string())?
            };
            config.save(&paths.config_file).map_err(|e| e.to_string())?;
            match &config.nick {
                Some(n) => println!("✓ Nick: {n} (shared the next time the worker runs)."),
                None => println!("✓ No nick: you appear as anonymous."),
            }
        }
        Cmd::Worker => {
            use std::sync::atomic::{AtomicBool, Ordering};
            // No anonymous collaborators: the coordinator must know who uploads.
            if config.nick.is_none() {
                return Err(
                    "a nick is required to collaborate: set it with `reborn coordinator nick <nick>`"
                        .into(),
                );
            }
            let auto_update = config.auto_update;
            let ctx = Arc::new(WorkerContext::open(paths, config, secrets).map_err(e2s)?);
            let client = Arc::new(reborn_worker::coordinated::client_for(&ctx).map_err(e2s)?);
            let stop = ctrl_c_token();
            let current_obs: Arc<tokio::sync::Mutex<Option<Arc<runner::RunObserver>>>> =
                Arc::default();
            let parked = Arc::new(AtomicBool::new(false));
            let updates = if let Ok(updater) =
                reborn_updater::Updater::new(reborn_updater::UpdaterConfig::for_component(
                    reborn_updater::Component::Cli,
                    env!("CARGO_PKG_VERSION"),
                    auto_update,
                )) {
                let updater = Arc::new(updater);
                let is_parked = Arc::clone(&parked);
                let hooks = reborn_worker::coordinated::UpdateHooks {
                    ready: Some(updater.update_ready_flag()),
                    wake: Some(updater.wake_handle()),
                    parked: Some(Arc::clone(&parked)),
                };
                updater.spawn_auto_loop(move || is_parked.load(Ordering::Acquire), stop.clone());
                hooks
            } else {
                Default::default()
            };
            println!("Worker running. Press Ctrl-C to stop (progress is saved).");
            reborn_worker::coordinated::run_loop_with_updates(
                ctx,
                client,
                stop,
                Default::default(),
                Some(current_obs),
                updates,
            )
            .await
            .map_err(e2s)?;
        }
        Cmd::Web { .. } => unreachable!("web is handled before CLI setup"),
        Cmd::Update { .. } => unreachable!("update is handled before CLI setup"),
        Cmd::Limits {
            download,
            upload,
            buffer,
        } => {
            if let Some(d) = download {
                config.limits.download = d;
            }
            if let Some(u) = upload {
                config.limits.upload = u;
            }
            if let Some(b) = buffer {
                config.limits.buffer_budget = b;
            }
            config.save(&paths.config_file).map_err(|e| e.to_string())?;
            println!(
                "download: {}  upload: {}  buffers: {}",
                config.limits.download, config.limits.upload, config.limits.buffer_budget
            );
        }
        Cmd::Schedule { what } => {
            use reborn_worker::schedule::{SchedulePolicy, Scheduler};
            let print_schedule = |cfg: &WorkerConfig, paths: &Paths| {
                let mut sched = Scheduler::load(cfg.schedule.clone(), &paths.counters_file());
                let avail = sched.availability_now();
                let p = &cfg.schedule;
                let windows = if p.allowed_windows.is_empty() {
                    "any".to_string()
                } else {
                    p.allowed_windows
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let days = if p.allowed_days.is_empty() {
                    "every day".to_string()
                } else {
                    p.allowed_days
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let fmt_sz =
                    |o: Option<ByteSize>| o.map_or_else(|| "none".to_string(), |b| b.to_string());
                let fmt_min =
                    |o: Option<u32>| o.map_or_else(|| "none".to_string(), |m| format!("{m} min"));
                println!("Windows:           {windows}");
                println!("Days:              {days}");
                println!(
                    "Timezone:          {}",
                    p.timezone.as_deref().unwrap_or("system")
                );
                println!("Daily upload:      {}", fmt_sz(p.daily_upload_limit));
                println!("Daily download:    {}", fmt_sz(p.daily_download_limit));
                println!("Stop after upload: {}", fmt_sz(p.stop_after_upload));
                println!(
                    "Max active / day:  {}",
                    fmt_min(p.max_active_minutes_per_day)
                );
                println!("Break after job:   {}", fmt_min(p.break_after_job_minutes));
                println!("Break after bytes: {}", fmt_sz(p.break_after_bytes));
                println!(
                    "Break after time:  {}",
                    fmt_min(p.break_after_active_minutes)
                );
                println!("Break length:      {}", fmt_min(p.break_minutes));
                println!(
                    "Usage today:       ↑ {}  ↓ {}  active {} min",
                    ByteSize(sched.counters.uploaded_today),
                    ByteSize(sched.counters.downloaded_today),
                    sched.counters.active_secs_today / 60
                );
                println!(
                    "Uploaded (cap):    {}",
                    ByteSize(sched.counters.uploaded_since_reset)
                );
                println!(
                    "Availability:      {}",
                    serde_json::to_string(&avail).unwrap()
                );
            };
            match what.unwrap_or(ScheduleCmd::Show) {
                ScheduleCmd::Show => {
                    print_schedule(&config, &paths);
                }
                ScheduleCmd::Set {
                    window,
                    clear_windows,
                    days,
                    clear_days,
                    timezone,
                    clear_timezone,
                    daily_upload,
                    daily_download,
                    stop_after_upload,
                    max_active_minutes,
                    break_after_job,
                    break_after_bytes,
                    break_after_active,
                    break_minutes,
                } => {
                    let s = &mut config.schedule;
                    if clear_windows {
                        s.allowed_windows.clear();
                    } else if !window.is_empty() {
                        s.allowed_windows = window;
                    }
                    if clear_days {
                        s.allowed_days.clear();
                    } else if let Some(d) = days {
                        let mut uniq = Vec::with_capacity(d.len());
                        for day in d {
                            if !uniq.contains(&day) {
                                uniq.push(day);
                            }
                        }
                        s.allowed_days = uniq;
                    }
                    if clear_timezone {
                        s.timezone = None;
                    } else if let Some(tz) = timezone {
                        s.timezone = Some(tz);
                    }
                    if let Some(v) = daily_upload {
                        s.daily_upload_limit = v.0;
                    }
                    if let Some(v) = daily_download {
                        s.daily_download_limit = v.0;
                    }
                    if let Some(v) = stop_after_upload {
                        s.stop_after_upload = v.0;
                    }
                    if let Some(m) = max_active_minutes {
                        s.max_active_minutes_per_day = (m > 0).then_some(m);
                    }
                    if let Some(m) = break_after_job {
                        s.break_after_job_minutes = (m > 0).then_some(m);
                    }
                    if let Some(v) = break_after_bytes {
                        s.break_after_bytes = v.0;
                    }
                    if let Some(m) = break_after_active {
                        s.break_after_active_minutes = (m > 0).then_some(m);
                    }
                    if let Some(m) = break_minutes {
                        s.break_minutes = (m > 0).then_some(m);
                    }
                    config.schedule.validate()?;
                    config.save(&paths.config_file).map_err(|e| e.to_string())?;
                    print_schedule(&config, &paths);
                }
                ScheduleCmd::ResetCap => {
                    let counters = paths.counters_file();
                    let mut sched = Scheduler::load(config.schedule.clone(), &counters);
                    let prev = sched.counters.uploaded_since_reset;
                    sched.reset_upload_cap();
                    sched.save(&counters).map_err(|e| e.to_string())?;
                    println!("✓ Total upload counter reset (was {}).", ByteSize(prev));
                }
                ScheduleCmd::SkipBreak => {
                    let counters = paths.counters_file();
                    let mut sched = Scheduler::load(config.schedule.clone(), &counters);
                    sched.skip_break();
                    sched.save(&counters).map_err(|e| e.to_string())?;
                    println!("✓ Active break cleared.");
                }
                ScheduleCmd::Clear => {
                    config.schedule = SchedulePolicy::default();
                    config.save(&paths.config_file).map_err(|e| e.to_string())?;
                    println!("✓ Schedule, quota and break rules cleared.");
                }
            }
        }
        Cmd::Transfer {
            links,
            random_names: _,
            max_download,
            max_upload,
            out,
            attempts,
            obfuscate,
            no_sanitize_media,
            sanitize_media,
            par2,
            par2_max_ram,
        } => {
            if links.is_empty() {
                return Err("give at least one link".into());
            }
            if let Some(d) = max_download {
                config.limits.download = d;
            }
            if let Some(u) = max_upload {
                config.limits.upload = u;
            }
            if out.is_some() {
                config.output_dir = out;
            }
            if let Some(p) = obfuscate {
                config.obfuscation.profile = p;
            }
            if no_sanitize_media {
                config.obfuscation.sanitize_media = false;
            } else if sanitize_media {
                config.obfuscation.sanitize_media = true;
            }
            if let Some(pct) = par2 {
                config.par2.redundancy_percent = pct;
            }
            if let Some(ram) = par2_max_ram {
                config.par2.max_ram_bytes = Some(ram.0);
            }
            config.par2.validate()?;
            let ctx = Arc::new(WorkerContext::open(paths, config, secrets).map_err(e2s)?);
            let control = TransferControl::new();
            {
                let c = control.clone();
                tokio::spawn(async move {
                    if tokio::signal::ctrl_c().await.is_ok() {
                        eprintln!(
                            "\nStopping… progress is saved; run the same command again to resume."
                        );
                        c.cancel();
                    }
                });
            }
            for link in links {
                let observer = Arc::new(runner::RunObserver::default());
                let reporter = spawn_reporter(Arc::clone(&observer));
                let r = ctx
                    .run_link(&link, &control, Some(observer), attempts)
                    .await;
                reporter.abort();
                eprintln!();
                match r {
                    Ok(r) => {
                        println!("✓ NZB:      {}", r.nzb_path.display());
                        println!(
                            "  Manifest: {} (private: keeps original names and SHA-256)",
                            r.manifest_path.display()
                        );
                        if r.outcome
                            .warnings
                            .iter()
                            .any(|w| w == reborn_transfer::naming::COLLISION_WARNING)
                        {
                            println!(
                                "  ⚠ Several files of the same type were published with random names. Some NZB clients\n    \
                                 (NZBGet 26.x with RenameAfterUnpack=yes) rename them all to the job name and overwrite\n    \
                                 them. Disable that option before downloading. See docs/compatibility.md."
                            );
                        }
                        if r.outcome
                            .warnings
                            .iter()
                            .any(|w| w == reborn_transfer::naming::PAR2_SKIPPED_WARNING)
                        {
                            println!(
                                "  ⚠ PAR 2.0 recovery was skipped for one or more files (resumed mid-file via HTTP Range\n    \
                                 or encoder fallback)."
                            );
                        }
                        if r.outcome
                            .warnings
                            .iter()
                            .any(|w| w == reborn_transfer::naming::PAR2_CAPPED_WARNING)
                        {
                            println!(
                                "  ⚠ PAR 2.0 redundancy was reduced or omitted for one or more files to stay within\n    \
                                 the configured --par2-max-ram ceiling."
                            );
                        }
                        for f in &r.outcome.files {
                            println!(
                                "  {}  {}  sha256={}",
                                f.record.original_name,
                                ByteSize(f.record.size),
                                f.record.sha256.as_deref().unwrap_or("?")
                            );
                        }
                    }
                    Err(e) if e.is_account_problem() => {
                        return Err(format!(
                            "{e}\nThe worker stopped. Check your account and run `reborn check`."
                        ));
                    }
                    Err(e) => return Err(e.to_string()),
                }
            }
        }
        Cmd::Download { nzb, out } => {
            let ctx = WorkerContext::open(paths, config, secrets).map_err(e2s)?;
            let nntp = ctx.nntp_config(ctx.profile().map_err(e2s)?).map_err(e2s)?;
            let bytes = std::fs::read(&nzb).map_err(|e| e.to_string())?;
            let parsed = reborn_nzb::Nzb::parse(&bytes).map_err(|e| e.to_string())?;
            std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            for (i, f) in parsed.files.iter().enumerate() {
                let tmp = out.join(format!(".reborn-download-{i}.part"));
                let mut file = tokio::fs::File::create(&tmp)
                    .await
                    .map_err(|e| e.to_string())?;
                let d = reborn_transfer::verify::download_file(&nntp, f, Some(&mut file))
                    .await
                    .map_err(|e| e.to_string())?;
                let name = reborn_transfer::naming::sanitize_file_name(&d.name);
                let name = if name.is_empty() {
                    format!("file-{i}")
                } else {
                    name
                };
                let target = out.join(&name);
                if target.exists() {
                    return Err(format!("{} already exists", target.display()));
                }
                std::fs::rename(&tmp, &target).map_err(|e| e.to_string())?;
                println!(
                    "✓ {}  {}  sha256={}",
                    target.display(),
                    ByteSize(d.size),
                    d.sha256
                );
            }
        }
        Cmd::Obfuscate {
            input,
            out,
            random_name,
        } => {
            let file_name = input
                .file_name()
                .and_then(|s| s.to_str())
                .ok_or_else(|| "invalid input filename".to_string())?;
            let target = if random_name {
                std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
                let id = reborn_core::ids::random_name_id();
                let name = reborn_transfer::naming::choose_publish_name(file_name, &id, 0, 1);
                out.join(name)
            } else {
                if let Some(parent) = out.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                out
            };
            let reader = std::fs::File::open(&input).map_err(|e| e.to_string())?;
            let tmp = target.with_extension(format!("part.{}", std::process::id()));
            let writer = std::fs::File::create(&tmp).map_err(|e| e.to_string())?;
            let seed = ObfuscationSeed::random();
            let (written, stats) = reborn_obfuscate::sanitize_reader_to_writer(
                std::io::BufReader::new(reader),
                std::io::BufWriter::new(writer),
                seed.media_uid(file_name),
            )
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp);
                e.to_string()
            })?;
            std::fs::rename(&tmp, &target).map_err(|e| e.to_string())?;
            println!("✓ {}  ({})", target.display(), ByteSize(written));
            if stats.detected_mkv {
                println!(
                    "  MKV sanitized: info={}  tags={}  voided={}  uid_replaced={}",
                    stats.info_sanitized,
                    stats.tags_sanitized,
                    stats.elements_voided,
                    stats.uid_replaced
                );
            } else if stats.detected_mp4 {
                println!(
                    "  MP4 sanitized: boxes_cleared={}  bytes_cleared={}",
                    stats.mp4_boxes_cleared,
                    ByteSize(stats.mp4_bytes_cleared)
                );
            } else {
                println!("  Non-MKV/MP4 container: copied untouched (passthrough).");
            }
        }
        Cmd::Restore { manifest, dir } => {
            let m: reborn_transfer::naming::Manifest =
                serde_json::from_slice(&std::fs::read(&manifest).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            let r = reborn_transfer::restore::restore_names(&dir, &m)
                .await
                .map_err(|e| e.to_string())?;
            for (name, status) in r.results {
                println!("{name}: {status:?}");
            }
        }
        Cmd::Rescue {
            paths: inputs,
            from,
            to,
            connections,
            group,
            max_segments,
            dry_run,
            no_verify,
        } => {
            let ctx = WorkerContext::open(paths, config, secrets).map_err(e2s)?;
            run_rescue(
                &ctx,
                RescueArgs {
                    inputs,
                    from,
                    to,
                    connections,
                    group,
                    max_segments,
                    dry_run,
                    no_verify,
                },
            )
            .await?;
        }
    }
    Ok(())
}

fn spawn_reporter(observer: Arc<runner::RunObserver>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut last = (0u64, 0u64);
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            let t = observer.totals();
            let pct = if t.total_bytes > 0 {
                t.bytes_confirmed as f64 * 100.0 / t.total_bytes as f64
            } else {
                0.0
            };
            eprint!(
                "\r{pct:5.1}%  {} / {}  ↓ {}  ↑ {}      ",
                ByteSize(t.bytes_confirmed),
                ByteSize(t.total_bytes),
                ByteRate(t.bytes_downloaded.saturating_sub(last.0) / 2),
                ByteRate(t.bytes_uploaded.saturating_sub(last.1) / 2)
            );
            last = (t.bytes_downloaded, t.bytes_uploaded);
        }
    })
}

async fn probe(ctx: &WorkerContext, link: &str, full: bool, limit_mb: u64) -> Result<(), String> {
    use futures::StreamExt;
    use reborn_core::ResumableSha256;
    use reborn_worker::runner::WorkerError;
    let e2s = |e: WorkerError| e.to_string();
    let provider = ctx.alldebrid().map_err(e2s)?;
    let resolved = reborn_worker::runner::resolve_link(&provider, link)
        .await
        .map_err(e2s)?;
    println!(
        "provider: alldebrid · files: {} · source id: {}",
        resolved.files.len(),
        resolved.source_id.as_deref().unwrap_or("-")
    );
    let cap: u64 = if full {
        u64::MAX
    } else {
        limit_mb.max(1) * 1_000_000
    };
    let rss = || {
        memory_stats::memory_stats()
            .map(|m| m.physical_mem as u64)
            .unwrap_or(0)
    };
    let base_rss = rss();
    for (i, f) in resolved.files.iter().enumerate() {
        println!(
            "\n[{}] {}  {}",
            i + 1,
            f.name,
            f.size
                .map(|s| ByteSize(s).to_string())
                .unwrap_or("?".into())
        );
        let src = reborn_worker::runner::open_source(&provider, &resolved, i)
            .await
            .map_err(e2s)?;
        // Name as reported by each source (the URL itself is never printed).
        let unlock_name = match &f.source_file_id {
            Some(l) => provider
                .client()
                .download_url(l)
                .await
                .ok()
                .and_then(|(_, u)| u.filename),
            None => None,
        };
        let start = std::time::Instant::now();
        let mut opened = src.open(0).await.map_err(|e| e.to_string())?;
        println!(
            "    range support advertised: {} · etag: {}",
            opened.range_supported,
            opened.validators.etag.is_some()
        );
        let show = |n: &Option<String>| n.clone().map_or("-".to_string(), |n| format!("{n:?}"));
        println!("    name · link/infos:          {:?}", f.name);
        println!("    name · link/unlock:         {}", show(&unlock_name));
        println!(
            "    name · Content-Disposition: {}",
            show(&opened.name_hints.content_disposition)
        );
        println!(
            "    name · URL path:            {}",
            show(&opened.name_hints.url_path)
        );
        let mut sha = ResumableSha256::new();
        let mut peak = 0u64;
        let mut mid_bytes: Option<Vec<u8>> = None;
        let size = f.size.unwrap_or(0);
        // Range check point: inside the part we download.
        let mid = (size / 2).min(cap / 2);
        let mut pos = 0u64;
        while pos < cap {
            let Some(chunk) = opened.stream.next().await else {
                break;
            };
            let chunk = chunk.map_err(|e| e.to_string())?;
            ctx.limits.download.acquire(chunk.len() as u64).await;
            // keep 64 KiB at the midpoint to compare with a ranged request
            if mid_bytes.is_none() && pos + chunk.len() as u64 > mid && mid >= pos && mid < cap {
                let off = (mid - pos) as usize;
                let mut v = chunk[off..].to_vec();
                v.truncate(65_536);
                mid_bytes = Some(v);
            }
            let take = ((cap - pos) as usize).min(chunk.len());
            sha.update(&chunk[..take]);
            pos += take as u64;
            peak = peak.max(rss());
        }
        let secs = start.elapsed().as_secs_f64().max(0.001);
        let complete = size > 0 && pos == size;
        println!(
            "    downloaded {} in {:.1}s → {}/s · peak RSS +{} MB",
            ByteSize(pos),
            secs,
            ByteSize((pos as f64 / secs) as u64),
            peak.saturating_sub(base_rss) / 1_000_000
        );
        if complete {
            println!("    sha256 {}", sha.finalize_hex());
        } else {
            println!(
                "    sha256 (first {}) {}  — use --full for the whole file",
                ByteSize(pos),
                sha.finalize_hex()
            );
        }
        drop(opened);
        // Range check: reopen at the midpoint and compare bytes.
        if let Some(expect) = mid_bytes {
            match src.open(mid).await {
                Ok(mut o) if o.start_offset == mid => {
                    let mut got = Vec::new();
                    while got.len() < expect.len() {
                        match o.stream.next().await {
                            Some(Ok(c)) => got.extend_from_slice(&c),
                            _ => break,
                        }
                    }
                    got.truncate(expect.len());
                    println!(
                        "    range resume at {}: {}",
                        ByteSize(mid),
                        if got == expect {
                            "OK (bytes match)"
                        } else {
                            "MISMATCH"
                        }
                    );
                }
                Ok(_) => println!("    range resume: not supported (server restarted from 0)"),
                Err(e) => println!("    range resume: error {e}"),
            }
        }
    }
    Ok(())
}

struct RescueArgs {
    inputs: Vec<PathBuf>,
    from: String,
    to: String,
    connections: Option<usize>,
    group: Option<Vec<String>>,
    max_segments: usize,
    dry_run: bool,
    no_verify: bool,
}

fn collect_nzb_paths(inputs: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
    let mut out = Vec::new();
    for p in inputs {
        if p.is_dir() {
            let mut dir_entries = Vec::new();
            let rd = std::fs::read_dir(p)
                .map_err(|e| format!("cannot read directory {}: {e}", p.display()))?;
            for entry in rd {
                let path = entry.map_err(|e| e.to_string())?.path();
                if path.is_file()
                    && path
                        .extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|e| e.eq_ignore_ascii_case("nzb"))
                {
                    dir_entries.push(path);
                }
            }
            dir_entries.sort();
            out.extend(dir_entries);
        } else {
            out.push(p.clone());
        }
    }
    if out.is_empty() {
        return Err("no .nzb files found in the given path(s)".into());
    }
    Ok(out)
}

async fn run_rescue(ctx: &WorkerContext, args: RescueArgs) -> Result<(), String> {
    let find_profile = |name: &str| -> Result<&UsenetProfile, String> {
        ctx.config
            .usenet_profiles
            .iter()
            .find(|p| p.name == name)
            .ok_or_else(|| {
                let names: Vec<&str> = ctx
                    .config
                    .usenet_profiles
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect();
                if names.is_empty() {
                    format!(
                        "Usenet profile '{name}' not found (no profiles configured; run `reborn setup usenet`)"
                    )
                } else {
                    format!(
                        "Usenet profile '{name}' not found (available: {})",
                        names.join(", ")
                    )
                }
            })
    };
    let from_profile = find_profile(&args.from)?;
    let to_profile = find_profile(&args.to)?;
    if from_profile.same_account(to_profile) {
        return Err("`--from` and `--to` point to the same Usenet account".into());
    }
    let e2s = |e: reborn_worker::WorkerError| e.to_string();
    let source_nntp = ctx.nntp_config(from_profile).map_err(e2s)?;
    let target_nntp = ctx.nntp_config(to_profile).map_err(e2s)?;
    let max_allowed = from_profile
        .connections()
        .min(to_profile.connections())
        .max(1);
    let connections = match args.connections {
        Some(c) => {
            let requested = c.max(1);
            if requested > max_allowed {
                eprintln!(
                    "warning: --connections {requested} exceeds profile limit ({max_allowed}); \
                     capping to {max_allowed}"
                );
                max_allowed
            } else {
                requested
            }
        }
        None => max_allowed.min(8),
    };
    if let Some(groups) = &args.group {
        if groups.is_empty() {
            return Err("at least one newsgroup is required".into());
        }
        if let Some(bad) = groups.iter().find(|g| !reborn_nzb::validate_group(g)) {
            return Err(format!("invalid newsgroup '{bad}'"));
        }
    }
    let nzb_paths = collect_nzb_paths(&args.inputs)?;
    let rescue_cfg = reborn_transfer::rescue::RescueConfig {
        connections,
        dry_run: args.dry_run,
        newsgroups: args.group,
        max_segments: (args.max_segments > 0).then_some(args.max_segments),
        verify_after_post: !args.no_verify,
        ..Default::default()
    };
    let cancel = ctrl_c_token();

    let mut total_complete = 0usize;
    let mut total_incomplete = 0usize;
    let mut total_failed = 0usize;
    let mut total_posted = 0usize;
    let mut total_verified = 0usize;
    let mut total_bytes = 0u64;
    let mut any_id_not_preserved = false;

    for path in &nzb_paths {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let bytes = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                total_failed += 1;
                println!("✗ {}  read error: {e}", path.display());
                continue;
            }
        };
        let nzb = match reborn_nzb::Nzb::parse(&bytes) {
            Ok(n) => n,
            Err(e) => {
                total_failed += 1;
                println!("✗ {}  invalid NZB: {e}", path.display());
                continue;
            }
        };
        match reborn_transfer::rescue::rescue_nzb(
            &nzb,
            &source_nntp,
            &target_nntp,
            &rescue_cfg,
            cancel.clone(),
        )
        .await
        {
            Ok(o) => {
                total_posted += o.posted;
                total_verified += o.verified_on_target;
                total_bytes += o.bytes_transferred;
                if o.message_id_not_preserved > 0 {
                    any_id_not_preserved = true;
                }
                if o.missing_on_target == 0 {
                    total_complete += 1;
                    println!(
                        "✓ {}  already complete ({}/{} segments)",
                        path.display(),
                        o.already_present,
                        o.total_segments
                    );
                } else if o.dry_run {
                    total_incomplete += 1;
                    println!(
                        "• {}  missing {}/{} on '{}' (found {} on '{}', {} missing on both)",
                        path.display(),
                        o.missing_on_target,
                        o.total_segments,
                        args.to,
                        o.found_on_source,
                        args.from,
                        o.missing_on_source
                    );
                } else if o.is_complete() {
                    total_complete += 1;
                    let verify_note = if o.verify_after_post {
                        format!("verified={}", o.verified_on_target)
                    } else {
                        "verified=skipped".into()
                    };
                    println!(
                        "✓ {}  rescued {}/{} missing segments ({}, {verify_note})",
                        path.display(),
                        o.posted,
                        o.missing_on_target,
                        ByteSize(o.bytes_transferred),
                    );
                } else {
                    total_incomplete += 1;
                    println!(
                        "⚠ {}  missing={} posted={} verified={} id_not_preserved={} missing_on_source={} failed={}",
                        path.display(),
                        o.missing_on_target,
                        o.posted,
                        o.verified_on_target,
                        o.message_id_not_preserved,
                        o.missing_on_source,
                        o.failed
                    );
                }
            }
            Err(reborn_transfer::rescue::RescueError::Cancelled) => {
                return Err("cancelled".into());
            }
            Err(reborn_transfer::rescue::RescueError::TooManyMissing { missing, limit }) => {
                total_incomplete += 1;
                println!(
                    "⚠ {}  skipped: {missing} missing segments exceeds --max-segments {limit}",
                    path.display()
                );
            }
            Err(e) => {
                total_failed += 1;
                println!(
                    "✗ {}  error: {}",
                    path.display(),
                    reborn_core::redact(&e.to_string())
                );
            }
        }
    }

    if nzb_paths.len() > 1 {
        println!(
            "Summary: {} NZB(s) — {} complete, {} incomplete, {} failed · {} segments posted ({} verified, {})",
            nzb_paths.len(),
            total_complete,
            total_incomplete,
            total_failed,
            total_posted,
            total_verified,
            ByteSize(total_bytes)
        );
    }
    if any_id_not_preserved {
        eprintln!(
            "warning: '{}' accepted POST (240) but did not serve the original Message-ID on STAT; \
             this provider may rewrite Message-IDs on POST — try another posting backbone that preserves them.",
            args.to
        );
    }
    match (total_incomplete, total_failed) {
        (0, 0) => Ok(()),
        (inc, 0) => Err(format!("{inc} NZB(s) incomplete")),
        (0, fail) => Err(format!("{fail} NZB(s) failed")),
        (inc, fail) => Err(format!("{inc} NZB(s) incomplete, {fail} failed")),
    }
}

fn ctrl_c_token() -> tokio_util::sync::CancellationToken {
    let t = tokio_util::sync::CancellationToken::new();
    let t2 = t.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("\nStopping…");
            t2.cancel();
        }
    });
    t
}

async fn run_update(check_only: bool, action: Option<&UpdateAction>) -> Result<(), String> {
    if let Some(act) = action {
        match act {
            UpdateAction::Keygen => {
                let kp = reborn_updater::crypto::generate_keypair()?;
                println!("REBORN_UPDATE_PUBKEY={}", kp.public_key_hex);
                println!("REBORN_SIGNING_KEY={}", kp.private_key_pkcs8_hex);
                return Ok(());
            }
            UpdateAction::Sign {
                target,
                version,
                sha256,
                member,
            } => {
                let key = std::env::var("REBORN_SIGNING_KEY").map_err(|_| {
                    "REBORN_SIGNING_KEY environment variable is required".to_string()
                })?;
                let sig = match member.as_deref() {
                    Some(m) => reborn_updater::crypto::sign_archive_artifact(
                        &key, target, version, m, sha256,
                    )?,
                    None => reborn_updater::crypto::sign_artifact(&key, target, version, sha256)?,
                };
                println!("{sig}");
                return Ok(());
            }
        }
    }

    let updater = reborn_updater::Updater::new(reborn_updater::UpdaterConfig::for_component(
        reborn_updater::Component::Cli,
        env!("CARGO_PKG_VERSION"),
        true,
    ))
    .map_err(|e| e.to_string())?;
    let status = updater.check_now().await.map_err(|e| e.to_string())?;
    match status.state {
        reborn_updater::UpdateState::UpToDate => {
            println!("reborn {} is already up to date.", status.current_version);
            Ok(())
        }
        reborn_updater::UpdateState::Available | reborn_updater::UpdateState::ReadyToRestart => {
            let latest = status.latest_version.as_deref().unwrap_or("unknown");
            println!("Update available: {} -> {}", status.current_version, latest);
            if check_only {
                if let Some(url) = &status.release_url {
                    println!("Release: {url}");
                }
                return Ok(());
            }
            if !status.can_self_update {
                let why = status
                    .cannot_update_reason
                    .as_deref()
                    .unwrap_or("cannot replace binary");
                return Err(format!(
                    "cannot self-update ({why}); download manually from {}",
                    status.release_url.as_deref().unwrap_or("GitHub Releases")
                ));
            }
            println!("Downloading and verifying {latest}…");
            let staged = updater
                .download_and_stage()
                .await
                .map_err(|e| e.to_string())?;
            match &updater.install_info().strategy {
                reborn_updater::InstallStrategy::ReplaceBinary { target_path } => {
                    reborn_updater::install::replace_binary_on_disk(&staged, target_path)
                        .map_err(|e| e.to_string())?;
                    println!("Updated to {latest}.");
                    Ok(())
                }
                strategy => reborn_updater::install::apply_and_restart(strategy, &staged)
                    .map_err(|e| e.to_string()),
            }
        }
        other => Err(format!("unexpected update state: {other:?}")),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("REBORN_LOG")
                .unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {}", reborn_core::redact(&e));
            ExitCode::FAILURE
        }
    }
}
