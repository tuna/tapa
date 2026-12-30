//! Small shared helpers.

use camino::Utf8PathBuf;
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};
use zip::read::{ArchiveOffset, Config, ZipArchive};

/// Open a platform or kernel archive. Ordinary ZIPs begin at byte zero,
/// so their directory offsets are absolute. Automatic prefix detection
/// can scan a whole bitstream. Reserve that for archives with a preamble.
pub fn open_archive<R: Read + Seek + Clone>(reader: R) -> zip::result::ZipResult<ZipArchive<R>> {
    let config = Config {
        archive_offset: ArchiveOffset::Known(0),
    };
    ZipArchive::with_config(config, reader.clone()).or_else(|_| ZipArchive::new(reader))
}

const ZIP_STAGING_PREFIX: &str = ".tapa-pack-";
const ZIP_STAGING_SUFFIX: &str = ".partial";

/// In-progress packages must stay out of concurrent RTL archive walks.
pub fn is_zip_staging_dir(name: &str) -> bool {
    name.starts_with(ZIP_STAGING_PREFIX) && name.ends_with(ZIP_STAGING_SUFFIX)
}

/// Write a ZIP or XO beside its destination and publish only on success.
/// The writer receives its private path and the resolved destination, so a
/// source directory walk can exclude the existing package as well.
pub fn publish_zip<E: From<std::io::Error>>(
    path: &Path,
    invalid: fn(String) -> E,
    write: impl FnOnce(&Path, &Path) -> Result<(), E>,
) -> Result<(), E> {
    // Resolve dangling links too, without changing the filename given to Vivado.
    let mut target = path.to_owned();
    while target.is_symlink() && !target.try_exists()? {
        target = target.with_file_name(fs_err::read_link(&target)?);
    }
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs_err::create_dir_all(parent)?;
    let (destination, permissions) = match fs_err::metadata(&target) {
        Ok(meta) => {
            if !meta.is_file() {
                return Err(invalid(format!(
                    "ZIP output `{}` must be a regular file",
                    path.display()
                )));
            }
            let destination = fs_err::canonicalize(&target)?;
            let existing = fs_err::OpenOptions::new().write(true).open(&destination)?;
            (destination, Some(existing.metadata()?.permissions()))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let name = target.file_name().ok_or_else(|| {
                invalid(format!(
                    "missing ZIP output filename in `{}`",
                    path.display()
                ))
            })?;
            (fs_err::canonicalize(parent)?.join(name), None)
        }
        Err(error) => return Err(error.into()),
    };
    // A sibling directory keeps the final rename on the destination filesystem.
    // The RTL walk skips these directories, including those of concurrent packs.
    let mut staging = tempfile::Builder::new();
    staging
        .prefix(ZIP_STAGING_PREFIX)
        .suffix(ZIP_STAGING_SUFFIX);
    #[cfg(unix)]
    staging.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let staging = staging.tempdir_in(destination.parent().expect("absolute file path"))?;
    let staged = staging
        .path()
        .join(path.file_name().expect("resolved filename"));
    write(&staged, &destination)?;
    if let Some(permissions) = permissions {
        fs_err::set_permissions(&staged, permissions)?;
    }
    fs_err::rename(staged, destination)?;
    Ok(())
}

/// Convert a local path for the toolchain. Keep owned UTF-8 storage and
/// replace invalid sequences using the standard lossy path spelling.
pub fn utf8(path: impl Into<std::path::PathBuf>) -> Utf8PathBuf {
    Utf8PathBuf::from_path_buf(path.into())
        .unwrap_or_else(|p| p.to_string_lossy().into_owned().into())
}

/// Link tools see the exact paths checked when selecting the package and its products.
pub fn try_utf8(path: impl Into<PathBuf>) -> std::io::Result<Utf8PathBuf> {
    Utf8PathBuf::try_from(path.into()).map_err(camino::FromPathBufError::into_io_error)
}

/// Keep absolute paths as written. Resolve relative paths from the
/// caller's directory and follow links when the target already exists.
pub fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_owned();
    }
    let joined = std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join(path);
    // When an alias is UTF-8 but its target is not, resolve through
    // the last usable parent. Uploads still need leading `..` resolved.
    for prefix in joined.ancestors() {
        let Ok(mut real) = prefix.canonicalize() else {
            break;
        };
        if real.to_str().is_some() || joined.to_str().is_none() {
            real.extend(joined.strip_prefix(prefix).expect("ancestor"));
            return real;
        }
    }
    joined
}

/// Resolve the native path before converting it for the toolchain.
pub fn absolutize(path: impl AsRef<camino::Utf8Path>) -> Utf8PathBuf {
    utf8(absolute_path(path.as_ref().as_std_path()))
}

/// Overlay `src` onto `dest`. Returns `true` if `dest` already existed
/// and `false` if it was newly added. Identical source and destination
/// files are left untouched, including symbolic and hard-link aliases.
pub fn copy_file(src: impl AsRef<Path>, dest: impl AsRef<Path>) -> std::io::Result<bool> {
    let (src, dest) = (src.as_ref(), dest.as_ref());
    let source = fs_err::metadata(src)?;
    if !source.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("expected a regular file at {}", src.display()),
        ));
    }
    let replaced = dest.try_exists()?;
    #[cfg(unix)]
    if replaced {
        use std::os::unix::fs::MetadataExt as _;

        // Canonical paths miss hard links. Metadata follows symbolic links
        // without requiring read permission on a write-only destination.
        let destination = fs_err::metadata(dest)?;
        if (source.dev(), source.ino()) == (destination.dev(), destination.ino()) {
            return Ok(true);
        }
    }
    let mut input = fs_err::File::open(src)?;
    let mut options = fs_err::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use fs_err::os::unix::fs::OpenOptionsExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        options.mode(source.permissions().mode());
    }
    let mut output = options.open(dest)?;
    // Keep this a buffered read/write. On ZFS, copy_file_range can return
    // success while freshly staged RTL reads as zeros during packaging.
    std::io::copy(&mut input as &mut dyn Read, &mut output)?;
    output.set_permissions(source.permissions())?;
    Ok(replaced)
}

/// Regular files in walk order. Prune excluded directories before
/// descending, and report traversal errors to the caller.
pub fn regular_files(
    root: impl AsRef<Path>,
    include: impl Fn(&walkdir::DirEntry) -> bool,
) -> impl Iterator<Item = std::io::Result<PathBuf>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(include)
        .filter_map(|entry| match entry {
            Ok(entry) if entry.file_type().is_file() => Some(Ok(entry.into_path())),
            Ok(_) => None,
            Err(error) => Some(Err(error.into())),
        })
}

/// Copy every regular file under `src` into `dest`, recreating the
/// directory layout as it goes. Return the sorted destination paths.
pub fn copy_tree(
    src: &camino::Utf8Path,
    dest: &camino::Utf8Path,
) -> std::io::Result<Vec<Utf8PathBuf>> {
    let mut files = Vec::new();
    if !src.is_dir() {
        return Ok(files);
    }
    for file in regular_files(src, |_| true) {
        let src_path = file?;
        let rel = src_path.strip_prefix(src).expect("prefix must match");
        let dest_path = dest.join(rel.to_string_lossy().as_ref());
        if let Some(parent) = dest_path.parent() {
            fs_err::create_dir_all(parent)?;
        }
        copy_file(src_path, &dest_path)?;
        files.push(dest_path);
    }
    files.sort();
    Ok(files)
}

/// Test fixtures for platform and kernel archives.
#[cfg(test)]
pub fn zip_bytes(entries: &[(&str, &str)]) -> Vec<u8> {
    use std::io::Write as _;
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for &(name, body) in entries {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(body.as_bytes()).unwrap();
    }
    zip.finish().unwrap().into_inner()
}

#[cfg(test)]
pub fn write_xo(path: &camino::Utf8Path, entries: &[(&str, &str)]) {
    std::fs::write(path, zip_bytes(entries)).unwrap();
}
