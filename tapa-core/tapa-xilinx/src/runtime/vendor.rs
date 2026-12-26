//! Vendor-include sync over SSH.
//!
//! Exposes one public entry point,
//! [`sync_remote_vendor_includes`], plus a [`VendorRemoteFs`] trait
//! so unit tests drive the algorithm without a live `SshSession`.
//! The `SshSession`-backed implementation streams
//! `$XILINX_HLS/include` and every `$XILINX_HLS/tps/lnx64/gcc-*/include`
//! directory into a cache keyed by
//! `sha256(host:port:xilinx_settings)[:16]`.

use std::path::Path;

use camino::Utf8PathBuf;

use crate::error::{Result, XilinxError};
use crate::runtime::process::HLS_ROOT_VARS;
use crate::runtime::remote::shell_quote;
use crate::runtime::ssh::SshSession;

/// Abstraction over the two remote operations the vendor sync
/// needs: running a shell command over SSH and capturing
/// stdout/stderr/exit-code, and streaming a remote directory's
/// contents into a local destination via tar-pipe.
pub trait VendorRemoteFs {
    /// Run `cmd` on the remote in a login-style shell. Returns
    /// `(exit_code, stdout_bytes, stderr_bytes)`.
    fn ssh_exec(&self, cmd: &str) -> Result<(i32, Vec<u8>, Vec<u8>)>;

    /// Stream the remote directory at `remote_path` into the local
    /// directory `local_dest` (created if missing). Equivalent to
    /// `ssh … tar -czf - -C remote_path . | tar -xzf - -C local_dest`.
    fn download_dir(&self, remote_path: &str, local_dest: &Path) -> Result<()>;
}

struct SshVendorFs<'a> {
    session: &'a SshSession,
}

impl VendorRemoteFs for SshVendorFs<'_> {
    fn ssh_exec(&self, cmd: &str) -> Result<(i32, Vec<u8>, Vec<u8>)> {
        let out = self.session.exec_cmd(cmd).output().map_err(|e| {
            XilinxError::RemoteTransfer(format!("cannot spawn ssh to run a remote command: {e}"))
        })?;
        Ok((out.status.code().unwrap_or(-1), out.stdout, out.stderr))
    }

    fn download_dir(&self, remote_path: &str, local_dest: &Path) -> Result<()> {
        crate::runtime::remote::download_path(self.session, remote_path, local_dest)
    }
}

/// Prefer the last nonempty setting for each root, even if the sourced
/// script also printed assignments before our probe.
fn remote_hls_root(stdout: &str) -> Option<&str> {
    HLS_ROOT_VARS.into_iter().find_map(|name| {
        stdout.lines().rev().find_map(|line| {
            let (key, value) = line.split_once('=')?;
            let value = value.trim();
            (key.trim() == name && !value.is_empty()).then_some(value)
        })
    })
}

/// Compute the deterministic cache directory under the user cache root, where
/// `<key>` is the first 16 hex chars of `sha256(host:port:xilinx_settings)`.
pub(crate) fn vendor_cache_dir(host: &str, port: u16, xilinx_settings: &str) -> Utf8PathBuf {
    use sha2::{Digest, Sha256};
    let base = directories::BaseDirs::new()
        .map(|d| crate::util::utf8(d.cache_dir()))
        .or_else(|| std::env::var_os("XDG_CACHE_HOME").map(crate::util::utf8))
        .or_else(|| std::env::var_os("HOME").map(|h| crate::util::utf8(h).join(".cache")))
        .unwrap_or_else(|| crate::util::utf8(std::env::temp_dir()).join("tapa-cache"));
    let raw = format!("{host}:{port}:{xilinx_settings}");
    let hash = Sha256::digest(raw.as_bytes());
    base.join("tapa")
        .join("vendor-headers")
        .join(hex::encode(&hash[..8]))
}

fn cache_error<'a>(
    action: &'static str,
    path: &'a Path,
) -> impl FnOnce(std::io::Error) -> XilinxError + 'a {
    move |e| XilinxError::RemoteTransfer(format!("cannot {action} `{}`: {e}", path.display()))
}

/// The `std::complex` forward-declaration block the vendor ships in its
/// `ap_*_special.h` headers. The macOS patch replaces it with
/// `#include <complex>`; the tests reproduce it verbatim.
const AP_AUTOCC_COMPLEX_BLOCK: &str = "// FIXME AP_AUTOCC cannot handle many standard headers, so declare instead of\n// include.\n// #include <complex>\nnamespace std {\ntemplate<typename _Tp> class complex;\n}";

/// Apply the macOS libc++ compatibility patch to
/// `<cache_dir>/include/etc/ap_*_special.h`. Replaces the forward-
/// declaration block with `#include <complex>`. Idempotent: writes a marker
/// `.patched_macos_complex` to skip on subsequent calls. On non-macOS
/// hosts this is a no-op.
pub(crate) fn apply_macos_vendor_patch(cache_dir: &Path) -> Result<()> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let marker = cache_dir.join(".patched_macos_complex");
    if marker.is_file() {
        return Ok(());
    }
    let etc_dir = cache_dir.join("include").join("etc");
    if !etc_dir.is_dir() {
        return Ok(());
    }
    let mut any = false;
    for entry in std::fs::read_dir(&etc_dir).map_err(cache_error("list", &etc_dir))? {
        let entry = entry.map_err(cache_error("read an entry of", &etc_dir))?;
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !(name.starts_with("ap_") && name.ends_with("_special.h")) {
            continue;
        }
        let content = std::fs::read_to_string(&path).map_err(cache_error("read", &path))?;
        let new_content = content.replacen(AP_AUTOCC_COMPLEX_BLOCK, "#include <complex>", 1);
        if new_content != content {
            std::fs::write(&path, new_content.as_bytes()).map_err(cache_error("write", &path))?;
            any = true;
        }
    }
    if any {
        std::fs::write(&marker, b"patched\n")
            .map_err(cache_error("write the macOS patch marker", &marker))?;
    }
    Ok(())
}

/// One-shot vendor header sync from the configured remote.
///
/// 1. Source the remote `xilinx_settings` script and read back
///    `XILINX_HLS` / `XILINX_VITIS`.
/// 2. Stream `$XILINX_HLS/include` into `<cache_dir>/include` via
///    tar-pipe.
/// 3. Glob `$XILINX_HLS/tps/lnx64/gcc-*/include` on the remote and
///    mirror each one under `<cache_dir>/tps/lnx64/gcc-*/include`.
/// 4. On macOS hosts, patch the `ap_*_special.h` headers.
///
/// The cache directory is keyed by
/// `sha256(host:port:xilinx_settings)[:16]` so distinct remote
/// toolchains don't collide. Writing a `.synced` marker makes the
/// function idempotent.
pub fn sync_remote_vendor_includes(session: &SshSession) -> Result<Utf8PathBuf> {
    let cfg = session.config();
    let xilinx_settings = cfg.xilinx_settings.as_deref().ok_or_else(|| {
        XilinxError::RemoteTransfer(
            "sync_remote_vendor_includes: remote xilinx_settings unset".into(),
        )
    })?;
    session.ensure_established()?;
    let fs = SshVendorFs { session };
    let cache_dir = vendor_cache_dir(&cfg.host, cfg.port, xilinx_settings);
    sync_vendor_includes_impl(&fs, xilinx_settings, cache_dir.as_std_path()).map(|()| cache_dir)
}

/// Pure algorithm driving the vendor include sync, parameterized
/// over a [`VendorRemoteFs`] and an explicit cache root so unit
/// tests can exercise every branch without a live SSH session and
/// without racing on the process-wide `XDG_CACHE_HOME` env var.
pub(crate) fn sync_vendor_includes_impl<F: VendorRemoteFs>(
    fs: &F,
    xilinx_settings: &str,
    cache_dir: &Path,
) -> Result<()> {
    std::fs::create_dir_all(cache_dir)
        .map_err(cache_error("create the vendor include cache", cache_dir))?;

    // Advisory lock to prevent concurrent sync corruption.
    let lock_path = cache_dir.join(".sync.lock");
    let lock_file = std::fs::File::create(&lock_path)
        .map_err(cache_error("open the vendor cache lock", &lock_path))?;
    lock_file
        .lock()
        .map_err(cache_error("lock the vendor cache", cache_dir))?;

    let marker = cache_dir.join(".synced");
    if marker.is_file() {
        apply_macos_vendor_patch(cache_dir)?;
        return Ok(());
    }

    let [hls, vitis] = HLS_ROOT_VARS;
    let probe = format!(
        "source {} && echo {hls}=${hls} && echo {vitis}=${vitis}",
        shell_quote(xilinx_settings),
    );
    let (rc, stdout, stderr) = fs.ssh_exec(&probe)?;
    if rc != 0 {
        return Err(XilinxError::RemoteTransfer(format!(
            "probe xilinx_settings: exit {rc}: {}",
            String::from_utf8_lossy(&stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&stdout);
    let xilinx_tool = remote_hls_root(&stdout).ok_or_else(|| {
        XilinxError::RemoteTransfer(format!(
            "remote {hls} / {vitis} not set after sourcing xilinx_settings"
        ))
    })?;

    // Remove any stale macOS patch marker so the patch re-applies
    // after a fresh header download.
    let patch_marker = cache_dir.join(".patched_macos_complex");
    if patch_marker.exists() {
        std::fs::remove_file(&patch_marker).map_err(cache_error(
            "remove the stale macOS patch marker",
            &patch_marker,
        ))?;
    }

    // Download include/.
    let remote_include = format!("{xilinx_tool}/include");
    let local_include = cache_dir.join("include");
    fs.download_dir(&remote_include, &local_include)?;

    // Glob remote tps/lnx64/gcc-*/include directories and mirror each
    // one under the same relative path locally.
    let ls_cmd = format!(
        "ls -d {xt}/tps/lnx64/gcc-*/include 2>/dev/null || true",
        xt = shell_quote(xilinx_tool),
    );
    let (_, ls_out, _) = fs.ssh_exec(&ls_cmd)?;
    let prefix = format!("{xilinx_tool}/");
    for remote_gcc_inc in String::from_utf8_lossy(&ls_out)
        .lines()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let rel = remote_gcc_inc
            .strip_prefix(&prefix)
            .unwrap_or(remote_gcc_inc);
        fs.download_dir(remote_gcc_inc, &cache_dir.join(rel))?;
    }

    apply_macos_vendor_patch(cache_dir)?;
    std::fs::write(&marker, format!("{xilinx_tool}\n"))
        .map_err(cache_error("write the vendor sync marker", &marker))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    type SshCannedResponse = (i32, Vec<u8>, Vec<u8>);

    const HLS: &str = "XILINX_HLS=/opt/xilinx/hls\n";

    fn stdout(text: &str) -> SshCannedResponse {
        (0, text.into(), Vec::new())
    }

    // Consume SSH replies in order and materialize each download in the
    // temporary cache so marker and header checks read the actual files.
    #[derive(Default)]
    struct MockFs {
        ssh_exec_responses: RefCell<VecDeque<SshCannedResponse>>,
        download_fail_on: Option<&'static str>,
        recorded_downloads: RefCell<Vec<String>>,
        write_ap_special: bool,
    }

    impl MockFs {
        fn new(responses: Vec<SshCannedResponse>) -> Self {
            Self {
                ssh_exec_responses: RefCell::new(responses.into()),
                ..Self::default()
            }
        }

        fn hls() -> Self {
            Self::new(vec![stdout(HLS), stdout("")])
        }

        fn sync(&self, cache: &Path) -> Result<()> {
            sync_vendor_includes_impl(self, "/opt/settings64.sh", cache)
        }
    }

    fn special_header(include: &Path, tail: &str) -> std::path::PathBuf {
        let etc = include.join("etc");
        std::fs::create_dir_all(&etc).unwrap();
        let path = etc.join("ap_fixed_special.h");
        std::fs::write(&path, format!("{AP_AUTOCC_COMPLEX_BLOCK}\n{tail}")).unwrap();
        path
    }

    impl VendorRemoteFs for MockFs {
        fn ssh_exec(&self, _cmd: &str) -> Result<(i32, Vec<u8>, Vec<u8>)> {
            self.ssh_exec_responses
                .borrow_mut()
                .pop_front()
                .ok_or_else(|| {
                    XilinxError::RemoteTransfer("MockFs: no more canned ssh responses".into())
                })
        }
        fn download_dir(&self, remote_path: &str, local_dest: &Path) -> Result<()> {
            self.recorded_downloads
                .borrow_mut()
                .push(remote_path.to_string());
            if self
                .download_fail_on
                .is_some_and(|frag| remote_path.contains(frag))
            {
                return Err(XilinxError::RemoteTransfer(format!(
                    "mock tar-pipe failed for {remote_path}"
                )));
            }
            std::fs::create_dir_all(local_dest).map_err(|e| {
                XilinxError::RemoteTransfer(format!("mock mkdir {}: {e}", local_dest.display()))
            })?;
            std::fs::write(local_dest.join(".mock_download"), remote_path)
                .map_err(|e| XilinxError::RemoteTransfer(format!("mock write: {e}")))?;
            if self.write_ap_special && local_dest.ends_with("include") {
                special_header(local_dest, "struct rest_of_header {};\n");
            }
            Ok(())
        }
    }

    fn isolate_cache() -> (tempfile::TempDir, std::path::PathBuf) {
        let td = tempfile::tempdir().expect("tempdir");
        let key = td.path().join("tapa").join("vendor-headers").join("k");
        (td, key)
    }

    #[test]
    fn parse_remote_xilinx_paths_handles_mixed_lines() {
        let text = "XILINX_HLS=/opt/xilinx/hls\nXILINX_VITIS=\nnoise";
        assert_eq!(remote_hls_root(text), Some("/opt/xilinx/hls"));
        assert_eq!(remote_hls_root("noise\nXILINX_VITIS="), None);
        let both = "XILINX_HLS=/old\n XILINX_HLS = /hls \nXILINX_HLS=\nXILINX_VITIS=/vitis";
        assert_eq!(remote_hls_root(both), Some("/hls"));
        assert_eq!(
            remote_hls_root("XILINX_HLS=\nXILINX_VITIS=/vitis"),
            Some("/vitis")
        );
    }

    #[test]
    fn cache_dir_is_deterministic_and_keyed() {
        let a = vendor_cache_dir("h1", 22, "/opt/settings64.sh");
        let b = vendor_cache_dir("h1", 22, "/opt/settings64.sh");
        let c = vendor_cache_dir("h2", 22, "/opt/settings64.sh");
        assert_eq!(a, b);
        assert_ne!(a, c);
        let key = a.file_name().unwrap();
        assert_eq!(key.len(), 16);
        assert!(key.chars().all(|ch| ch.is_ascii_hexdigit()));
    }

    #[test]
    fn happy_path_downloads_include_and_gcc_dirs() {
        let (_td, cache) = isolate_cache();
        let mock = MockFs::new(vec![
            stdout("XILINX_HLS=/opt/xilinx/hls\nXILINX_VITIS=\n"),
            stdout("/opt/xilinx/hls/tps/lnx64/gcc-6.2.0/include\n"),
        ]);
        mock.sync(&cache).expect("sync must succeed");
        assert!(cache.join("include/.mock_download").is_file());
        assert!(cache
            .join("tps/lnx64/gcc-6.2.0/include/.mock_download")
            .is_file());
        assert!(cache.join(".synced").is_file());
        assert_eq!(
            mock.recorded_downloads.borrow().as_slice(),
            [
                "/opt/xilinx/hls/include",
                "/opt/xilinx/hls/tps/lnx64/gcc-6.2.0/include"
            ]
        );
    }

    #[test]
    fn failed_probes_and_downloads_leave_the_cache_unsynced() {
        for (reply, failure, expected) in [
            (
                stdout("XILINX_HLS=\nXILINX_VITIS=\n"),
                None,
                &["XILINX_HLS"][..],
            ),
            (
                (127, vec![], "settings64.sh: not found".into()),
                None,
                &["probe", "127"],
            ),
            (stdout(HLS), Some("/include"), &["mock tar-pipe failed"]),
        ] {
            let (_td, cache) = isolate_cache();
            let mut mock = MockFs::new(vec![reply]);
            mock.download_fail_on = failure;
            let err = mock.sync(&cache).unwrap_err();
            let XilinxError::RemoteTransfer(detail) = err else {
                panic!("wrong variant: {err:?}");
            };
            for part in expected {
                assert!(detail.contains(part), "{detail}");
            }
            assert!(!cache.join(".synced").exists());
        }
    }

    #[test]
    fn idempotent_second_call_skips_runner() {
        let (_td, cache) = isolate_cache();
        let mock = MockFs::hls();
        mock.sync(&cache).unwrap();
        let remaining = mock.ssh_exec_responses.borrow().len();
        mock.sync(&cache).unwrap();
        assert_eq!(remaining, mock.ssh_exec_responses.borrow().len());
        assert_eq!(mock.recorded_downloads.borrow().len(), 1);
    }

    #[test]
    fn fresh_sync_patches_new_headers_even_after_a_stale_marker() {
        for stale in [false, true] {
            let (_td, cache) = isolate_cache();
            let marker = cache.join(".patched_macos_complex");
            if stale {
                std::fs::create_dir_all(&cache).unwrap();
                std::fs::write(&marker, b"stale\n").unwrap();
            }
            let mut mock = MockFs::hls();
            mock.write_ap_special = true;
            mock.sync(&cache).unwrap();

            if cfg!(target_os = "macos") {
                let patched =
                    std::fs::read_to_string(cache.join("include/etc/ap_fixed_special.h")).unwrap();
                assert!(patched.contains("#include <complex>"));
                assert!(!patched.contains("template<typename _Tp> class complex"));
                assert_eq!(std::fs::read_to_string(marker).unwrap(), "patched\n");
            } else {
                assert!(!marker.exists());
            }
        }
    }

    #[test]
    fn synced_marker_skips_download_but_still_applies_patch() {
        let (_td, cache) = isolate_cache();
        let header = special_header(&cache.join("include"), "");
        std::fs::write(cache.join(".synced"), b"/opt/xilinx/hls\n").unwrap();
        let mock = MockFs::default();
        mock.sync(&cache).unwrap();
        assert!(mock.recorded_downloads.borrow().is_empty());
        if cfg!(target_os = "macos") {
            assert!(cache.join(".patched_macos_complex").is_file());
            assert!(std::fs::read_to_string(header)
                .unwrap()
                .contains("#include <complex>"));
        }
    }

    #[test]
    fn patch_marker_prevents_repeated_patching() {
        let (_td, cache) = isolate_cache();
        let header = special_header(&cache.join("include"), "");
        std::fs::write(cache.join(".patched_macos_complex"), b"patched\n").unwrap();
        let modified = || std::fs::metadata(&header).unwrap().modified().unwrap();
        let before = modified();
        apply_macos_vendor_patch(&cache).unwrap();
        assert_eq!(before, modified(), "marker must prevent file modification");
    }
}
