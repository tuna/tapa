use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::Command;

/// Read the current tool settings. The caller already inherits everything else.
pub fn xilinx_environ() -> HashMap<OsString, OsString> {
    let settings = which::which("vitis_hls")
        .or_else(|_| which::which("vivado"))
        .ok()
        .and_then(|bin| Some(bin.parent()?.parent()?.join("settings64.sh")));
    let setup = std::env::var_os("XILINX_XRT").map(|dir| PathBuf::from(dir).join("setup.sh"));
    source(settings.into_iter().chain(setup))
}

fn source(scripts: impl Iterator<Item = PathBuf>) -> HashMap<OsString, OsString> {
    const SOURCE: &str = r#"script=$1; shift; . "$script" >&2 && env -0"#;
    let mut env = HashMap::new();
    for script in scripts.filter(|p| p.exists()) {
        // Give the next script the settings so far. Keep script arguments
        // empty and separate any banners from the NUL-delimited records.
        let Ok(out) = Command::new("bash")
            .envs(&env)
            .args(["-c", SOURCE, "bash"])
            .arg(script)
            .output()
        else {
            continue;
        };
        if out.status.success() {
            env = out.stdout.split(|&b| b == 0).filter_map(change).collect();
        }
    }
    env
}

fn change(entry: &[u8]) -> Option<(OsString, OsString)> {
    let mut fields = entry.splitn(2, |&b| b == b'=').map(OsStr::from_bytes);
    let (key, value) = (fields.next()?, fields.next()?);
    (std::env::var_os(key).as_deref() != Some(value)).then(|| (key.to_owned(), value.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xrt_sees_the_current_tool_settings_in_order() {
        let root = tempfile::tempdir().expect("temp dir");
        let setup = root.path().join("setup.sh");
        std::fs::write(&setup, r#"export FRT_CHAIN="$FRT_CHAIN=xrt""#).expect("setup script");
        for version in ["one", "two"] {
            let dir = root.path().join(format!("Tools $HOME; {version}"));
            std::fs::create_dir_all(&dir).expect("tool directory");
            let settings = dir.join("settings64.sh");
            let script = format!(r#"test "$#" = 0 && export FRT_CHAIN=$'{version}\xff'"#);
            std::fs::write(&settings, script).expect("settings script");
            let env = source([settings, setup.clone()].into_iter());
            let expected = [version.as_bytes(), b"\xff=xrt"].concat();
            assert!(env
                .get(OsStr::new("FRT_CHAIN"))
                .is_some_and(|v| v.as_bytes() == expected));
        }
    }
}
