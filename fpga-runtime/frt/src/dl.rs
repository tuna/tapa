//! The dlopen/dlsym scaffolding shared by the lazily loaded C libraries
//! (XRT, libvrtd, libzmq): each backend keeps only its candidate list and
//! symbol table.

use std::ffi::{c_int, c_void, CStr, CString, OsStr};

/// Try the explicit file, the loader's search path, then each install
/// directory. Try every supported name in order at each location.
pub fn candidates(override_path: Option<&OsStr>, names: &[&str], dirs: &[&str]) -> Vec<String> {
    let mut paths = Vec::new();
    if let Some(path) = override_path.filter(|path| !path.is_empty()) {
        paths.push(path.to_string_lossy().into_owned());
    }
    paths.extend(names.iter().copied().map(str::to_owned));
    for dir in dirs {
        paths.extend(names.iter().map(|name| format!("{dir}/{name}")));
    }
    paths
}

/// A successful handle stays open for the lifetime of the process.
pub struct Library(*mut c_void);

/// Open the first loadable library among `candidates`, reporting every
/// loader reason in order. `header` leads the error when none loads.
pub fn open_library(
    candidates: &[String],
    flags: c_int,
    header: std::fmt::Arguments<'_>,
) -> Result<Library, String> {
    let mut reasons = Vec::new();
    for candidate in candidates {
        let name = CString::new(candidate.as_str())
            .map_err(|error| format!("bad library path `{candidate}`: {error}"))?;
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
            reasons.push(format!("{candidate}: {reason}"));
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

/// Declare each foreign symbol with its pinned C signature. Each table has
/// an independent first-use cache, including its first loader error.
macro_rules! dl_api {
    (
        $(#[$doc:meta])*
        $vis:vis struct $api:ident = $get:ident($open:path, $lib:expr, $error:path) {
            $($(#[$attr:meta])* $field:ident($($arg:tt)*) $(-> $ret:ty)? = $symbol:literal;)*
        }
    ) => {
        $(#[$doc])*
        $vis struct $api {
            $($(#[$attr])* pub $field: unsafe extern "C" fn($($arg)*) $(-> $ret)?,)*
        }

        $vis fn $get() -> $crate::Result<&'static $api> {
            static API: std::sync::OnceLock<std::result::Result<$api, String>> =
                std::sync::OnceLock::new();
            API.get_or_init(|| {
                let library = $open()?;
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
            })
            .as_ref()
            .map_err(|reason| $error(reason.clone()))
        }
    };
}

pub(crate) use dl_api;
