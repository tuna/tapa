//! Small shared helpers.

use std::path::PathBuf;

use camino::Utf8PathBuf;
use tapa_ir::ClockPeriod;

use crate::error::CliError;

/// Single-quote an argument unless it is made only of characters every shell
/// leaves alone.
pub fn shell_quote(arg: &str) -> String {
    let safe = !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_=+:,./@".contains(c));
    if safe {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', r"'\''"))
    }
}

/// Parse a synthesis target in decimal nanoseconds.
pub fn parse_clock_period(value: &str) -> Result<ClockPeriod, tapa_ir::clock::ClockPeriodError> {
    ClockPeriod::from_nanoseconds_str(value)?.require_target()
}

/// Convert a path to a [`Utf8PathBuf`] via a lossy conversion. The
/// synth/pack paths all originate from TAPA-controlled directories, so
/// the lossy branch is a last resort rather than a real data path.
pub fn utf8(p: impl AsRef<std::path::Path>) -> Utf8PathBuf {
    Utf8PathBuf::from(p.as_ref().to_string_lossy().into_owned())
}

/// Regular files in walk order. Prune excluded directories before
/// descending, and report traversal errors to the caller.
pub fn regular_files(
    root: impl AsRef<std::path::Path>,
    include: impl Fn(&walkdir::DirEntry) -> bool,
) -> impl Iterator<Item = std::io::Result<PathBuf>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(include)
        .filter_map(|entry| match entry {
            Ok(entry) if entry.file_type().is_file() => Some(Ok(entry.into_path())),
            Ok(_) => None,
            Err(error) => Some(Err(std::io::Error::other(error))),
        })
}

/// Build a dedicated rayon pool of `workers` threads, run `f` inside
/// it, and return the `Vec` `f` collects. Callers collect with
/// indexed `par_iter().map().collect()`, so entry order is stable
/// regardless of completion order. Pool-construction failure becomes
/// a caller-shaped [`CliError`] (`label` names the workload in the
/// message, `make_err` picks the step's error variant) instead of a
/// panic — a failed pool is a user-visible resource problem, not a
/// programming bug.
pub fn run_in_pool<T, F>(
    workers: usize,
    label: &str,
    make_err: impl FnOnce(String) -> CliError,
    f: F,
) -> crate::error::Result<Vec<T>>
where
    F: FnOnce() -> Vec<T> + Send,
    T: Send,
{
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(|error| make_err(format!("cannot create {label} pool: {error}")))?;
    Ok(pool.install(f))
}

/// Resolve the first Xilinx HLS/Vitis installation root (preferring
/// `XILINX_HLS`) whose `include/` subdir exists. Used both to add
/// `-isystem` flags (`tapa g++`) and to seed vendor include probing
/// (`tapacc` cflags).
pub fn vendor_hls_root() -> Option<PathBuf> {
    for env_name in ["XILINX_HLS", "XILINX_VITIS"] {
        if let Some(root) = std::env::var_os(env_name) {
            let root = PathBuf::from(root);
            if root.join("include").exists() {
                return Some(root);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_in_pool_collects_each_item_in_stable_order() {
        use rayon::prelude::*;

        let out = run_in_pool(4, "test workload", CliError::Codegen, || {
            (0..64usize)
                .into_par_iter()
                .map(|i| i * 2)
                .collect::<Vec<_>>()
        })
        .expect("pool must build and run");
        assert_eq!(
            out,
            (0..64usize).map(|i| i * 2).collect::<Vec<_>>(),
            "indexed collect must preserve submission order",
        );
    }

    #[test]
    fn clock_period_must_be_finite_and_positive() {
        assert_eq!(
            parse_clock_period("3.33").expect("valid period"),
            ClockPeriod::from_picoseconds(3330)
        );
        for invalid in ["fast", "0", "-1", "NaN", "inf", "-inf"] {
            assert!(parse_clock_period(invalid).is_err(), "accepted {invalid}");
        }
    }
}
