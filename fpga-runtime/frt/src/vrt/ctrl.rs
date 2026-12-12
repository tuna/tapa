//! The `ap_ctrl` handshake both VRT backends drive over their register seam.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use super::vbin::{ArgKind, Kernel};
use crate::device::ExecutionState;
use crate::elapsed_ns;
use crate::error::{FrtError, Result};

const CTRL_START: u32 = 1;
const CTRL_DONE: u32 = 1 << 1;

/// A kernel has this long to raise DONE; neither backend can cancel a run.
pub(super) const FINISH_TIMEOUT: Duration = Duration::from_secs(60);
const FINISH_POLL: Duration = Duration::from_millis(1);

impl ExecutionState {
    /// Control-channel mutations are rejected while the kernel runs.
    pub(super) fn ensure_not_running(self, action: &str, kernel: &str) -> Result<()> {
        if matches!(self, Self::Running(_)) {
            Err(FrtError::Vrt(format!(
                "cannot {action} while the {kernel} is running"
            )))
        } else {
            Ok(())
        }
    }
}

/// Register bindings and the lifecycle shared by the board and simulator.
pub(super) struct Control {
    pub(super) kernel: Kernel,
    scalars: BTreeMap<u32, u64>,
    pub(super) state: ExecutionState,
    pub(super) compute_ns: u64,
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

/// The control channel uses absolute byte addresses for 32-bit words on both backends.
pub(super) trait ControlChannel {
    const LABEL: &'static str;

    fn ctrl_write(&mut self, address: u64, value: u32) -> Result<()>;
    fn ctrl_read(&mut self, address: u64) -> Result<u32>;
    fn control(&self) -> &Control;
    fn control_mut(&mut self) -> &mut Control;
    fn buffer_address(&self, index: u32) -> Option<u64>;

    /// Stage one scalar argument for the next run.
    fn set_scalar(&mut self, index: u32, value: &[u8]) -> Result<()> {
        let control = self.control_mut();
        control
            .state
            .ensure_not_running("change an argument", Self::LABEL)?;
        let value = control.kernel.scalar_value(index, value)?;
        control.scalars.insert(index, value);
        Ok(())
    }

    /// Write every writable argument's register image and pulse START.
    fn start(&mut self) -> Result<()> {
        self.control()
            .state
            .ensure_not_running("start the kernel again", Self::LABEL)?;
        for (address, word) in self.control().image(|index| self.buffer_address(index))? {
            self.ctrl_write(address, word)?;
        }
        let started = Instant::now();
        self.ctrl_write(self.control().kernel.base_address, CTRL_START)?;
        let control = self.control_mut();
        control.compute_ns = 0;
        control.state = ExecutionState::Running(started);
        Ok(())
    }

    /// The DONE bit, latching the compute time on the running→finished edge.
    fn poll_finished(&mut self) -> Result<bool> {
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

    /// Poll the DONE bit until the kernel finishes; `timeout` builds the
    /// error reported when `FINISH_TIMEOUT` expires.
    fn wait_finished(&mut self, timeout: impl FnOnce(u64) -> FrtError) -> Result<()> {
        if !matches!(self.control().state, ExecutionState::Running(_)) {
            return Ok(());
        }
        let wait_started = Instant::now();
        while !self.poll_finished()? {
            if wait_started.elapsed() >= FINISH_TIMEOUT {
                return Err(timeout(FINISH_TIMEOUT.as_secs()));
            }
            std::thread::sleep(FINISH_POLL);
        }
        Ok(())
    }
}
