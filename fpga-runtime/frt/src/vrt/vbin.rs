//! SLASH VBIN extraction and typed `system_map.xml` metadata.
//!
//! The extraction directory is owned by [`Vbin`], keeping extracted member
//! paths valid for the backend's lifetime.

use flate2::read::GzDecoder;
use quick_xml::de::from_str;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Component, Path, PathBuf};
use tar::{Archive, EntryType};
use tempfile::TempDir;

use tapa_ir::vbin::SystemMap;
pub(super) use tapa_ir::vbin::{ArgKind, Kernel, MemoryTarget, Platform};

use crate::error::{FrtError, Result};

fn position(kernel: &Kernel, index: u32) -> Result<usize> {
    kernel
        .args
        .binary_search_by_key(&index, |arg| arg.index)
        .map_err(|_insertion| FrtError::Vrt(format!("unknown VRT argument index {index}")))
}

/// Zero-pad one scalar to its register image before staging it.
pub(super) fn bind_scalar(kernel: &mut Kernel, index: u32, value: &[u8]) -> Result<()> {
    let pos = position(kernel, index)?;
    let arg = &mut kernel.args[pos];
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
    let bytes = frt_cosim::metadata::scalar_register(arg.bits, value);
    *slot = Some(u64::from_le_bytes(bytes));
    Ok(())
}

/// Validate the argument before either backend stages an allocation.
pub(super) fn buffer_target(kernel: &Kernel, index: u32) -> Result<(MemoryTarget, usize)> {
    let arg = &kernel.args[position(kernel, index)?];
    match (&arg.kind, arg.bits) {
        (ArgKind::Buffer(target, slot), 64) => Ok((*target, *slot)),
        (ArgKind::UnconnectedBuffer(port), 64) => Err(FrtError::Vrt(if port.is_empty() {
            format!("buffer argument {index} (`{}`) has no AXI port", arg.name)
        } else {
            format!(
                "kernel `{}` has no memory connection for port `{port}`",
                kernel.name
            )
        })),
        _ => Err(FrtError::Vrt(format!(
            "argument {index} (`{}`) is not a 64-bit buffer pointer",
            arg.name
        ))),
    }
}

/// A fully extracted VBIN and the typed metadata shared by VRT backends.
#[derive(Debug)]
pub(super) struct Vbin {
    /// Owns every extracted path for as long as a backend needs them.
    pub(super) temp_dir: TempDir,
    pub(super) metadata: SystemMap,
    pub(super) pdi_paths: Vec<PathBuf>,
    /// Path to the extracted `vpp_sim`, when present.
    pub(super) simulation_executable: Option<PathBuf>,
}

impl Vbin {
    pub(super) fn open(path: &Path) -> Result<Self> {
        let temp_dir = tempfile::tempdir()
            .map_err(|error| FrtError::Vrt(format!("cannot create VBIN temp dir: {error}")))?;
        // The set already orders PDI paths and catches duplicates before unpacking.
        let files = extract(path, temp_dir.path())?;
        let named = |name: &str| {
            let mut matches = files
                .iter()
                .filter(|path| path.file_name().is_some_and(|file| file == name));
            let first = matches.next();
            match matches.count() {
                0 => Ok(first.map(|path| temp_dir.path().join(path))),
                extra => Err(FrtError::Vrt(format!(
                    "VBIN contains {} files named `{name}`; expected at most one",
                    extra + 1
                ))),
            }
        };
        let system_map = named("system_map.xml")?.ok_or_else(|| {
            FrtError::Vrt(format!("{} contains no system_map.xml", path.display()))
        })?;
        let xml = std::fs::read_to_string(&system_map)
            .map_err(io_error("cannot read extracted", &system_map))?;
        let metadata = parse_system_map(&xml)?;
        let simulation_executable = named("vpp_sim")?;
        let pdi_paths = files
            .into_iter()
            .filter(|path| path.extension().is_some_and(|ext| ext == "pdi"))
            .map(|path| temp_dir.path().join(path))
            .collect();
        Ok(Self {
            temp_dir,
            metadata,
            pdi_paths,
            simulation_executable,
        })
    }

    /// Root of the owned archive extraction directory.
    pub(super) fn extraction_dir(&self) -> &Path {
        self.temp_dir.path()
    }
}

fn io_error<'a>(action: &'static str, path: &'a Path) -> impl FnOnce(io::Error) -> FrtError + 'a {
    move |error| FrtError::Vrt(format!("{action} `{}`: {error}", path.display()))
}

fn extract(path: &Path, destination: &Path) -> Result<BTreeSet<PathBuf>> {
    let file = File::open(path).map_err(io_error("cannot open", path))?;
    let mut reader = BufReader::new(file);
    let gzip = reader
        .fill_buf()
        .map_err(io_error("cannot inspect", path))?
        .starts_with(&[0x1f, 0x8b]);
    let input: Box<dyn Read> = if gzip {
        Box::new(GzDecoder::new(reader))
    } else {
        Box::new(reader)
    };
    let mut archive = Archive::new(input);
    let entries = archive
        .entries()
        .map_err(io_error("cannot read VBIN tar", path))?;
    let mut files = BTreeSet::new();

    for entry in entries {
        let mut entry = entry.map_err(io_error("invalid VBIN tar", path))?;
        let entry_type = entry.header().entry_type();
        if entry_type != EntryType::Regular && entry_type != EntryType::Directory {
            return Err(FrtError::Vrt(format!(
                "VBIN entry `{}` is not a regular file or directory; links and special files are not allowed",
                entry.path().map_or_else(|_| "<invalid>".into(), |p| p.display().to_string())
            )));
        }
        let entry_path = entry.path().map_err(io_error("invalid path in", path))?;
        let Some(relative) = safe_relative_path(&entry_path)? else {
            continue;
        };
        if entry_type == EntryType::Regular && !files.insert(relative.clone()) {
            return Err(FrtError::Vrt(format!(
                "VBIN contains duplicate file `{}`",
                relative.display()
            )));
        }
        entry.set_preserve_permissions(false);
        entry.set_preserve_mtime(false);
        entry.set_unpack_xattrs(false);
        let unpacked = entry
            .unpack_in(destination)
            .map_err(io_error("cannot extract VBIN entry", &relative))?;
        if !unpacked {
            return Err(FrtError::Vrt(format!(
                "VBIN entry `{}` escapes the extraction directory",
                relative.display()
            )));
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
    let mut clean = PathBuf::with_capacity(path.as_os_str().len());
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

fn parse_system_map(xml: &str) -> Result<SystemMap> {
    from_str(xml).map_err(|error| FrtError::Vrt(format!("cannot parse system_map.xml: {error}")))
}

#[cfg(test)]
mod tests {
    use super::{
        bind_scalar, buffer_target, parse_system_map, ArgKind, MemoryTarget, Platform, Vbin,
    };
    use crate::vrt::tests::vbin_bytes;
    use flate2::{write::GzEncoder, Compression};
    use std::io::Write;
    use std::path::Path;
    use tapa_ir::vbin::ShellType;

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

    fn archive(path: &Path, xml: &str, gzip: bool, extra: Option<(&str, &[u8])>) {
        let mut members = vec![
            ("images/partial.pdi", b"PDI".as_slice(), 0o644),
            ("vpp_sim", b"SIM", 0o755),
        ];
        if let Some((path, bytes)) = extra {
            members.push((path, bytes, 0o644));
        }
        let tar = vbin_bytes(xml, &members);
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
            assert_eq!(vbin.metadata.platform, Platform::Hardware);
            assert_eq!(vbin.metadata.clock_hz, 300_000_000);
            assert_eq!(vbin.metadata.kernel.name, "VecAdd_0");
            assert_eq!(vbin.metadata.kernel.base_address, 0x202_0000_0000);
            let args = &vbin.metadata.kernel.args;
            assert_eq!(args.len(), 3);
            assert_eq!(args[0].kind, ArgKind::Buffer(MemoryTarget::Hbm(0), 0));
            assert_eq!(args[1].kind, ArgKind::Buffer(MemoryTarget::Ddr, 1));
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
        assert_eq!(
            buffer_target(&kernel, 2).unwrap(),
            (MemoryTarget::HbmVnoc, 0)
        );
        assert!(buffer_target(&kernel, 1)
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
            .contains("duplicate field `Kernel`"));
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
            ArgKind::Buffer(MemoryTarget::Ddr, 1)
        );

        let xml = VADD_MAP.replace("<Platform>", "<ShellType>bogus</ShellType><Platform>");
        assert!(parse_system_map(&xml)
            .expect_err("unknown shell")
            .to_string()
            .contains("cannot parse system_map.xml"));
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
            bind_scalar(&mut kernel, 2, &[0x34, 0x12]).expect("u16 scalar");
            assert_eq!(kernel.args[2].kind, ArgKind::Scalar(Some(0x1234)));
            bind_scalar(&mut kernel, 2, &[0xff; 8][..bytes]).expect("value fits");
            let mask = u64::MAX >> (64 - kernel.args[2].bits);
            assert_eq!(kernel.args[2].kind, ArgKind::Scalar(Some(mask)));
            assert!(bind_scalar(&mut kernel, 2, &[1; 9][..=bytes])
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
