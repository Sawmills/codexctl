pub(crate) mod alias_suggest;
pub(crate) mod ansi;
pub mod api;
#[cfg(feature = "central-prototype")]
pub mod central;
mod cli;
pub(crate) mod codex_args;
mod commands;
pub mod config;
pub(crate) mod daemon;
#[cfg(feature = "central-prototype")]
mod outcomes;
pub mod profile;
#[cfg(feature = "central-prototype")]
pub mod relay;
pub(crate) mod state_cap;
pub mod status_format;
pub mod status_json;
pub mod status_pace;
pub(crate) mod statusline;
pub mod store;

pub use cli::run_cli;

/// Acquire a `std::sync::Mutex` without cascading a panic from another task
/// into a server-wide poisoning crash.
#[cfg(feature = "central-prototype")]
pub(crate) fn lock_unpoisoned<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(feature = "central-prototype")]
pub(crate) trait MutexExt<T> {
    fn lock_unpoisoned(&self) -> std::sync::MutexGuard<'_, T>;
}

#[cfg(feature = "central-prototype")]
impl<T> MutexExt<T> for std::sync::Mutex<T> {
    fn lock_unpoisoned(&self) -> std::sync::MutexGuard<'_, T> {
        lock_unpoisoned(self)
    }
}

/// Models allowed in central relay capacity metric labels. Unknown models use `other`.
#[cfg(feature = "central-prototype")]
pub(crate) const RELAY_KNOWN_MODELS: &[&str] = &[
    "gpt-5",
    "gpt-5.1",
    "gpt-5.2",
    "gpt-5.3",
    "gpt-5.4",
    "gpt-5.5",
    "gpt-6",
    "gpt-6.1",
    // Preserve the model label when reading stored relay evidence.
    "gpt-6.1-sol",
    "gpt-6.2-sol",
    "gpt-6-astra",
    "gpt-6-luna",
    "gpt-6-sol",
];
