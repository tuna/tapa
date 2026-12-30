pub mod context;
pub mod control;
pub mod error;
pub mod metadata;
pub mod runner;
pub mod tb;

#[cfg(test)]
extern crate self as frt_cosim;
#[cfg(test)]
#[path = "../tests/common/args.rs"]
mod fixtures;

pub(crate) fn has_ext(path: &std::path::Path, exts: &[&str], case_insensitive: bool) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    exts.iter().any(|x| {
        if case_insensitive {
            ext.eq_ignore_ascii_case(x)
        } else {
            ext == *x
        }
    })
}

// Only inspection needs text. A non-UTF-8 byte in a comment must not
// hide a module, pin or directive. Simulators still see the source bytes.
pub(crate) fn read_rtl(path: &std::path::Path) -> std::io::Result<String> {
    std::fs::read(path).map(String::from_utf8_lossy_owned)
}
