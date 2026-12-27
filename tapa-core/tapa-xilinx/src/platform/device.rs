//! `.xpfm` / `.hpfm` device config parsing.
//!
//! An installed platform's `.xpfm` names a hardware archive (`.xsa`/`.dsa`).
//! Its `.hpfm` XML document supplies the part number and default clock.

use camino::{Utf8Path, Utf8PathBuf};
use quick_xml::events::{BytesStart, Event};
use quick_xml::Reader;
use std::io::{Cursor, Read, Seek};
use tapa_ir::ClockPeriod;

use crate::error::{Result, XilinxError};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub part_num: String,
    pub clock_period: ClockPeriod,
}

fn invalid(detail: impl Into<String>) -> XilinxError {
    XilinxError::DeviceConfig {
        path: Utf8PathBuf::new(),
        detail: detail.into(),
    }
}

/// Extract an attribute value by its local name.
fn attr_value(e: &BytesStart<'_>, name: &str) -> Result<Option<String>> {
    for attr in e.attributes() {
        let attr =
            attr.map_err(|e| invalid(format!("cannot parse a platform XML attribute: {e}")))?;
        if attr.key.local_name().as_ref() == name {
            return Ok(Some(
                attr.normalized_value(quick_xml::XmlVersion::Implicit1_0)?
                    .into_owned(),
            ));
        }
    }
    Ok(None)
}

/// Parse the `.hpfm` XML document body (namespace-aware).
///
/// Scans for `platformInfo` / `xd:platformInfo` and extracts
/// `deviceInfo@name` and the period of the platform's default clock: the
/// `clock` whose `id` is `systemClocks@defaultClock`, falling back to id
/// `"0"`. On Alveo shells the default is id 0; a Versal base platform
/// declares another (VCK190: id 2, 312.5 MHz, while id 0 runs at 625 MHz),
/// and `v++` wires the kernel to the default. This is resilient to
/// different nesting depths (e.g. root `platform` vs root `component`).
pub fn parse_hpfm_xml(xml: &[u8]) -> Result<DeviceInfo> {
    parse_hpfm(xml)?.device(None)
}

/// The part and architecture come from the same device declaration.
/// Architecture alone is useful even for a description without clocks.
#[derive(Default)]
struct Hpfm {
    part: Option<String>,
    period: Option<String>,
    versal: bool,
}

fn parse_hpfm(xml: &[u8]) -> Result<Hpfm> {
    let mut reader = Reader::from_reader(xml);
    let mut platform = Hpfm::default();
    let mut default_clock = None;
    let mut periods = std::collections::BTreeMap::new();
    let mut depth = 0;

    loop {
        match reader
            .read_event()
            .map_err(|e| invalid(format!("cannot parse the .hpfm platform XML: {e}")))?
        {
            Event::Eof => break,
            Event::Start(e) if e.local_name().as_ref() == "platformInfo" => depth += 1,
            Event::End(e) if e.local_name().as_ref() == "platformInfo" => depth -= 1,
            Event::Start(e) | Event::Empty(e) if depth > 0 => match e.local_name().as_ref() {
                "deviceInfo" => {
                    platform.part = attr_value(&e, "name")?;
                    platform.versal = attr_value(&e, "architecture")?.as_deref() == Some("versal");
                }
                "systemClocks" => default_clock = attr_value(&e, "defaultClock")?,
                "clock" => {
                    if let (Some(id), Some(period)) =
                        (attr_value(&e, "id")?, attr_value(&e, "period")?)
                    {
                        periods.entry(id).or_insert(period);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    let default = default_clock.as_deref().unwrap_or("0");
    platform.period = periods.remove(default).or_else(|| periods.remove("0"));
    Ok(platform)
}

impl Hpfm {
    fn device(self, clock_override: Option<ClockPeriod>) -> Result<DeviceInfo> {
        let part_num = self
            .part
            .ok_or_else(|| invalid("the platform XML does not declare a part number"))?;
        let period = self
            .period
            .ok_or_else(|| invalid("the platform XML does not declare a clock period"))?;
        // Only the selected clock is a kernel target. An explicit override
        // takes precedence over the platform's default.
        let clock_period = clock_override
            .map_or_else(|| ClockPeriod::from_nanoseconds_str(&period), Ok)
            .and_then(ClockPeriod::require_target)
            .map_err(|e| invalid(e.to_string()))?;
        Ok(DeviceInfo {
            part_num,
            clock_period,
        })
    }
}

/// Parse an `.xpfm`-adjacent ZIP (`.xsa` / `.dsa`) that holds one
/// `.hpfm` XML entry.
pub fn parse_xpfm(bytes: &[u8]) -> Result<DeviceInfo> {
    parse_hpfm_xml(&archive_hpfm(Cursor::new(bytes))?)
}

/// The `.hpfm` XML entry of a platform archive (`.xsa` / `.dsa`).
fn archive_hpfm(reader: impl Read + Seek + Clone) -> Result<Vec<u8>> {
    let mut archive = crate::open_archive(reader)
        .map_err(|e| invalid(format!("cannot open the platform archive: {e}")))?;
    let index = archive
        .file_names()
        .position(|name| name.is_ok_and(|name| name.ends_with(".hpfm")))
        .ok_or_else(|| invalid("the platform archive contains no .hpfm entry"))?;
    let mut xml = Vec::new();
    archive
        .by_index(index)
        .map_err(|e| invalid(format!("cannot read the .hpfm entry: {e}")))?
        .read_to_end(&mut xml)?;
    Ok(xml)
}

/// Read only the platform description, even for an archive with a bitstream.
fn read_platform<T>(platform: &Utf8Path, select: impl FnOnce(Hpfm) -> Result<T>) -> Result<T> {
    let path = platform_archive(platform)?;
    let file = std::fs::File::open(&path)?;
    archive_hpfm(&file)
        .and_then(|xml| parse_hpfm(&xml))
        .and_then(select)
        .map_err(|error| match error {
            XilinxError::DeviceConfig { detail, .. } => XilinxError::DeviceConfig { path, detail },
            XilinxError::Xml(e) => XilinxError::DeviceConfig {
                path,
                detail: format!("cannot parse the .hpfm platform XML: {e}"),
            },
            other => other,
        })
}

// Try the literal directory before normalizing the last component of a
// platform identifier. Never rewrite a parent directory.
fn platform_candidate(raw: &Utf8Path) -> Option<Utf8PathBuf> {
    let name = raw.file_name()?;
    Some(if raw.is_dir() {
        raw.to_owned()
    } else {
        raw.with_file_name(name.replace([':', '.'], "_"))
    })
}

/// The local directory for synthesis. Only bare names can select an installation.
pub fn resolve_platform_dir(platform: &str) -> Option<Utf8PathBuf> {
    let raw = Utf8Path::new(platform);
    let direct = platform_candidate(raw)?;
    if direct.is_dir() {
        return Some(direct);
    }
    if raw.file_name() != Some(platform) {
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
            let candidate = Utf8Path::new(&root).join(dir).join(&direct);
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    None
}

/// v++ accepts a descriptor or a platform name, and runs from its own
/// job directory. Leave installed names and remote-only paths to that host.
pub(crate) fn vpp_platform(platform: &str) -> Result<String> {
    let raw = Utf8Path::new(platform);
    let descriptor = if raw.extension() == Some("xpfm") && raw.is_file() {
        Some(raw.to_owned())
    } else if let Some(dir) = platform_candidate(raw).filter(|p| p.is_dir()) {
        platform_xpfm(&dir)?
    } else {
        None
    };
    match descriptor {
        Some(path) => Ok(crate::util::utf8(std::path::absolute(path)?).into_string()),
        None => Ok(platform.to_owned()),
    }
}

/// Directory enumeration order must not select the synthesized part.
fn platform_file(dir: &Utf8Path, exts: &[&str], kind: &str) -> Result<Option<Utf8PathBuf>> {
    let entries =
        std::fs::read_dir(dir).map_err(|_| XilinxError::PlatformNotFound(dir.to_owned()))?;
    let mut selected = None;
    for entry in entries {
        let path = entry?.path();
        let Some(ext) = path.extension().and_then(|s| s.to_str()) else {
            continue;
        };
        if exts.contains(&ext) && path.metadata()?.is_file() && selected.replace(path).is_some() {
            return Err(XilinxError::DeviceConfig {
                path: dir.to_owned(),
                detail: format!("the platform has several {kind}"),
            });
        }
    }
    Ok(selected.map(crate::util::utf8))
}

/// Select the same platform description for the PL and AI Engine tools.
pub fn platform_xpfm(dir: &Utf8Path) -> Result<Option<Utf8PathBuf>> {
    platform_file(dir, &["xpfm"], "`.xpfm` descriptors")
}

/// The hardware archive (`.xsa`/`.dsa`) of the platform at `platform_path`:
/// the one its `.xpfm` names as `hardwarePlatform`, which is what `v++`
/// links against. A `hw/` directory may hold several (an extensible
/// platform keeps its base `.xsa` beside the one it ships), so directory
/// order is no answer. Without an `.xpfm`, the sole archive under `hw/`.
fn platform_archive(platform_path: &Utf8Path) -> Result<Utf8PathBuf> {
    if let Some(xpfm) = platform_xpfm(platform_path)? {
        let named = xpfm_hardware_platform(&std::fs::read(&xpfm)?)
            .map_err(|detail| XilinxError::DeviceConfig { path: xpfm, detail })?;
        let archive = platform_path.join(named);
        return if archive.is_file() {
            Ok(archive)
        } else {
            Err(XilinxError::PlatformNotFound(archive))
        };
    }
    let hw = platform_path.join("hw");
    platform_file(
        &hw,
        &["xsa", "dsa"],
        "hardware archives and no `.xpfm` naming one",
    )?
    .ok_or(XilinxError::PlatformNotFound(hw))
}

/// The `<path>/<name>` of an `.xpfm`'s `hardwarePlatform` element.
fn xpfm_hardware_platform(xml: &[u8]) -> std::result::Result<Utf8PathBuf, String> {
    let mut reader = Reader::from_reader(xml);
    let mut hardware = None;
    loop {
        match reader
            .read_event()
            .map_err(|e| format!("cannot parse the .xpfm platform XML: {e}"))?
        {
            Event::Eof => break,
            Event::Start(e) | Event::Empty(e) if e.local_name().as_ref() == "hardwarePlatform" => {
                if hardware.replace(e).is_some() {
                    return Err("the .xpfm names several `hardwarePlatform` entries".into());
                }
            }
            _ => {}
        }
    }
    let element = hardware.ok_or_else(|| "the .xpfm names no `hardwarePlatform`".to_owned())?;
    let attr = |name| {
        attr_value(&element, name)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| format!("the .xpfm `hardwarePlatform` has no `{name}`"))
    };
    Ok(Utf8PathBuf::from(attr("path")?).join(attr("name")?))
}

/// Whether the platform installed at `platform_path` is a Versal device,
/// its `deviceInfo` declaring the `versal` architecture: `v++ --link` makes
/// an `.xsa` for it, which `v++ --package` turns into the xclbin.
pub fn platform_is_versal(platform_path: &Utf8Path) -> Result<bool> {
    read_platform(platform_path, |platform| Ok(platform.versal))
}

/// Resolve the device and, for a Vitis link, its Versal flag from the same
/// archive. Part and clock overrides leave the architecture unchanged.
pub fn parse_platform_info(
    platform_path: &Utf8Path,
    part_num_override: Option<&str>,
    clock_period_override: Option<ClockPeriod>,
    vitis_link: bool,
) -> Result<(DeviceInfo, Option<bool>)> {
    read_platform(platform_path, |platform| {
        let versal = vitis_link.then_some(platform.versal);
        let mut info = platform.device(clock_period_override)?;
        if let Some(p) = part_num_override {
            info.part_num = p.to_string();
        }
        Ok((info, versal))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const HPFM_NO_NS: &str = r#"<?xml version="1.0"?>
<component>
  <platformInfo>
    <deviceInfo name="xcu250-figd2104-2L-e"/>
    <systemClocks>
      <clock id="0" period="3.333"/>
    </systemClocks>
  </platformInfo>
</component>"#;

    const HPFM_XD: &str = r#"<?xml version="1.0"?>
<xd:component xmlns:xd="http://www.xilinx.com/xd">
  <xd:platformInfo>
    <xd:deviceInfo xd:name="xcu250-figd2104-2L-e"/>
    <xd:systemClocks>
      <xd:clock xd:id="0" xd:period="3.333"/>
    </xd:systemClocks>
  </xd:platformInfo>
</xd:component>"#;

    #[test]
    fn parses_hpfm_without_namespace() {
        let info = parse_hpfm_xml(HPFM_NO_NS.as_bytes()).unwrap();
        assert_eq!(info.part_num, "xcu250-figd2104-2L-e");
        assert_eq!(info.clock_period.picoseconds(), 3333);
    }

    #[test]
    fn parses_hpfm_with_xd_prefix() {
        let info = parse_hpfm_xml(HPFM_XD.as_bytes()).unwrap();
        assert_eq!(info.part_num, "xcu250-figd2104-2L-e");
        assert_eq!(info.clock_period.picoseconds(), 3333);
    }

    #[test]
    fn versal_platform_takes_its_declared_default_clock() {
        // The VCK190 base platform: id 0 runs at 625 MHz, but v++ wires
        // kernels to the declared default, id 2.
        let xml = r#"<xd:platformInfo xmlns:xd="http://www.xilinx.com/xd">
          <xd:deviceInfo xd:name="xcvc1902-vsva2197-2MP-e-S"/>
          <xd:systemClocks xd:defaultClock="2">
            <xd:clock xd:name="CPU" xd:period="1000.000000"/>
            <xd:clock xd:id="0" xd:period="1.600000"/>
            <xd:clock xd:id="2" xd:period="3.200000"/>
          </xd:systemClocks>
        </xd:platformInfo>"#;
        let info = parse_hpfm_xml(xml.as_bytes()).unwrap();
        assert_eq!(info.clock_period.picoseconds(), 3200);
    }

    #[test]
    fn selected_platform_clock_must_survive_picosecond_rounding() {
        let xml = HPFM_XD.replace("3.333", "0.0001");
        let clock = ClockPeriod::from_picoseconds(3200);
        assert!(matches!(
            parse_hpfm_xml(xml.as_bytes()),
            Err(XilinxError::DeviceConfig { .. })
        ));
        assert_eq!(
            parse_hpfm(xml.as_bytes())
                .unwrap()
                .device(Some(clock))
                .unwrap()
                .clock_period,
            clock
        );
    }

    #[test]
    fn missing_part_number_is_typed_error() {
        let xml = r#"<platformInfo><systemClocks><clock id="0" period="3"/></systemClocks></platformInfo>"#;
        let err = parse_hpfm_xml(xml.as_bytes()).unwrap_err();
        assert!(matches!(err, XilinxError::DeviceConfig { .. }));
    }

    #[test]
    fn missing_clock_period_is_typed_error() {
        let xml = r#"<platformInfo><deviceInfo name="x"/></platformInfo>"#;
        let err = parse_hpfm_xml(xml.as_bytes()).unwrap_err();
        assert!(matches!(err, XilinxError::DeviceConfig { .. }));
    }

    fn build_xpfm_zip(hpfm: &str) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::<u8>::new());
        {
            let mut zw = zip::ZipWriter::new(&mut out);
            zw.start_file("shell.hpfm", zip::write::SimpleFileOptions::default())
                .unwrap();
            zw.write_all(hpfm.as_bytes()).unwrap();
            zw.finish().unwrap();
        }
        out.into_inner()
    }

    #[test]
    fn parse_xpfm_round_trips_fixture() {
        let zip = build_xpfm_zip(HPFM_XD);
        let info = parse_xpfm(&zip).unwrap();
        let with_preamble = [b"preamble".as_slice(), &zip].concat();
        assert_eq!(parse_xpfm(&with_preamble).unwrap(), info);
        assert_eq!(info.part_num, "xcu250-figd2104-2L-e");
        assert_eq!(info.clock_period.picoseconds(), 3333);
    }

    #[test]
    fn parse_xpfm_missing_hpfm_is_typed_error() {
        let mut out = std::io::Cursor::new(Vec::<u8>::new());
        {
            let mut zw = zip::ZipWriter::new(&mut out);
            zw.start_file("other.txt", zip::write::SimpleFileOptions::default())
                .unwrap();
            zw.write_all(b"no hpfm").unwrap();
            zw.finish().unwrap();
        }
        let err = parse_xpfm(&out.into_inner()).unwrap_err();
        assert!(matches!(err, XilinxError::DeviceConfig { .. }));
    }

    /// A Versal platform's `deviceInfo` names its architecture (the
    /// VCK5000's, abridged); an Alveo shell's names another.
    #[test]
    fn platform_is_versal_reads_the_device_architecture() {
        let archive = |hpfm: &str| {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join("hw")).unwrap();
            std::fs::write(dir.path().join("hw/hw.xsa"), build_xpfm_zip(hpfm)).unwrap();
            dir
        };
        let platform = |xml| platform_is_versal(&crate::util::utf8(archive(xml).path())).unwrap();
        assert!(platform(
            r#"<xd:platformInfo xmlns:xd="http://www.xilinx.com/xd">
              <xd:deviceInfo xd:name="xcvc1902-vsvd1760-2MP-e-S" xd:architecture="versal"/>
            </xd:platformInfo>"#
        ));
        assert!(!platform(
            r#"<platformInfo><deviceInfo name="xcu55c-fsvh2892-2L-e" architecture="virtexuplusHBM"/></platformInfo>"#
        ));

        // Neither a peer of platformInfo nor a sibling following an empty
        // platformInfo can supply the part or change its link mode.
        let xml = r#"<component>
          <deviceInfo name="other" architecture="versal"/>
          <platformInfo><deviceInfo name="shell"/><clock id="0" period="3"/></platformInfo>
          <platformInfo/><deviceInfo name="last" architecture="versal"/>
        </component>"#;
        let dir = archive(xml);
        let root = crate::util::utf8(dir.path());
        let (device, versal) = parse_platform_info(&root, None, None, true).unwrap();
        assert_eq!(device.part_num, "shell");
        assert_eq!(versal, Some(false));
        assert!(!platform_is_versal(&root).unwrap());
    }

    /// An extensible platform keeps its base `.xsa` beside the one its
    /// `.xpfm` names (`rapidstream_vhk158_pfm_202320_1`): the named one is
    /// the platform, whatever order the directory lists them in.
    #[test]
    fn the_xpfm_names_the_hardware_archive() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::util::utf8(dir.path());
        std::fs::create_dir(root.join("hw")).unwrap();
        let hpfm = |part: &str| {
            build_xpfm_zip(&format!(
                r#"<xd:platformInfo xmlns:xd="http://www.xilinx.com/xd">
                  <xd:deviceInfo xd:name="{part}"/>
                  <xd:systemClocks xd:defaultClock="0">
                    <xd:clock xd:id="0" xd:period="5.000050"/>
                  </xd:systemClocks>
                </xd:platformInfo>"#
            ))
        };
        std::fs::write(root.join("hw/a_base.xsa"), hpfm("xcbase")).unwrap();
        std::fs::write(root.join("hw/z_ext.xsa"), hpfm("xcext")).unwrap();
        assert!(matches!(
            parse_platform_info(&root, None, None, false),
            Err(XilinxError::DeviceConfig { .. })
        ));
        std::fs::write(
            root.join("pfm.xpfm"),
            r#"<sdx:platform xmlns:sdx="http://www.xilinx.com/sdx"><sdx:hardwarePlatforms>
               <sdx:hardwarePlatform sdx:name="z_ext.xsa" sdx:path="hw"/>
               <sdx:hwEmuPlatform sdx:path="hw_emu" sdx:name="hw_emu.xsa"/>
               </sdx:hardwarePlatforms></sdx:platform>"#,
        )
        .unwrap();
        let (info, _) = parse_platform_info(&root, None, None, false).expect("named archive");
        assert_eq!(info.part_num, "xcext");

        // Neither directory order nor descriptor order selects an archive.
        let base = r#"<hardwarePlatform path="hw" name="a_base.xsa"/>"#;
        let ext = r#"<hardwarePlatform path="hw" name="z_ext.xsa"/>"#;
        std::fs::write(root.join("base.xpfm"), base).unwrap();
        assert!(matches!(
            platform_xpfm(&root),
            Err(XilinxError::DeviceConfig { .. })
        ));
        let both = format!("<platform>{base}{ext}</platform>");
        let error = xpfm_hardware_platform(both.as_bytes()).unwrap_err();
        assert!(error.contains("several `hardwarePlatform`"), "{error}");
    }

    #[test]
    fn parse_device_info_nonexistent_path_is_typed_error() {
        let err = parse_platform_info(
            Utf8Path::new("/definitely/not/a/platform"),
            None,
            None,
            false,
        )
        .unwrap_err();
        assert!(matches!(err, XilinxError::PlatformNotFound(_)));
    }
}
