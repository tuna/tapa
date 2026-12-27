//! Device / platform resolution helpers for `tapa synth`. The resolved
//! values are persisted by the caller into `<work_dir>/tapa.json`.
//!
//! Splits the platform-directory lookup and the
//! `--platform` / `--part-num` / `--clock-period` precedence rules out
//! of `mod.rs` so the dispatcher stays focused on flow.

use camino::{Utf8Path, Utf8PathBuf};

use tapa_ir::Target;
use tapa_xilinx::{find_slash_platform, parse_platform_info, DeviceInfo, SLASH_PLATFORMS};

use crate::error::{CliError, Result};

use super::SynthArgs;

/// The graph compiler takes a platform in preference to a part. Place on
/// that same array, even when the PL build has a part override.
pub(in crate::steps) fn platform_info(
    dir: &Utf8PathBuf,
    args: &SynthArgs,
    vitis_link: bool,
) -> Result<(DeviceInfo, Option<bool>)> {
    let part = args.part_num.as_deref();
    let (info, versal) = parse_platform_info(
        dir,
        part.filter(|_| !args.aie_place),
        args.clock_period,
        vitis_link,
    )?;
    if let Some(part) = part.filter(|part| !part.eq_ignore_ascii_case(&info.part_num)) {
        return Err(CliError::InvalidArg(format!(
            "`--aie-place` requires `--part-num {part}` to match platform part `{}`",
            info.part_num
        )));
    }
    Ok((info, versal))
}

/// Check built-in SLASH shells first. Each requires the SLASH target and
/// a matching part. Other targets use the installed platform or explicit
/// part and clock.
pub(super) fn resolve_device_info(
    args: &SynthArgs,
    target: Target,
) -> Result<(DeviceInfo, Option<bool>)> {
    let part = args.part_num.as_deref();
    let platform = args.platform.as_deref();
    if let Some(shell) = platform.and_then(find_slash_platform) {
        let platform = shell.name;
        if target != Target::XilinxSlash {
            return Err(CliError::InvalidArg(format!(
                "`--platform {platform}` is a SLASH shell, but this work directory \
                 targets `{}`; analyze with `--target xilinx-slash`",
                target.as_str(),
            )));
        }
        if let Some(part) = part.filter(|&part| part != shell.part_num) {
            return Err(CliError::InvalidArg(format!(
                "`--part-num {part}` does not match `--platform {platform}`, \
                 which builds part `{}`",
                shell.part_num,
            )));
        }
        let device = DeviceInfo {
            part_num: shell.part_num.to_string(),
            clock_period: args.clock_period.unwrap_or(shell.default_clock_period),
        };
        return Ok((device, None));
    }
    if target == Target::XilinxSlash {
        let prefix = platform.map_or_else(String::new, |name| {
            format!("`--platform {name}` is not a SLASH shell; ")
        });
        let shells = SLASH_PLATFORMS
            .iter()
            .map(|shell| format!("`--platform {}`", shell.name))
            .collect::<Vec<_>>()
            .join(" or ");
        return Err(CliError::InvalidArg(format!(
            "{prefix}the `xilinx-slash` target requires {shells}"
        )));
    }
    if let Some(platform) = platform {
        let resolved = resolve_platform_dir(platform).ok_or_else(|| {
            CliError::InvalidArg(format!(
                "cannot find the specified platform `{platform}`; are you sure it has \
                 been installed, e.g., in `/opt/xilinx/platforms`?",
            ))
        })?;
        return platform_info(&resolved, args, target == Target::XilinxVitis);
    }

    let missing = |field: &str, flag: &str| {
        CliError::InvalidArg(format!(
            "cannot determine the target {field}; please either specify \
             `--platform` so the target {field} can be extracted from it, or \
             specify `{flag}` directly."
        ))
    };
    let device = DeviceInfo {
        part_num: part
            .ok_or_else(|| missing("part number", "--part-num"))?
            .to_owned(),
        clock_period: args
            .clock_period
            .ok_or_else(|| missing("clock period", "--clock-period"))?,
    };
    Ok((device, None))
}

pub fn resolve_platform_dir(platform: &str) -> Option<Utf8PathBuf> {
    let raw = Utf8Path::new(platform);
    let name = raw.file_name()?;
    if raw.is_dir() {
        return Some(raw.to_owned());
    }
    let normalized = name.replace([':', '.'], "_");
    let direct = raw.with_file_name(&normalized);
    if direct.is_dir() {
        return Some(direct);
    }
    // Only a bare platform name can select a machine installation.
    if platform != name {
        return None;
    }
    // Alveo shells install under `platforms/`. Vitis ships its own base
    // platforms (VCK190, VEK280, ...) under `base_platforms/`.
    let roots = [
        Some("/opt/xilinx".to_owned()),
        std::env::var("XILINX_VITIS").ok(),
        std::env::var("XILINX_SDX").ok(),
    ];
    for root in roots.into_iter().flatten() {
        for dir in ["platforms", "base_platforms"] {
            let candidate = Utf8Path::new(&root).join(dir).join(&normalized);
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    use clap::Parser;

    use crate::steps::synth::fixtures::parse_synth;

    const V80_PART: &str = "xcv80-lsva4737-2MHP-e-S";

    #[test]
    fn part_num_without_clock_errors() {
        let args = parse_synth(&["--part-num", "xcvu37p"]);
        let err = resolve_device_info(&args, Target::XilinxVitis).expect_err("missing clock");
        assert!(matches!(err, CliError::InvalidArg(ref m) if m.contains("clock period")));
    }

    #[test]
    fn part_num_and_clock_resolve_without_platform() {
        let args = parse_synth(&[
            "--part-num",
            "xcvu37p-fsvh2892-2L-e",
            "--clock-period",
            "3.33",
        ]);
        let (info, versal) = resolve_device_info(&args, Target::XilinxVitis).expect("must resolve");
        assert_eq!(versal, None);
        assert_eq!(info.part_num, "xcvu37p-fsvh2892-2L-e");
        assert_eq!(info.clock_period.picoseconds(), 3330);
    }

    #[test]
    fn invalid_clock_period_is_rejected_by_clap() {
        for value in ["0", "-1", "NaN", "inf"] {
            let clock_arg = format!("--clock-period={value}");
            let error = SynthArgs::try_parse_from([
                "synth",
                "--part-num",
                "xcvu37p-fsvh2892-2L-e",
                &clock_arg,
            ])
            .expect_err("invalid clock period");
            assert!(error.to_string().contains("clock period"), "{error}");
        }
    }

    #[test]
    fn an_explicit_platform_directory_takes_precedence_over_its_normalized_name() {
        let dir = tempfile::tempdir().expect("tempdir");
        let raw = "weird_platform:1.0";
        let normalized = "weird_platform_1_0";
        let target = dir.path().join(normalized);
        std::fs::create_dir_all(&target).expect("mkdir");
        let qualified = dir.path().join(raw);
        let resolve = || resolve_platform_dir(qualified.to_str().unwrap());
        assert_eq!(resolve().unwrap(), target);
        std::fs::create_dir(&qualified).unwrap();
        assert_eq!(resolve().unwrap(), qualified);
    }

    #[test]
    fn slash_platform_on_slash_target_takes_the_table_defaults() {
        let args = parse_synth(&["--platform", "slash_v80_service"]);
        let (info, versal) = resolve_device_info(&args, Target::XilinxSlash).expect("must resolve");
        assert_eq!(versal, None);
        assert_eq!(info.part_num, V80_PART);
        assert_eq!(info.clock_period.picoseconds(), 3330);
    }

    #[test]
    fn slash_platform_clock_override_wins_over_the_table_default() {
        let args = parse_synth(&["--platform", "slash_v80_service", "--clock-period", "5"]);
        let (info, _) = resolve_device_info(&args, Target::XilinxSlash).expect("must resolve");
        assert_eq!(info.clock_period.picoseconds(), 5000);
    }

    #[test]
    fn slash_platform_accepts_only_the_table_part() {
        let args = parse_synth(&["--platform", "slash_v80_service", "--part-num", V80_PART]);
        let (info, _) = resolve_device_info(&args, Target::XilinxSlash).expect("must resolve");
        assert_eq!(info.part_num, V80_PART);

        let args = parse_synth(&["--platform", "slash_v80_service", "--part-num", "xcu280"]);
        let err = resolve_device_info(&args, Target::XilinxSlash).expect_err("part clash");
        assert!(
            matches!(err, CliError::InvalidArg(ref m) if m.contains(V80_PART)),
            "{err}"
        );
    }

    #[test]
    fn slash_platform_rejects_every_other_target() {
        for target in [Target::XilinxVitis, Target::XilinxHls] {
            let args = parse_synth(&["--platform", "slash_v80_service"]);
            let err = resolve_device_info(&args, target).expect_err("target clash");
            assert!(
                matches!(err, CliError::InvalidArg(ref m)
                    if m.contains("xilinx-slash") && m.contains(target.as_str())),
                "{err}"
            );
        }
    }

    #[test]
    fn slash_target_rejects_non_slash_and_missing_platforms() {
        // A non-SLASH `--platform` must not fall through to the directory
        // search on the SLASH target.
        let args = parse_synth(&["--platform", "xilinx_u250_gen3x16_xdma_4_1_202210_1"]);
        let err = resolve_device_info(&args, Target::XilinxSlash).expect_err("wrong shell");
        assert!(
            matches!(err, CliError::InvalidArg(ref m)
                if m.contains("not a SLASH shell") && m.contains("slash_v80_service")),
            "{err}"
        );

        let args = parse_synth(&["--part-num", V80_PART, "--clock-period", "3.33"]);
        let err = resolve_device_info(&args, Target::XilinxSlash).expect_err("no shell");
        assert!(
            matches!(err, CliError::InvalidArg(ref m) if m.contains("slash_v80_service")),
            "{err}"
        );
    }
}
