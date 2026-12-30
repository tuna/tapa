use std::ffi::OsString;

pub mod config;
pub mod control;
pub mod env;
pub mod mmap_segment;
pub mod queue;

pub use mmap_segment::MmapSegment;
pub use queue::SharedMemoryQueue;

/// Parse an environment variable as a boolean flag.
///
/// Returns `true` for `"1"`, `"true"`, `"TRUE"`, `"yes"`, `"YES"`;
/// `false` for everything else (including unset).
pub fn env_bool(name: &str) -> bool {
    std::env::var(name).is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "yes" | "YES"))
}

/// Read an environment variable, returning `None` if unset, empty, or
/// whitespace-only.
pub fn env_non_empty(name: &str) -> Option<String> {
    env_non_empty_os(name)?.into_string().ok()
}

/// Trim text like [`env_non_empty`]. Preserve native paths that are not UTF-8.
pub fn env_non_empty_os(name: &str) -> Option<OsString> {
    let value = std::env::var_os(name)?;
    match value.to_str().map(str::trim) {
        Some("") => None,
        Some(trimmed) if trimmed.len() != value.len() => Some(trimmed.into()),
        _ => Some(value),
    }
}
