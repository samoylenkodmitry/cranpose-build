//! Local cross-platform builds with explicit toolchains and owned subprocesses.
pub mod config;
#[cfg(feature = "dev")]
pub mod dev;
pub mod download;
pub mod early_request;
pub mod engine;
pub mod first_screen_code;
pub mod function_order;
pub mod github;
mod linux_link;
pub mod page_scripts;
pub mod platform;
pub mod process;
pub mod project;
pub mod shader_inventory;
pub mod shader_manifest;
pub mod tools;
pub mod web;

pub use config::{Config, Request};
#[cfg(feature = "dev")]
pub use dev::DevRequest;
pub use engine::{Artifact, Event, build, plan, run};
pub use platform::{Host, Platform};
pub use process::Cancellation;
