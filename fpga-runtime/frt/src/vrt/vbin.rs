//! SLASH VBIN extraction and typed `system_map.xml` metadata.
//!
//! The extraction directory is owned by [`Vbin`], keeping extracted member
//! paths valid for the backend's lifetime.

use flate2::read::GzDecoder;
use quick_xml::de::from_str;
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use tar::{Archive, EntryType};
use tempfile::TempDir;

use crate::error::{FrtError, Result};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Platform {
    Hardware,
    Simulation,
    Emulation,
}

/// Shell identity in the VBIN, also the required-shell wire value in vrtd.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub(super) enum ShellType {
    #[default]
    Service = 1,
    Compute = 2,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum ArgKind {
    /// Register value once the host has bound the scalar.
    Scalar(Option<u64>),
    /// Resolved memory destination.
    Buffer(MemoryTarget),
    /// Unresolved AXI port, possibly absent. Fail only if the host binds it.
    UnconnectedBuffer(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum MemoryTarget {
    Ddr,
    Hbm(u8),
    /// SLASH's allocator-selected HBM target (`HBM`, `HBM_VNOC`, or `MEM`).
    HbmVnoc,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Arg {
    pub(super) index: u32,
    pub(super) name: String,
    pub(super) kind: ArgKind,
    /// Absolute address of the first 32-bit word.
    pub(super) address: u64,
    pub(super) bits: u32,
    pub(super) writable: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Kernel {
    pub(super) name: String,
    pub(super) base_address: u64,
    pub(super) args: Box<[Arg]>,
}

impl Kernel {
    /// START and every writable argument word must be distinct, both in
    /// the system map and after the board maps addresses into BAR0.
    pub(super) fn validate_registers<T: Ord>(
        &self,
        locate: impl Fn(u64) -> Result<T>,
    ) -> Result<()> {
        let mut used = BTreeSet::from([locate(self.base_address)?]);
        for arg in self.args.iter().filter(|arg| arg.writable) {
            for word in 0..arg.bits.div_ceil(32) {
                let address = arg.address + u64::from(word) * 4;
                if !used.insert(locate(address)?) {
                    return Err(FrtError::Vrt(format!(
                        "argument {} (`{}`) overlaps another writable register at {address:#x}",
                        arg.index, arg.name
                    )));
                }
            }
        }
        Ok(())
    }

    fn position(&self, index: u32) -> Result<usize> {
        self.args
            .binary_search_by_key(&index, |arg| arg.index)
            .map_err(|_insertion| FrtError::Vrt(format!("unknown VRT argument index {index}")))
    }

    /// Zero-pad one scalar to its register image before staging it.
    pub(super) fn bind_scalar(&mut self, index: u32, value: &[u8]) -> Result<()> {
        let pos = self.position(index)?;
        let arg = &mut self.args[pos];
        let ArgKind::Scalar(slot) = &mut arg.kind else {
            return Err(FrtError::Vrt(format!(
                "argument {index} (`{}`) is not a scalar",
                arg.name
            )));
        };
        if value.len() > arg.bits.div_ceil(8) as usize {
            return Err(FrtError::Vrt(format!(
                "{}-byte value does not fit the {}-bit register at {:#x}",
                value.len(),
                arg.bits,
                arg.address
            )));
        }
        *slot = Some(u64::from_le_bytes(frt_cosim::metadata::scalar_word(value)));
        Ok(())
    }

    /// Reject an invalid buffer binding and resolve its memory target and
    /// the bytes to allocate, before the caller allocates or stages
    /// anything. A zero-length buffer gets [`PLACEHOLDER_BYTES`], which no
    /// transfer touches: the kernel's argument still needs an address.
    pub(super) fn validate_buffer_arg(
        &self,
        index: u32,
        bytes: usize,
    ) -> Result<(MemoryTarget, u64)> {
        let arg = &self.args[self.position(index)?];
        let target = match (&arg.kind, arg.bits) {
            (ArgKind::Buffer(target), 64) => *target,
            (ArgKind::UnconnectedBuffer(port), 64) => {
                return Err(FrtError::Vrt(if port.is_empty() {
                    format!("buffer argument {index} (`{}`) has no AXI port", arg.name)
                } else {
                    format!(
                        "kernel `{}` has no memory connection for port `{port}`",
                        self.name
                    )
                }));
            }
            _ => {
                return Err(FrtError::Vrt(format!(
                    "argument {index} (`{}`) is not a 64-bit buffer pointer",
                    arg.name
                )));
            }
        };
        let size = u64::try_from(bytes)
            .map_err(|error| FrtError::Vrt(format!("buffer argument {index}: {error}")))?;
        Ok((target, if size == 0 { PLACEHOLDER_BYTES } else { size }))
    }
}

/// What a zero-length buffer argument gets allocated.
pub(super) const PLACEHOLDER_BYTES: u64 = 4096;

/// A fully extracted VBIN and the typed metadata shared by VRT backends.
#[derive(Debug)]
pub(super) struct Vbin {
    /// Owns every extracted path for as long as a backend needs them.
    pub(super) temp_dir: TempDir,
    pub(super) platform: Platform,
    pub(super) shell: ShellType,
    pub(super) clock_frequency_hz: u64,
    pub(super) kernel: Kernel,
    pub(super) pdi_paths: Vec<PathBuf>,
    /// Path to the extracted `vpp_sim`, when present.
    pub(super) simulation_executable: Option<PathBuf>,
}

impl Vbin {
    pub(super) fn open(path: &Path) -> Result<Self> {
        let temp_dir = tempfile::tempdir()
            .map_err(|error| FrtError::Vrt(format!("cannot create VBIN temp dir: {error}")))?;
        let files = extract(path, temp_dir.path())?;
        let system_map = exactly_one(files.system_maps, "system_map.xml")?.ok_or_else(|| {
            FrtError::Vrt(format!("{} contains no system_map.xml", path.display()))
        })?;
        let xml = std::fs::read_to_string(&system_map).map_err(|error| {
            FrtError::Vrt(format!(
                "cannot read extracted `{}`: {error}",
                system_map.display()
            ))
        })?;
        let metadata = parse_system_map(&xml)?;
        let mut pdi_paths = files.pdis;
        pdi_paths.sort();
        Ok(Self {
            temp_dir,
            platform: metadata.platform,
            shell: metadata.shell,
            clock_frequency_hz: metadata.clock_frequency_hz,
            kernel: metadata.kernel,
            pdi_paths,
            simulation_executable: exactly_one(files.simulators, "vpp_sim")?,
        })
    }

    /// Root of the owned archive extraction directory.
    pub(super) fn extraction_dir(&self) -> &Path {
        self.temp_dir.path()
    }
}

#[derive(Default)]
struct ExtractedFiles {
    system_maps: Vec<PathBuf>,
    pdis: Vec<PathBuf>,
    simulators: Vec<PathBuf>,
}

fn exactly_one(mut paths: Vec<PathBuf>, name: &str) -> Result<Option<PathBuf>> {
    match paths.len() {
        0 => Ok(None),
        1 => Ok(paths.pop()),
        count => Err(FrtError::Vrt(format!(
            "VBIN contains {count} files named `{name}`; expected at most one"
        ))),
    }
}

fn extract(path: &Path, destination: &Path) -> Result<ExtractedFiles> {
    let file = File::open(path)
        .map_err(|error| FrtError::Vrt(format!("cannot open `{}`: {error}", path.display())))?;
    let mut reader = BufReader::new(file);
    let gzip = reader
        .fill_buf()
        .map_err(|error| FrtError::Vrt(format!("cannot inspect `{}`: {error}", path.display())))?
        .starts_with(&[0x1f, 0x8b]);
    let input: Box<dyn Read> = if gzip {
        Box::new(GzDecoder::new(reader))
    } else {
        Box::new(reader)
    };
    let mut archive = Archive::new(input);
    let entries = archive.entries().map_err(|error| {
        FrtError::Vrt(format!(
            "cannot read VBIN tar `{}`: {error}",
            path.display()
        ))
    })?;
    let mut files = ExtractedFiles::default();
    let mut seen_files = BTreeSet::new();

    for entry in entries {
        let mut entry = entry.map_err(|error| {
            FrtError::Vrt(format!("invalid VBIN tar `{}`: {error}", path.display()))
        })?;
        let entry_type = entry.header().entry_type();
        if entry_type != EntryType::Regular && entry_type != EntryType::Directory {
            return Err(FrtError::Vrt(format!(
                "VBIN entry `{}` is not a regular file or directory; links and special files are not allowed",
                entry.path().map_or_else(|_| "<invalid>".into(), |p| p.display().to_string())
            )));
        }
        let entry_path = entry.path().map_err(|error| {
            FrtError::Vrt(format!("invalid path in `{}`: {error}", path.display()))
        })?;
        let Some(relative) = safe_relative_path(&entry_path)? else {
            continue;
        };
        if entry_type == EntryType::Regular && !seen_files.insert(relative.clone()) {
            return Err(FrtError::Vrt(format!(
                "VBIN contains duplicate file `{}`",
                relative.display()
            )));
        }
        entry.set_preserve_permissions(false);
        entry.set_preserve_mtime(false);
        entry.set_unpack_xattrs(false);
        let unpacked = entry.unpack_in(destination).map_err(|error| {
            FrtError::Vrt(format!(
                "cannot extract VBIN entry `{}`: {error}",
                relative.display()
            ))
        })?;
        if !unpacked {
            return Err(FrtError::Vrt(format!(
                "VBIN entry `{}` escapes the extraction directory",
                relative.display()
            )));
        }
        if entry_type != EntryType::Regular {
            continue;
        }
        let extracted = destination.join(&relative);
        match relative.file_name().and_then(|name| name.to_str()) {
            Some("system_map.xml") => files.system_maps.push(extracted),
            Some("vpp_sim") => files.simulators.push(extracted),
            _ if relative.extension().and_then(|ext| ext.to_str()) == Some("pdi") => {
                files.pdis.push(extracted);
            }
            _ => {}
        }
    }
    Ok(files)
}

/// Normalize an archive path without ever allowing it to leave `destination`.
fn safe_relative_path(path: &Path) -> Result<Option<PathBuf>> {
    if path.is_absolute() {
        return Err(FrtError::Vrt(format!(
            "VBIN contains absolute path `{}`",
            path.display()
        )));
    }
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => clean.push(part),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(FrtError::Vrt(format!(
                    "VBIN contains unsafe path `{}`",
                    path.display()
                )));
            }
        }
    }
    Ok((!clean.as_os_str().is_empty()).then_some(clean))
}

#[derive(Debug)]
struct Metadata {
    platform: Platform,
    shell: ShellType,
    clock_frequency_hz: u64,
    kernel: Kernel,
}

#[derive(Deserialize)]
#[serde(rename = "SystemMap")]
struct RawSystemMap {
    #[serde(rename = "ShellType", default)]
    shell: ShellType,
    #[serde(rename = "Platform")]
    platform: String,
    #[serde(rename = "ClockFrequency")]
    clock_frequency: String,
    #[serde(rename = "Kernel", default)]
    kernels: Vec<RawKernel>,
}

#[derive(Deserialize)]
struct RawKernel {
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "BaseAddress")]
    base_address: String,
    #[serde(rename = "functional_args", default)]
    args: RawArgs,
    #[serde(rename = "connection", default)]
    connections: Vec<RawConnection>,
}

#[derive(Default, Deserialize)]
struct RawArgs {
    #[serde(rename = "arg", default)]
    entries: Vec<RawArg>,
}

#[derive(Deserialize)]
struct RawArg {
    #[serde(rename = "@idx")]
    index: String,
    #[serde(rename = "@name")]
    name: String,
    #[serde(rename = "@type")]
    kind: String,
    #[serde(rename = "@offset")]
    offset: String,
    #[serde(rename = "@range", default)]
    range: String,
    #[serde(rename = "@w", default)]
    writable: String,
    #[serde(rename = "@port", default)]
    port: String,
}

#[derive(Deserialize)]
struct RawConnection {
    #[serde(rename = "@port")]
    port: String,
    #[serde(rename = "@target")]
    target: String,
}

fn parse_system_map(xml: &str) -> Result<Metadata> {
    let raw: RawSystemMap = from_str(xml)
        .map_err(|error| FrtError::Vrt(format!("cannot parse system_map.xml: {error}")))?;
    let platform = match raw.platform.trim() {
        "Hardware" => Platform::Hardware,
        "Simulation" => Platform::Simulation,
        "Emulation" => Platform::Emulation,
        other => {
            return Err(FrtError::Vrt(format!("unknown VBIN platform `{other}`")));
        }
    };
    let clock_frequency_hz = parse_u64(&raw.clock_frequency, "ClockFrequency")?;
    if clock_frequency_hz == 0 {
        return Err(FrtError::Vrt(
            "system_map.xml has a zero ClockFrequency".into(),
        ));
    }
    if raw.kernels.len() != 1 {
        return Err(FrtError::Vrt(format!(
            "system_map.xml contains {} kernels; a TAPA VBIN must contain exactly one",
            raw.kernels.len()
        )));
    }
    let raw_kernel = raw.kernels.into_iter().next().expect("length checked");
    let name = raw_kernel.name.trim().to_owned();
    if name.is_empty() {
        return Err(FrtError::Vrt(
            "system_map.xml has an empty kernel name".into(),
        ));
    }
    let base_address = parse_u64(&raw_kernel.base_address, "Kernel BaseAddress")?;
    if !base_address.is_multiple_of(4) {
        return Err(FrtError::Vrt(format!(
            "kernel `{name}` base address {base_address:#x} is not 32-bit aligned"
        )));
    }
    let mut args = raw_kernel
        .args
        .entries
        .into_iter()
        .map(|arg| parse_arg(arg, base_address))
        .collect::<Result<Box<[_]>>>()?;
    args.sort_by_key(|arg| arg.index);
    if let Some(pair) = args.windows(2).find(|pair| pair[0].index == pair[1].index) {
        return Err(FrtError::Vrt(format!(
            "kernel `{name}` has duplicate argument index {}",
            pair[0].index
        )));
    }
    let mut connections = BTreeMap::new();
    for RawConnection { port, target } in &raw_kernel.connections {
        let target = parse_memory_target(target)?;
        if connections.insert(port.as_str(), target).is_some() {
            return Err(FrtError::Vrt(format!(
                "kernel `{name}` has duplicate connection for port `{port}`"
            )));
        }
    }
    for arg in &mut args {
        if let ArgKind::UnconnectedBuffer(port) = &arg.kind {
            let port = port.trim();
            arg.kind = match connections.get(port) {
                Some(&target) if !port.is_empty() => ArgKind::Buffer(target),
                _ => ArgKind::UnconnectedBuffer(port.to_owned()),
            };
        }
    }
    let kernel = Kernel {
        name,
        base_address,
        args,
    };
    kernel.validate_registers(Ok)?;
    Ok(Metadata {
        shell: raw.shell,
        platform,
        clock_frequency_hz,
        kernel,
    })
}

fn parse_arg(raw: RawArg, base: u64) -> Result<Arg> {
    let index = parse_u32(&raw.index, "argument idx")?;
    let kind = match raw.kind.trim() {
        "scalar" => ArgKind::Scalar(None),
        "buffer" => ArgKind::UnconnectedBuffer(raw.port),
        other => {
            return Err(FrtError::Vrt(format!(
                "argument {index} has unsupported type `{other}`"
            )));
        }
    };
    let offset = parse_u32(&raw.offset, "argument offset")?;
    if !offset.is_multiple_of(4) {
        return Err(FrtError::Vrt(format!(
            "argument {index} offset {offset:#x} is not 32-bit aligned"
        )));
    }
    let width = if raw.range.trim().is_empty() {
        0
    } else {
        parse_u32(&raw.range, "argument range")?
    };
    let bits = match width {
        0 => 32,
        bits @ 1..=64 => bits,
        bits => {
            return Err(FrtError::Vrt(format!(
                "argument {index} is {bits} bits wide; VRT supports at most 64"
            )))
        }
    };
    // Both the relative offset and the last absolute word have to fit
    // before either backend can start issuing register writes.
    let last = offset
        .checked_add(if bits > 32 { 4 } else { 0 })
        .ok_or_else(|| FrtError::Vrt("register offset overflow".into()))?;
    base.checked_add(u64::from(last))
        .ok_or_else(|| FrtError::Vrt("kernel register address overflow".into()))?;
    Ok(Arg {
        index,
        name: raw.name,
        kind,
        address: base + u64::from(offset),
        bits,
        writable: parse_bool(&raw.writable, "argument w")?,
    })
}

fn parse_memory_target(target: &str) -> Result<MemoryTarget> {
    let target = target.trim();
    if target == "MEM" || target == "HBM" || target == "HBM_VNOC" {
        return Ok(MemoryTarget::HbmVnoc);
    }
    if let Some(bank) = target.strip_prefix("HBM") {
        let bank = bank
            .parse::<u8>()
            .ok()
            .filter(|bank| *bank <= 63)
            .ok_or_else(|| FrtError::Vrt(format!("invalid HBM memory target `{target}`")))?;
        return Ok(MemoryTarget::Hbm(bank));
    }
    if let Some(bank) = target.strip_prefix("DDR") {
        if !bank.is_empty()
            && bank.bytes().all(|digit| digit.is_ascii_digit())
            && bank.parse::<u32>().is_ok()
        {
            return Ok(MemoryTarget::Ddr);
        }
    }
    Err(FrtError::Vrt(format!(
        "unsupported memory target `{target}`"
    )))
}

fn parse_u64(text: &str, field: &str) -> Result<u64> {
    let text = text.trim();
    let parsed = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .map_or_else(|| text.parse::<u64>(), |hex| u64::from_str_radix(hex, 16));
    parsed.map_err(|error| FrtError::Vrt(format!("invalid {field} value `{text}`: {error}")))
}

fn parse_u32(text: &str, field: &str) -> Result<u32> {
    let value = parse_u64(text, field)?;
    u32::try_from(value)
        .map_err(|error| FrtError::Vrt(format!("invalid {field} value `{text}`: {error}")))
}

fn parse_bool(text: &str, field: &str) -> Result<bool> {
    if text.trim().is_empty() {
        return Ok(false);
    }
    Ok(parse_u32(text, field)? != 0)
}

#[cfg(test)]
mod tests {
    use super::{
        parse_memory_target, parse_system_map, ArgKind, MemoryTarget, Platform, ShellType, Vbin,
    };
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;
    use std::path::Path;
    use tar::{Builder, Header};

    const VADD_MAP: &str = r#"<?xml version="1.0"?>
<SystemMap>
  <Platform>Hardware</Platform>
  <ClockFrequency>300000000</ClockFrequency>
  <ServiceLayer><Ethernet enabled="false" /></ServiceLayer>
  <Kernel>
    <Name>VecAdd_0</Name>
    <BaseAddress>0x20200000000</BaseAddress>
    <Range>0x1000</Range>
    <register offset="0" name="CTRL" access="RW" range="32" />
    <functional_args>
      <arg idx="0" name="a" type="buffer" offset="0x10" range="64" r="1" w="1" port="m_axi_a" />
      <arg idx="1" name="b" type="buffer" offset="0x18" range="64" r="1" w="1" port="m_axi_b" />
      <arg idx="2" name="n" type="scalar" offset="0x20" range="64" r="1" w="1" />
    </functional_args>
    <connection port="m_axi_a" target="HBM0" />
    <connection port="m_axi_b" target="DDR0" />
  </Kernel>
</SystemMap>"#;

    fn append(archive: &mut Builder<&mut Vec<u8>>, path: &str, bytes: &[u8], mode: u32) {
        let mut header = Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(mode);
        // Write the name directly so the traversal fixture can represent a
        // malicious archive that tar::Builder would itself refuse to create.
        header.as_mut_bytes()[..path.len()].copy_from_slice(path.as_bytes());
        header.set_cksum();
        archive
            .append(&header, bytes)
            .expect("append fixture member");
    }

    fn archive(path: &Path, xml: &str, gzip: bool, extra: Option<(&str, &[u8])>) {
        let mut tar = Vec::new();
        let mut builder = Builder::new(&mut tar);
        append(&mut builder, "system_map.xml", xml.as_bytes(), 0o644);
        append(&mut builder, "images/partial.pdi", b"PDI", 0o644);
        append(&mut builder, "vpp_sim", b"SIM", 0o755);
        if let Some((path, bytes)) = extra {
            append(&mut builder, path, bytes, 0o644);
        }
        builder.finish().expect("finish fixture tar");
        drop(builder);
        let bytes = if gzip {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
            encoder.write_all(&tar).expect("gzip fixture");
            encoder.finish().expect("finish fixture gzip")
        } else {
            tar
        };
        std::fs::write(path, bytes).expect("write fixture VBIN");
    }

    #[test]
    fn plain_and_gzip_vbins_expose_the_same_typed_metadata() {
        for gzip in [false, true] {
            let temp = tempfile::tempdir().expect("temp dir");
            let path = temp.path().join("vadd.vbin");
            archive(&path, VADD_MAP, gzip, None);
            let vbin = Vbin::open(&path).expect("open VBIN");
            assert_eq!(vbin.platform, Platform::Hardware);
            assert_eq!(vbin.clock_frequency_hz, 300_000_000);
            assert_eq!(vbin.kernel.name, "VecAdd_0");
            assert_eq!(vbin.kernel.base_address, 0x202_0000_0000);
            let args = &vbin.kernel.args;
            assert_eq!(args.len(), 3);
            assert_eq!(args[0].kind, ArgKind::Buffer(MemoryTarget::Hbm(0)));
            assert_eq!(args[1].kind, ArgKind::Buffer(MemoryTarget::Ddr));
            assert_eq!(args[2].kind, ArgKind::Scalar(None));
            assert_eq!(vbin.pdi_paths.len(), 1);
            assert!(vbin.pdi_paths[0].is_file());
            assert!(vbin.simulation_executable.as_ref().expect("sim").is_file());
            assert!(vbin.extraction_dir().join("system_map.xml").is_file());
        }
    }

    #[test]
    fn parser_sorts_args_and_accepts_vrt_memory_aliases() {
        let xml = VADD_MAP
            .replace("idx=\"0\" name=\"a\"", "idx=\"2\" name=\"a\"")
            .replace("idx=\"2\" name=\"n\"", "idx=\"0\" name=\"n\"")
            .replacen("port=\"m_axi_b\"", "port=\" missing \"", 1)
            .replace("target=\"HBM0\"", "target=\"MEM\"");
        let kernel = parse_system_map(&xml).expect("parse metadata").kernel;
        assert_eq!(kernel.args[0].name, "n");
        assert_eq!(kernel.args[2].name, "a");
        assert_eq!(kernel.args[2].kind, ArgKind::Buffer(MemoryTarget::HbmVnoc));
        assert!(kernel
            .validate_buffer_arg(1, 8)
            .expect_err("only binding the disconnected port should fail")
            .to_string()
            .contains("no memory connection for port `missing`"));
    }

    #[test]
    fn parser_rejects_multiple_kernels_and_bad_memory_targets() {
        let second_kernel =
            "<Kernel><Name>other</Name><BaseAddress>0</BaseAddress><Range>0x1000</Range></Kernel>";
        let xml = VADD_MAP.replace("</SystemMap>", &format!("{second_kernel}</SystemMap>"));
        assert!(parse_system_map(&xml)
            .expect_err("two kernels")
            .to_string()
            .contains("exactly one"));
        let xml = VADD_MAP.replace("target=\"HBM0\"", "target=\"HOST\"");
        assert!(parse_system_map(&xml)
            .expect_err("HOST is not a device allocation")
            .to_string()
            .contains("unsupported memory target"));
    }

    #[test]
    fn parser_defaults_the_shell_and_accepts_multi_digit_ddr_banks() {
        let metadata = parse_system_map(VADD_MAP).expect("service is the default shell");
        assert_eq!(metadata.shell, ShellType::Service);

        let xml = VADD_MAP
            .replace("<Platform>", "<ShellType>compute</ShellType><Platform>")
            .replace("target=\"DDR0\"", "target=\"DDR11\"");
        let metadata = parse_system_map(&xml).expect("compute shell with DDR11");
        assert_eq!(metadata.shell, ShellType::Compute);
        assert_eq!(
            metadata.kernel.args[1].kind,
            ArgKind::Buffer(MemoryTarget::Ddr)
        );

        let xml = VADD_MAP.replace("<Platform>", "<ShellType>bogus</ShellType><Platform>");
        assert!(parse_system_map(&xml)
            .expect_err("unknown shell")
            .to_string()
            .contains("cannot parse system_map.xml"));
    }

    #[test]
    fn ddr_targets_need_a_decimal_bank() {
        for target in ["DDR0", "DDR10", "DDR11"] {
            assert_eq!(
                parse_memory_target(target).expect(target),
                MemoryTarget::Ddr
            );
        }
        for target in ["DDR", "DDRx", "DDR1x"] {
            assert!(parse_memory_target(target).is_err(), "{target}");
        }
    }

    #[test]
    fn extraction_rejects_unsafe_paths() {
        for (member, expected) in [("../escape", "unsafe path"), ("/absolute", "absolute path")] {
            let temp = tempfile::tempdir().expect("temp dir");
            let path = temp.path().join("unsafe.vbin");
            archive(&path, VADD_MAP, false, Some((member, b"bad")));
            let error = Vbin::open(&path).expect_err("unsafe path must fail");
            assert!(error.to_string().contains(expected), "{error}");
            assert!(!temp.path().join("escape").exists());
        }
    }

    #[test]
    fn register_writes_zero_pad_narrow_values() {
        for (bits, bytes) in [(0, 4), (16, 2), (32, 4), (33, 5), (64, 8)] {
            let xml = VADD_MAP.replace(r#"range="64""#, &format!(r#"range="{bits}""#));
            let mut kernel = parse_system_map(&xml).expect("valid register width").kernel;
            kernel.bind_scalar(2, &[0x34, 0x12]).expect("u16 scalar");
            assert_eq!(kernel.args[2].kind, ArgKind::Scalar(Some(0x1234)));
            kernel.bind_scalar(2, &[1; 8][..bytes]).expect("value fits");
            assert!(kernel
                .bind_scalar(2, &[1; 9][..=bytes])
                .expect_err("wide scalar")
                .to_string()
                .contains("does not fit"));
        }
    }

    #[test]
    fn writable_words_cannot_alias_each_other_or_start() {
        for offset in ["0", "0x14", "0x1c"] {
            let xml = VADD_MAP.replace(r#"offset="0x20""#, &format!(r#"offset="{offset}""#));
            assert!(parse_system_map(&xml)
                .expect_err("conflicting register")
                .to_string()
                .contains("overlaps"));
        }
        let kernel = parse_system_map(VADD_MAP).expect("distinct words").kernel;
        kernel
            .validate_registers(|addr| Ok(addr % 32))
            .expect_err("wraps onto START");
    }

    #[test]
    fn register_addresses_must_include_the_upper_word() {
        for (from, to) in [
            (r#"offset="0x20""#, r#"offset="0xfffffffc""#),
            ("0x20200000000", "0xffffffffffffffdc"),
        ] {
            let xml = VADD_MAP.replace(from, to);
            assert!(parse_system_map(&xml)
                .expect_err("upper word wraps")
                .to_string()
                .contains("overflow"));
        }
    }
}
