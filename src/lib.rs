pub(crate) mod alias_suggest;
pub mod ansi;
pub mod api;
#[cfg(feature = "central-prototype")]
pub mod central;
pub mod codex_args;
pub mod config;
pub mod daemon;
#[cfg(feature = "central-prototype")]
mod outcomes;
pub mod profile;
#[cfg(feature = "central-prototype")]
pub mod relay;
pub mod state_cap;
pub mod status_format;
pub mod status_json;
pub mod status_pace;
pub mod statusline;
pub mod store;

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
