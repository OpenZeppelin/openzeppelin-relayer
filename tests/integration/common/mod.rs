//! Common utilities and helpers for integration tests

pub mod anvil;
pub mod client;
pub mod confirmation;
pub mod context;
pub mod evm_helpers;
pub mod logging;
pub mod network_selection;
pub mod registry;
pub mod scenario;
pub mod servers;

/// Whether a missing prerequisite (relayer down, plugin not configured, no relayer
/// for a network) fails the test. On by default, so a green run means the tests ran.
/// Set `STRICT_E2E=false` to skip instead.
pub fn strict_e2e_enabled() -> bool {
    std::env::var("STRICT_E2E")
        .map(|v| !matches!(v.to_lowercase().as_str(), "0" | "false" | "no" | "off"))
        .unwrap_or(true)
}

/// Reports a missing prerequisite: panics in strict mode, otherwise logs the skip.
/// Callers return right after it.
#[track_caller]
pub fn missing_prerequisite(what: &str) {
    if strict_e2e_enabled() {
        panic!("{what} (set STRICT_E2E=false to skip)");
    }
    eprintln!("SKIPPED: {what}");
}
