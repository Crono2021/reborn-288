use reborn_core::ByteSize;
use reborn_nzb::{Nzb, NzbFile, Segment};
use reborn_testkit::nntp_server::{MockNntp, MockNntpConfig, StoredArticle};
use reborn_worker::config::{UsenetProfile, UsenetRole};
use reborn_worker::secrets::{EnvSecretStore, names};
use reborn_worker::{Paths, WorkerConfig};
use std::path::Path;
use std::process::Output;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::process::Command;

fn cli(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_reborn"));
    cmd.kill_on_drop(true)
        .env("REBORN_HOME", home)
        .env("REBORN_NO_AUTO_UPDATE", "1");
    cmd
}

async fn run(mut cmd: Command) -> Output {
    tokio::time::timeout(Duration::from_secs(30), cmd.output())
        .await
        .expect("reborn CLI timed out")
        .unwrap()
}

fn profile(name: &str, port: u16, role: UsenetRole) -> UsenetProfile {
    UsenetProfile {
        name: name.into(),
        host: "127.0.0.1".into(),
        port,
        tls: false,
        username: Some("user".into()),
        max_connections: 4,
        usage_percent: 100,
        newsgroups: vec!["alt.binaries.test".into()],
        segment_size: ByteSize(700 * 1024),
        ca_pem: None,
        role: Some(role),
        enabled: true,
    }
}

fn insert_article(server: &MockNntp, id: &str, body: &[u8]) {
    server.state.articles.lock().unwrap().insert(
        id.to_string(),
        StoredArticle {
            headers: format!(
                "From: p <p@mock.invalid>\r\nNewsgroups: alt.binaries.test\r\nSubject: s\r\nMessage-ID: <{id}>"
            ),
            body: Some(body.to_vec()),
            part_crc32: None,
            part_offset: None,
            part_len: None,
        },
    );
}

#[tokio::test]
async fn rescue_cli_rescues_directory_of_nzbs_and_supports_dry_run() {
    let source = MockNntp::start(MockNntpConfig::default()).await;
    let target = MockNntp::start(MockNntpConfig::default()).await;

    let home = tempfile::tempdir().unwrap();
    let paths = Paths::under(home.path());
    let cfg = WorkerConfig {
        usenet_profiles: vec![
            profile("viper", source.addr.port(), UsenetRole::Upload),
            profile("omicron", target.addr.port(), UsenetRole::Both),
        ],
        active_usenet_profile: Some("viper".into()),
        ..WorkerConfig::default()
    };
    cfg.save(&paths.config_file).unwrap();

    // Seed 3 segments on source; target misses segment 2.
    let ids = [
        "cli-rescue-1@mock.invalid",
        "cli-rescue-2@mock.invalid",
        "cli-rescue-3@mock.invalid",
    ];
    for id in ids {
        insert_article(&source, id, b"plain article payload\r\n");
    }
    insert_article(&target, ids[0], b"plain article payload\r\n");
    insert_article(&target, ids[2], b"plain article payload\r\n");

    let nzb = Nzb {
        meta: vec![],
        files: vec![NzbFile {
            poster: "p <p@mock.invalid>".into(),
            date: 1_700_000_000,
            subject: "\"sample.nfo\" (1/3)".into(),
            groups: vec!["alt.binaries.test".into()],
            segments: ids
                .iter()
                .enumerate()
                .map(|(i, id)| Segment {
                    number: i as u32 + 1,
                    bytes: 23,
                    message_id: (*id).into(),
                })
                .collect(),
        }],
    };
    let nzb_dir = home.path().join("bad-nzbs");
    std::fs::create_dir_all(&nzb_dir).unwrap();
    std::fs::write(nzb_dir.join("movie.nzb"), nzb.to_xml().unwrap()).unwrap();

    let src_env = EnvSecretStore::var_name(&names::usenet_password("viper"));
    let dst_env = EnvSecretStore::var_name(&names::usenet_password("omicron"));

    // 1. Dry-run reports 1 missing on target and 1 found on source without posting.
    let mut dry = cli(home.path());
    dry.env(&src_env, "pass").env(&dst_env, "pass").args([
        "rescue",
        nzb_dir.to_str().unwrap(),
        "--from",
        "viper",
        "--to",
        "omicron",
        "--dry-run",
    ]);
    let out = run(dry).await;
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("missing 1/3"), "{stdout}");
    assert_eq!(target.state.posts_received.load(Ordering::SeqCst), 0);

    // 2. Real rescue posts only the missing segment and confirms it on target.
    let mut real = cli(home.path());
    real.env(&src_env, "pass").env(&dst_env, "pass").args([
        "rescue",
        nzb_dir.to_str().unwrap(),
        "--from",
        "viper",
        "--to",
        "omicron",
    ]);
    let out = run(real).await;
    assert!(
        out.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("rescued 1/1"), "{stdout}");
    assert!(target.article(ids[1]).is_some());

    // 3. Re-running reports already complete and posts nothing further.
    let mut again = cli(home.path());
    again.env(&src_env, "pass").env(&dst_env, "pass").args([
        "rescue",
        nzb_dir.to_str().unwrap(),
        "--from",
        "viper",
        "--to",
        "omicron",
    ]);
    let out = run(again).await;
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("already complete (3/3 segments)"),
        "{stdout}"
    );
    assert_eq!(target.state.posts_accepted.load(Ordering::SeqCst), 1);

    // 4. Rejects rescuing from a profile onto itself.
    let mut same = cli(home.path());
    same.env(&src_env, "pass").args([
        "rescue",
        nzb_dir.to_str().unwrap(),
        "--from",
        "viper",
        "--to",
        "viper",
    ]);
    let out = run(same).await;
    assert!(!out.status.success());
}
