//! Host-side launcher primitives for running Goose inside a Tart VM.
//!
//! This crate is an intentionally narrow spike. Goose and its writable tools
//! run inside Tart. Inference either calls a provider API from the guest or
//! reaches an experimental guarded Codex/Claude adapter on the macOS host.
//! The direct API path passed a live spike; the host-CLI path is research-only.

mod bridge;
mod config;
mod plan;
mod runner;

pub use bridge::{run_guest_proxy, run_toolshim_noop_server, BridgeError};
pub use config::{
    ApiProvider, ConfigError, GooseBinary, HostCliRuntime, InferenceConfig, SandboxConfig,
    ValidatedConfig,
};
pub use plan::{LaunchPlan, PlanAction, PlanReadiness, StdinSource};
pub use runner::{run, RunError};
