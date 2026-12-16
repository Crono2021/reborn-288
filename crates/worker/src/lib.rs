//! Worker runtime shared by the CLI, the desktop app and the Docker image.
//!
//! * [`config`]: non-secret settings (JSON, owner-only permissions).
//! * [`secrets`]: OS keyring, environment and explicitly selected secret files.
//! * [`schedule`]: breaks, daily quotas, allowed hours (persisted counters).
//! * [`runner`]: standalone transfers (link → NZB + private manifest).

pub mod config;
pub mod coordinated;
pub(crate) mod direct_download;
pub mod local_remote;
pub mod local_upload;
pub mod nzb_source;
pub mod replica;
pub mod requests;
pub mod retention;
pub mod runner;
pub mod schedule;
pub mod secrets;
pub mod service;
pub mod status;

pub use config::{
    NetworkSettings, Paths, ProviderProxy, ProxyProvider, UsenetProfile, WorkerConfig,
};
pub use runner::{ProxyCheck, WorkerContext, WorkerError};
