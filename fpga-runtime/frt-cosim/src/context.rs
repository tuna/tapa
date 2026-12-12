use crate::control::Control;
use crate::error::{CosimError, Result};
use crate::metadata::{memory_groups, ArgKind, KernelSpec};
use frt_shm::config::{BufferEntry, DpiConfig, StreamEntry};
use frt_shm::{MmapSegment, SharedMemoryQueue};
use serde::Deserialize as _;
use std::collections::{BTreeMap, HashMap};

/// Size of the segment an mmap argument gets before the host binds one.
///
/// The real size arrives with `set_buffer_arg`, which replaces the segment, so
/// this is a stand-in and nothing reads it: an argument the host never binds
/// reads as zero and its writes go nowhere, whatever the size.
const PLACEHOLDER_BUFFER_BYTES: usize = 1;
const BUFFER_STRIDE: u64 = 0x1000_0000;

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
        let mut mmap_idx = 1u64;
        for arg in &spec.args {
            match &arg.kind {
                ArgKind::Mmap { .. } => {
                    let seg = MmapSegment::create(&arg.name, PLACEHOLDER_BUFFER_BYTES)?;
                    let base = mmap_idx * BUFFER_STRIDE;
                    ctx.buffers.insert(arg.name.clone(), seg);
                    ctx.base_addresses.insert(arg.name.clone(), base);
                    mmap_idx += 1;
                }
                ArgKind::Stream { width, depth, .. } => {
                    // Both default queues and tapa-lib encode the RTL payload
                    // bytes followed by a separate EOS byte.
                    // AXIS maps the extra EOS byte to TLAST; ApFifo maps it to
                    // the MSB of the dout/din FIFO port.
                    let width_bytes = (*width).div_ceil(8) + 1;
                    let q = SharedMemoryQueue::create(&arg.name, *depth, width_bytes)?;
                    let plio = spec.host_tasks.iter().any(|task| {
                        let tapa_ir::HostTask::Aie { streams, memories } = task else {
                            return false;
                        };
                        // The host owns a queue of whole elements even when
                        // a PL mover returns each one over several AXIS beats.
                        streams.iter().flatten().any(|name| name == &arg.name)
                            || memories.iter().any(|memory| {
                                [
                                    memory.read_requests.as_ref(),
                                    memory.read_data.as_ref(),
                                    memory.write_requests.as_ref(),
                                    memory.write_responses.as_ref(),
                                ]
                                .contains(&Some(&arg.name))
                            })
                    });
                    ctx.stream_bindings.insert(
                        arg.name.clone(),
                        StreamEntry {
                            dpi_width_bytes: q.width(),
                            path: q.path().to_string_lossy().into_owned(),
                            plio,
                        },
                    );
                    ctx.streams.insert(arg.name.clone(), q);
                }
                ArgKind::Scalar { .. } => {}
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
        let buses = memory_groups(spec.args.iter().filter_map(|arg| {
            let ArgKind::Mmap { addr_width, .. } = arg.kind else {
                return None;
            };
            let base = self.base_addresses.get(&arg.name).copied();
            let segment = self.buffers.get(&arg.name);
            Some((
                arg.memory_port(),
                (base, arg.name.as_str(), addr_width, segment),
            ))
        }));
        let mut updates = Vec::new();
        for mut regions in buses {
            if regions.len() < 2 {
                continue;
            }
            regions.sort_by_key(|row| row.0);
            // The exclusive upper bound of a valid allocation can be 2^64.
            let mut end = 0_u128;
            for (base, name, width, segment) in regions {
                let (Some(base), Some(segment)) = (base, segment) else {
                    return Err(CosimError::Metadata(format!(
                        "missing shared AXI buffer {name:?}"
                    )));
                };
                let mut start = u128::from(base);
                if start < end {
                    if resume {
                        return Err(CosimError::Metadata(format!(
                            "buffer {name:?} at {base:#x} overlaps another buffer on the same AXI interface"
                        )));
                    }
                    start = end.next_multiple_of(u128::from(BUFFER_STRIDE));
                }
                let bytes = segment.byte_len();
                end = start + bytes as u128;
                if bytes == 0 || end > 1_u128 << width.min(64) {
                    return Err(CosimError::Metadata(format!(
                        "shared AXI buffer {name:?} ({bytes} bytes) exceeds its {width}-bit address space"
                    )));
                }
                if start != u128::from(base) {
                    updates.push((
                        name.to_owned(),
                        u64::try_from(start).expect("checked address"),
                    ));
                }
            }
        }
        self.base_addresses.extend(updates);
        Ok(())
    }

    fn resize_buffer_with<F>(&mut self, name: &str, size: usize, create: F) -> Result<()>
    where
        F: FnOnce(&str, usize) -> std::io::Result<MmapSegment>,
    {
        let seg = {
            let Some(old) = self.buffers.get(name) else {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("the kernel metadata declares no buffer argument `{name}`"),
                )
                .into());
            };
            let mut seg = create(name, size.max(1))?;
            let len = old.byte_len().min(seg.byte_len());
            seg.as_mut_slice()[..len].copy_from_slice(&old.as_slice()[..len]);
            seg
        };
        self.buffers.insert(name.to_owned(), seg);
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
        let Some(binding) = self.stream_bindings.get_mut(name) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("the kernel metadata declares no stream argument `{name}`"),
            )
            .into());
        };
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
    use crate::metadata::{ArgSpec, Mode, StreamDir};

    fn make_spec() -> KernelSpec {
        KernelSpec {
            top_name: "vadd".into(),
            mode: Mode::Hls,
            part_num: None,
            verilog_files: vec![],
            tcl_files: vec![],
            xci_files: vec![],
            scalar_register_map: HashMap::new(),
            host_tasks: Vec::new(),
            rings: Vec::new(),
            args: vec![
                ArgSpec::new(
                    0,
                    "a".into(),
                    ArgKind::Mmap {
                        data_width: 512,
                        addr_width: 64,
                    },
                ),
                ArgSpec::new(
                    1,
                    "s".into(),
                    ArgKind::Stream {
                        width: 32,
                        depth: 8,
                        dir: StreamDir::In,
                        protocol: crate::metadata::StreamProtocol::ApFifo,
                    },
                ),
            ],
        }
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
    fn base_addresses_are_unique() {
        let ctx = CosimContext::new(&make_spec()).expect("new");
        let addrs: Vec<_> = ctx.base_addresses.values().collect();
        assert_eq!(addrs.len(), 1);
        assert_eq!(*addrs[0], 0x1000_0000u64);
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
        assert_eq!(ctx.base_addresses["b"], 2 * BUFFER_STRIDE);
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
