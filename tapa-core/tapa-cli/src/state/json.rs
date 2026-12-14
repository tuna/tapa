//! Atomic publication for work-directory files, including the state
//! checkpoint, reports and implementation artifacts.

use std::io::Write;
use std::path::Path;

use crate::error::Result;

/// Checkpoints and floorplan diagnostics share one pretty JSON format.
pub fn pretty_bytes(value: &impl serde::Serialize) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(value)?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// Atomically write raw `bytes` to `<work_dir>/<file_name>`.
///
/// Writes into a temporary file created in `work_dir`, then renames it into
/// place so readers never observe a partially written file.
pub fn write_bytes_atomic(
    work_dir: &Path,
    file_name: impl AsRef<Path>,
    bytes: &[u8],
) -> Result<()> {
    write_atomic(work_dir, file_name, |file| {
        file.write_all(bytes)?;
        file.flush()
    })
}

/// Publish only after the writer has finished, including any required sync.
pub fn write_atomic(
    work_dir: &Path,
    file_name: impl AsRef<Path>,
    write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>,
) -> Result<()> {
    fs_err::create_dir_all(work_dir)?;
    let mut temp = staging_file_in(work_dir)?;
    write(temp.as_file_mut())?;
    fs_err::rename(temp.path(), work_dir.join(file_name))?;
    Ok(())
}

/// A temporary file in `dir` that is renamed into place as a work-dir file.
/// It gets the mode `File::create` would give it (`0o666` less the umask), not
/// `NamedTempFile`'s private `0o600`: work directories and the bitstreams
/// published into them are shared between users, CI jobs, and containers.
pub fn staging_file_in(dir: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o666));
    builder.tempfile_in(dir)
}

#[cfg(test)]
mod tests {
    /// A rename-into-place file must be as readable as one `File::create`
    /// writes in the same directory under the same umask.
    #[cfg(unix)]
    #[test]
    fn atomically_written_files_get_the_mode_file_create_gives() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        super::write_bytes_atomic(dir.path(), "tapa.json", b"{}").expect("write");
        fs_err::File::create(dir.path().join("plain")).expect("create");
        let mode = |name: &str| {
            fs_err::metadata(dir.path().join(name))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("tapa.json"), mode("plain"));
    }
}
