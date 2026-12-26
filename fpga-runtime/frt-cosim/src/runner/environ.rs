use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

pub fn xilinx_environ() -> &'static HashMap<String, String> {
    static CACHE: OnceLock<HashMap<String, String>> = OnceLock::new();
    CACHE.get_or_init(compute_xilinx_environ)
}

fn compute_xilinx_environ() -> HashMap<String, String> {
    let settings = which::which("vitis_hls")
        .or_else(|_| which::which("vivado"))
        .ok()
        .and_then(|bin| Some(bin.parent()?.parent()?.join("settings64.sh")));
    let setup = std::env::var("XILINX_XRT")
        .ok()
        .map(|dir| Path::new(&dir).join("setup.sh"));
    let mut env = std::env::vars().collect();
    for script in settings.into_iter().chain(setup).filter(|p| p.exists()) {
        merge_sourced_env(&script, &mut env);
    }
    env
}

fn merge_sourced_env(script: &Path, env: &mut HashMap<String, String>) {
    // The path goes in as an argument, not into the command text, where a
    // space or a `$` in an install path would change what is sourced; the
    // script then sees no arguments, as when sourced by hand.
    let Ok(out) = Command::new("bash")
        .args(["-c", "script=$1; shift; . \"$script\" && env -0", "bash"])
        .arg(script)
        .output()
    else {
        return;
    };
    if out.status.success() {
        for entry in String::from_utf8_lossy(&out.stdout).split('\0') {
            if let Some((k, v)) = entry.split_once('=') {
                env.insert(k.to_owned(), v.to_owned());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::merge_sourced_env;
    use std::collections::HashMap;

    /// Tool installs may sit under a path with spaces or shell
    /// metacharacters; the script is sourced from that path as is.
    #[test]
    fn a_settings_script_under_any_path_is_sourced() {
        let root = tempfile::tempdir().expect("temp dir");
        let dir = root.path().join("Xilinx Tools $HOME;");
        std::fs::create_dir_all(&dir).expect("install dir");
        let script = dir.join("settings64.sh");
        std::fs::write(&script, "export FRT_SOURCED_PROBE=1\n").expect("write script");
        let mut env = HashMap::new();
        merge_sourced_env(&script, &mut env);
        assert_eq!(env.get("FRT_SOURCED_PROBE").map(String::as_str), Some("1"));
    }
}
