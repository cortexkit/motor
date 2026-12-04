//! Client-side executor. Submitted commands only ever reach the remote runner;
//! transport loss after submission is recovered by attach, never by rerunning.
mod agent;
mod agent_route;
#[cfg(test)]
mod allocation_tests;
#[cfg(feature = "bench-client")]
pub mod benchmark;
pub mod cli;
mod config;
mod default_tip;
mod diagnostics;
mod engram_catalog;
mod git_dependency_cache;
mod health_cache;
mod hosted;
mod hosted_salt;
pub mod logging;
mod managed_settings;
pub mod module;
mod motor;
mod return_paths;
mod snapshot;
mod storage;
pub use return_paths::ReturnOptions;
mod transport;
pub mod vault;
mod wsl;

pub use config::{BrokerTokenSource, Config, DevConfig, MacosRunner, WindowsRunner};
pub use hosted::account::AccountTokens;
pub use hosted::{BillingStatus, HostedJobState};
pub use managed_settings::check_file as check_settings_file;
pub use motor::{JobStream, Motor};
pub use transport::{Connector, Duplex, SshConnector};
pub use transport::{RUNNER_CREDENTIAL_CATEGORY, RUNNER_CREDENTIAL_ID};

pub use motor_protocol::allowed_env;

mod direct_secret;
#[cfg(test)]
mod macos_tests;
#[cfg(test)]
#[path = "../tests/it/mod.rs"]
mod tests;
