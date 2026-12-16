//! The CLI chooses a remote tool host from `~/.taparc` and `--remote-*`.
//!
//! Parse the command-line host before touching the file. Its supplied
//! fields replace even invalid YAML values before `RemoteConfig` checks
//! the merged mapping. Other flags override the validated settings.
//! Only `bootstrap_remote` contacts the host to sync vendor headers.

use std::path::{Path, PathBuf};

use serde_yaml::{Mapping, Value};
use tapa_xilinx::{sync_remote_vendor_includes, RemoteConfig, SshSession};

use crate::error::{CliError, Result};
use crate::globals::GlobalArgs;

/// Env var consulted before falling back to `$HOME/.taparc`. Tests use
/// this to point the loader at a temporary directory; production users
/// do not need to set it.
const TAPARC_PATH_ENV: &str = "TAPA_RC_PATH";

/// Resolve the on-disk path to `~/.taparc`. Returns `None` when neither
/// `TAPA_RC_PATH` nor `HOME` is set.
fn taparc_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os(TAPARC_PATH_ENV) {
        return Some(PathBuf::from(p));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".taparc"))
}

/// Parse `user@host[:port]` with the user and port both optional.
fn parse_remote_host_spec(spec: &str) -> std::result::Result<RemoteHostSpec<'_>, String> {
    let (user, rest) = match spec.split_once('@') {
        Some((u, r)) => (Some(u), r),
        None => (None, spec),
    };
    let (host, port) = match rest.rsplit_once(':') {
        Some((h, p)) => {
            let port: u16 = p
                .parse()
                .map_err(|e| format!("invalid port `{p}` in `--remote-host`: {e}"))?;
            (h, Some(port))
        }
        None => (rest, None),
    };
    if host.is_empty() {
        return Err(format!("`--remote-host` is missing a host: `{spec}`"));
    }
    Ok(RemoteHostSpec { user, host, port })
}

#[derive(Debug)]
struct RemoteHostSpec<'a> {
    user: Option<&'a str>,
    host: &'a str,
    port: Option<u16>,
}

/// Missing files, empty documents and absent or null remote sections
/// all contribute no settings. Reject malformed mappings at either level.
fn load_taparc_remote_section(path: &Path) -> Result<Mapping> {
    let invalid = |message| CliError::RemoteConfigParse {
        path: path.to_path_buf(),
        message,
    };
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Mapping::new()),
        Err(e) => return Err(invalid(e.to_string())),
    };
    let mapping = |value, expected: &str| match value {
        Value::Mapping(map) => Ok(map),
        Value::Null => Ok(Mapping::new()),
        other @ (Value::Bool(_)
        | Value::Number(_)
        | Value::String(_)
        | Value::Sequence(_)
        | Value::Tagged(_)) => Err(invalid(format!("expected {expected}, got {other:?}"))),
    };
    let doc = serde_yaml::from_str(&text).map_err(|e| invalid(e.to_string()))?;
    let mut root = mapping(doc, "a top-level YAML mapping")?;
    mapping(
        root.remove("remote").unwrap_or_default(),
        "`remote` to be a YAML mapping",
    )
}

/// Apply non-host CLI overrides to the resolved remote configuration.
fn apply_cli_overrides(cfg: &mut RemoteConfig, globals: &GlobalArgs) {
    if let Some(p) = globals.remote_key_file.as_deref() {
        cfg.key_file = Some(crate::util::utf8(p));
    }
    if let Some(s) = globals.remote_xilinx_settings.as_deref() {
        cfg.xilinx_settings = Some(s.to_string());
    }
    if let Some(d) = globals.remote_ssh_control_dir.as_deref() {
        cfg.ssh_control_dir = Some(crate::util::utf8(d));
    }
    if let Some(p) = globals.remote_ssh_control_persist.as_deref() {
        cfg.ssh_control_persist = p.to_string();
    }
    if globals.remote_disable_ssh_mux {
        cfg.ssh_multiplex = false;
    }
    cfg.normalize_paths();
}

/// Build the active `RemoteConfig` (or `None`) from `~/.taparc` plus
/// the CLI override flags, without connecting to the tool host.
pub fn build_remote_config(globals: &GlobalArgs) -> Result<Option<RemoteConfig>> {
    let host = globals
        .remote_host
        .as_deref()
        .map(parse_remote_host_spec)
        .transpose()
        .map_err(CliError::InvalidArg)?;
    let taparc = taparc_path();
    let mut map = taparc
        .as_deref()
        .map(load_taparc_remote_section)
        .transpose()?
        .unwrap_or_default();
    if let Some(spec) = host {
        map.insert("host".into(), spec.host.into());
        if let Some(user) = spec.user {
            map.insert("user".into(), user.into());
        }
        if let Some(port) = spec.port {
            map.insert("port".into(), port.into());
        }
    } else if !map.contains_key("host") {
        return Ok(None);
    }

    let source_path = taparc.unwrap_or_else(|| PathBuf::from("<merged>"));
    let mut cfg =
        RemoteConfig::from_yaml_value(Value::Mapping(map), crate::util::utf8(&source_path))
            .map_err(|e| CliError::RemoteConfigParse {
                path: source_path,
                message: e.to_string(),
            })?;
    apply_cli_overrides(&mut cfg, globals);
    Ok(Some(cfg))
}

/// Side effects after a config is resolved: sync vendor includes from
/// the remote and export `XILINX_HLS`/`XILINX_VITIS` defaults into the
/// process environment. Sync failures are logged and swallowed so test
/// environments without SSH still run.
fn sync_and_export_env(cfg: &RemoteConfig) {
    let session = SshSession::new(cfg.clone());
    match sync_remote_vendor_includes(&session) {
        Ok(cache_dir) => {
            // `setdefault` semantics: never clobber an explicit
            // `XILINX_HLS=...` already exported by the user.
            for name in tapa_xilinx::runtime::process::HLS_ROOT_VARS {
                if std::env::var_os(name).is_none() {
                    std::env::set_var(name, cache_dir.as_str());
                }
            }
        }
        Err(e) => {
            log::warn!("remote vendor-header sync failed: {e}");
        }
    }
}

/// Top-level bootstrap. Reads `~/.taparc`, applies CLI overrides,
/// triggers the vendor-include sync, exports `XILINX_HLS` /
/// `XILINX_VITIS`, and returns the active config (or `None`).
pub fn bootstrap_remote(globals: &GlobalArgs) -> Result<Option<RemoteConfig>> {
    let cfg = build_remote_config(globals)?;
    if let Some(c) = cfg.as_ref() {
        log::info!(
            "using remote host {}@{}:{} for vendor tools",
            c.user,
            c.host,
            c.port,
        );
        sync_and_export_env(c);
    }
    Ok(cfg)
}
#[cfg(test)]
#[path = "remote_config/tests.rs"]
mod tests;
