//! Frames between a host stream and a device that moves whole frames.
//!
//! The device is a GMIO of a top on the AI Engine, or a ring in device
//! memory. A device thread fills a frame from the host's queue, or empties
//! one into it, element by element; the queue the host binds may change
//! from run to run.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use frt_shm::config::{QueueId, StreamDir, StreamRoles};
use frt_shm::SharedMemoryQueue;

use crate::error::{FrtError, Result};

/// How long a device thread waits before it looks at an empty or full queue,
/// or a device counter, again.
pub const POLL: Duration = Duration::from_micros(100);

/// Binding pauses the old transmission. Launch activates all replacements
/// after checking the final reader and writer of every queue.
enum Binding {
    Unbound,
    Pending(String),
    // The first transfer initializes the end flag. A rebind always resets it.
    Open(SharedMemoryQueue, QueueId, Option<bool>),
}

/// One stream argument the device moves frames of.
pub struct FrameQueue {
    /// The argument, as messages name it.
    pub name: String,
    pub element_bytes: usize,
    /// The host queue bound for the current run.
    bound: Mutex<Binding>,
    stop: AtomicBool,
}

impl FrameQueue {
    pub fn new(name: String, element_bytes: usize) -> Self {
        Self {
            name,
            element_bytes,
            bound: Mutex::new(Binding::Unbound),
            stop: AtomicBool::new(false),
        }
    }

    /// Binds the host queue at `path` for the next run.
    pub fn bind(&self, path: &str) {
        *self.bound.lock().expect("bound queue") = Binding::Pending(path.to_owned());
    }

    /// A failed check leaves each path pending. No worker can consume a
    /// new queue before all its roles have been checked.
    pub fn activate<'a>(
        mut roles: StreamRoles<'a>,
        ports: impl Clone + IntoIterator<Item = (&'a Self, u32, bool)>,
    ) -> Result<()> {
        let changes = ports
            .clone()
            .into_iter()
            .filter(|(port, _, _)| {
                !matches!(*port.bound.lock().expect("bound queue"), Binding::Open(..))
            })
            .count();
        if changes == 0 {
            return Ok(());
        }
        let mut pending = Vec::with_capacity(changes);
        for (port, index, input) in ports {
            let dir = if input { StreamDir::In } else { StreamDir::Out };
            let bound = port.bound.lock().expect("bound queue");
            match &*bound {
                Binding::Pending(path) => {
                    let queue = roles.open(&port.name, dir, path)?;
                    pending.push((bound, queue));
                }
                Binding::Open(_, id, _) => roles.check(&port.name, dir, *id)?,
                Binding::Unbound => {
                    return Err(FrtError::Xrt(format!(
                        "the stream argument {index} (`{}`) was never bound",
                        port.name
                    )))
                }
            }
        }
        for (mut slot, (queue, id)) in pending {
            *slot = Binding::Open(queue, id, None);
        }
        Ok(())
    }

    pub fn is_bound(&self) -> bool {
        !matches!(*self.bound.lock().expect("bound queue"), Binding::Unbound)
    }

    /// Stops the thread moving this argument's frames.
    pub fn stop(&self) {
        self.stop.store(true, Ordering::Release);
    }

    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Acquire)
    }

    /// Waits until `done`, or fails once the device stops the thread.
    pub fn wait_for(&self, done: impl Fn() -> Result<bool>) -> Result<()> {
        if self.until(done)? {
            return Ok(());
        }
        Err(FrtError::Xrt(format!(
            "the stream argument `{}` stopped short of its frames",
            self.name
        )))
    }

    /// A stop interrupts either side of a transfer, including register waits.
    pub fn until(&self, mut ready: impl FnMut() -> Result<bool>) -> Result<bool> {
        while !self.stopped() {
            if ready()? {
                return Ok(true);
            }
            std::thread::sleep(POLL);
        }
        Ok(false)
    }

    /// Keep each transmission on its own queue.
    /// Release the lock before waiting so the next run can rebind the port.
    fn transfer(
        &self,
        mut step: impl FnMut(&SharedMemoryQueue, &mut bool, bool) -> bool,
    ) -> Result<bool> {
        self.until(|| {
            let mut bound = self.bound.lock().expect("bound queue");
            let Binding::Open(queue, _, closed) = &mut *bound else {
                return Ok(false);
            };
            let fresh = closed.is_none();
            if fresh && queue.width() <= self.element_bytes {
                return Err(FrtError::Xrt(format!(
                    "the host stream of `{}` has {}-byte slots, too narrow for {}-byte elements",
                    self.name,
                    queue.width(),
                    self.element_bytes
                )));
            }
            Ok(step(queue, closed.get_or_insert(false), fresh))
        })
    }

    /// Zero-pad the last frame if the host closes the stream part way.
    pub fn fill(&self, frame: &mut [u8]) -> Result<bool> {
        let mut filled = 0;
        self.transfer(|queue, closed, fresh| {
            // A persistent pump may be waiting partway through a frame.
            // Never complete it with elements from a new transmission.
            if fresh {
                filled = 0;
            }
            while filled < frame.len() && !*closed {
                let next = filled + self.element_bytes;
                match queue.pop_element(&mut frame[filled..next]) {
                    None => return false,
                    Some(true) => filled = next,
                    Some(false) => *closed = true,
                }
            }
            if filled == 0 {
                return false;
            }
            frame[filled..].fill(0);
            true
        })
    }

    /// Output slots have a clear flag and padding.
    pub fn drain(&self, frame: &[u8]) -> Result<bool> {
        let mut left = frame;
        self.transfer(|queue, _, _| {
            while !left.is_empty() {
                let (value, rest) = left.split_at(self.element_bytes);
                if queue.push_prefix(value).is_err() {
                    return false;
                }
                left = rest;
            }
            true
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bound(queue: &SharedMemoryQueue) -> FrameQueue {
        let frames = FrameQueue::new("g".into(), 8);
        frames.bind(&queue.path().to_string_lossy());
        FrameQueue::activate(StreamRoles::default(), [(&frames, 0, true)]).expect("activate");
        frames
    }

    /// An element of two words, as bytes.
    fn element(words: [u32; 2]) -> Vec<u8> {
        words.iter().flat_map(|word| word.to_le_bytes()).collect()
    }

    /// A slot: an element and the end-of-transmission flag after it.
    fn slot(words: [u32; 2], eot: bool) -> Vec<u8> {
        let mut slot = element(words);
        slot.push(u8::from(eot));
        slot
    }

    #[test]
    fn a_frame_the_host_closes_part_way_is_zero_padded() {
        let queue = SharedMemoryQueue::create(8, 9).expect("queue");
        for element in [
            slot([1, 2], false),
            slot([3, 4], false),
            slot([5, 6], false),
        ] {
            queue.try_push(&element).expect("push");
        }
        queue.try_push(&slot([0, 0], true)).expect("push");
        let frames = bound(&queue);
        let mut frame = [9u8; 16];
        assert!(frames.fill(&mut frame).expect("fill"));
        assert_eq!(frame[..8], element([1, 2]));
        assert_eq!(frame[8..], element([3, 4]));
        assert!(frames.fill(&mut frame).expect("fill"));
        assert_eq!(frame[..8], element([5, 6]));
        assert_eq!(frame[8..], [0; 8]);

        // The next invocation can bind the same host stream again.
        frames.bind(&queue.path().to_string_lossy());
        FrameQueue::activate(StreamRoles::default(), [(&frames, 0, true)]).expect("activate");
        queue.try_push(&slot([7, 8], false)).expect("push");
        queue.try_push(&slot([9, 10], false)).expect("push");
        let (send, recv) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            frames.fill(&mut frame).expect("refill");
            let _ = send.send(frame);
        });
        let frame = recv
            .recv_timeout(Duration::from_secs(5))
            .expect("new binding opens after an end token");
        assert_eq!(frame[..8], element([7, 8]));
        assert_eq!(frame[8..], element([9, 10]));
    }

    #[test]
    fn a_frame_reaches_the_host_element_by_element() {
        let queue = SharedMemoryQueue::create(8, 9).expect("queue");
        let frames = bound(&queue);
        let frame: Vec<u8> = [element([1, 2]), element([3, 4])].concat();
        assert!(frames.drain(&frame).expect("drain"));
        let mut got = vec![0u8; 9];
        for want in [slot([1, 2], false), slot([3, 4], false)] {
            assert!(queue.pop_into(&mut got));
            assert_eq!(got, want);
        }
        assert!(!queue.pop_into(&mut got));
    }
}
