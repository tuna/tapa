//! The dlopen/dlsym scaffolding shared by the lazily loaded C libraries
//! (XRT, libvrtd, libzmq): each backend keeps only its candidate list and
//! symbol table.

use std::ffi::{c_int, c_void, CStr, CString, OsStr, OsString};

/// Try the explicit file, the loader's search path, then each install
/// directory. Try every supported name in order at each location.
pub fn candidates(override_path: Option<&OsStr>, names: &[&str], dirs: &[&str]) -> Vec<OsString> {
    let mut paths = Vec::new();
    paths.extend(override_path.filter(|p| !p.is_empty()).map(OsStr::to_owned));
    paths.extend(names.iter().map(OsString::from));
    for dir in dirs {
        paths.extend(names.iter().map(|name| format!("{dir}/{name}").into()));
    }
    paths
}

/// A successful handle stays open for the lifetime of the process.
pub struct Library(*mut c_void);

// SAFETY: the loader handle is never closed and dlsym is thread-safe.
unsafe impl Send for Library {}
// SAFETY: the only shared operation on this process-wide handle is dlsym.
unsafe impl Sync for Library {}

/// Open the first loadable library among `candidates`, reporting every
/// loader reason in order. `header` leads the error when none loads.
pub fn open_library(
    candidates: &[OsString],
    flags: c_int,
    header: std::fmt::Arguments<'_>,
) -> Result<Library, String> {
    let mut reasons = Vec::new();
    for candidate in candidates {
        let name = CString::new(candidate.as_encoded_bytes())
            .map_err(|error| format!("bad library path `{}`: {error}", candidate.display()))?;
        // SAFETY: name is NUL-terminated. A successful handle is intentionally
        // never closed, so every resolved pointer stays valid for the process.
        let library = unsafe { libc::dlopen(name.as_ptr(), flags) };
        if !library.is_null() {
            return Ok(Library(library));
        }
        // SAFETY: dlerror returns null or a borrowed NUL-terminated
        // thread-local string, copied here before another loader call.
        let error = unsafe { libc::dlerror() };
        if !error.is_null() {
            // SAFETY: a non-null dlerror result is a C string.
            let reason = unsafe { CStr::from_ptr(error) }.to_string_lossy();
            reasons.push(format!("{}: {reason}", candidate.display()));
        }
    }
    Err(format!("{header}: {}", reasons.join("; ")))
}

impl Library {
    pub fn symbol(&self, library: &str, name: &CStr) -> Result<*mut c_void, String> {
        // SAFETY: open_library produced a live handle and name is NUL-terminated.
        let pointer = unsafe { libc::dlsym(self.0, name.as_ptr()) };
        if pointer.is_null() {
            return Err(format!("{library} has no `{}`", name.to_string_lossy()));
        }
        Ok(pointer)
    }
}

/// Resolve each table on first use in one shared library. Optional symbols
/// can use handles from the main API without becoming prerequisites.
macro_rules! dl_api {
    ($open:path, $lib:expr, $error:path; $(
        $(#[$doc:meta])*
        $vis:vis struct $api:ident = $get:ident {
            $($(#[$attr:meta])* $field:ident($($arg:tt)*) $(-> $ret:ty)? = $symbol:literal;)*
        }
    )+) => {
        static LIB: std::sync::LazyLock<std::result::Result<$crate::dl::Library, String>> =
            std::sync::LazyLock::new($open);
        $(
            $(#[$doc])*
            $vis struct $api {
                $($(#[$attr])* pub $field: unsafe extern "C" fn($($arg)*) $(-> $ret)?,)*
            }

            $vis fn $get() -> $crate::Result<&'static $api> {
                static API: std::sync::LazyLock<std::result::Result<$api, String>> =
                    std::sync::LazyLock::new(|| {
                        let library = LIB.as_ref().map_err(Clone::clone)?;
                        Ok($api {
                            $($field: {
                                let address = library.symbol($lib, $symbol)?;
                                // SAFETY: the declaration gives this symbol's C ABI.
                                // The library stays open for the process lifetime.
                                unsafe { std::mem::transmute::<
                                    *mut std::ffi::c_void, unsafe extern "C" fn($($arg)*) $(-> $ret)?
                                >(address) }
                            },)*
                        })
                    });
                API.as_ref().map_err(|reason| $error(reason.clone()))
            }
        )+
    };
}

pub(crate) use dl_api;

#[test]
fn extension_resolves_in_the_already_open_library() {
    fn open() -> Result<Library, String> {
        use std::sync::atomic::{AtomicBool, Ordering};
        static OPENED: AtomicBool = AtomicBool::new(false);
        if OPENED.swap(true, Ordering::Relaxed) {
            return Err("the installation changed".into());
        }
        Ok(Library(libc::RTLD_DEFAULT))
    }

    dl_api! {
        open, "process", crate::error::FrtError::NoXrtRuntime;
        struct Core = core { pid() -> libc::pid_t = c"getpid"; }
        struct Extension = extension { pid() -> libc::pid_t = c"getpid"; }
    }
    let first = core().unwrap().pid;
    let second = extension().unwrap().pid;
    assert!(std::ptr::fn_addr_eq(first, second));
}
