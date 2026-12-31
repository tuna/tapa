pub mod context;
pub mod control;
pub mod error;
pub mod metadata;
pub mod runner;
pub mod tb;

#[cfg(test)]
extern crate self as frt_cosim;
#[cfg(test)]
#[path = "../../../tapa-core/tapa-ir/tests/common/checks.rs"]
mod checks;
#[cfg(test)]
#[path = "../tests/common/args.rs"]
mod fixtures;

pub(crate) fn has_ext(path: &std::path::Path, exts: &[&str]) -> bool {
    path.extension()
        .is_some_and(|ext| exts.iter().any(|name| ext.eq_ignore_ascii_case(name)))
}

// Only inspection needs text. A non-UTF-8 byte in a comment must not
// hide a module, pin or directive. Simulators still see the source bytes.
pub(crate) fn read_rtl(path: &std::path::Path) -> std::io::Result<String> {
    std::fs::read(path).map(String::from_utf8_lossy_owned)
}
