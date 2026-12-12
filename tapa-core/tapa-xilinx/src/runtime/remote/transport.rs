//! Low-level SSH transport helpers: shell quoting, tar-pipe
//! upload/download, per-invocation session ids, and cleanup.
//!
//! These are extracted from `remote/mod.rs` so the runner there can
//! focus on the invocation lifecycle (rootfs layout, path
//! rewriting, retry) without the batched-tar mechanics mixed in.

use std::path::Path;
use std::process::Stdio;

use camino::Utf8PathBuf;

use crate::error::{Result, XilinxError};
use crate::runtime::ssh::SshSession;

pub fn shell_quote(s: &str) -> String {
    shlex::try_quote(s)
        .unwrap_or_else(|_| std::borrow::Cow::Owned(format!("{s:?}")))
        .into_owned()
}

/// Map a local absolute path to the corresponding remote path under
/// the session's `rootfs/` prefix, preserving its layout after the
/// leading `/`.
pub(super) fn local_to_remote_path(local: &Utf8PathBuf, session_dir: &str) -> String {
    let s = local.as_str();
    let rel = s.trim_start_matches('/');
    format!("{session_dir}/rootfs/{rel}")
}

/// Generate a process-unique id for the per-invocation session
/// directory from the process id, current nanoseconds, and a counter.
pub(super) fn unique_session_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let pid = std::process::id();
    let ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("tapa-{pid}-{ns}-{n}")
}

/// Upload a batch of local absolute paths into `session_dir/rootfs`
/// via a single `tar | ssh tar -xzf -` session. Each path is added
/// to the archive preserving its absolute layout (minus the leading
/// `/`) so the remote tree mirrors the local one.
#[allow(
    clippy::too_many_lines,
    reason = "streams the in-memory tar archive inline for one SSH session; \
              splitting into helpers would obscure the batched-upload flow"
)]
pub(super) fn upload_batch(
    session: &SshSession,
    session_dir: &str,
    local_paths: &[Utf8PathBuf],
) -> Result<()> {
    let rootfs = format!("{session_dir}/rootfs");
    let remote_cmd = format!(
        "mkdir -p {rf} && tar -xzf - -C {rf} --no-same-owner",
        rf = shell_quote(&rootfs),
    );
    let mut ssh_child = session
        .exec_cmd(&remote_cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            XilinxError::RemoteTransfer(format!(
                "cannot spawn ssh to upload the session files: {e}"
            ))
        })?;

    let ssh_in = ssh_child
        .stdin
        .take()
        .ok_or_else(|| XilinxError::RemoteTransfer("the ssh stdin pipe is unavailable".into()))?;
    let gz = flate2::write::GzEncoder::new(ssh_in, flate2::Compression::fast());
    let mut builder = tar::Builder::new(gz);
    builder.follow_symlinks(true);
    for p in local_paths {
        if !p.exists() {
            continue;
        }
        let rel = p.as_str();
        let rel = rel.trim_start_matches('/');
        if p.is_dir() {
            builder.append_dir_all(rel, p.as_std_path()).map_err(|e| {
                XilinxError::RemoteTransfer(format!(
                    "cannot add directory `{rel}` to the upload archive: {e}"
                ))
            })?;
        } else if p.is_file() {
            let mut f = std::fs::File::open(p.as_std_path())
                .map_err(|e| XilinxError::RemoteTransfer(format!("cannot open `{p}`: {e}")))?;
            builder.append_file(rel, &mut f).map_err(|e| {
                XilinxError::RemoteTransfer(format!(
                    "cannot add `{rel}` to the upload archive: {e}"
                ))
            })?;
        }
    }
    let gz = builder.into_inner().map_err(|e| {
        XilinxError::RemoteTransfer(format!("cannot finish the upload archive: {e}"))
    })?;
    let stdin_handle = gz.finish().map_err(|e| {
        XilinxError::RemoteTransfer(format!("cannot compress the upload archive: {e}"))
    })?;
    drop(stdin_handle);

    let out = ssh_child
        .wait_with_output()
        .map_err(|e| XilinxError::RemoteTransfer(format!("cannot wait for the ssh upload: {e}")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        return Err(XilinxError::RemoteTransfer(format!(
            "remote upload tar-extract failed (exit {}): {}",
            out.status.code().unwrap_or(-1),
            stderr.trim()
        )));
    }
    Ok(())
}

/// Download one remote file or directory into the same caller-facing path.
/// The tar contains just the source basename and is unpacked into the local
/// parent, so both forms use one transport without downloading sibling files.
pub fn download_path(session: &SshSession, remote_path: &str, dest: &Path) -> Result<()> {
    let remote = Path::new(remote_path);
    let remote_parent = remote.parent().ok_or_else(|| {
        XilinxError::RemoteTransfer(format!("remote download `{remote_path}` has no parent"))
    })?;
    let remote_name = remote.file_name().ok_or_else(|| {
        XilinxError::RemoteTransfer(format!("remote download `{remote_path}` has no basename"))
    })?;
    let remote_parent = remote_parent.to_str().ok_or_else(|| {
        XilinxError::RemoteTransfer(format!(
            "remote download parent is not UTF-8: `{remote_path}`"
        ))
    })?;
    let remote_name = remote_name.to_str().ok_or_else(|| {
        XilinxError::RemoteTransfer(format!(
            "remote download name is not UTF-8: `{remote_path}`"
        ))
    })?;
    let dest_parent = dest
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dest_parent).map_err(|e| {
        XilinxError::RemoteTransfer(format!("cannot create `{}`: {e}", dest_parent.display()))
    })?;
    let remote_cmd = format!(
        "tar -czf - -C {} -- {}",
        shell_quote(remote_parent),
        shell_quote(remote_name),
    );
    let mut ssh_child = session
        .exec_cmd(&remote_cmd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            XilinxError::RemoteTransfer(format!(
                "cannot spawn ssh to download `{remote_path}`: {e}"
            ))
        })?;

    let ssh_out = ssh_child
        .stdout
        .take()
        .ok_or_else(|| XilinxError::RemoteTransfer("the ssh stdout pipe is unavailable".into()))?;
    let mut ssh_err = ssh_child
        .stderr
        .take()
        .ok_or_else(|| XilinxError::RemoteTransfer("the ssh stderr pipe is unavailable".into()))?;

    let stderr_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut ssh_err, &mut buf);
        buf
    });

    let unpack_result = {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(ssh_out));
        archive.unpack(dest_parent)
    };

    let ssh_status = ssh_child.wait().map_err(|e| {
        XilinxError::RemoteTransfer(format!("cannot wait for the ssh download: {e}"))
    })?;
    let stderr_bytes = stderr_handle.join().unwrap_or_default();
    let stderr = String::from_utf8_lossy(&stderr_bytes);
    if !ssh_status.success() {
        return Err(XilinxError::RemoteTransfer(format!(
            "remote tar -cz failed (exit {}): {stderr}",
            ssh_status.code().unwrap_or(-1),
        )));
    }
    unpack_result.map_err(|e| {
        XilinxError::RemoteTransfer(format!("cannot unpack the downloaded path: {e}"))
    })?;
    Ok(())
}

/// Best-effort teardown of the per-invocation session directory. Run
/// after every attempt so the remote work dir doesn't accumulate
/// stale rootfs trees. Errors are ignored — cleanup failures must
/// not mask the real tool output or swallow a retry trigger.
pub(super) fn cleanup_session(session: &SshSession, session_dir: &str) {
    let remote_cmd = format!("rm -rf {}", shell_quote(session_dir));
    let _ = session
        .exec_cmd(&remote_cmd)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_quote_empty_string() {
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn shell_quote_simple_word() {
        // shlex omits quotes for words that don't need them
        assert_eq!(shell_quote("hello"), "hello");
    }

    #[test]
    fn shell_quote_preserves_spaces() {
        assert_eq!(shell_quote("hello world"), "'hello world'");
    }

    #[test]
    fn shell_quote_escapes_single_quotes() {
        // shlex uses double quotes when single quotes are present
        assert_eq!(shell_quote("it's"), "\"it's\"");
    }

    #[test]
    fn shell_quote_multiple_single_quotes() {
        // shlex uses double quotes when single quotes are present
        assert_eq!(shell_quote("a'b'c"), "\"a'b'c\"");
    }

    #[test]
    fn local_to_remote_path_strips_leading_slash() {
        assert_eq!(
            local_to_remote_path(&Utf8PathBuf::from("/home/alice/project"), "/tmp/session"),
            "/tmp/session/rootfs/home/alice/project"
        );
    }

    #[test]
    fn local_to_remote_path_preserves_relative() {
        assert_eq!(
            local_to_remote_path(&Utf8PathBuf::from("relative/path"), "/tmp/session"),
            "/tmp/session/rootfs/relative/path"
        );
    }

    #[test]
    fn unique_session_ids_are_unique() {
        let a = unique_session_id();
        let b = unique_session_id();
        assert_ne!(a, b);
        assert!(a.starts_with("tapa-"));
        assert!(b.starts_with("tapa-"));
    }
}
