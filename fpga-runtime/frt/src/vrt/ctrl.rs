//! One VBIN device lifecycle over the board and simulator transports.

use std::collections::BTreeMap;
use std::mem::MaybeUninit;
use std::time::{Duration, Instant};

use super::vbin::{ArgKind, Kernel, MemoryTarget};
use crate::device::{BufferAccess, Device, ExecutionState, HostBuffer};
use crate::elapsed_ns;
use crate::error::{FrtError, Result};

const CTRL_START: u32 = 1;
const CTRL_DONE: u32 = 1 << 1;

/// A kernel has this long to raise DONE; neither backend can cancel a run.
const FINISH_TIMEOUT: Duration = Duration::from_secs(60);
const FINISH_POLL: Duration = Duration::from_millis(1);

/// A host upload supplies initialized bytes. A download can be the
/// first write to its destination.
pub(super) enum Transfer<'a> {
    Upload(&'a [u8]),
    Download(&'a mut [MaybeUninit<u8>]),
}

/// One validated allocation request shared by both backends.
pub(super) struct BufferSpec {
    pub index: u32,
    pub target: MemoryTarget,
    pub access: BufferAccess,
    pub size: u64,
}

/// Register bindings and the lifecycle shared by the board and simulator.
pub(super) struct Control<B: Backend> {
    kernel: Kernel,
    state: ExecutionState,
    // Drop device allocations before the connection that owns them.
    pub(super) buffers: BTreeMap<u32, (HostBuffer, B::Buffer)>,
    pub(super) backend: B,
}

impl<B: Backend> Control<B> {
    pub(super) fn new(kernel: Kernel, backend: B) -> Self {
        Self {
            kernel,
            state: ExecutionState::Idle,
            buffers: BTreeMap::new(),
            backend,
        }
    }

    fn transfer(&mut self, select: impl Fn(&mut HostBuffer) -> Option<Transfer<'_>>) -> Result<()> {
        for (&index, (host, buffer)) in &mut self.buffers {
            if let Some(data) = select(host) {
                self.backend.transfer(index, buffer, data)?;
            }
        }
        Ok(())
    }
}

/// Backends supply register access (absolute byte addresses, 32-bit
/// words), buffer allocation and the actual transfers.
pub(super) trait Backend: Send + Sized {
    type Buffer: Send;
    const LABEL: &'static str;
    const CLOSE: &'static str;

    fn ctrl_write(&mut self, address: u64, value: u32) -> Result<()>;
    fn ctrl_read(&mut self, address: u64) -> Result<u32>;

    fn address(buffer: &Self::Buffer) -> u64;
    fn allocate(&mut self, spec: BufferSpec, old: Option<&Self::Buffer>) -> Result<Self::Buffer>;
    fn transfer(&mut self, index: u32, buffer: &Self::Buffer, data: Transfer<'_>) -> Result<()>;
    fn before_close(_device: &mut Control<Self>) {}
}

impl<B: Backend> Drop for Control<B> {
    fn drop(&mut self) {
        B::before_close(self);
    }
}

impl<B: Backend> Device for Control<B> {
    fn set_scalar_arg(&mut self, index: u32, value: &[u8]) -> Result<()> {
        self.state
            .ensure_not_running("change an argument", B::LABEL)?;
        self.kernel.bind_scalar(index, value)
    }

    fn set_buffer_arg(&mut self, index: u32, host: HostBuffer) -> Result<()> {
        self.state
            .ensure_not_running("change an argument", B::LABEL)?;
        let target = self.kernel.buffer_target(index)?;
        let size = u64::try_from(host.allocation_bytes())
            .map_err(|error| FrtError::Vrt(format!("buffer argument {index}: {error}")))?;
        let old = self.buffers.get(&index).map(|(_, b)| b);
        let spec = BufferSpec {
            index,
            target,
            access: host.access(),
            size,
        };
        let buffer = self.backend.allocate(spec, old)?;
        self.buffers.insert(index, (host, buffer));
        Ok(())
    }

    fn set_stream_arg(&mut self, index: u32, _shm_path: &str) -> Result<()> {
        Err(FrtError::Vrt(format!(
            "argument {index}: host streams are unsupported by the {} backend",
            B::LABEL
        )))
    }

    fn write_to_device(&mut self) -> Result<()> {
        self.state.ensure_not_running("upload buffers", B::LABEL)?;
        self.transfer(|host| host.input().map(Transfer::Upload))
    }

    fn read_from_device(&mut self) -> Result<()> {
        self.finish()?;
        self.transfer(|host| host.output().map(Transfer::Download))
    }

    /// Write every writable argument's register image and pulse START.
    fn exec(&mut self) -> Result<()> {
        self.state
            .ensure_not_running("start the kernel again", B::LABEL)?;
        // Both lists follow argument ID order. Advance the buffer cursor
        // even for read-only registers, whose buffers still transfer.
        let mut buffers = self.buffers.iter().peekable();
        let values = self.kernel.args.iter().filter_map(move |arg| {
            let (kind, value) = match arg.kind {
                ArgKind::Scalar(value) => ("scalar", value),
                ArgKind::UnconnectedBuffer(_) => ("buffer", None),
                ArgKind::Buffer(_) => {
                    let buffer = buffers.next_if(|(id, _)| **id == arg.index);
                    ("buffer", buffer.map(|(_, (_, b))| B::address(b)))
                }
            };
            arg.writable.then_some((arg, kind, value))
        });
        // Validate the whole image before issuing the first write.
        if let Some((arg, kind, _)) = values.clone().find(|(_, _, v)| v.is_none()) {
            return Err(FrtError::Vrt(format!(
                "unbound {kind} argument {} (`{}`)",
                arg.index, arg.name
            )));
        }
        for (arg, _, value) in values {
            let value = value.expect("validated register");
            self.backend.ctrl_write(arg.address, value as u32)?;
            if arg.bits > 32 {
                self.backend
                    .ctrl_write(arg.address + 4, (value >> 32) as u32)?;
            }
        }
        // START can reach the kernel before a BAR sync or a simulator
        // reply fails. Keep the bindings live until DONE in either case.
        self.state = ExecutionState::Running(Instant::now());
        self.backend
            .ctrl_write(self.kernel.base_address, CTRL_START)
    }

    /// The DONE bit, latching the compute time on the running→finished edge.
    fn is_finished(&mut self) -> Result<bool> {
        let ExecutionState::Running(started) = self.state else {
            return Ok(matches!(self.state, ExecutionState::Finished(_)));
        };
        if self.backend.ctrl_read(self.kernel.base_address)? & CTRL_DONE == 0 {
            return Ok(false);
        }
        self.state = ExecutionState::Finished(elapsed_ns(started));
        Ok(true)
    }

    fn finish(&mut self) -> Result<()> {
        if !matches!(self.state, ExecutionState::Running(_)) {
            return Ok(());
        }
        let secs = FINISH_TIMEOUT.as_secs();
        tracing::debug!(timeout_seconds = secs, "waiting for {} kernel", B::LABEL);
        let wait_started = Instant::now();
        while !self.is_finished()? {
            if wait_started.elapsed() >= FINISH_TIMEOUT {
                let error = FrtError::Vrt(format!(
                    "{} kernel did not finish within {secs}s and cannot be cancelled",
                    B::LABEL
                ));
                tracing::warn!(%error, "bounded VBIN wait expired");
                return Err(error);
            }
            std::thread::sleep(FINISH_POLL);
        }
        Ok(())
    }

    fn kill(&mut self) -> Result<()> {
        Err(FrtError::Vrt(format!(
            "{} has no kernel cancellation; {}",
            B::LABEL,
            B::CLOSE
        )))
    }

    fn compute_ns(&self) -> u64 {
        self.state.compute_ns()
    }
}
