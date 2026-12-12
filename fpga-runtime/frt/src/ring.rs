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

use frt_cosim::metadata::{ArgKind, ArgSpec};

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

    pub fn frame(&self, at: usize, bytes: usize) -> *mut u8 {
        assert!(
            at.checked_add(bytes).is_some_and(|end| end <= self.0.len()),
            "frame outside the ring mapping"
        );
        self.0.cast::<u8>().wrapping_add(at)
    }
}

/// What a ring's backend provides: the top's control registers and the
/// ring's memory.
pub trait RingAccess: Send + Sync {
    fn read_register(&self, offset: u32) -> Result<u32>;
    fn write_register(&self, offset: u32, value: u32) -> Result<()>;
    /// Writes `data` at byte `at` of the ring, visible to the kernel.
    fn write_ring(&self, at: usize, data: &[u8]) -> Result<()>;
    /// Reads what the kernel wrote at byte `at` of the ring.
    fn read_ring(&self, at: usize, data: &mut [u8]) -> Result<()>;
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

/// One ring's pump state, shared by its thread and the device.
pub struct RingPump {
    pub layout: RingLayout,
    pub frames: FrameQueue,
    /// The host's count, as last written.
    host: AtomicU32,
}

impl RingPump {
    /// A pump that starts from the host's count `host`.
    pub fn new(layout: RingLayout, name: String, host: u32) -> Self {
        let frames = FrameQueue::new(name, layout.element_bytes);
        Self {
            layout,
            frames,
            host: AtomicU32::new(host),
        }
    }

    /// The host's count, as last written.
    pub fn host_frames(&self) -> u32 {
        self.host.load(Ordering::Acquire)
    }

    /// Whether the host has every output frame the kernel has written.
    pub fn delivered(&self, access: &dyn RingAccess) -> Result<bool> {
        if self.layout.input {
            return Ok(true);
        }
        let written = access.read_register(self.layout.kernel_frames)?;
        Ok(self.host.load(Ordering::Acquire) == written)
    }

    /// Moves the ring's frames until the device stops the pump.
    pub fn run(&self, access: &dyn RingAccess) -> Result<()> {
        let layout = &self.layout;
        let mut frame = vec![0u8; layout.frame_bytes];

        loop {
            let count = self.host.load(Ordering::Acquire);
            let at = (count % layout.slots) as usize * layout.frame_bytes;
            // A free slot (input) or a frame to take (output).
            let ready = || -> Result<bool> {
                let kernel = access.read_register(layout.kernel_frames)?;
                Ok(if layout.input {
                    count.wrapping_sub(kernel) < layout.slots
                } else {
                    kernel != count
                })
            };
            if layout.input && !self.frames.fill(&mut frame)? {
                return Ok(());
            }
            if !self.frames.until(ready)? {
                return Ok(());
            }
            if layout.input {
                access.write_ring(at, &frame)?;
            } else {
                access.read_ring(at, &mut frame)?;
                if !self.frames.drain(&frame)? {
                    return Ok(());
                }
            }
            access.write_register(layout.host_frames, count.wrapping_add(1))?;
            self.host.store(count.wrapping_add(1), Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host_frames::POLL;
    use frt_shm::SharedMemoryQueue;
    use std::sync::{Arc, Mutex};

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
        memory: Mutex<Vec<u8>>,
    }

    impl RingAccess for FakeRing {
        fn read_register(&self, offset: u32) -> Result<u32> {
            Ok(self.registers.lock().expect("registers")[offset as usize])
        }
        fn write_register(&self, offset: u32, value: u32) -> Result<()> {
            self.registers.lock().expect("registers")[offset as usize] = value;
            Ok(())
        }
        fn write_ring(&self, at: usize, data: &[u8]) -> Result<()> {
            self.memory.lock().expect("memory")[at..at + data.len()].copy_from_slice(data);
            Ok(())
        }
        fn read_ring(&self, at: usize, data: &mut [u8]) -> Result<()> {
            data.copy_from_slice(&self.memory.lock().expect("memory")[at..at + data.len()]);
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

    #[test]
    fn an_input_ring_fills_free_slots_only_and_wraps() {
        let queue = SharedMemoryQueue::create("frt_ring_input", 8, 2).expect("queue");
        for value in 1..=6u8 {
            queue.try_push(&[value, 0]).expect("push");
        }
        let ring = Arc::new(FakeRing {
            registers: Mutex::new([0, 0]),
            memory: Mutex::new(vec![0; 4]),
        });
        let pump = Arc::new(RingPump::new(layout(true), "in".into(), 0));
        pump.frames.bind(&queue.path().to_string_lossy());
        let thread = {
            let (ring, pump) = (Arc::clone(&ring), Arc::clone(&pump));
            std::thread::spawn(move || pump.run(ring.as_ref()))
        };
        // Two slots: the third frame waits for the kernel to take one.
        wait(|| ring.registers.lock().expect("registers")[0] == 2);
        std::thread::sleep(POLL * 20);
        assert_eq!(ring.registers.lock().expect("registers")[0], 2);
        assert_eq!(*ring.memory.lock().expect("memory"), [1, 2, 3, 4]);
        ring.registers.lock().expect("registers")[1] = 1;
        wait(|| ring.registers.lock().expect("registers")[0] == 3);
        assert_eq!(*ring.memory.lock().expect("memory"), [5, 6, 3, 4]);
        pump.frames.stop();
        thread.join().expect("join").expect("pump");
    }

    #[test]
    fn an_output_ring_delivers_every_frame_the_kernel_wrote() {
        let queue = SharedMemoryQueue::create("frt_ring_output", 8, 2).expect("queue");
        let ring = Arc::new(FakeRing {
            registers: Mutex::new([1, 1]),
            memory: Mutex::new(vec![0, 0, 7, 8]),
        });
        // The host took frame 0 in an earlier run; the kernel writes frame 1.
        let pump = Arc::new(RingPump::new(layout(false), "out".into(), 1));
        pump.frames.bind(&queue.path().to_string_lossy());
        let thread = {
            let (ring, pump) = (Arc::clone(&ring), Arc::clone(&pump));
            std::thread::spawn(move || pump.run(ring.as_ref()))
        };
        ring.registers.lock().expect("registers")[1] = 2;
        wait(|| pump.delivered(ring.as_ref()).expect("delivered"));
        let mut slot = [0u8; 2];
        assert!(queue.pop_into(&mut slot));
        assert_eq!(slot, [7, 0]);
        assert!(queue.pop_into(&mut slot));
        assert_eq!(slot, [8, 0]);
        assert_eq!(ring.registers.lock().expect("registers")[0], 2);
        pump.frames.stop();
        thread.join().expect("join").expect("pump");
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
        let queue = SharedMemoryQueue::create("frt_ring_wrap", 8, 2).expect("queue");
        let ring = Arc::new(FakeRing {
            registers: Mutex::new([START, START]),
            memory: Mutex::new(vec![0; 8]),
        });
        let pump = Arc::new(RingPump::new(
            RingLayout {
                slots: 4,
                ..layout(input)
            },
            "wrap".into(),
            START,
        ));
        pump.frames.bind(&queue.path().to_string_lossy());
        let thread = {
            let (ring, pump) = (Arc::clone(&ring), Arc::clone(&pump));
            std::thread::spawn(move || pump.run(ring.as_ref()))
        };
        let kernel = {
            let ring = Arc::clone(&ring);
            std::thread::spawn(move || {
                for frame in 0..FRAMES {
                    let want = [element(frame * 2), element(frame * 2 + 1)];
                    loop {
                        assert!(std::time::Instant::now() < deadline, "kernel timed out");
                        let mut registers = ring.registers.lock().expect("registers");
                        let [host, kernel] = *registers;
                        let at = (kernel % 4) as usize * 2;
                        let mut memory = ring.memory.lock().expect("memory");
                        if input && host != kernel {
                            assert_eq!(memory[at..at + 2], want, "frame {frame}");
                        } else if !input && kernel.wrapping_sub(host) < 4 {
                            memory[at..at + 2].copy_from_slice(&want);
                        } else {
                            drop((registers, memory));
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
        wait(|| pump.host_frames() == START.wrapping_add(FRAMES));
        pump.frames.stop();
        thread.join().expect("join").expect("pump");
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
