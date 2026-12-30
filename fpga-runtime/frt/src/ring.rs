//! The host side of a ring, on XRT or in cosimulation.
//!
//! A ring of frame slots in device memory carries a frame argument of a PL
//! top (see `tapa_ir::Ring`). A pump per ring moves frames between the
//! host's queue and the slots, handing them over through two counters in
//! the control registers, each counting modulo 2^32: the host's, which it
//! writes, and the kernel's, which it reads. Frame f sits in slot f % slots.
//!
//! An input pump fills a frame from the host, waits for a free slot (fewer
//! than `slots` frames the kernel has not taken), writes the frame there and
//! raises the host's count. An output pump waits for a frame the kernel has
//! written, reads it, hands it to the host and raises the host's count.
//! After a run the kernel's count is final, since the top is done only
//! once every frame it released is in memory: an output delivers up to it.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;

use frt_cosim::metadata::{ArgKind, ArgSpec};
use frt_shm::config::StreamRoles;

use crate::error::{FrtError, Result};
use crate::host_frames::FrameQueue;

/// A mapping shared with a running kernel. The counters grant the pump
/// access to one frame, never a Rust borrow of every slot in the ring.
pub struct RingMapping(*mut [u8]);

// SAFETY: the backend keeps the mapping live until the pump joins.
unsafe impl Send for RingMapping {}
// SAFETY: sharing the address grants no access. Only the pump dereferences
// a frame, after the backend and the counters have handed it over.
unsafe impl Sync for RingMapping {}

impl RingMapping {
    pub fn new(ptr: *mut u8, bytes: usize) -> Self {
        Self(std::ptr::slice_from_raw_parts_mut(ptr, bytes))
    }

    fn frame(&self, at: usize, bytes: usize) -> *mut u8 {
        assert!(
            at.checked_add(bytes).is_some_and(|end| end <= self.0.len()),
            "frame outside the ring mapping"
        );
        self.0.cast::<u8>().wrapping_add(at)
    }
}

/// The backend controls the counters and makes mapped bytes visible.
pub trait RingAccess: Send + Sync + 'static {
    const ERROR: fn(String) -> FrtError;

    /// XRT programs the base asynchronously. A testbench starts with it set.
    fn wait_for_base(&self, _frames: &FrameQueue) -> Result<bool> {
        Ok(true)
    }
    /// XRT preserves the host counter across processes.
    fn persist_host_frames(&self, _offset: u32, _frames: u32) {}

    fn read_register(&self, offset: u32) -> Result<u32>;
    fn write_register(&self, offset: u32, value: u32) -> Result<()>;
    /// Make the host copy visible on the device, or vice versa.
    /// The cosimulator already shares the host mapping.
    fn sync(&self, _at: usize, _bytes: usize, _input: bool) -> Result<()> {
        Ok(())
    }
}

/// Where a ring's registers are, and its shape.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingLayout {
    /// The host argument the ring carries.
    pub index: u32,
    pub input: bool,
    pub element_bytes: usize,
    pub frame_bytes: usize,
    pub slots: u32,
    pub host_frames: u32,
    pub kernel_frames: u32,
}

impl RingLayout {
    pub fn new(
        arg: &ArgSpec,
        ring: &tapa_ir::Ring,
        host_frames: u32,
        kernel_frames: u32,
    ) -> Result<Self> {
        let ArgKind::Mmap { data_width, .. } = arg.kind else {
            return Err(FrtError::MetadataParse(format!(
                "the ring of `{}` has no memory argument",
                ring.port
            )));
        };
        let bytes = ring.byte_len(data_width).map_err(FrtError::MetadataParse)?;
        Ok(Self {
            index: arg.id,
            input: ring.input,
            element_bytes: (data_width / 8) as usize,
            frame_bytes: bytes / ring.slots as usize,
            slots: ring.slots,
            host_frames,
            kernel_frames,
        })
    }

    pub fn ring_bytes(&self) -> usize {
        self.frame_bytes * self.slots as usize
    }
}

/// A device owns the worker until it joins. The worker shares only the
/// pump and the backend's access to this ring.
pub struct Ring<A: RingAccess> {
    pub pump: Arc<RingPump<A>>,
    thread: Option<JoinHandle<Result<()>>>,
}

pub struct RingPump<A> {
    pub layout: RingLayout,
    pub frames: FrameQueue,
    pub access: A,
    memory: RingMapping,
    host: AtomicU32,
}

impl<A: RingAccess> Ring<A> {
    /// # Safety
    /// Keep the mapping live until the pump joins. The counters must grant
    /// exclusive access to each slot and publish initialized output frames.
    pub unsafe fn new(
        layout: RingLayout,
        name: String,
        host: u32,
        access: A,
        memory: RingMapping,
    ) -> Self {
        let frames = FrameQueue::new(name, layout.element_bytes);
        Self {
            pump: Arc::new(RingPump {
                layout,
                frames,
                access,
                memory,
                host: AtomicU32::new(host),
            }),
            thread: None,
        }
    }

    pub fn bind(&self, path: &str) {
        self.pump.frames.bind(path);
    }

    pub fn activate<'a>(rings: &'a [Self], roles: StreamRoles<'a>) -> Result<()> {
        FrameQueue::activate(
            A::ERROR,
            roles,
            rings
                .iter()
                .map(|r| (&r.pump.frames, r.pump.layout.index, r.pump.layout.input)),
        )
    }

    pub fn has_worker(&self) -> bool {
        self.thread.is_some()
    }

    pub fn start(&mut self) -> Result<()> {
        if !self.has_worker() {
            let pump = Arc::clone(&self.pump);
            self.thread = Some(
                std::thread::Builder::new()
                    .name(format!("ring-{}", pump.frames.name))
                    .spawn(move || pump.run())?,
            );
        }
        Ok(())
    }

    fn join(&mut self) -> Result<()> {
        let Some(thread) = self.thread.take() else {
            return Ok(());
        };
        let reason = match thread.join() {
            Ok(Err(error)) => return Err(error),
            Ok(Ok(())) if self.pump.frames.stopped() => return Ok(()),
            Ok(Ok(())) => "stopped",
            Err(_panic) => "panicked",
        };
        Err((A::ERROR)(format!(
            "the ring of `{}` {reason}",
            self.pump.frames.name
        )))
    }

    /// A failed pump may be the only reason its kernel is still waiting.
    pub fn failure(&mut self) -> Option<FrtError> {
        if !self.thread.as_ref()?.is_finished() {
            return None;
        }
        self.join().err()
    }

    fn stop(&mut self) -> Result<()> {
        self.pump.frames.stop();
        self.join()
    }
}

impl<A: RingAccess> Drop for Ring<A> {
    fn drop(&mut self) {
        let _ = self.stop();
        self.pump
            .access
            .persist_host_frames(self.pump.layout.host_frames, self.pump.host_frames());
    }
}

impl<A: RingAccess> RingPump<A> {
    /// The host's count, as last written.
    pub fn host_frames(&self) -> u32 {
        self.host.load(Ordering::Acquire)
    }

    /// Whether the host has every output frame the kernel has written.
    pub fn delivered(&self) -> Result<bool> {
        if self.layout.input {
            return Ok(true);
        }
        let written = self.access.read_register(self.layout.kernel_frames)?;
        Ok(self.host_frames() == written)
    }

    /// Moves the ring's frames until the device stops the pump.
    fn run(&self) -> Result<()> {
        let access = &self.access;
        if !access.wait_for_base(&self.frames)? {
            return Ok(());
        }
        let layout = &self.layout;
        let bytes = layout.frame_bytes;
        // Only inputs prefetch a frame before the kernel grants a slot.
        let mut input = vec![0; if layout.input { bytes } else { 0 }];

        loop {
            let count = self.host_frames();
            let at = (count % layout.slots) as usize * bytes;
            // A free slot (input) or a frame to take (output).
            let ready = || -> Result<bool> {
                let kernel = access.read_register(layout.kernel_frames)?;
                Ok(if layout.input {
                    count.wrapping_sub(kernel) < layout.slots
                } else {
                    kernel != count
                })
            };
            if layout.input && !self.frames.fill(&mut input)? {
                return Ok(());
            }
            if !self.frames.until(ready)? {
                return Ok(());
            }
            let slot = self.memory.frame(at, bytes);
            if layout.input {
                // SAFETY: the pump owns this free slot and a separate scratch frame.
                unsafe { slot.copy_from_nonoverlapping(input.as_ptr(), bytes) };
            }
            access.sync(at, bytes, layout.input)?;
            if !layout.input {
                // SAFETY: the synchronized slot stays initialized and owned
                // by the pump until it publishes the next host count.
                let frame = unsafe { std::slice::from_raw_parts(slot, bytes) };
                if !self.frames.drain(frame)? {
                    return Ok(());
                }
            }
            let next = count.wrapping_add(1);
            access.write_register(layout.host_frames, next)?;
            self.host.store(next, Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_frames::POLL;
    use frt_shm::SharedMemoryQueue;
    use std::sync::{atomic::AtomicU8, Mutex};

    #[test]
    fn a_frame_access_leaves_the_adjacent_slot_with_the_kernel() {
        let mut slots = [[0u8; 4], [0; 4], [2; 4]];
        let mapping = RingMapping::new(slots.as_mut_ptr().cast(), std::mem::size_of_val(&slots));
        // Miri catches a borrow covering the middle slot during the copy.
        let kernel = &mut slots[1];
        let src = mapping.frame(8, 4);
        let dst = mapping.frame(0, 4);
        // SAFETY: the pump owns both disjoint outer slots.
        unsafe { src.copy_to_nonoverlapping(dst, 4) };
        kernel.fill(3);
        assert_eq!(slots, [[2; 4], [3; 4], [2; 4]]);
    }

    /// A kernel that takes (input) or writes (output) a frame whenever the
    /// test says, over a ring in host memory.
    struct FakeRing {
        registers: Mutex<[u32; 2]>,
        memory: Vec<AtomicU8>,
    }

    impl FakeRing {
        fn read<const N: usize>(&self, at: usize) -> [u8; N] {
            std::array::from_fn(|i| self.memory[at + i].load(Ordering::Relaxed))
        }
    }

    impl RingAccess for FakeRing {
        const ERROR: fn(String) -> FrtError = FrtError::Xrt;

        fn read_register(&self, offset: u32) -> Result<u32> {
            Ok(self.registers.lock().expect("registers")[offset as usize])
        }
        fn write_register(&self, offset: u32, value: u32) -> Result<()> {
            self.registers.lock().expect("registers")[offset as usize] = value;
            Ok(())
        }
    }

    fn layout(input: bool) -> RingLayout {
        RingLayout {
            index: 0,
            input,
            element_bytes: 1,
            frame_bytes: 2,
            slots: 2,
            host_frames: 0,
            kernel_frames: 1,
        }
    }

    fn wait(done: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !done() {
            assert!(std::time::Instant::now() < deadline, "timed out");
            std::thread::sleep(POLL);
        }
    }

    fn start(
        queue: &SharedMemoryQueue,
        layout: RingLayout,
        start: u32,
        memory: Vec<u8>,
    ) -> Ring<FakeRing> {
        let access = FakeRing {
            registers: Mutex::new([start; 2]),
            memory: memory.into_iter().map(AtomicU8::new).collect(),
        };
        let memory = RingMapping::new(
            access.memory.as_ptr().cast_mut().cast(),
            access.memory.len(),
        );
        // SAFETY: access owns the bytes. The register mutex orders all slot handoffs.
        let mut ring = unsafe { Ring::new(layout, "test".into(), start, access, memory) };
        ring.bind(&queue.path().to_string_lossy());
        Ring::activate(std::slice::from_ref(&ring), StreamRoles::default()).expect("activate");
        ring.start().expect("pump");
        ring
    }

    #[test]
    fn an_input_ring_fills_free_slots_only_and_wraps() {
        let queue = SharedMemoryQueue::create(8, 2).expect("queue");
        for value in 1..=6u8 {
            queue.try_push(&[value, 0]).expect("push");
        }
        let mut running = start(&queue, layout(true), 0, vec![0; 4]);
        let ring = &running.pump.access;
        // Two slots: the third frame waits for the kernel to take one.
        wait(|| ring.registers.lock().expect("registers")[0] == 2);
        std::thread::sleep(POLL * 20);
        assert_eq!(ring.registers.lock().expect("registers")[0], 2);
        assert_eq!(ring.read(0), [1, 2, 3, 4]);
        ring.registers.lock().expect("registers")[1] = 1;
        wait(|| ring.registers.lock().expect("registers")[0] == 3);
        assert_eq!(ring.read(0), [5, 6, 3, 4]);
        running.stop().expect("pump");
    }

    #[test]
    fn rebinding_an_input_discards_only_the_partial_frame() {
        let first = SharedMemoryQueue::create(4, 2).expect("queue");
        let second = SharedMemoryQueue::create(4, 2).expect("queue");
        let mut running = start(&first, layout(true), 0, vec![0; 4]);
        for (count, next) in [(1, &first), (2, &second)] {
            first.try_push(&[41, 0]).expect("partial frame");
            wait(|| first.is_empty());
            running.bind(&next.path().to_string_lossy());
            Ring::activate(std::slice::from_ref(&running), StreamRoles::default())
                .expect("activate");
            next.try_push(&[count, 0]).expect("first element");
            next.try_push(&[52, 0]).expect("second element");
            wait(|| running.pump.host_frames() == u32::from(count));
        }
        assert_eq!(running.pump.access.read(0), [1, 52, 2, 52]);
        running.stop().expect("pump");
    }

    #[test]
    fn an_output_ring_delivers_every_frame_the_kernel_wrote() {
        let queue = SharedMemoryQueue::create(8, 2).expect("queue");
        // The host took frame 0 in an earlier run; the kernel writes frame 1.
        let mut running = start(&queue, layout(false), 1, vec![0, 0, 7, 8]);
        let ring = &running.pump.access;
        ring.registers.lock().expect("registers")[1] = 2;
        wait(|| running.pump.delivered().expect("delivered"));
        let mut slot = [0u8; 2];
        assert!(queue.pop_into(&mut slot));
        assert_eq!(slot, [7, 0]);
        assert!(queue.pop_into(&mut slot));
        assert_eq!(slot, [8, 0]);
        assert_eq!(ring.registers.lock().expect("registers")[0], 2);
        running.stop().expect("pump");
    }

    /// Moves `FRAMES` frames through a 4-slot ring whose counts start just
    /// short of 2^32, against a kernel on its own thread that takes (input)
    /// or writes (output) a frame whenever the handshake lets it: every
    /// frame arrives once, in order, across the wrap of the counts.
    fn frames_cross_the_count_wrap(input: bool) {
        const FRAMES: u32 = 300;
        const START: u32 = u32::MAX - 100;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let element = |n: u32| (n % 251) as u8 + 1;
        let queue = SharedMemoryQueue::create(8, 2).expect("queue");
        let mut running = start(
            &queue,
            RingLayout {
                slots: 4,
                ..layout(input)
            },
            START,
            vec![0; 8],
        );
        let kernel = {
            let pump = Arc::clone(&running.pump);
            std::thread::spawn(move || {
                let ring = &pump.access;
                for frame in 0..FRAMES {
                    let want = [element(frame * 2), element(frame * 2 + 1)];
                    loop {
                        assert!(std::time::Instant::now() < deadline, "kernel timed out");
                        let mut registers = ring.registers.lock().expect("registers");
                        let [host, kernel] = *registers;
                        let at = (kernel % 4) as usize * 2;
                        if input && host != kernel {
                            assert_eq!(ring.read(at), want, "frame {frame}");
                        } else if !input && kernel.wrapping_sub(host) < 4 {
                            for (i, byte) in want.into_iter().enumerate() {
                                ring.memory[at + i].store(byte, Ordering::Relaxed);
                            }
                        } else {
                            drop(registers);
                            std::thread::yield_now();
                            continue;
                        }
                        registers[1] = kernel.wrapping_add(1);
                        break;
                    }
                }
            })
        };
        let mut slot = [0u8; 2];
        for n in 0..FRAMES * 2 {
            loop {
                assert!(std::time::Instant::now() < deadline, "host timed out");
                if input && queue.try_push(&[element(n), 0]).is_ok() {
                    break;
                }
                if !input && queue.pop_into(&mut slot) {
                    assert_eq!(slot, [element(n), 0], "element {n}");
                    break;
                }
                std::thread::yield_now();
            }
        }
        kernel.join().expect("kernel");
        wait(|| running.pump.host_frames() == START.wrapping_add(FRAMES));
        running.stop().expect("pump");
    }

    #[test]
    fn input_frames_cross_the_count_wrap_in_order() {
        frames_cross_the_count_wrap(true);
    }

    #[test]
    fn output_frames_cross_the_count_wrap_in_order() {
        frames_cross_the_count_wrap(false);
    }
}
