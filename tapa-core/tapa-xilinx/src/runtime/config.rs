//! `~/.taparc` YAML schema for remote Xilinx tool execution.
//!
//! The runtime config schema:
//! - `user` defaults to the login name, not `None`;
//! - `~` is expanded in `key_file` and `ssh_control_dir`;
//! - unknown fields are ignored so additions do not fault the
//!   Rust loader;
//! - `from_env` seeds from the `REMOTE_*` names used in `VARS.local.bzl`.

use camino::Utf8PathBuf;
use serde::Deserialize;

use crate::error::{Result, XilinxError};

fn default_port() -> u16 {
    22
}

fn default_work_dir() -> String {
    "/tmp/tapa-remote".to_string()
}

fn default_ssh_control_persist() -> String {
    "30m".to_string()
}

fn default_ssh_multiplex() -> bool {
    true
}

fn environment(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

fn username(get: impl Fn(&str) -> Option<String>) -> String {
    ["USER", "LOGNAME", "USERNAME"]
        .into_iter()
        .find_map(get)
        .unwrap_or_else(|| "unknown".into())
}

fn current_username() -> String {
    username(environment)
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RemoteConfig {
    pub host: String,

    #[serde(default = "current_username")]
    pub user: String,

    #[serde(default = "default_port")]
    pub port: u16,

    #[serde(default)]
    pub key_file: Option<Utf8PathBuf>,

    #[serde(default)]
    pub xilinx_settings: Option<String>,

    #[serde(default = "default_work_dir")]
    pub work_dir: String,

    #[serde(default)]
    pub ssh_control_dir: Option<Utf8PathBuf>,

    #[serde(default = "default_ssh_control_persist")]
    pub ssh_control_persist: String,

    #[serde(default = "default_ssh_multiplex")]
    pub ssh_multiplex: bool,
}

impl RemoteConfig {
    /// Expand home-relative paths after configuration overrides.
    pub fn normalize_paths(&mut self) {
        for path in self.key_file.iter_mut().chain(&mut self.ssh_control_dir) {
            if let std::borrow::Cow::Owned(expanded) = shellexpand::tilde(path.as_str()) {
                *path = expanded.into();
            }
        }
    }

    /// Decode a remote mapping already parsed by a configuration loader,
    /// applying schema defaults and tilde expansion.
    pub fn from_yaml_value(
        value: serde_yaml::Value,
        path: impl AsRef<camino::Utf8Path>,
    ) -> Result<Self> {
        let mut cfg: Self =
            serde_yaml::from_value(value).map_err(|source| XilinxError::Config {
                path: path.as_ref().to_path_buf(),
                source,
            })?;
        cfg.normalize_paths();
        Ok(cfg)
    }

    /// Build a `RemoteConfig` from environment variables matching the
    /// `VARS.local.bzl` naming used by the integration tests.
    /// `REMOTE_HOST` is required; everything else falls back to the
    /// same defaults as the YAML parser.
    pub fn from_env() -> Option<Self> {
        Self::from_vars(environment)
    }

    fn from_vars(get: impl Fn(&str) -> Option<String>) -> Option<Self> {
        let mut cfg = Self {
            host: get("REMOTE_HOST")?,
            user: get("REMOTE_USER").unwrap_or_else(|| username(&get)),
            port: get("REMOTE_PORT")
                .and_then(|s| s.parse().ok())
                .unwrap_or_else(default_port),
            key_file: get("REMOTE_KEY_FILE").map(Utf8PathBuf::from),
            xilinx_settings: resolve_xilinx_settings(
                get("REMOTE_XILINX_SETTINGS").as_deref(),
                get("REMOTE_XILINX_TOOL_PATH").as_deref(),
            ),
            work_dir: get("REMOTE_WORK_DIR").unwrap_or_else(default_work_dir),
            ssh_control_dir: get("REMOTE_SSH_CONTROL_DIR").map(Utf8PathBuf::from),
            ssh_control_persist: get("REMOTE_SSH_CONTROL_PERSIST")
                .unwrap_or_else(default_ssh_control_persist),
            ssh_multiplex: get("REMOTE_SSH_MULTIPLEX").map_or_else(default_ssh_multiplex, |s| {
                matches!(
                    s.trim().to_lowercase().as_str(),
                    "true" | "yes" | "1" | "on"
                )
            }),
        };
        cfg.normalize_paths();
        Some(cfg)
    }
}

/// The runner sources a script. `VARS.local.bzl` can provide either
/// the installation directory or a custom script as the tool path.
#[must_use]
pub(crate) fn resolve_xilinx_settings(
    explicit_settings: Option<&str>,
    tool_root: Option<&str>,
) -> Option<String> {
    if let Some(path) = explicit_settings.map(str::trim).filter(|p| !p.is_empty()) {
        return Some(path.into());
    }
    match tool_root?.trim() {
        "" => None,
        script if script.ends_with(".sh") => Some(script.into()),
        root => Some(format!("{}/settings64.sh", root.trim_end_matches('/'))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VALID: &str = "
host: fpga01.example.com
user: alice
port: 2222
key_file: ~/.ssh/id_ed25519
xilinx_settings: /opt/xilinx/Vitis/2023.2/settings64.sh
";

    fn cfg_from_yaml(text: &str) -> Result<RemoteConfig> {
        RemoteConfig::from_yaml_value(serde_yaml::from_str(text).unwrap(), "/tmp/.taparc")
    }

    #[test]
    fn parses_valid_taparc_and_expands_tilde() {
        let cfg = cfg_from_yaml(VALID).unwrap();
        assert_eq!(cfg.host, "fpga01.example.com");
        assert_eq!(cfg.user, "alice");
        assert_eq!(cfg.port, 2222);
        let home = directories::BaseDirs::new().unwrap();
        assert_eq!(
            cfg.key_file.unwrap().as_std_path(),
            home.home_dir().join(".ssh/id_ed25519")
        );
        assert!(cfg.ssh_multiplex);
    }

    #[test]
    fn unknown_fields_are_accepted() {
        // Unknown keys are ignored so newer config files remain readable.
        let cfg = cfg_from_yaml("host: h\nfuture_field: yes\n").unwrap();
        assert_eq!(cfg.host, "h");
    }

    #[test]
    fn wrong_type_surfaces_config_error() {
        let err = cfg_from_yaml("host: h\nport: not-a-number\n").unwrap_err();
        assert!(matches!(err, XilinxError::Config { .. }));
    }

    // Keep these fixtures independent of each other and of a developer's
    // configured remote. Other tests may read the environment concurrently.
    fn from_vars(vars: &[(&str, &str)]) -> Option<RemoteConfig> {
        RemoteConfig::from_vars(|name| {
            vars.iter()
                .find_map(|&(k, v)| (k == name).then(|| v.into()))
        })
    }

    #[test]
    fn remote_host_is_required_and_defaults_match_yaml() {
        assert!(from_vars(&[]).is_none());
        let mut yaml = cfg_from_yaml("host: h\n").unwrap();
        assert_eq!(yaml.host, "h");
        assert_eq!(yaml.port, 22);
        assert_eq!(yaml.work_dir, "/tmp/tapa-remote");
        assert_eq!(yaml.ssh_control_persist, "30m");
        assert!(yaml.ssh_multiplex);
        assert_eq!(yaml.user, current_username());
        assert!(yaml.key_file.is_none() && yaml.xilinx_settings.is_none());

        yaml.user = "testuser".into();
        let cfg = from_vars(&[("REMOTE_HOST", "h"), ("USER", "testuser")]).unwrap();
        assert_eq!(cfg, yaml);
    }

    #[test]
    fn from_env_seeds_from_remote_vars() {
        let cfg = from_vars(&[
            ("REMOTE_HOST", "fpga-ci.example.com"),
            ("REMOTE_USER", "ci"),
            ("REMOTE_PORT", "2323"),
            ("REMOTE_KEY_FILE", "/tmp/ci_key"),
            ("REMOTE_XILINX_TOOL_PATH", "/opt/xilinx"),
            ("REMOTE_SSH_MULTIPLEX", "false"),
        ])
        .unwrap();
        assert_eq!(cfg.host, "fpga-ci.example.com");
        assert_eq!(cfg.user, "ci");
        assert_eq!(cfg.port, 2323);
        assert_eq!(cfg.key_file, Some("/tmp/ci_key".into()));
        assert_eq!(
            cfg.xilinx_settings.as_deref(),
            Some("/opt/xilinx/settings64.sh")
        );
        assert!(!cfg.ssh_multiplex);
    }

    #[test]
    fn remote_vars_override_defaults_and_local_user() {
        let cfg = from_vars(&[
            ("USER", "testuser"),
            ("REMOTE_HOST", "env-host"),
            ("REMOTE_USER", "env-user"),
            ("REMOTE_PORT", "9999"),
            ("REMOTE_WORK_DIR", "/env/work"),
            ("REMOTE_SSH_CONTROL_PERSIST", "1h"),
            ("REMOTE_SSH_MULTIPLEX", "false"),
        ])
        .unwrap();
        assert_eq!(cfg.host, "env-host");
        assert_eq!(cfg.user, "env-user");
        assert_eq!(cfg.port, 9999);
        assert_eq!(cfg.work_dir, "/env/work");
        assert_eq!(cfg.ssh_control_persist, "1h");
        assert!(!cfg.ssh_multiplex);
    }

    #[test]
    fn remote_settings_prefer_an_explicit_script_and_accept_tool_roots() {
        let root = "/opt/tapa/software/tools/xilinx";
        let script = "/opt/xilinx/Vitis/2023.2/settings64.sh";
        for (settings, path, expected) in [
            (Some(script), Some(root), Some(script)),
            (
                None,
                Some(root),
                Some("/opt/tapa/software/tools/xilinx/settings64.sh"),
            ),
            (None, Some("/opt/x/"), Some("/opt/x/settings64.sh")),
            (None, Some("/opt/my/custom.sh"), Some("/opt/my/custom.sh")),
            (None, None, None),
            (Some(""), Some("  "), None),
        ] {
            let cfg = RemoteConfig::from_vars(|key| match key {
                "REMOTE_HOST" => Some("h".into()),
                "REMOTE_XILINX_SETTINGS" => settings.map(String::from),
                "REMOTE_XILINX_TOOL_PATH" => path.map(String::from),
                _ => None,
            })
            .unwrap();
            assert_eq!(
                cfg.xilinx_settings.as_deref(),
                expected,
                "{settings:?} {path:?}"
            );
        }
    }
}
