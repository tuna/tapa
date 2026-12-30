use crate::control::Control;
use crate::error::{CosimError, Result};
use crate::metadata::{ArgKind, KernelSpec};
use frt_shm::config::{BufferEntry, DpiConfig, StreamEntry, StreamRoles};
use frt_shm::{MmapSegment, SharedMemoryQueue};
use serde::Deserialize as _;
use std::collections::{btree_map::Entry, BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// The host replaces this minimal mapping when it binds the buffer.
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
    pub buffers: BTreeMap<String, BufferEntry<MmapSegment>>,
    pub streams: BTreeMap<String, StreamEntry<SharedMemoryQueue>>,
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
                let Entry::Vacant(slot) = ctx.buffers.entry(arg.name.clone()) else {
                    continue;
                };
                let entry: BufferEntry = BufferEntry::deserialize(&config["buffers"][&arg.name])
                    .map_err(|error| {
                        std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            format!("invalid buffer `{}` in dpi_config.json: {error}", arg.name),
                        )
                    })?;
                slot.insert(entry.open()?);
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
                    let buffer = match ctx.buffers.entry(arg.name.clone()) {
                        Entry::Vacant(slot) => slot.insert(BufferEntry {
                            segment: MmapSegment::create(PLACEHOLDER_BUFFER_BYTES)?,
                            base_addr: next,
                        }),
                        Entry::Occupied(slot) => slot.into_mut(),
                    };
                    // Every port of this segment sees only its low address bits.
                    buffer.base_addr =
                        (u128::from(buffer.base_addr) % address_space(*addr_width)) as u64;
                    next += BUFFER_STRIDE;
                }
                ArgKind::Stream { width, depth, dir } => {
                    // Both default queues and tapa-lib encode the RTL payload
                    // bytes followed by a separate EoT or TLAST byte.
                    let width_bytes = (*width).div_ceil(8) + 1;
                    let q = SharedMemoryQueue::create(*depth, width_bytes)?;
                    let binding = StreamEntry {
                        dir: *dir,
                        dpi_width_bytes: q.width(),
                        path: q.path().to_string_lossy().into_owned(),
                        plio: false,
                        queue: q,
                    };
                    ctx.streams.insert(arg.name.clone(), binding);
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
                    if let Some(stream) = ctx.streams.get_mut(name) {
                        stream.plio = true;
                    }
                }
            }
        }

        if !spec.rings.is_empty() {
            ctx.control = Some(std::sync::Arc::new(Control::create()?));
        }
        Ok(ctx)
    }

    /// Check the final queue bindings and settle the address map before
    /// emitting either testbench or passing the configuration to DPI.
    pub fn prepare_buffers(&mut self, spec: &KernelSpec) -> Result<()> {
        self.stream_roles()?;
        self.place_buffers(spec, false)
    }

    /// Include direct simulator streams when checking ring pump bindings.
    pub fn stream_roles(&self) -> Result<StreamRoles<'_>> {
        // Manual setup can name queues that will exist only at attachment.
        let mut roles = StreamRoles::default();
        for (name, stream) in &self.streams {
            if let Ok(file) = std::fs::metadata(&stream.path) {
                roles.check(name, stream.dir, (&file).into())?;
            }
        }
        Ok(roles)
    }

    fn place_buffers(&mut self, spec: &KernelSpec, resume: bool) -> Result<()> {
        let mut regions = Vec::new();
        for arg in &spec.args {
            if let ArgKind::Mmap {
                addr_width,
                data_width,
                ..
            } = arg.kind
            {
                let name = arg.name.as_str();
                let buffer = self.buffers.get(name);
                regions.push((buffer, name, addr_width, data_width, arg.memory_port(name)));
            }
        }
        // XML argument IDs can name one mapping on several buses. Place it
        // once after its predecessors on all of them, at their narrowest width.
        regions
            .sort_unstable_by_key(|(b, name, width, ..)| (b.map(|b| b.base_addr), *name, *width));
        let mut ends = HashMap::new();
        let mut updates = Vec::new();
        for aliases in regions.chunk_by(|a, b| a.1 == b.1) {
            let (buffer, name, width, ..) = aliases[0];
            let Some(buffer) = buffer else {
                return Err(CosimError::Metadata(format!(
                    "missing shared AXI buffer {name:?}"
                )));
            };
            let base = buffer.base_addr;
            // Honor both the HLS minimum and a whole beat on the widest bus.
            let mut alignment = 64;
            let mut prior = 0;
            for (_, _, _, bits, port) in aliases {
                alignment = alignment.max(bits.div_ceil(8));
                prior = prior.max(ends.get(port.as_ref()).copied().unwrap_or(0));
            }
            let mut start = u128::from(base);
            if !resume && start < prior {
                start = prior.next_multiple_of(u128::from(alignment.next_power_of_two()));
            }
            let bytes = buffer.segment.byte_len();
            let end = start + bytes as u128;
            if bytes == 0 || end > address_space(width) {
                return Err(CosimError::Metadata(format!(
                    "shared AXI buffer {name:?} ({bytes} bytes) exceeds its {width}-bit address space"
                )));
            }
            for (.., port) in aliases {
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
                updates.push((name, start as u64));
            }
        }
        for (name, base) in updates {
            self.buffers.get_mut(name).unwrap().base_addr = base;
        }
        Ok(())
    }

    /// Replace the mapping only after creating and populating its successor.
    pub fn resize_buffer(&mut self, name: &str, size: usize) -> Result<&mut MmapSegment> {
        let old = &mut self
            .buffers
            .get_mut(name)
            .ok_or_else(|| missing_argument("buffer", name))?
            .segment;
        let mut seg = MmapSegment::create(size.max(1))?;
        let len = old.byte_len().min(seg.byte_len());
        seg.as_mut_slice()[..len].copy_from_slice(&old.as_slice()[..len]);
        *old = seg;
        Ok(old)
    }

    /// Removes the files behind every segment and queue this process
    /// created, which stay mapped: a run that is killed may be followed by
    /// an exit that never drops the context (see
    /// [`frt_shm::MmapSegment::unlink`]).
    pub fn unlink(&self) {
        self.buffers.values().for_each(|b| b.segment.unlink());
        self.streams.values().for_each(|s| s.queue.unlink());
        if let Some(control) = &self.control {
            control.unlink();
        }
    }

    pub fn bind_stream_path(&mut self, name: &str, path: &str) -> Result<()> {
        let stream = self
            .streams
            .get_mut(name)
            .ok_or_else(|| missing_argument("stream", name))?;
        if path.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the stream shared-memory path is empty",
            )
            .into());
        }
        path.clone_into(&mut stream.path);
        Ok(())
    }

    /// Setup and automatic runs publish the same DPI configuration.
    pub fn write_dpi_config(&self, dir: &Path) -> std::io::Result<PathBuf> {
        let path = std::path::absolute(dir)?.join("dpi_config.json");
        std::fs::write(&path, self.dpi_config_json())?;
        Ok(path)
    }

    pub fn dpi_config_json(&self) -> String {
        let config = DpiConfig {
            buffers: &self.buffers,
            streams: &self.streams,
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
    fn long_argument_names_keep_distinct_resources() {
        let mut spec = make_spec();
        let prefix = "p".repeat(1024);
        for arg in &mut spec.args {
            arg.name.insert_str(0, &prefix);
        }
        let ctx = CosimContext::new(&spec).expect("new");
        let buffer = &ctx.buffers[&spec.args[0].name];
        let stream = &ctx.streams[&spec.args[1].name];
        assert_ne!(buffer.segment.path(), stream.queue.path());
    }

    #[test]
    fn dpi_config_json_is_valid() {
        let ctx = CosimContext::new(&make_spec()).expect("new");
        let json = ctx.dpi_config_json();
        let config: DpiConfig = serde_json::from_str(&json).expect("live DPI schema");
        assert_eq!(
            config.buffers["a"].segment,
            ctx.buffers["a"].segment.path().to_string_lossy()
        );
        assert_eq!(config.streams["s"].dpi_width_bytes, 5);
        let value: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(json, value.to_string(), "preserve deterministic wire bytes");
    }

    #[test]
    fn narrow_buses_share_one_placement_per_buffer() {
        let spec = crate::metadata::xo::parse_kernel_xml(
            r#"<kernel name="Top">
            <port name="m_axi_y" mode="master" dataWidth="1024"/>
            <arg id="0" name="a" addressQualifier="1" port="m_axi_x" addrWidth="12"/>
            <arg id="1" name="b" addressQualifier="1" port="m_axi_x" addrWidth="12"/>
            <arg id="2" name="b" addressQualifier="1" port="m_axi_y" addrWidth="12"/>
            <arg id="3" name="a" addressQualifier="1" port="m_axi_y" addrWidth="12"/>
            <arg id="4" name="c" addressQualifier="1" port="m_axi_z" addrWidth="12"/>
        </kernel>"#,
        )
        .unwrap();
        let mut ctx = CosimContext::new(&spec).unwrap();
        ctx.resize_buffer("a", 64).unwrap();
        ctx.resize_buffer("b", 64).unwrap();
        ctx.resize_buffer("c", 4096).unwrap();
        ctx.prepare_buffers(&spec).unwrap();
        // Both buses must see the same ranges, aligned for the wider second bus.
        assert_eq!(ctx.buffers["a"].base_addr, 0);
        assert_eq!(ctx.buffers["b"].base_addr, 128);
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
        ctx.buffers.get_mut("b").unwrap().base_addr = BUFFER_STRIDE + 4;
        ctx.buffers.get_mut("c").unwrap().base_addr = BUFFER_STRIDE + 4;
        ctx.resize_buffer("a", 8).unwrap();
        let saved = serde_json::from_str(&ctx.dpi_config_json()).unwrap();
        let err = CosimContext::open_from_config(&spec, &saved).err().unwrap();
        assert!(err.to_string().contains("overlaps"), "{err}");
        ctx.prepare_buffers(&spec).unwrap();
        assert_eq!(ctx.buffers["a"].base_addr, BUFFER_STRIDE);
        assert_eq!(ctx.buffers["b"].base_addr, BUFFER_STRIDE + 64);
        assert_eq!(ctx.buffers["c"].base_addr, BUFFER_STRIDE + 4);
        ctx.buffers.get_mut("c").unwrap().base_addr = u64::MAX;
        ctx.prepare_buffers(&spec)
            .expect("last address fits one byte");
        // A late overflow must not commit a pending move on another bus.
        ctx.buffers.get_mut("b").unwrap().base_addr = BUFFER_STRIDE + 4;
        ctx.resize_buffer("c", 2).unwrap();
        let error = ctx.prepare_buffers(&spec).unwrap_err();
        assert_eq!(ctx.buffers["b"].base_addr, BUFFER_STRIDE + 4);
        assert!(
            error.to_string().contains("64-bit address space"),
            "{error}"
        );
    }

    #[test]
    fn resize_keeps_the_previous_bytes_and_commits_only_on_success() {
        let mut ctx = CosimContext::new(&make_spec()).expect("new");
        let previous = ctx.resize_buffer("a", 1).unwrap();
        previous.as_mut_slice()[0] = 0xaa;
        let path = previous.path().to_owned();
        assert!(ctx.resize_buffer("a", usize::MAX).is_err());
        let original = &ctx.buffers["a"].segment;
        assert_eq!(original.path(), path);
        assert_eq!(original.as_slice(), [0xaa]);
        let grown = ctx.resize_buffer("a", 5 * 1024 * 1024).unwrap();
        assert_eq!(grown.byte_len(), 5 * 1024 * 1024);
        assert_eq!(grown.as_slice()[0], 0xaa);
    }
}
