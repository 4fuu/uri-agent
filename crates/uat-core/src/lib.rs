#[cfg(feature = "acp")]
pub mod acp;
#[cfg(feature = "agent")]
pub mod agent;
mod atomic_file;
#[cfg(feature = "serve")]
pub mod auth;
pub mod builtins;
#[cfg(feature = "model")]
pub mod catalog;
#[cfg(feature = "code-exec")]
pub mod code_exec;
#[cfg(feature = "model")]
pub mod config;
pub mod context_block;
pub mod context_meter;
pub mod environment;
#[cfg(feature = "agent")]
pub mod execute;
mod image_processing;
pub mod model;
#[cfg(feature = "model")]
pub mod oauth;
pub mod plugin;
pub mod prelude;
mod process;
pub mod prompts;
#[cfg(feature = "agent")]
pub mod remote;
#[cfg(feature = "cli")]
pub mod repl;
#[cfg(feature = "retrieval")]
mod retrieval;
#[cfg(feature = "agent")]
pub mod runtime;
#[cfg(feature = "serve")]
pub mod serve;
#[cfg(feature = "agent")]
pub mod session;
#[cfg(all(test, feature = "model"))]
mod test_http;
mod tool_download;
pub mod tools;
pub mod types;

/// Lowercase hexadecimal encoding for digest and checksum bytes.
pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}
