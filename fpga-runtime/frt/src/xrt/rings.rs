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
use std::thread::JoinHandle;

use frt_cosim::metadata::{args_by_name, ArgKind, ArgSpec};

use super::api::{
    check, Api, Handle, Owned, RUN_ABORT, RUN_COMPLETED, RUN_ERROR, RUN_NORESPONSE, RUN_SKCRASHED,
    RUN_SKERROR, RUN_TIMEOUT, SYNC_FROM_DEVICE, SYNC_TO_DEVICE,
};
use crate::error::{FrtError, Result};
use crate::host_frames::{FrameQueue, POLL};
use crate::ring::{RingAccess, RingLayout, RingPump};

/// One ring's buffer, as the pump reaches it.
struct Access {
    api: &'static Api,
    kernel: Arc<Owned>,
    bo: Owned,
    /// The buffer, mapped into the host.
    map: usize,
    bytes: usize,
    /// The register of the ring's argument, and the buffer's address.
    base: u32,
    address: u64,
}

impl Access {
    /// Waits until the kernel's argument holds the ring's address; false
    /// once the device stops the pump.
    fn wait_for_base(&self, frames: &FrameQueue) -> Result<bool> {
        frames.until(|| {
            let low = self.read_register(self.base)?;
            let high = self.read_register(self.base + 4)?;
            Ok(((u64::from(high) << 32) | u64::from(low)) == self.address)
        })
    }
}

fn read_register(api: &Api, kernel: Handle, offset: u32) -> Result<u32> {
    let mut value = 0;
    // SAFETY: live kernel opened for exclusive access. XRT writes one word.
    let rc = unsafe { (api.kernel_read_register)(kernel, offset, &raw mut value) };
    check(rc, &format!("read the kernel register at {offset:#x}"))?;
    Ok(value)
}

impl RingAccess for Access {
    fn read_register(&self, offset: u32) -> Result<u32> {
        read_register(self.api, self.kernel.raw(), offset)
    }

    fn write_register(&self, offset: u32, value: u32) -> Result<()> {
        // SAFETY: live kernel opened for exclusive access.
        let rc = unsafe { (self.api.kernel_write_register)(self.kernel.raw(), offset, value) };
        check(rc, &format!("write the kernel register at {offset:#x}"))
    }

    fn write_ring(&self, at: usize, data: &[u8]) -> Result<()> {
        // SAFETY: XRT maps the whole ring, for the buffer's life; only the
        // pump writes it from the host.
        let ring = unsafe { std::slice::from_raw_parts_mut(self.map as *mut u8, self.bytes) };
        ring[at..at + data.len()].copy_from_slice(data);
        // SAFETY: live buffer handle; the range is in the buffer.
        let rc = unsafe { (self.api.bo_sync)(self.bo.raw(), SYNC_TO_DEVICE, data.len(), at) };
        check(rc, "write a frame to its ring")
    }

    fn read_ring(&self, at: usize, data: &mut [u8]) -> Result<()> {
        // SAFETY: live buffer handle; the range is in the buffer.
        let rc = unsafe { (self.api.bo_sync)(self.bo.raw(), SYNC_FROM_DEVICE, data.len(), at) };
        check(rc, "read a frame from its ring")?;
        // SAFETY: XRT maps the whole ring, for the buffer's life.
        let ring = unsafe { std::slice::from_raw_parts(self.map as *const u8, self.bytes) };
        data.copy_from_slice(&ring[at..at + data.len()]);
        Ok(())
    }
}

/// One ring of the kernel.
pub(super) struct XrtRing {
    pump: Arc<RingPump>,
    access: Arc<Access>,
    /// The kernel argument of the host's count.
    host_arg: c_int,
    thread: Option<JoinHandle<Result<()>>>,
}

/// The rings among `args`: each memory argument with every register of
/// `tapa_ir::ring_registers` beside it. Their registers are no argument
/// the host program sets.
pub(super) fn ring_args(args: &[ArgSpec]) -> Vec<(&ArgSpec, [&ArgSpec; 3])> {
    let by_name = args_by_name(
        args.iter()
            .filter(|arg| matches!(arg.kind, ArgKind::Scalar { .. })),
    );
    args.iter()
        .filter(|arg| matches!(arg.kind, ArgKind::Mmap { .. }))
        .filter_map(|arg| {
            let registers = tapa_ir::ring_registers(&arg.name)
                .map(|register| by_name.get(register.name.as_str()).copied());
            let [Some(host), Some(kernel), Some(shape)] = registers else {
                return None;
            };
            Some((arg, [host, kernel, shape]))
        })
        .collect()
}

impl XrtRing {
    /// Opens the ring of `arg` on `kernel`: a buffer in the argument's bank,
    /// bound to the run, with the shape the kernel reports.
    pub(super) fn open(
        api: &'static Api,
        device: &Owned,
        parent: &Arc<Owned>,
        run: &Owned,
        arg: &ArgSpec,
        registers: [&ArgSpec; 3],
    ) -> Result<Self> {
        let kernel = parent.raw();
        let arg_index = |spec: &ArgSpec| {
            c_int::try_from(spec.id)
                .map_err(|e| FrtError::Xrt(format!("argument index {}: {e}", spec.id)))
        };
        let offset = |spec: &ArgSpec| {
            arg_index(spec).map(|id| {
                // SAFETY: live kernel handle; a valid argument index.
                unsafe { (api.kernel_arg_offset)(kernel, id) }
            })
        };
        let [host, kernel_frames, shape] = registers;
        let index = arg_index(arg)?;
        let register_pair = |spec: &ArgSpec| {
            let low = offset(spec)?;
            let high = low.checked_add(4).ok_or_else(|| {
                FrtError::MetadataParse(format!("register pair of `{}` overflows", spec.name))
            })?;
            Ok::<_, FrtError>((low, high))
        };
        let (base, _) = register_pair(arg)?;
        let host_arg = arg_index(host)?;
        let (shape_offset, high) = register_pair(shape)?;
        let flags = read_register(api, kernel, high)?;
        let ring = tapa_ir::Ring {
            port: arg.name.clone(),
            input: flags >> 31 != 0,
            frame: read_register(api, kernel, shape_offset)?,
            slots: flags & 0x7fff_ffff,
        };
        let layout = RingLayout::new(arg, &ring, offset(host)?, offset(kernel_frames)?)?;
        // An earlier process may have left its count in this register.
        let start = read_register(api, kernel, layout.host_frames)?;
        let bytes = layout.ring_bytes();
        // SAFETY: live kernel handle; a valid argument index.
        let group = unsafe { (api.kernel_arg_group_id)(kernel, index) };
        let group = u32::try_from(group)
            .map_err(|e| FrtError::Xrt(format!("the ring of `{}` has no bank: {e}", arg.name)))?;
        let (bo, map) =
            api.mapped_buffer(device, bytes, group, &format!("the ring of `{}`", arg.name))?;
        // SAFETY: live run and buffer handles. A buffer argument reads a buffer handle.
        let rc = unsafe { (api.run_set_arg)(run.raw(), index, bo.raw()) };
        check(rc, &format!("bind the ring of `{}`", arg.name))?;
        Ok(Self {
            host_arg,
            pump: Arc::new(RingPump::new(layout, ring.port, start)),
            access: Arc::new(Access {
                api,
                kernel: Arc::clone(parent),
                map: map as usize,
                bytes,
                base,
                // SAFETY: live buffer handle.
                address: unsafe { (api.bo_address)(bo.raw()) },
                bo,
            }),
            thread: None,
        })
    }

    pub(super) fn bind(&self, path: &str) {
        self.pump.frames.bind(path);
    }

    pub(super) fn index(&self) -> u32 {
        self.pump.layout.index
    }

    pub(super) fn is_bound(&self) -> bool {
        self.pump.frames.is_bound()
    }

    /// Starts the pump, once.
    pub(super) fn start(&mut self) -> Result<()> {
        if self.thread.is_none() {
            let (pump, access) = (Arc::clone(&self.pump), Arc::clone(&self.access));
            self.thread = Some(
                std::thread::Builder::new()
                    .name(format!("ring-{}", pump.frames.name))
                    .spawn(move || {
                        if !access.wait_for_base(&pump.frames)? {
                            return Ok(());
                        }
                        pump.run(access.as_ref())
                    })?,
            );
        }
        Ok(())
    }

    /// Whether every output frame the kernel has written reached the host.
    fn delivered(&self) -> Result<bool> {
        self.pump.delivered(self.access.as_ref())
    }

    /// Why the pump stopped, if it did.
    fn failure(&mut self) -> Option<FrtError> {
        if !self.thread.as_ref().is_some_and(JoinHandle::is_finished) {
            return None;
        }
        Some(match self.thread.take()?.join() {
            Ok(Err(error)) => error,
            Ok(Ok(())) => FrtError::Xrt(format!("the ring of `{}` stopped", self.pump.frames.name)),
            Err(_panic) => {
                FrtError::Xrt(format!("the ring of `{}` panicked", self.pump.frames.name))
            }
        })
    }
}

impl Drop for XrtRing {
    /// Stops the pump, leaves its count in the host's register, where XRT
    /// may have left an older one, and frees the ring.
    fn drop(&mut self) {
        self.pump.frames.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = self
            .access
            .write_register(self.pump.layout.host_frames, self.pump.host_frames());
    }
}

/// Starts `run` with each ring's host count set to the one its pump last
/// wrote, which the ring takes for no change.
pub(super) fn start_run(api: &Api, run: Handle, rings: &[XrtRing]) -> Result<()> {
    for ring in rings {
        // SAFETY: live run handle; XRT reads a 32-bit word.
        let rc = unsafe { (api.run_set_arg)(run, ring.host_arg, ring.pump.host_frames()) };
        check(rc, "set a ring's host count")?;
    }
    // SAFETY: live run handle with every argument set.
    check(unsafe { (api.run_start)(run) }, "start the kernel")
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
        if state == RUN_COMPLETED {
            let mut delivered = true;
            for ring in &*rings {
                delivered &= ring.delivered()?;
            }
            if delivered {
                return Ok(Some(state));
            }
        }
        if !wait {
            return Ok(None);
        }
        std::thread::sleep(POLL);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xrt::fake::{Fake, API};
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
        let device = fake.device();
        let (kernel, run) = api.kernel_run(&device, &[0; 16], "test", true)?;
        XrtRing::open(api, &device, &Arc::new(kernel), &run, &arg, regs.each_ref())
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
        let (base, address) = (ring.access.base, ring.access.address);
        fake.set_register(base, address as u32);
        fake.set_register(base + 4, (address >> 32) as u32);
        // The kernel wrote a frame, which the host stream is too narrow for.
        fake.set_register(ring.pump.layout.kernel_frames, 1);
        let queue = SharedMemoryQueue::create("xrt_ring_narrow", 4, 1).expect("queue");
        ring.bind(&queue.path().to_string_lossy());
        ring.start().expect("start");
        let (delivered, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = delivered.send(run_status(&BLOCKED, fake.handle(), &mut [ring], true));
        });
        let error = result
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("delivery must end once the pump has failed")
            .expect_err("the pump failed")
            .to_string();
        assert!(error.contains("too narrow"), "{error}");
    }
}
