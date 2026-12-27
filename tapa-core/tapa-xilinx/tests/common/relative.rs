use camino::{Utf8Path, Utf8PathBuf};

/// Exercise a relative spelling without changing the process working directory.
pub fn from_cwd(path: &Utf8Path) -> Utf8PathBuf {
    let cwd = Utf8PathBuf::from_path_buf(std::env::current_dir().unwrap()).unwrap();
    let mut back = Utf8PathBuf::new();
    for dir in cwd.ancestors() {
        if let Ok(suffix) = path.strip_prefix(dir) {
            return back.join(suffix);
        }
        back.push("..");
    }
    panic!("{path} and {cwd} have no common root")
}
