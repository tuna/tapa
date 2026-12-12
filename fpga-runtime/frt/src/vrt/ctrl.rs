//! One VBIN device lifecycle over the board and simulator transports.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::vbin::{ArgKind, Kernel, MemoryTarget};
use crate::device::{Device, ExecutionState, HostBuffer};
use crate::elapsed_ns;
use crate::error::{FrtError, Result};

const CTRL_START: u32 = 1;
const CTRL_DONE: u32 = 1 << 1;

/// A kernel has this long to raise DONE; neither backend can cancel a run.
const FINISH_TIMEOUT: Duration = Duration::from_secs(60);
const FINISH_POLL: Duration = Duration::from_millis(1);

impl ExecutionState {
    /// Control-channel mutations are rejected while the kernel runs.
    fn ensure_not_running(self, action: &str, kernel: &str) -> Result<()> {
        if matches!(self, Self::Running(_)) {
            Err(FrtError::Vrt(format!(
                "cannot {action} while the {kernel} kernel is running"
            )))
        } else {
            Ok(())
        }
    }
}

/// Register bindings and the lifecycle shared by the board and simulator.
pub(super) struct Control {
    kernel: Kernel,
    scalars: BTreeMap<u32, u64>,
    pub(super) state: ExecutionState,
    compute_ns: u64,
}

impl Control {
    pub(super) fn new(kernel: Kernel) -> Self {
        Self {
            kernel,
            scalars: BTreeMap::new(),
            state: ExecutionState::Idle,
            compute_ns: 0,
        }
    }

    /// Resolve all writable arguments before touching a single register.
    fn image(&self, buffer: impl Fn(u32) -> Option<u64>) -> Result<Vec<(u64, u32)>> {
        let mut words = Vec::with_capacity(self.kernel.args.len());
        for arg in self.kernel.args.iter().filter(|arg| arg.writable) {
            let (kind, value) = match arg.kind {
                ArgKind::Scalar => ("scalar", self.scalars.get(&arg.index).copied()),
                ArgKind::Buffer => ("buffer", buffer(arg.index)),
            };
            let value = value.ok_or_else(|| {
                FrtError::Vrt(format!(
                    "unbound {kind} argument {} (`{}`)",
                    arg.index, arg.name
                ))
            })?;
            words.push((arg.address, value as u32));
            if arg.bits > 32 {
                words.push((arg.address + 4, (value >> 32) as u32));
            }
        }
        Ok(words)
    }
}

/// Backends supply register access (absolute byte addresses, 32-bit
/// words), buffer allocation and the actual transfers.
pub(super) trait Backend: Send {
    const LABEL: &'static str;
    const CLOSE: &'static str;

    fn ctrl_write(&mut self, address: u64, value: u32) -> Result<()>;
    fn ctrl_read(&mut self, address: u64) -> Result<u32>;
    fn control(&self) -> &Control;
    fn control_mut(&mut self) -> &mut Control;
    fn buffer_address(&self, index: u32) -> Option<u64>;

    fn bind_buffer(
        &mut self,
        index: u32,
        host: HostBuffer,
        target: MemoryTarget,
        size: u64,
    ) -> Result<()>;
    fn upload(&mut self) -> Result<()>;
    fn download(&mut self) -> Result<()>;
}

impl<B: Backend> Device for B {
    fn set_scalar_arg(&mut self, index: u32, value: &[u8]) -> Result<()> {
        let control = self.control_mut();
        control
            .state
            .ensure_not_running("change an argument", Self::LABEL)?;
        let value = control.kernel.scalar_value(index, value)?;
        control.scalars.insert(index, value);
        Ok(())
    }

    fn set_buffer_arg(&mut self, index: u32, host: HostBuffer) -> Result<()> {
        let control = self.control();
        control
            .state
            .ensure_not_running("change an argument", Self::LABEL)?;
        let (target, size) = control.kernel.validate_buffer_arg(index, host.bytes())?;
        self.bind_buffer(index, host, target, size)
    }

    fn set_stream_arg(&mut self, index: u32, _shm_path: &str) -> Result<()> {
        Err(FrtError::Vrt(format!(
            "argument {index}: host streams are unsupported by the {} backend",
            Self::LABEL
        )))
    }

    fn write_to_device(&mut self) -> Result<()> {
        self.control()
            .state
            .ensure_not_running("upload buffers", Self::LABEL)?;
        self.upload()
    }

    fn read_from_device(&mut self) -> Result<()> {
        self.finish()?;
        self.download()
    }

    /// Write every writable argument's register image and pulse START.
    fn exec(&mut self) -> Result<()> {
        self.control()
            .state
            .ensure_not_running("start the kernel again", Self::LABEL)?;
        for (address, word) in self.control().image(|index| self.buffer_address(index))? {
            self.ctrl_write(address, word)?;
        }
        // START can reach the kernel before a BAR sync or a simulator
        // reply fails. Keep the bindings live until DONE in either case.
        let control = self.control_mut();
        control.compute_ns = 0;
        control.state = ExecutionState::Running(Instant::now());
        let address = control.kernel.base_address;
        self.ctrl_write(address, CTRL_START)
    }

    /// The DONE bit, latching the compute time on the running→finished edge.
    fn is_finished(&mut self) -> Result<bool> {
        let ExecutionState::Running(started) = self.control().state else {
            return Ok(matches!(self.control().state, ExecutionState::Finished));
        };
        if self.ctrl_read(self.control().kernel.base_address)? & CTRL_DONE == 0 {
            return Ok(false);
        }
        let control = self.control_mut();
        control.compute_ns = elapsed_ns(started);
        control.state = ExecutionState::Finished;
        Ok(true)
    }

    fn finish(&mut self) -> Result<()> {
        if !matches!(self.control().state, ExecutionState::Running(_)) {
            return Ok(());
        }
        let secs = FINISH_TIMEOUT.as_secs();
        tracing::debug!(timeout_seconds = secs, "waiting for {} kernel", Self::LABEL);
        let wait_started = Instant::now();
        while !self.is_finished()? {
            if wait_started.elapsed() >= FINISH_TIMEOUT {
                let error = FrtError::Vrt(format!(
                    "{} kernel did not finish within {secs}s and cannot be cancelled",
                    Self::LABEL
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
            Self::LABEL,
            Self::CLOSE
        )))
    }

    fn compute_ns(&self) -> u64 {
        self.control().compute_ns
    }
}
