pub mod kernel_xml;
pub mod xo;
pub mod zip_pkg;

use crate::error::{CosimError, Result};
pub use frt_shm::config::StreamDir;
use std::borrow::Cow;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use tapa_ir::port::ControlNames;
use tapa_ir::work_state::{WorkState, FILE_NAME};

/// The package interface fixes both the controls and all stream handshakes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Direct pins and HLS FIFOs.
    Hls,
    /// AXI-Lite registers and AXI streams, including SLASH packages.
    Vitis,
}

impl Mode {
    /// Lowercase mode name in the simulator's completion message.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Hls => "hls",
            Self::Vitis => "vitis",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgKind {
    Scalar {
        width: u32,
    },
    Mmap {
        data_width: u32,
        addr_width: u32,
        /// Vitis identifies an argument carried by a frame ring.
        ring: bool,
    },
    Stream {
        width: u32,
        depth: u32,
        dir: StreamDir,
    },
}

/// Only the selected AXI-Lite slave can establish a simulation address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Register {
    Missing,
    Declared(u32),
    Decoded(u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArgSpec {
    pub name: String,
    pub id: u32,
    pub kind: ArgKind,
    /// Physical interface fixed by kernel.xml, an upper task or custom RTL.
    /// The logical name still identifies the host buffer or stream queue.
    pub port: Option<String>,
    pub register: Register,
}

impl ArgSpec {
    /// An argument without Vitis XML annotations.
    pub fn new(id: u32, name: String, kind: ArgKind) -> Self {
        Self {
            id,
            name,
            kind,
            port: None,
            register: Register::Missing,
        }
    }

    /// A Vitis stream carried in device memory.
    pub fn is_ring(&self) -> bool {
        matches!(self.kind, ArgKind::Mmap { ring: true, .. })
    }

    pub fn decoded_offset(&self) -> Option<u32> {
        match self.register {
            Register::Decoded(offset) => Some(offset),
            Register::Missing | Register::Declared(_) => None,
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
}

/// IDs key both host bindings and generated testbench state.
pub(crate) fn check_arg_ids(args: &[ArgSpec]) -> Result<()> {
    if let Some([a, b]) = args.array_windows().find(|[a, b]| a.id >= b.id) {
        let issue = if a.id == b.id {
            format!("share id {}", a.id)
        } else {
            format!("are out of ID order ({} before {})", a.id, b.id)
        };
        return Err(CosimError::Metadata(format!(
            "kernel arguments {:?} and {:?} {issue}",
            a.name, b.name
        )));
    }
    Ok(())
}

/// Split an ID-ordered signature into user arguments and the register
/// triples (two counters and a shape) in ring argument order.
///
/// Check the exact names and widths against the visible argument names
/// before hiding any registers from XRT or starting a cosimulation pump.
pub fn ring_args(args: &[ArgSpec]) -> Result<(&[ArgSpec], &[[ArgSpec; 3]])> {
    let rings = args.iter().filter(|a| a.is_ring());
    let count = rings.clone().count();
    if count == 0 {
        return Ok((args, &[]));
    }
    let start = args
        .len()
        .checked_sub(3 * count)
        .ok_or_else(|| CosimError::Metadata("missing appended ring control registers".into()))?;
    let (users, controls) = args.split_at(start);
    let names = ControlNames::new(users.iter().map(|arg| arg.name.as_str()));
    let controls = controls.as_chunks::<3>().0;
    for (owner, group) in rings.zip(controls) {
        let expected = names.ring_registers(&owner.name);
        if !expected.iter().zip(group).all(|(reg, arg)| {
            reg.name == arg.name && arg.kind == ArgKind::Scalar { width: reg.bits }
        }) {
            return Err(CosimError::Metadata(format!(
                "the ring `{}` has no matching appended control registers",
                owner.name
            )));
        }
    }
    Ok((users, controls))
}

#[derive(Debug, Clone)]
pub struct KernelSpec {
    pub top_name: String,
    pub mode: Mode,
    /// Strictly increasing argument IDs. Gaps are allowed.
    pub args: Vec<ArgSpec>,
    pub part_num: Option<String>,
    pub verilog_files: Vec<PathBuf>,
    pub tcl_files: Vec<PathBuf>,
    pub xci_files: Vec<PathBuf>,
    /// Source-order execution ownership compiled by TAPA for hybrid runs.
    pub host_tasks: Vec<tapa_ir::HostTask>,
    /// The top's frame rings in device memory, in kernel argument ID order.
    pub rings: Vec<tapa_ir::Ring>,
    /// The PL kernel connects the rings of an AI Engine top to PLIOs.
    pub ring_shell: bool,
}

impl KernelSpec {
    /// A kernel interface from arguments in ID order. Use [`load_spec`] for
    /// a packaged kernel with its RTL, bound registers and host plan.
    pub fn new(top_name: String, mode: Mode, args: Vec<ArgSpec>) -> Self {
        Self {
            top_name,
            mode,
            args,
            part_num: None,
            verilog_files: Vec::new(),
            tcl_files: Vec::new(),
            xci_files: Vec::new(),
            host_tasks: Vec::new(),
            rings: Vec::new(),
            ring_shell: false,
        }
    }

    /// Each ring's memory argument and graph shape, in binding order.
    pub fn ring_ports(&self) -> impl Iterator<Item = (&ArgSpec, &tapa_ir::Ring)> {
        self.args
            .iter()
            .filter(|arg| arg.is_ring())
            .zip(&self.rings)
    }

    /// Prefer the module over headers and ROMs with the same stem.
    pub(crate) fn top_file(&self) -> Option<&Path> {
        self.verilog_files
            .iter()
            .filter(|p| p.file_stem() == Some(self.top_name.as_ref()))
            .min_by_key(|p| crate::has_ext(p, &["vh", "svh", "dat"]))
            .map(PathBuf::as_path)
    }

    /// Without a projected Vitis shell, the XML or ZIP lists the parameters.
    pub(crate) fn control_names(&self) -> ControlNames<'_> {
        ControlNames::new(self.args.iter().filter_map(|arg| {
            let name = arg.name.as_str();
            match arg.kind {
                ArgKind::Mmap { .. } => None,
                // A direct HLS address competes with the source stream
                // before it becomes a single `_s` FIFO or a numbered lane.
                ArgKind::Stream { .. } if self.mode == Mode::Hls => Some(
                    name.rsplit_once('_')
                        .filter(|(_, lane)| {
                            *lane == "s" || tapa_ir::port::channel_index(lane).is_some()
                        })
                        .map_or(name, |(base, _)| base),
                ),
                ArgKind::Scalar { .. } | ArgKind::Stream { .. } => Some(name),
            }
        }))
    }

    /// Pair each argument with its HLS address pin or control register.
    pub(crate) fn control_args<'a>(
        &'a self,
        names: &'a ControlNames<'a>,
    ) -> impl Iterator<Item = (&'a ArgSpec, Cow<'a, str>)> {
        // Public register names follow the projected bus. Address decoding
        // still uses the original HLS controls.
        let n = self.args.len();
        let first = n.checked_sub(self.rings.len() * 3).unwrap_or(n);
        let (users, controls) = self.args.split_at(first);
        let registers = self
            .rings
            .iter()
            .flat_map(|ring| names.ring_registers(&ring.port))
            .map(|reg| Cow::Owned(reg.name));
        users
            .iter()
            .map(|arg| {
                let pin = if matches!(arg.kind, ArgKind::Mmap { .. }) {
                    Cow::Owned(names.offset(&arg.name))
                } else {
                    Cow::Borrowed(arg.name.as_str())
                };
                (arg, pin)
            })
            .chain(controls.iter().zip(registers))
    }

    fn apply_state(&mut self, state: WorkState) -> Result<()> {
        self.part_num = state.flow.part_num;
        if self.mode != Mode::Vitis {
            return Ok(());
        }
        // A lifted PLIO can occupy a memory alias after HLS. A Vitis
        // kernel with an AI Engine top always uses the PL ring shell.
        let (partition, pl) = tapa_ir::AiePartition::split(&state.graph, tapa_ir::TopFrames::Rings)
            .map_err(|e| CosimError::Metadata(e.0))?;
        if let Some(partition) = partition {
            self.ring_shell = partition.has_rings();
            self.host_tasks = partition
                .host_tasks(&state.graph)
                .map_err(|e| CosimError::Metadata(e.0))?;
        }
        let graph = pl.as_ref().unwrap_or(&state.graph);
        self.rings = graph.rings();
        if pl.is_none() && self.rings.is_empty() {
            return crate::tb::resolve_interfaces(self, None);
        }
        let controls = graph.tasks[&graph.top].control_names(graph.target);
        // The graph can identify rings in hand-written XML without C types.
        // Otherwise only the marked arguments can own the rings.
        let tagged = self.args.iter().any(ArgSpec::is_ring);
        let mut args = self.args.iter_mut();
        for ring in &self.rings {
            let name = controls.memory(&ring.port);
            let Some(marker) = args.find_map(|arg| {
                let ArgKind::Mmap { ring, .. } = &mut arg.kind else {
                    return None;
                };
                ((!tagged || *ring) && arg.name == name).then_some(ring)
            }) else {
                return Err(CosimError::Metadata(format!(
                    "the ring `{}` has no argument in binding order",
                    ring.port
                )));
            };
            *marker = true;
        }
        crate::tb::resolve_interfaces(self, Some(controls))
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

/// Cosim scalars can span arbitrarily many register words.
pub fn normalized_scalar_bytes(width_bits: u32, raw: Option<&[u8]>) -> Vec<u8> {
    let mut bytes = vec![0; scalar_len(width_bits)];
    write_scalar(&mut bytes, width_bits, raw.unwrap_or_default());
    bytes
}

/// XRT and VRT stage the low bits in a zero-filled 64-bit register.
pub fn scalar_register(width_bits: u32, raw: &[u8]) -> [u8; 8] {
    let mut word = [0; 8];
    write_scalar(&mut word, width_bits, raw);
    word
}

fn scalar_len(width_bits: u32) -> usize {
    (width_bits as usize).div_ceil(8).max(1)
}

// Copy only declared bits into zero-filled little-endian storage. For
// example, the host can store ap_int<12>(-5) as fb ff. The register gets fb 0f.
fn write_scalar(out: &mut [u8], width_bits: u32, raw: &[u8]) {
    let bytes = scalar_len(width_bits);
    let len = bytes.min(raw.len()).min(out.len());
    out[..len].copy_from_slice(&raw[..len]);
    let partial = width_bits % 8;
    if partial != 0 && len == bytes {
        out[len - 1] &= (1u8 << partial) - 1;
    }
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
    let mut verilog = Vec::new();
    let mut tcl = Vec::new();
    let mut xci = Vec::new();
    let mut xml = None;
    let mut state = None;

    for index in 0..zip.len() {
        let mut entry = zip.by_index(index).map_err(CosimError::metadata)?;
        let name = entry.name().map_err(CosimError::metadata)?;
        if name.ends_with('/') {
            continue;
        }
        let extracted = safe_extract_path(&name, dir.path())?;
        // Ignore XCI files more than two directories deep, e.g. in ip_repo.
        let deep = name.matches('/').count() > 2;
        if let Some(parent) = extracted.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::io::copy(&mut entry, &mut std::fs::File::create(&extracted)?)?;

        // The root entry wins regardless of archive order. Only fall back
        // to a nested basename when the package has no root entry.
        let metadata = |root: Option<usize>, expected: &str| match root {
            Some(i) => i == index,
            None => extracted.file_name().is_some_and(|n| n == expected),
        };
        if vitis && metadata(root_xml, "kernel.xml") {
            xml = Some(std::fs::read_to_string(extracted)?);
        } else if metadata(root_state, FILE_NAME) {
            state = Some(
                WorkState::from_json(&std::fs::read_to_string(extracted)?)
                    .map_err(CosimError::metadata)?,
            );
        } else if crate::has_ext(&extracted, &["v", "sv", "vh", "svh", "dat"]) {
            verilog.push(extracted);
        } else if crate::has_ext(&extracted, &["tcl"]) {
            tcl.push(extracted);
        } else if crate::has_ext(&extracted, &["xci"]) && !deep {
            xci.push(extracted);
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
    spec.verilog_files = verilog;
    spec.tcl_files = tcl;
    spec.xci_files = xci;
    if let Some(state) = state {
        spec.apply_state(state)?;
    } else if vitis {
        crate::tb::resolve_interfaces(&mut spec, None)?;
    }
    Ok((spec, dir))
}

pub(crate) fn is_contained(path: &Path) -> bool {
    use std::path::Component;
    path.components()
        .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}

/// Join a zip entry name under `out_dir`, refusing entries that would
/// land outside it — absolute paths and `..` components ("zip slip"):
/// archives come from user-supplied `.xo`/`.zip` files.
fn safe_extract_path(name: &str, out_dir: &Path) -> Result<PathBuf> {
    let rel = Path::new(name);
    if !is_contained(rel) {
        return Err(CosimError::Metadata(format!(
            "archive entry {name:?} would extract outside the staging directory"
        )));
    }
    Ok(out_dir.join(rel))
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
