//! Unprivileged tenant admission and durable relay ownership.

pub mod billing;
pub mod broker;
pub mod capacity;
pub mod claim_log;
pub mod closure;
pub mod config;
pub mod enroll;
pub mod helper;
pub mod ingress;
pub mod jobs;
pub mod journal;
pub mod local_runner;
mod lost_diagnostics;
pub mod metrics;
mod relay;
#[cfg(unix)]
mod replay;
#[cfg(unix)]
pub mod sandbox;
pub mod server;
pub mod state;
pub mod store;
pub mod tls;
#[cfg(windows)]
pub mod windows_state;
pub mod wire;

#[cfg(test)]
extern crate self as motor_host;
#[cfg(test)]
mod test_logs;
#[cfg(test)]
#[cfg(unix)]
#[path = "../tests/it/mod.rs"]
mod tests;
#[cfg(test)]
#[cfg(windows)]
#[path = "../tests/it/windows_service.rs"]
mod windows_service_tests;
