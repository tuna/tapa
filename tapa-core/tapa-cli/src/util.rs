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

/// Finish every job and collect in submission order. Callers choose the
/// first error or rank candidates only after the entire batch has run.
pub fn run_ordered<T: Send, U: Send>(
    items: Vec<T>,
    workers: usize,
    label: &str,
    make_err: impl FnOnce(String) -> CliError,
    run: impl Fn(T) -> U + Send + Sync,
) -> crate::error::Result<Vec<U>> {
    use rayon::prelude::*;

    if workers <= 1 {
        return Ok(items.into_iter().map(run).collect());
    }
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .map_err(|error| make_err(format!("cannot create {label} pool: {error}")))?;
    Ok(pool.install(|| items.into_par_iter().map(run).collect()))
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
    fn batches_return_every_result_in_submission_order_even_after_errors() {
        let run = |i: usize| {
            if i.is_multiple_of(5) {
                Err(i)
            } else {
                Ok(i * 2)
            }
        };
        let expected = (0..64).map(run).collect::<Vec<_>>();
        for workers in [0, 1, 4] {
            let out = run_ordered((0..64).collect(), workers, "test", CliError::Codegen, run)
                .expect("batch must run");
            assert_eq!(out, expected);
        }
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
