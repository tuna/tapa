//! Rings in cosimulation (see `crate::ring`).
//!
//! Each ring is the shared segment of its memory argument, which the
//! simulator reads and writes as the run goes, and the host reaches the
//! kernel's registers through the testbench (`frt_cosim::control`). Every
//! run is a new simulation, so its pumps start from zero counts.

use std::sync::{Arc, OnceLock};

use frt_cosim::context::CosimContext;
use frt_cosim::control::Control;
use frt_cosim::metadata::KernelSpec;

use crate::error::{FrtError, Result};
use crate::ring::{Ring, RingAccess, RingLayout, RingMapping};

/// A ring's segment and the testbench, as a pump reaches them.
pub(super) struct Access {
    control: Arc<Control>,
    /// The first kernel counter sampled after DONE is final.
    final_count: OnceLock<u32>,
    /// The ring's segment, mapped into the host.
    memory: RingMapping,
}

impl RingAccess for Access {
    const ERROR: fn(String) -> FrtError = FrtError::MetadataParse;

    fn read_register(&self, offset: u32) -> Result<u32> {
        if let Some(&count) = self.final_count.get() {
            return Ok(count);
        }
        // DONE may arrive during a read, so observe it before issuing the
        // request. Only the pump reads this ring's kernel counter.
        let done = self.control.done();
        let count = self.control.read(offset)?;
        if done {
            self.final_count.set(count).expect("one pump per ring");
        }
        Ok(count)
    }

    fn write_register(&self, offset: u32, value: u32) -> Result<()> {
        Ok(self.control.write(offset, value)?)
    }

    fn write_ring(&self, at: usize, data: &[u8]) -> Result<()> {
        let dst = self.memory.frame(at, data.len());
        // SAFETY: the pump owns this free slot. Its scratch frame is separate.
        unsafe { dst.copy_from_nonoverlapping(data.as_ptr(), data.len()) };
        Ok(())
    }

    fn read_ring(&self, at: usize, data: &mut [u8]) -> Result<()> {
        let src = self.memory.frame(at, data.len());
        // SAFETY: the kernel released this initialized slot to the pump.
        unsafe { src.copy_to_nonoverlapping(data.as_mut_ptr(), data.len()) };
        Ok(())
    }
}

/// One ring's metadata and host binding, valid across runs.
pub(super) struct CosimRing {
    name: String,
    layout: RingLayout,
    /// The host queue bound to it.
    path: Option<String>,
}

impl CosimRing {
    /// The rings of `spec`, each at its memory argument, with its registers
    /// at the offsets the control slave gives them.
    pub(super) fn of(spec: &KernelSpec) -> Result<Vec<Self>> {
        // Only kernels with rings need to resolve register aliases in the XML.
        let registers = std::cell::LazyCell::new(|| frt_cosim::metadata::ring_args(&spec.args));
        spec.rings
            .iter()
            .map(|(id, ring)| {
                let arg = crate::device::argument(&spec.args, *id)
                    .ok_or_else(|| missing(&ring.port, "argument"))?;
                let [host, kernel, _] = tapa_ir::ring_registers(&ring.port);
                let (host, kernel) = registers
                    .get(id)
                    .map_or((&host.name, &kernel.name), |[host, kernel, _]| {
                        (&host.name, &kernel.name)
                    });
                let offset = |name: &str| {
                    spec.scalar_register_map
                        .get(name)
                        .or_else(|| spec.scalar_register_map.get(&name.to_lowercase()))
                        .copied()
                        .ok_or_else(|| missing(name, "control register"))
                };
                Ok(Self {
                    name: arg.name.clone(),
                    layout: RingLayout::new(arg, ring, offset(host)?, offset(kernel)?)?,
                    path: None,
                })
            })
            .collect()
    }

    pub(super) fn index(&self) -> u32 {
        self.layout.index
    }

    pub(super) fn bind(&mut self, path: &str) {
        self.path = Some(path.to_owned());
    }

    /// Sizes the ring's segment, before the simulation opens it.
    pub(super) fn size(&self, ctx: &mut CosimContext) -> Result<()> {
        Ok(ctx.resize_buffer(&self.name, self.layout.ring_bytes())?)
    }

    /// Bind the pump to the segment and queue of this simulation.
    pub(super) fn open(&self, ctx: &CosimContext) -> Result<RunningRing> {
        let path = self.path.as_deref().ok_or_else(|| {
            FrtError::MetadataParse(format!(
                "the stream argument {} (`{}`) was never bound",
                self.layout.index, self.name
            ))
        })?;
        let control = ctx
            .control
            .clone()
            .ok_or_else(|| missing(&self.name, "control queue"))?;
        let segment = ctx
            .buffers
            .get(&self.name)
            .ok_or_else(|| missing(&self.name, "segment"))?;
        let access = Access {
            control,
            final_count: OnceLock::new(),
            memory: RingMapping::new(segment.shared_ptr(), segment.byte_len()),
        };
        let ring = Ring::new(self.layout.clone(), self.name.clone(), 0, access);
        ring.bind(path);
        Ok(ring)
    }
}

pub(super) type RunningRing = Ring<Access>;

impl RunningRing {
    /// The simulation's host thread can poll for completion even if
    /// the pump is waiting for a register reply.
    pub(super) fn delivered(&self) -> bool {
        self.pump.layout.input
            || self.pump.access.final_count.get() == Some(&self.pump.host_frames())
    }
}

fn missing(name: &str, what: &str) -> FrtError {
    FrtError::MetadataParse(format!("the ring `{name}` has no {what}"))
}
