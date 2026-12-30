//! Rings in cosimulation (see `crate::ring`).
//!
//! Each ring is the shared segment of its memory argument, which the
//! simulator reads and writes as the run goes, and the host reaches the
//! kernel's registers through the testbench (`frt_cosim::control`). Every
//! run is a new simulation, so its pumps start from zero counts.

use std::sync::{Arc, OnceLock};

use frt_cosim::context::CosimContext;
use frt_cosim::control::Control;
use frt_cosim::metadata::{ArgSpec, KernelSpec};

use crate::error::{FrtError, Result};
use crate::ring::{Ring, RingAccess, RingLayout, RingMapping};

/// One pump's register access through the testbench.
pub(super) struct Access {
    control: Arc<Control>,
    /// The first kernel counter sampled after DONE is final.
    final_count: OnceLock<u32>,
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
}

/// One ring's metadata and host binding, valid across runs.
pub(super) struct CosimRing {
    name: String,
    layout: RingLayout,
    /// The host queue bound to it.
    pub(super) path: Option<String>,
}

impl CosimRing {
    /// Reserve each ring's fixed-size segment when binding its registers.
    /// Later launches start fresh pumps and counters on the same storage.
    pub(super) fn prepare(
        spec: &KernelSpec,
        registers: &[[ArgSpec; 3]],
    ) -> Result<(CosimContext, Vec<Self>)> {
        let offset = |arg: &ArgSpec| {
            arg.decoded_offset().ok_or_else(|| {
                FrtError::MetadataParse(format!("the ring `{}` has no control register", arg.name))
            })
        };
        let mut rings = Vec::with_capacity(spec.rings.len());
        for ((arg, ring), [host, kernel, _]) in spec.ring_ports().zip(registers) {
            rings.push(Self {
                name: arg.name.clone(),
                layout: RingLayout::new(arg, ring, offset(host)?, offset(kernel)?)?,
                path: None,
            });
        }
        let mut ctx = CosimContext::new(spec)?;
        for ring in &rings {
            ctx.resize_buffer(&ring.name, ring.layout.ring_bytes())?;
        }
        Ok((ctx, rings))
    }

    /// Bind the pump to the segment and queue of this simulation.
    pub(super) fn open(&self, ctx: &CosimContext, control: &Arc<Control>) -> Result<RunningRing> {
        let path = self.path.as_deref().ok_or_else(|| {
            FrtError::MetadataParse(format!(
                "the stream argument {} (`{}`) was never bound",
                self.layout.index, self.name
            ))
        })?;
        let segment = &ctx.buffers[&self.name].segment;
        let access = Access {
            control: Arc::clone(control),
            final_count: OnceLock::new(),
        };
        let memory = RingMapping::new(segment.shared_ptr(), segment.byte_len());
        // SAFETY: the simulation owns the segment until the pump joins.
        // Control-register handoffs grant one slot at a time.
        let ring = unsafe { Ring::new(self.layout.clone(), self.name.clone(), 0, access, memory) };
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
