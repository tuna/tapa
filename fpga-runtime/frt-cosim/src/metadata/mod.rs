pub mod kernel_xml;
pub mod xo;
pub mod zip_pkg;

use crate::error::{CosimError, Result};
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Read;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use tapa_ir::graph::RING_SHAPE_SUFFIX;
use tapa_ir::port::ControlNames;
use tapa_ir::work_state::{WorkState, FILE_NAME};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    Hls,
    Vitis,
}

impl Mode {
    /// The mode string the testbench templates speak.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Hls => "hls",
            Self::Vitis => "vitis",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDir {
    In,
    Out,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamProtocol {
    Axis,
    ApFifo,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgKind {
    Scalar {
        width: u32,
    },
    Mmap {
        data_width: u32,
        addr_width: u32,
    },
    Stream {
        width: u32,
        depth: u32,
        dir: StreamDir,
        protocol: StreamProtocol,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgSpec {
    pub name: String,
    pub id: u32,
    pub kind: ArgKind,
    /// Physical interface fixed by kernel.xml, an upper task or custom RTL.
    /// The logical name still identifies the host buffer or stream queue.
    pub port: Option<String>,
    /// C type from kernel.xml, used by XRT to pass a scalar by value.
    pub host_type: String,
    /// Control register as declared by kernel.xml, when present.
    pub offset: Option<u32>,
}

impl ArgSpec {
    /// An argument without Vitis XML annotations.
    pub fn new(id: u32, name: String, kind: ArgKind) -> Self {
        Self {
            id,
            name,
            kind,
            port: None,
            host_type: String::new(),
            offset: None,
        }
    }

    pub(crate) fn memory_port(&self, base: &str) -> Cow<'_, str> {
        self.port.as_deref().map_or_else(
            || format!("{}{}", tapa_protocol::M_AXI_PREFIX, base).into(),
            Into::into,
        )
    }

    /// The testbench writes a 64-bit memory address or every scalar word.
    /// Check the highest word before allocating its scalar image.
    pub(crate) fn register_span(&self, offset: u32) -> Result<RangeInclusive<u32>> {
        let last_word = match self.kind {
            ArgKind::Mmap { .. } => 1,
            ArgKind::Scalar { width } => width.saturating_sub(1) / 32,
            ArgKind::Stream { .. } => 0,
        };
        let last = offset.checked_add(last_word * 4).ok_or_else(|| {
            CosimError::Metadata(format!(
                "control register offset {offset:#x} of argument {:?} overflows 32 bits at word {last_word}",
                self.name
            ))
        })?;
        Ok(offset..=last)
    }

    /// Prefer the generated control signal. Handwritten slaves sometimes
    /// name an address directly or append `_offset` to a scalar instead.
    pub(crate) fn register_offset(&self, map: &HashMap<String, u32>, control: &str) -> Option<u32> {
        let lookup = |key: &str| {
            map.get(key).copied().or_else(|| {
                let mut matches = map.iter().filter_map(|(candidate, &offset)| {
                    candidate.eq_ignore_ascii_case(key).then_some(offset)
                });
                let first = matches.next()?;
                matches.all(|offset| offset == first).then_some(first)
            })
        };
        match self.kind {
            ArgKind::Mmap { .. } => lookup(control).or_else(|| lookup(&self.name)),
            ArgKind::Scalar { .. } => {
                lookup(control).or_else(|| lookup(&format!("{}_offset", self.name)))
            }
            ArgKind::Stream { .. } => None,
        }
    }
}

/// Keep the first-argument order of interfaces in the generated testbench.
/// The host places the same groups in independent address spaces.
pub(crate) fn memory_groups<'a, T>(
    arguments: impl IntoIterator<Item = (Cow<'a, str>, T)>,
) -> Vec<Vec<T>> {
    let mut groups = Vec::new();
    let mut indices = HashMap::new();
    for (port, arg) in arguments {
        let index = indices.entry(port).or_insert_with(|| {
            groups.push(Vec::new());
            groups.len() - 1
        });
        groups[*index].push(arg);
    }
    groups
}

/// Resolve the XML names referenced by generated ports and registers.
/// Preserve the first argument in ID order when a name is repeated.
pub fn args_by_name<'a>(
    args: impl IntoIterator<Item = &'a ArgSpec>,
) -> HashMap<&'a str, &'a ArgSpec> {
    let mut by_name = HashMap::new();
    for arg in args {
        by_name.entry(arg.name.as_str()).or_insert(arg);
    }
    by_name
}

fn unchanged_args(args: &[ArgSpec]) -> impl Iterator<Item = &ArgSpec> {
    args.iter()
        .filter(|arg| !matches!(arg.kind, ArgKind::Mmap { .. }))
}

/// The three control registers of each frame ring, keyed by memory argument ID.
///
/// TAPA appends a triple per ring after all user arguments. Verify each triple
/// against the earlier names before accepting an escaped spelling. A user may
/// have taken even all three natural names.
pub fn ring_args(args: &[ArgSpec]) -> HashMap<u32, [&ArgSpec; 3]> {
    if !args.iter().any(|arg| arg.name.ends_with(RING_SHAPE_SUFFIX)) {
        return HashMap::new();
    }
    // A typed user mmap keeps its arguments even when they have the
    // names and widths of ring controls. Older kernels use pointer types.
    let memories = args.iter().filter(|arg| {
        matches!(arg.kind, ArgKind::Mmap { .. })
            && !(arg.host_type.starts_with("tapa::mmap<") && arg.host_type.ends_with('>'))
    });
    let mut owners = memories.clone().rev();
    let mut rings = HashMap::new();
    let first = args_by_name(unchanged_args(args));
    let mut names = ControlNames::new(first.keys().copied());
    for registers in args.as_rchunks::<3>().1.iter().rev() {
        // Keep an earlier claimant in a foreign XML file with repeated names.
        for reg in registers {
            if first.get(reg.name.as_str()) == Some(&reg) {
                names.remove(&reg.name);
            }
        }
        let Some(owner) = owners.find(|arg| {
            let expected = names.ring_registers(&arg.name);
            expected.iter().zip(registers).all(|(reg, actual)| {
                actual.name == reg.name && actual.kind == ArgKind::Scalar { width: reg.bits }
            })
        }) else {
            break;
        };
        rings.insert(owner.id, registers.each_ref());
    }

    // Older or hand-written kernels can put canonical registers out of order.
    let scalars = args
        .iter()
        .filter(|arg| matches!(arg.kind, ArgKind::Scalar { .. }));
    let by_name = std::cell::LazyCell::new(|| args_by_name(scalars));
    for arg in memories {
        let std::collections::hash_map::Entry::Vacant(slot) = rings.entry(arg.id) else {
            continue;
        };
        let registers = tapa_ir::ring_registers(&arg.name)
            .map(|register| by_name.get(register.name.as_str()).copied());
        if let [Some(host), Some(kernel), Some(shape)] = registers {
            slot.insert([host, kernel, shape]);
        }
    }
    rings
}

#[derive(Debug, Clone)]
pub struct KernelSpec {
    pub top_name: String,
    pub mode: Mode,
    pub args: Vec<ArgSpec>,
    pub part_num: Option<String>,
    pub verilog_files: Vec<PathBuf>,
    pub tcl_files: Vec<PathBuf>,
    pub xci_files: Vec<PathBuf>,
    pub scalar_register_map: HashMap<String, u32>,
    /// Source-order execution ownership compiled by TAPA for hybrid runs.
    pub host_tasks: Vec<tapa_ir::HostTask>,
    /// The top's frame rings in device memory, in kernel argument ID order.
    pub rings: Vec<(u32, tapa_ir::Ring)>,
}

impl KernelSpec {
    pub(crate) fn new(top_name: String, mode: Mode, args: Vec<ArgSpec>) -> Self {
        Self {
            top_name,
            mode,
            args,
            part_num: None,
            verilog_files: Vec::new(),
            tcl_files: Vec::new(),
            xci_files: Vec::new(),
            scalar_register_map: HashMap::new(),
            host_tasks: Vec::new(),
            rings: Vec::new(),
        }
    }

    /// HLS exposes memory controls as direct pins, Vitis as registers.
    /// Both reserve the same scalar and stream names before generating
    /// addresses. Extra ring registers never end with an address suffix.
    pub(crate) fn control_args(&self) -> impl Iterator<Item = (&ArgSpec, Cow<'_, str>)> {
        let names = ControlNames::new(unchanged_args(&self.args).map(|arg| arg.name.as_str()));
        self.args.iter().map(move |arg| {
            let pin = if matches!(arg.kind, ArgKind::Mmap { .. }) {
                Cow::Owned(names.offset(&arg.name))
            } else {
                Cow::Borrowed(arg.name.as_str())
            };
            (arg, pin)
        })
    }

    fn apply_state(&mut self, state: WorkState) -> Result<()> {
        self.part_num = state.flow.part_num;
        self.host_tasks = state.host_tasks;
        let rings = state.graph.rings();
        if self.mode == Mode::Vitis && !rings.is_empty() {
            let args = args_by_name(
                self.args
                    .iter()
                    .filter(|arg| matches!(arg.kind, ArgKind::Mmap { .. })),
            );
            for ring in rings {
                let name = tapa_ir::port::sanitize_array_name(&ring.port);
                let arg = args.get(name.as_str()).ok_or_else(|| {
                    CosimError::Metadata(format!("the ring `{}` has no argument", ring.port))
                })?;
                self.rings.push((arg.id, ring));
            }
            self.rings.sort_unstable_by_key(|&(id, _)| id);
        }
        Ok(())
    }
}

/// Low bytes of a little-endian scalar, zero-filled through a whole word.
pub fn scalar_word<const N: usize>(bytes: &[u8]) -> [u8; N] {
    std::array::from_fn(|i| bytes.get(i).copied().unwrap_or(0))
}

/// Control registers and AI Engine runtime parameters receive 32-bit words.
pub fn scalar_words(bytes: &[u8]) -> impl Iterator<Item = u32> + '_ {
    bytes.chunks(4).map(scalar_word).map(u32::from_le_bytes)
}

/// Normalize a scalar argument's raw bytes to exactly the width declared
/// in the kernel metadata.
///
/// This is the single scalar-binding rule shared by the XRT device and the
/// cosimulation testbenches, so the same scalar binds identically on
/// hardware and in simulation: a buffer shorter than the declared width is
/// zero-extended (little-endian high-order padding), a longer buffer is
/// truncated, and a missing or empty value becomes an all-zero value of
/// the declared width. The width is rounded up to whole bytes, with a
/// one-byte minimum so a zero-width scalar still binds one byte, and the
/// bits above the width in its last byte are cleared: a host `ap_int<12>`
/// holding -5 stores `fb ff`, sign-extended past its 12 bits, and a
/// simulator port expects those bits zero.
pub fn normalized_scalar_bytes(width_bits: u32, raw: Option<&[u8]>) -> Vec<u8> {
    let expected = (width_bits as usize).div_ceil(8).max(1);
    let raw = raw.unwrap_or_default();
    let len = expected.min(raw.len());
    let mut out = vec![0; expected];
    out[..len].copy_from_slice(&raw[..len]);
    let partial = width_bits % 8;
    if partial != 0 {
        out[expected - 1] &= (1u8 << partial) - 1;
    }
    out
}

/// Read the package metadata while extracting the RTL in archive order.
///
/// Only a root `kernel.xml` selects SLASH for a ZIP. Vivado can nest the
/// metadata in an XO, and HLS packages can carry unrelated vendor XML.
pub fn load_spec(path: &Path) -> Result<(KernelSpec, tempfile::TempDir)> {
    let reader = std::io::BufReader::new(std::fs::File::open(path)?);
    let mut zip = zip::ZipArchive::new(reader).map_err(CosimError::metadata)?;
    let root_xml = zip.index_for_name("kernel.xml");
    let root_state = zip.index_for_name(FILE_NAME);
    let vitis = match path.extension().and_then(|e| e.to_str()) {
        Some("xo") => true,
        Some("zip") => root_xml.is_some(),
        other => {
            return Err(CosimError::Metadata(format!(
                "unsupported cosim package extension: {other:?}"
            )))
        }
    };

    let tag = if vitis { "xo" } else { "zip" };
    let dir = tempfile::Builder::new()
        .prefix(&format!("frt-cosim-{tag}-"))
        .tempdir()?;
    let mut files = ExtractedFiles::default();
    let mut xml = None;
    let mut state = None;

    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(CosimError::metadata)?;
        let name = entry.name().map_err(CosimError::metadata)?.into_owned();
        if name.ends_with('/') {
            continue;
        }
        let extracted = extract_file(&mut entry, &name, dir.path())?;
        // The root entry wins regardless of archive order. Only fall back
        // to a nested basename when the package has no root entry.
        let metadata = |root: Option<usize>, expected: &str| match root {
            Some(i) => i == index,
            None => Path::new(&name).file_name().is_some_and(|n| n == expected),
        };
        if vitis && metadata(root_xml, "kernel.xml") {
            xml = Some(std::fs::read_to_string(extracted)?);
        } else if metadata(root_state, FILE_NAME) {
            state = Some(
                WorkState::from_json(&std::fs::read_to_string(extracted)?)
                    .map_err(CosimError::metadata)?,
            );
        } else {
            files.classify(&name, extracted);
        }
    }

    let mut spec = if vitis {
        let xml = xml.ok_or_else(|| {
            CosimError::Metadata(format!("no kernel.xml found in `{}`", path.display()))
        })?;
        xo::parse_kernel_xml(&xml)?
    } else {
        let state = state
            .as_ref()
            .ok_or_else(|| CosimError::Metadata(format!("no {FILE_NAME} in {}", path.display())))?;
        zip_pkg::spec_from_task_graph(&state.graph)?
    };
    spec.verilog_files = files.verilog;
    spec.tcl_files = files.tcl;
    spec.xci_files = files.xci;
    if vitis {
        crate::tb::resolve_interfaces(&mut spec)?;
        xo::check_register_offsets(&spec)?;
    }
    if let Some(state) = state {
        spec.apply_state(state)?;
    }
    Ok((spec, dir))
}

/// Files more than two directories deep (e.g. inside `ip_repo`
/// subdirectories) are not collected.
fn is_deeply_nested(zip_name: &str) -> bool {
    zip_name.matches('/').count() > 2
}

#[derive(Default)]
struct ExtractedFiles {
    verilog: Vec<PathBuf>,
    tcl: Vec<PathBuf>,
    xci: Vec<PathBuf>,
}

impl ExtractedFiles {
    fn classify(&mut self, name: &str, path: PathBuf) {
        let name_path = Path::new(name);
        if crate::has_ext(name_path, &["v", "sv", "vh", "dat"], true) {
            self.verilog.push(path);
        } else if crate::has_ext(name_path, &["tcl"], true) {
            self.tcl.push(path);
        } else if crate::has_ext(name_path, &["xci"], true) && !is_deeply_nested(name) {
            self.xci.push(path);
        }
    }
}

/// Join a zip entry name under `out_dir`, refusing entries that would
/// land outside it — absolute paths and `..` components ("zip slip"):
/// archives come from user-supplied `.xo`/`.zip` files.
fn safe_extract_path(name: &str, out_dir: &Path) -> Result<PathBuf> {
    use std::path::Component;
    let rel = Path::new(name);
    let contained = rel
        .components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if !contained {
        return Err(CosimError::Metadata(format!(
            "archive entry {name:?} would extract outside the staging directory"
        )));
    }
    Ok(out_dir.join(rel))
}

fn extract_file(file: &mut impl Read, name: &str, out_dir: &Path) -> Result<PathBuf> {
    let out = safe_extract_path(name, out_dir)?;
    if let Some(parent) = out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut fp = std::fs::File::create(&out)?;
    std::io::copy(file, &mut fp)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::normalized_scalar_bytes;
    use super::safe_extract_path;

    #[test]
    fn extract_paths_stay_under_the_staging_dir() {
        let out = std::path::Path::new("/staging");
        assert_eq!(
            safe_extract_path("rtl/top.v", out).expect("plain relative path"),
            out.join("rtl/top.v")
        );
        assert_eq!(
            safe_extract_path("./report.json", out).expect("cur-dir component"),
            out.join("./report.json")
        );
        for evil in ["../evil.v", "rtl/../../evil.v", "/etc/evil"] {
            assert!(
                safe_extract_path(evil, out).is_err(),
                "{evil:?} must be rejected"
            );
        }
    }

    #[test]
    fn short_buffers_are_zero_padded_to_width() {
        assert_eq!(normalized_scalar_bytes(16, Some(&[0x12])), vec![0x12, 0x00]);
        assert_eq!(
            normalized_scalar_bytes(128, Some(&[1, 2, 3, 4])),
            vec![1, 2, 3, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn oversized_buffers_are_truncated_to_width() {
        assert_eq!(
            normalized_scalar_bytes(16, Some(&[0x12, 0x34, 0x56])),
            vec![0x12, 0x34]
        );
    }

    #[test]
    fn exactly_sized_buffers_pass_through_unchanged() {
        assert_eq!(
            normalized_scalar_bytes(16, Some(&[0xab, 0xcd])),
            vec![0xab, 0xcd]
        );
        let exact: Vec<u8> = (0u8..16).collect();
        assert_eq!(normalized_scalar_bytes(128, Some(&exact)), exact);
    }

    #[test]
    fn unset_or_empty_buffers_yield_an_all_zero_value_of_width() {
        assert_eq!(normalized_scalar_bytes(16, None), vec![0x00, 0x00]);
        assert_eq!(normalized_scalar_bytes(16, Some(&[])), vec![0x00, 0x00]);
        assert_eq!(normalized_scalar_bytes(128, None), vec![0u8; 16]);
    }

    /// An odd-width scalar carries exactly its bits: a vendor host
    /// `ap_int<12>` holding -5 stores `fb ff` and `ap_int<80>` holding -3
    /// sixteen bytes of sign extension; the simulator port gets only the 12
    /// or 80 bits, and an unsigned value its zero extension.
    #[test]
    fn bits_above_an_odd_width_are_cleared() {
        assert_eq!(
            normalized_scalar_bytes(12, Some(&[0xfb, 0xff])),
            [0xfb, 0x0f]
        );
        let mut minus_three = vec![0xff; 16];
        minus_three[0] = 0xfd;
        let mut expected = vec![0xff; 10];
        expected[0] = 0xfd;
        assert_eq!(normalized_scalar_bytes(80, Some(&minus_three)), expected);
        assert_eq!(
            normalized_scalar_bytes(12, Some(&[0x34, 0x02])),
            [0x34, 0x02]
        );
        assert_eq!(normalized_scalar_bytes(1, Some(&[0xff])), [0x01]);
    }

    #[test]
    fn widths_round_up_to_bytes_with_a_one_byte_minimum() {
        assert_eq!(normalized_scalar_bytes(0, None), vec![0x00]);
        assert_eq!(normalized_scalar_bytes(1, None), vec![0x00]);
        assert_eq!(normalized_scalar_bytes(9, None), vec![0x00, 0x00]);
    }
}
