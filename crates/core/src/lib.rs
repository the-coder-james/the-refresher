//! Core of ios-app-auto-refresher.
//!
//! Everything the CLI and the desktop app share lives here: the app registry,
//! stack detection, the build/sign/install pipeline, expiry tracking,
//! scheduling and notifications. Front-ends only parse input and render
//! [`refresh::Reporter`] events.

pub mod artifacts;
pub mod autostart;
pub mod build;
pub mod config;
pub mod detect;
pub mod device;
pub mod doctor;
pub mod exec;
pub mod fingerprint;
pub mod lock;
pub mod notify;
pub mod paths;
pub mod phone;
pub mod provision;
pub mod refresh;
pub mod schedule;
pub mod state;
pub mod team;
pub mod util;

pub use refresher_appleid as appleid;

pub use config::{AppEntry, AppKind, Config, Global};
pub use paths::Paths;
pub use refresh::{Action, AppOutcome, RefreshOptions, Reporter};
pub use state::State;
