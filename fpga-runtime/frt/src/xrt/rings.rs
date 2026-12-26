//! Rings on XRT (see `crate::ring`).
//!
//! The kernel is opened for exclusive access, so the host reads and writes
//! its registers during a run, and each ring is a buffer object in its
//! argument's bank, mapped into the host, whose slots are synced one frame
//! at a time.
//!
//! XRT writes every argument register when it starts a run, at some point
//! after `xrtRunStart` returns, the host's counts among them: the device
//! sets each to the count its pump last wrote, and the ring follows its
//! host count only forward, so a frame the pump announces meanwhile stands.
//! A pump announces nothing before the kernel holds its ring's address,
//! which XRT writes then too; the host's count stays in its register when
//! the device closes, for the next process to continue.

use std::ffi::c_int;
use std::sync::Arc;

use frt_cosim::metadata::ArgSpec;

use super::api::{
    arg_index, check, Api, Handle, Kernel, Owned, VaArg, RUN_ABORT, RUN_COMPLETED, RUN_ERROR,
    RUN_NORESPONSE, RUN_SKCRASHED, RUN_SKERROR, RUN_TIMEOUT, SYNC_FROM_DEVICE, SYNC_TO_DEVICE,
};
use crate::error::{FrtError, Result};
use crate::host_frames::{FrameQueue, POLL};
use crate::ring::{Ring, RingAccess, RingLayout, RingMapping};

/// One ring's buffer, as the pump reaches it.
pub(super) struct Access {
    /// The kernel argument of the host's count.
    host_arg: c_int,
    bo: Owned,
    kernel: Arc<Kernel>,
    /// The buffer, mapped into the host.
    memory: RingMapping,
    /// The register of the ring's argument, and the buffer's address.
    base: u32,
    address: u64,
}

fn read_register(kernel: &Kernel, offset: u32) -> Result<u32> {
    let mut value = 0;
    // SAFETY: live kernel opened for exclusive access. XRT writes one word.
    let rc =
        unsafe { (kernel.api.kernel_read_register)(kernel.handle.raw(), offset, &raw mut value) };
    check(rc, format_args!("read the kernel register at {offset:#x}"))?;
    Ok(value)
}

impl RingAccess for Access {
    const ERROR: fn(String) -> FrtError = FrtError::Xrt;

    /// Waits until the kernel's argument holds the ring's address; false
    /// once the device stops the pump.
    fn wait_for_base(&self, frames: &FrameQueue) -> Result<bool> {
        frames.until(|| {
            let low = self.read_register(self.base)?;
            let high = self.read_register(self.base + 4)?;
            Ok(((u64::from(high) << 32) | u64::from(low)) == self.address)
        })
    }

    // XRT may have left an older count in the register.
    fn persist_host_frames(&self, offset: u32, frames: u32) {
        let _ = self.write_register(offset, frames);
    }

    fn read_register(&self, offset: u32) -> Result<u32> {
        read_register(&self.kernel, offset)
    }

    fn write_register(&self, offset: u32, value: u32) -> Result<()> {
        // SAFETY: live kernel opened for exclusive access.
        let rc = unsafe {
            (self.kernel.api.kernel_write_register)(self.kernel.handle.raw(), offset, value)
        };
        check(rc, format_args!("write the kernel register at {offset:#x}"))
    }

    fn write_ring(&self, at: usize, data: &[u8]) -> Result<()> {
        let dst = self.memory.frame(at, data.len());
        // SAFETY: the pump owns this free slot. Its scratch frame is separate.
        unsafe { dst.copy_from_nonoverlapping(data.as_ptr(), data.len()) };
        // SAFETY: live buffer handle; the range is in the buffer.
        let rc =
            unsafe { (self.kernel.api.bo_sync)(self.bo.raw(), SYNC_TO_DEVICE, data.len(), at) };
        check(rc, "write a frame to its ring")
    }

    fn read_ring(&self, at: usize, data: &mut [u8]) -> Result<()> {
        let src = self.memory.frame(at, data.len());
        // SAFETY: live buffer handle; the range is in the buffer.
        let rc =
            unsafe { (self.kernel.api.bo_sync)(self.bo.raw(), SYNC_FROM_DEVICE, data.len(), at) };
        check(rc, "read a frame from its ring")?;
        // SAFETY: the kernel released this initialized slot to the pump.
        unsafe { src.copy_to_nonoverlapping(data.as_mut_ptr(), data.len()) };
        Ok(())
    }
}

pub(super) type XrtRing = Ring<Access>;

impl XrtRing {
    /// Opens the ring of `arg` on `kernel`: a buffer in the argument's bank,
    /// bound to the run, with the shape the kernel reports.
    pub(super) fn open(
        kernel: &Arc<Kernel>,
        run: &Owned,
        arg: &ArgSpec,
        registers: [&ArgSpec; 3],
    ) -> Result<Self> {
        let api = kernel.api;
        let offset = |index| {
            // SAFETY: live kernel handle and a checked argument index.
            unsafe { (api.kernel_arg_offset)(kernel.handle.raw(), index) }
        };
        let register_pair = |spec: &ArgSpec| {
            let index = arg_index(spec.id)?;
            let low = offset(index);
            let high = low.checked_add(4).ok_or_else(|| {
                FrtError::MetadataParse(format!("register pair of `{}` overflows", spec.name))
            })?;
            Ok::<_, FrtError>((index, low, high))
        };
        let [host, kernel_frames, shape] = registers;
        let (index, base, _) = register_pair(arg)?;
        let host_arg = arg_index(host.id)?;
        let (_, shape_offset, high) = register_pair(shape)?;
        let flags = read_register(kernel, high)?;
        let ring = tapa_ir::Ring {
            port: arg.name.clone(),
            input: flags >> 31 != 0,
            frame: read_register(kernel, shape_offset)?,
            slots: flags & 0x7fff_ffff,
        };
        let host_frames = offset(host_arg);
        let kernel_frames = offset(arg_index(kernel_frames.id)?);
        let layout = RingLayout::new(arg, &ring, host_frames, kernel_frames)?;
        // An earlier process may have left its count in this register.
        let start = read_register(kernel, layout.host_frames)?;
        let bytes = layout.ring_bytes();
        let name = format_args!("the ring of `{}`", arg.name);
        let group = kernel.group(index, format_args!("{name} has no bank"))?;
        let (bo, map) = api.mapped_buffer(&kernel.device, bytes, group, name)?;
        let rc = kernel.bind(run, index, VaArg::Buffer(&bo));
        check(rc, format_args!("bind {name}"))?;
        let access = Access {
            host_arg,
            memory: RingMapping::new(map.cast(), bytes),
            base,
            // SAFETY: live buffer handle.
            address: unsafe { (api.bo_address)(bo.raw()) },
            bo,
            kernel: Arc::clone(kernel),
        };
        Ok(Self::new(layout, ring.port, start, access))
    }
}

/// Starts `run` with each ring's host count set to the one its pump last
/// wrote, which the ring takes for no change.
pub(super) fn start_run(kernel: &Kernel, run: &Owned, rings: &[XrtRing]) -> Result<()> {
    for ring in rings {
        let count = VaArg::U32(ring.pump.host_frames());
        let rc = kernel.bind(run, ring.pump.access.host_arg, count);
        check(rc, "set a ring's host count")?;
    }
    // SAFETY: live run handle with every argument set.
    let rc = unsafe { (kernel.api.run_start)(run.raw()) };
    check(rc, "start the kernel")
}

/// Whether an `ert_cmd_state` is a terminal failure rather than a pending
/// state or successful completion. ERT assigns SUBMITTED a value above the
/// terminal errors, so range comparisons are not a valid state classifier.
fn is_run_error(state: c_int) -> bool {
    matches!(
        state,
        RUN_ERROR | RUN_ABORT | RUN_TIMEOUT | RUN_NORESPONSE | RUN_SKERROR | RUN_SKCRASHED
    )
}

/// The terminal status after all outputs reach the host. A failed pump
/// can leave the kernel blocked on a stream, so only wait inside XRT
/// when the run does not depend on pumps.
pub(super) fn run_status(
    api: &Api,
    run: Handle,
    rings: &mut [XrtRing],
    wait: bool,
) -> Result<Option<c_int>> {
    if wait && rings.is_empty() {
        // SAFETY: live run handle.
        return Ok(Some(unsafe { (api.run_wait)(run) }));
    }
    loop {
        if let Some(error) = rings.iter_mut().find_map(XrtRing::failure) {
            return Err(error);
        }
        // SAFETY: live run handle.
        let state = unsafe { (api.run_state)(run) };
        if is_run_error(state) {
            return Ok(Some(state));
        }
        let mut done = state == RUN_COMPLETED;
        let mut stalled = None;
        for ring in &*rings {
            if state == RUN_COMPLETED && ring.pump.delivered()? {
                continue;
            }
            done = false;
            // An earlier poll may have joined a failed pump. Waiting
            // again cannot move any frames through this ring.
            if !ring.has_worker() {
                stalled.get_or_insert(&ring.pump.frames.name);
            }
        }
        if let Some(name) = stalled {
            return Err(FrtError::Xrt(format!("the ring of `{name}` stopped")));
        }
        if done || !wait {
            return Ok(done.then_some(state));
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xrt::fake::{Fake, API};
    use frt_cosim::metadata::ArgKind;
    use frt_shm::SharedMemoryQueue;

    #[test]
    fn submitted_is_pending_not_an_error() {
        assert!(!is_run_error(7));
        assert!(!is_run_error(RUN_COMPLETED));
        for state in [5, 6, 8, 9, 10, 11] {
            assert!(is_run_error(state), "state {state} must be an error");
        }
    }

    fn open(fake: &'static Fake, api: &'static Api) -> Result<XrtRing> {
        let name = "out";
        let arg = ArgSpec::new(
            0,
            name.into(),
            ArgKind::Mmap {
                data_width: 8,
                addr_width: 64,
            },
        );
        let mut index = 0;
        let regs = tapa_ir::ring_registers(name).map(|reg| {
            index += 1;
            ArgSpec::new(index, reg.name, ArgKind::Scalar { width: reg.bits })
        });
        // The fake assigns one register pair per argument starting at 0x10.
        fake.set_register(0x28, 2);
        fake.set_register(0x2c, 2);
        let (kernel, run) = api.kernel_run(&fake.device(), &[0; 16], "test", true)?;
        XrtRing::open(&Arc::new(kernel), &run, &arg, regs.each_ref())
    }

    #[test]
    fn failed_setup_never_leaves_a_bound_or_allocated_ring() {
        unsafe extern "C" fn read(kernel: Handle, offset: u32, value: *mut u32) -> c_int {
            if offset == 0x18 {
                return -1;
            }
            // SAFETY: same fake kernel and writable word as the wrapped call.
            unsafe { (API.kernel_read_register)(kernel, offset, value) }
        }
        unsafe extern "C" fn no_map(_: Handle) -> Handle {
            std::ptr::null_mut()
        }
        static COUNT_FAILURE: Api = Api {
            kernel_read_register: read,
            ..API
        };
        static MAPPING_FAILURE: Api = Api {
            bo_map: no_map,
            ..API
        };
        for (api, allocations) in [(&COUNT_FAILURE, 0), (&MAPPING_FAILURE, 1)] {
            let fake = Fake::leak();
            assert!(matches!(open(fake, api), Err(FrtError::Xrt(_))));
            assert_eq!(fake.count("run_set_arg"), 0);
            assert_eq!(fake.count("bo_alloc"), allocations);
            assert_eq!(fake.count("bo_free"), allocations);
        }
    }

    /// A pump that fails leaves no frames to wait for: `finish` reports
    /// why instead of waiting for them.
    #[test]
    fn delivery_fails_with_the_error_that_stopped_the_pump() {
        // A blocked kernel cannot finish after its consumer has failed.
        unsafe extern "C" fn pending(_: Handle) -> c_int {
            7 // SUBMITTED
        }
        static BLOCKED: Api = Api {
            run_state: pending,
            ..API
        };
        let fake = Fake::leak();
        let mut ring = open(fake, &API).expect("open");
        let (base, address) = (ring.pump.access.base, ring.pump.access.address);
        fake.set_register(base, address as u32);
        fake.set_register(base + 4, (address >> 32) as u32);
        // The kernel wrote a frame, which the host stream is too narrow for.
        fake.set_register(ring.pump.layout.kernel_frames, 1);
        let queue = SharedMemoryQueue::create("xrt_ring_narrow", 4, 1).expect("queue");
        ring.bind(&queue.path().to_string_lossy());
        ring.start().expect("start");
        let (delivered, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut rings = [ring];
            let first = run_status(&BLOCKED, fake.handle(), &mut rings, true);
            let retry = run_status(&BLOCKED, fake.handle(), &mut rings, false);
            let completed = run_status(&API, fake.handle(), &mut rings, false);
            let _ = delivered.send((first, retry, completed));
        });
        let (first, retry, completed) = result
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("delivery must end once the pump has failed");
        let error = first.expect_err("the pump failed").to_string();
        assert!(error.contains("too narrow"), "{error}");
        retry.expect_err("the kernel still needs the failed pump");
        completed.expect_err("the output still needs the failed pump");
    }
}
