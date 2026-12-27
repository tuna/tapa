use crate::control::Control;
use crate::error::{CosimError, Result};
use crate::metadata::{ArgKind, KernelSpec};
use frt_shm::config::{BufferEntry, DpiConfig, StreamEntry};
use frt_shm::{MmapSegment, SharedMemoryQueue};
use serde::Deserialize as _;
use std::collections::{hash_map::Entry, BTreeMap, HashMap};

/// Size of the segment an mmap argument gets before the host binds one.
///
/// The real size arrives with `set_buffer_arg`, which replaces the segment, so
/// this is a stand-in and nothing reads it: an argument the host never binds
/// reads as zero and its writes go nowhere, whatever the size.
const PLACEHOLDER_BUFFER_BYTES: usize = 1;
const BUFFER_STRIDE: u64 = 0x1000_0000;

/// A full 64-bit bus has an exclusive upper bound of 2^64.
fn address_space(width: u32) -> u128 {
    1_u128 << width.min(u64::BITS)
}

#[derive(Default)]
pub struct CosimContext {
    /// Host scalar bytes keyed by the kernel's argument IDs.
    pub scalars: HashMap<u32, Vec<u8>>,
    pub buffers: HashMap<String, MmapSegment>,
    pub streams: HashMap<String, SharedMemoryQueue>,
    pub stream_bindings: BTreeMap<String, StreamEntry>,
    pub base_addresses: HashMap<String, u64>,
    /// A kernel with rings: the host's register requests during the run.
    pub control: Option<std::sync::Arc<Control>>,
}

fn missing_argument(kind: &str, name: &str) -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::NotFound,
        format!("the kernel metadata declares no {kind} argument `{name}`"),
    )
}

impl CosimContext {
    /// Reopen only buffers for resume. The caller separately validates the
    /// config's stream attachments against the kernel spec.
    pub fn open_from_config(spec: &KernelSpec, config: &serde_json::Value) -> Result<Self> {
        let mut ctx = Self::default();
        for arg in &spec.args {
            if let ArgKind::Mmap { .. } = &arg.kind {
                let entry =
                    BufferEntry::deserialize(&config["buffers"][&arg.name]).map_err(|error| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("invalid buffer `{}` in dpi_config.json: {error}", arg.name),
                        )
                    })?;
                let seg = MmapSegment::open(&entry.path)?;
                ctx.buffers.insert(arg.name.clone(), seg);
                ctx.base_addresses.insert(arg.name.clone(), entry.base_addr);
            }
        }

        ctx.place_buffers(spec, true)?;
        Ok(ctx)
    }

    pub fn new(spec: &KernelSpec) -> Result<Self> {
        let mut ctx = Self::default();
        let mut next = BUFFER_STRIDE;
        for arg in &spec.args {
            match &arg.kind {
                ArgKind::Mmap { addr_width, .. } => {
                    let base = ctx.base_addresses.entry(arg.name.clone()).or_insert(next);
                    // Every port of this segment sees only its low address bits.
                    *base = (u128::from(*base) % address_space(*addr_width)) as u64;
                    if let Entry::Vacant(slot) = ctx.buffers.entry(arg.name.clone()) {
                        slot.insert(MmapSegment::create(&arg.name, PLACEHOLDER_BUFFER_BYTES)?);
                    }
                    next += BUFFER_STRIDE;
                }
                ArgKind::Stream { width, depth, .. } => {
                    // Both default queues and tapa-lib encode the RTL payload
                    // bytes followed by a separate EoT or TLAST byte.
                    let width_bytes = (*width).div_ceil(8) + 1;
                    let q = SharedMemoryQueue::create(&arg.name, *depth, width_bytes)?;
                    ctx.stream_bindings.insert(
                        arg.name.clone(),
                        StreamEntry {
                            dpi_width_bytes: q.width(),
                            path: q.path().to_string_lossy().into_owned(),
                            plio: false,
                        },
                    );
                    ctx.streams.insert(arg.name.clone(), q);
                }
                ArgKind::Scalar { .. } => {}
            }
        }

        // A PLIO queues whole elements across one or more AXIS beats.
        for task in &spec.host_tasks {
            if let tapa_ir::HostTask::Aie { streams, memories } = task {
                let ports = memories.iter().flat_map(|m| {
                    [&m.read_requests, &m.read_data]
                        .into_iter()
                        .chain([&m.write_requests, &m.write_responses])
                });
                for name in streams.iter().chain(ports).flatten() {
                    if let Some(binding) = ctx.stream_bindings.get_mut(name) {
                        binding.plio = true;
                    }
                }
            }
        }

        if !spec.rings.is_empty() {
            ctx.control = Some(std::sync::Arc::new(Control::create()?));
        }
        Ok(ctx)
    }

    /// Settle the address map after hosts and rings bind their segments,
    /// before emitting either testbench or passing that map to DPI.
    pub fn prepare_buffers(&mut self, spec: &KernelSpec) -> Result<()> {
        self.place_buffers(spec, false)
    }

    fn place_buffers(&mut self, spec: &KernelSpec, resume: bool) -> Result<()> {
        let mut regions = Vec::new();
        for arg in &spec.args {
            if let ArgKind::Mmap { addr_width, .. } = arg.kind {
                let name = arg.name.as_str();
                let base = self.base_addresses.get(name).copied();
                regions.push((base, name, addr_width, arg.memory_port(name)));
            }
        }
        // XML argument IDs can name one mapping on several buses. Place it
        // once after its predecessors on all of them, at their narrowest width.
        regions.sort_unstable();
        let mut ends = HashMap::new();
        let mut updates = Vec::new();
        for aliases in regions.chunk_by(|a, b| a.1 == b.1) {
            let (base, name, width, _) = aliases[0];
            let (Some(base), Some(segment)) = (base, self.buffers.get(name)) else {
                return Err(CosimError::Metadata(format!(
                    "missing shared AXI buffer {name:?}"
                )));
            };
            let prior = aliases
                .iter()
                .filter_map(|(_, _, _, port)| ends.get(port.as_ref()))
                .copied()
                .max()
                .unwrap_or(0);
            let mut start = u128::from(base);
            if !resume && start < prior {
                // Match the M-AXI alignment in run_hls.tcl.
                start = prior.next_multiple_of(64);
            }
            let bytes = segment.byte_len();
            let end = start + bytes as u128;
            if bytes == 0 || end > address_space(width) {
                return Err(CosimError::Metadata(format!(
                    "shared AXI buffer {name:?} ({bytes} bytes) exceeds its {width}-bit address space"
                )));
            }
            for (_, _, _, port) in aliases {
                if ends
                    .insert(port.as_ref(), end)
                    .is_some_and(|last| last > start)
                {
                    return Err(CosimError::Metadata(format!(
                        "buffer {name:?} at {base:#x} overlaps another buffer on the same AXI interface"
                    )));
                }
            }
            if start != u128::from(base) {
                updates.push((name.to_owned(), start as u64));
            }
        }
        self.base_addresses.extend(updates);
        Ok(())
    }

    fn resize_buffer_with<F>(&mut self, name: &str, size: usize, create: F) -> Result<()>
    where
        F: FnOnce(&str, usize) -> std::io::Result<MmapSegment>,
    {
        let old = self
            .buffers
            .get_mut(name)
            .ok_or_else(|| missing_argument("buffer", name))?;
        let mut seg = create(name, size.max(1))?;
        let len = old.byte_len().min(seg.byte_len());
        seg.as_mut_slice()[..len].copy_from_slice(&old.as_slice()[..len]);
        *old = seg;
        Ok(())
    }

    pub fn resize_buffer(&mut self, name: &str, size: usize) -> Result<()> {
        self.resize_buffer_with(name, size, MmapSegment::create)
    }

    /// Removes the files behind every segment and queue this process
    /// created, which stay mapped: a run that is killed may be followed by
    /// an exit that never drops the context (see
    /// [`frt_shm::MmapSegment::unlink`]).
    pub fn unlink(&self) {
        self.buffers.values().for_each(MmapSegment::unlink);
        self.streams.values().for_each(SharedMemoryQueue::unlink);
        if let Some(control) = &self.control {
            control.unlink();
        }
    }

    pub fn bind_stream_path(&mut self, name: &str, path: &str) -> Result<()> {
        let binding = self
            .stream_bindings
            .get_mut(name)
            .ok_or_else(|| missing_argument("stream", name))?;
        if path.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the stream shared-memory path is empty",
            )
            .into());
        }
        path.clone_into(&mut binding.path);
        Ok(())
    }

    pub fn dpi_config_json(&self) -> String {
        let config = DpiConfig {
            buffers: self
                .buffers
                .iter()
                .map(|(name, seg)| {
                    (
                        name.clone(),
                        BufferEntry {
                            base_addr: self.base_addresses.get(name).copied().unwrap_or(0),
                            path: seg.path().to_string_lossy().into_owned(),
                        },
                    )
                })
                .collect(),
            streams: self.stream_bindings.clone(),
            control: self.control.as_ref().map(|control| control.entry()),
        };
        serde_json::to_string(&config).expect("DPI configuration is JSON serializable")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{mmap, stream32};
    use crate::metadata::{Mode, StreamDir};

    fn make_spec() -> KernelSpec {
        KernelSpec::new(
            "vadd".into(),
            Mode::Hls,
            vec![mmap(0, "a", 512), stream32(1, "s", StreamDir::In, 8)],
        )
    }

    #[test]
    fn creates_shm_resources() {
        let ctx = CosimContext::new(&make_spec()).expect("new");
        assert!(ctx.buffers.contains_key("a"));
        assert!(ctx.streams.contains_key("s"));
    }

    #[test]
    fn dpi_config_json_is_valid() {
        let ctx = CosimContext::new(&make_spec()).expect("new");
        let json = ctx.dpi_config_json();
        let config: DpiConfig = serde_json::from_str(&json).expect("live DPI schema");
        assert_eq!(
            config.buffers["a"].path,
            ctx.buffers["a"].path().to_string_lossy()
        );
        assert_eq!(config.streams["s"].dpi_width_bytes, 5);
        let value: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(json, value.to_string(), "preserve deterministic wire bytes");
    }

    #[test]
    fn narrow_buses_share_one_placement_per_buffer() {
        let spec = crate::metadata::xo::parse_kernel_xml(
            r#"<kernel name="Top">
            <arg id="0" name="a" addressQualifier="1" port="m_axi_x" addrWidth="12"/>
            <arg id="1" name="b" addressQualifier="1" port="m_axi_x" addrWidth="12"/>
            <arg id="2" name="b" addressQualifier="1" port="m_axi_y" addrWidth="12"/>
            <arg id="3" name="a" addressQualifier="1" port="m_axi_y" addrWidth="12"/>
            <arg id="4" name="c" addressQualifier="1" port="m_axi_z" addrWidth="12"/>
        </kernel>"#,
        )
        .unwrap();
        let mut ctx = CosimContext::new(&spec).unwrap();
        ctx.resize_buffer("a", 128).unwrap();
        ctx.resize_buffer("b", 64).unwrap();
        ctx.resize_buffer("c", 4096).unwrap();
        ctx.prepare_buffers(&spec).unwrap();
        // Both buses must see the same disjoint ranges despite opposite ID order.
        assert_eq!(ctx.base_addresses["a"], 0);
        assert_eq!(ctx.base_addresses["b"], 128);
        let mut saved: serde_json::Value = serde_json::from_str(&ctx.dpi_config_json()).unwrap();
        CosimContext::open_from_config(&spec, &saved).unwrap();
        saved["buffers"]["c"]["base_addr"] = 1.into();
        let err = CosimContext::open_from_config(&spec, &saved).err().unwrap();
        assert!(err.to_string().contains("12-bit address space"), "{err}");
    }

    #[test]
    fn shared_buffers_are_disjoint_even_after_resize_and_checked_on_resume() {
        let spec = crate::metadata::xo::parse_kernel_xml(
            r#"<kernel name="Top">
            <arg id="0" name="a" addressQualifier="1" port="m_axi_gmem"/>
            <arg id="1" name="b" addressQualifier="1" port="m_axi_gmem"/>
            <arg id="2" name="c" addressQualifier="1" port="m_axi_other"/>
        </kernel>"#,
        )
        .unwrap();
        let mut ctx = CosimContext::new(&spec).unwrap();
        // Force an overlap with a tiny segment and an independent third bus.
        ctx.base_addresses.insert("b".into(), BUFFER_STRIDE + 4);
        ctx.base_addresses.insert("c".into(), BUFFER_STRIDE + 4);
        ctx.resize_buffer("a", 8).unwrap();
        let saved = serde_json::from_str(&ctx.dpi_config_json()).unwrap();
        let err = CosimContext::open_from_config(&spec, &saved).err().unwrap();
        assert!(err.to_string().contains("overlaps"), "{err}");
        ctx.prepare_buffers(&spec).unwrap();
        assert_eq!(ctx.base_addresses["a"], BUFFER_STRIDE);
        assert_eq!(ctx.base_addresses["b"], BUFFER_STRIDE + 64);
        assert_eq!(ctx.base_addresses["c"], BUFFER_STRIDE + 4);
        ctx.base_addresses.insert("b".into(), u64::MAX);
        ctx.prepare_buffers(&spec)
            .expect("last address fits one byte");
        ctx.resize_buffer("b", 2).unwrap();
        let error = ctx.prepare_buffers(&spec).unwrap_err();
        assert!(
            error.to_string().contains("64-bit address space"),
            "{error}"
        );
    }

    #[test]
    fn resize_buffer_grows_the_segment() {
        let mut ctx = CosimContext::new(&make_spec()).expect("new");
        ctx.resize_buffer("a", 5 * 1024 * 1024).expect("resize");
        assert_eq!(ctx.buffers["a"].byte_len(), 5 * 1024 * 1024);
    }

    #[test]
    fn resize_buffer_failure_preserves_existing_buffer() {
        let mut ctx = CosimContext::new(&make_spec()).expect("new");
        ctx.buffers.get_mut("a").expect("buffer").as_mut_slice()[0] = 0xaa;
        let original_path = ctx.buffers["a"].path().to_owned();

        let err = ctx
            .resize_buffer_with("a", 5 * 1024 * 1024, |_name, _size| {
                Err(std::io::Error::other("injected failure"))
            })
            .expect_err("resize should fail");
        assert!(err.to_string().contains("injected failure"));
        assert_eq!(ctx.buffers["a"].byte_len(), PLACEHOLDER_BUFFER_BYTES);
        assert_eq!(ctx.buffers["a"].path(), original_path.as_path());
        assert_eq!(ctx.buffers["a"].as_slice()[0], 0xaa);
    }
}
