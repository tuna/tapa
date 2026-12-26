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
    let value = std::env::var(name).ok()?;
    let trimmed = value.trim();
    match trimmed.len() {
        0 => None,
        n if n == value.len() => Some(value),
        _ => Some(trimmed.to_owned()),
    }
}
