use crate::MmapSegment;
use std::mem::MaybeUninit;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

#[repr(C)]
pub(crate) struct QueueHeader {
    magic: [u8; 4],
    version: i32,
    depth: u32,
    width: u32,
    tail: AtomicU64,
    head: AtomicU64,
}

const _: () = assert!(
    std::mem::size_of::<QueueHeader>() == 32,
    "QueueHeader must be exactly 32 bytes for shared-memory ABI"
);

pub struct SharedMemoryQueue {
    seg: MmapSegment,
    // Validated header snapshot. Never derive slot bounds from a live mapping.
    depth: u32,
    width: u32,
    // A stream has one writer and one reader. Guard each role separately
    // when a handle is shared. The counters synchronize opposite roles
    // across threads and separate mappings alike. The locks contain no
    // state to poison. Each transfer commits with one release store.
    writer: Mutex<()>,
    reader: Mutex<()>,
}

fn byte_len(depth: u32, width: u32) -> std::io::Result<usize> {
    if depth == 0 || width == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("queue needs depth >= 1 and width >= 1, got depth={depth} width={width}"),
        ));
    }
    (depth as usize)
        .checked_mul(width as usize)
        .and_then(|len| len.checked_add(std::mem::size_of::<QueueHeader>()))
        .filter(|len| isize::try_from(*len).is_ok())
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("queue shape is too large: depth={depth} width={width}"),
            )
        })
}

impl SharedMemoryQueue {
    fn new(seg: MmapSegment, depth: u32, width: u32) -> Self {
        Self {
            seg,
            depth,
            width,
            writer: Mutex::new(()),
            reader: Mutex::new(()),
        }
    }

    pub fn create(name: &str, depth: u32, width: u32) -> std::io::Result<Self> {
        let mut seg = MmapSegment::create(name, byte_len(depth, width)?)?;
        // SAFETY: The segment is at least 32 bytes (the header size) and
        // freshly created with zeroed memory, so the cast is aligned and in-bounds.
        let hdr = unsafe { &mut *seg.as_mut_slice().as_mut_ptr().cast::<QueueHeader>() };
        hdr.magic = *b"tapa";
        hdr.version = 1;
        hdr.depth = depth;
        hdr.width = width;
        hdr.tail.store(0, Ordering::Relaxed);
        hdr.head.store(0, Ordering::Relaxed);
        Ok(Self::new(seg, depth, width))
    }

    pub fn open(path: &str) -> std::io::Result<Self> {
        let seg = MmapSegment::open(path)?;
        if seg.byte_len() < std::mem::size_of::<QueueHeader>() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("shared-memory queue file is too small: {}", seg.byte_len()),
            ));
        }
        // SAFETY: The segment starts at a page-aligned mapping and
        // contains at least `size_of::<QueueHeader>()` bytes.
        let hdr = unsafe { &*seg.shared_ptr().cast::<QueueHeader>() };
        if hdr.magic != *b"tapa" {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "unexpected magic `{:?}`; expected `tapa`",
                    std::str::from_utf8(&hdr.magic).unwrap_or("????")
                ),
            ));
        }
        if hdr.version != 1 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unsupported queue version {}; expected 1", hdr.version),
            ));
        }
        let (depth, width) = (hdr.depth, hdr.width);
        let required = byte_len(depth, width)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        if seg.byte_len() < required {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "shared-memory queue payload is too small: {} bytes; need {required}",
                    seg.byte_len()
                ),
            ));
        }
        Ok(Self::new(seg, depth, width))
    }

    fn hdr(&self) -> &QueueHeader {
        // SAFETY: The segment is always at least 32 bytes (header size) and
        // was either initialised by `create` or validated by `open`.
        unsafe { &*self.seg.shared_ptr().cast::<QueueHeader>() }
    }

    fn slot(&self, index: u64) -> *mut u8 {
        let lane = (index % self.depth()) as usize;
        let offset = std::mem::size_of::<QueueHeader>() + lane * self.width();
        self.seg.shared_ptr().wrapping_add(offset)
    }

    pub fn depth(&self) -> u64 {
        u64::from(self.depth)
    }

    pub fn width(&self) -> usize {
        self.width as usize
    }

    pub fn head_tail(&self) -> (u64, u64) {
        let h = self.hdr();
        // Read head first: concurrent progress cannot produce a snapshot
        // whose head is newer than its tail when both counters only increase.
        (
            h.head.load(Ordering::Acquire),
            h.tail.load(Ordering::Acquire),
        )
    }

    pub fn is_empty(&self) -> bool {
        let h = self.hdr();
        h.tail.load(Ordering::Acquire) == h.head.load(Ordering::Acquire)
    }

    pub fn is_full(&self) -> bool {
        let (head, tail) = self.head_tail();
        tail - head >= self.depth()
    }

    pub fn try_push(&self, data: &[u8]) -> Result<(), &'static str> {
        self.try_push_check_full(data).map(|_| ())
    }

    /// Push `data` and return whether the queue is full after the push.
    /// Returns `Err` if the queue was already full or `data` has wrong length.
    pub fn try_push_check_full(&self, data: &[u8]) -> Result<bool, &'static str> {
        let _writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let h = self.hdr();
        let tail = h.tail.load(Ordering::Relaxed);
        let head = h.head.load(Ordering::Acquire);
        if tail - head >= self.depth() {
            return Err("the queue is full");
        }
        if data.len() != self.width() {
            return Err("the input size does not match the queue width");
        }
        // SAFETY: The validated layout holds a complete slot. The acquired
        // head gives the sole producer this slot until it publishes tail.
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), self.slot(tail), data.len()) };
        let new_tail = tail + 1;
        h.tail.store(new_tail, Ordering::Release);
        Ok(new_tail - head >= self.depth())
    }

    /// Pop the front element directly into `buf`, returning `true` on success.
    /// Returns `false` without consuming if empty or `buf` is shorter than
    /// `self.width()` bytes. Only `width` bytes are written.
    pub fn pop_into(&self, buf: &mut [u8]) -> bool {
        self.read_front(buf, true)
    }

    /// Peek the front element directly into `buf`, returning `true` on success.
    /// Returns `false` if empty or `buf` is shorter than `self.width()` bytes.
    /// Only `width` bytes are written.
    pub fn peek_into(&self, buf: &mut [u8]) -> bool {
        self.read_front(buf, false)
    }

    fn read_front(&self, buf: &mut [u8], consume: bool) -> bool {
        // SAFETY: MaybeUninit<u8> has the same layout as u8. The transfer
        // only writes initialized bytes, so the whole slice stays initialized.
        let dst = unsafe { std::slice::from_raw_parts_mut(buf.as_mut_ptr().cast(), buf.len()) };
        self.read_into_uninit(dst, consume).is_some()
    }

    /// Copy the front slot into `buf` and return the initialized prefix.
    /// Advance the head only on a successful read with `consume` set.
    /// An empty queue or a short buffer leaves the output untouched.
    pub fn read_into_uninit<'a>(
        &self,
        buf: &'a mut [MaybeUninit<u8>],
        consume: bool,
    ) -> Option<&'a mut [u8]> {
        self.read_prefix(buf.get_mut(..self.width())?, consume)
    }

    /// Copy as much of the front slot as fits, returning the initialized
    /// prefix. Consuming retires the whole slot even for an empty prefix.
    /// An empty queue leaves the output untouched.
    pub fn read_prefix<'a>(
        &self,
        buf: &'a mut [MaybeUninit<u8>],
        consume: bool,
    ) -> Option<&'a mut [u8]> {
        let _reader = self.reader.lock().unwrap_or_else(PoisonError::into_inner);
        let h = self.hdr();
        let head = h.head.load(Ordering::Relaxed);
        if h.tail.load(Ordering::Acquire) == head {
            return None;
        }
        let len = buf.len().min(self.width());
        let dst = &mut buf[..len];
        // SAFETY: The acquired tail publishes this complete slot to the
        // sole reader. It cannot be reused until head advances.
        let src = unsafe { std::slice::from_raw_parts(self.slot(head), dst.len()) };
        let initialized = dst.write_copy_of_slice(src);
        if consume {
            h.head.store(head + 1, Ordering::Release);
        }
        Some(initialized)
    }

    pub fn path(&self) -> &Path {
        self.seg.path()
    }

    /// See [`MmapSegment::unlink`].
    pub fn unlink(&self) {
        self.seg.unlink();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::mem::size_of;

    #[test]
    fn header_size_is_32() {
        assert_eq!(size_of::<QueueHeader>(), 32);
    }

    #[test]
    fn push_pop_roundtrip() {
        let q = SharedMemoryQueue::create("test_q_pp", 8, 4).expect("create");
        assert!(q.is_empty());
        q.try_push(b"abcd").expect("push");
        assert!(!q.is_empty());
        let mut got = [0u8; 4];
        assert!(q.pop_into(&mut got));
        assert_eq!(&got, b"abcd");
        assert!(q.is_empty());
    }

    #[test]
    fn full_blocks_push() {
        let q = SharedMemoryQueue::create("test_q_full", 2, 4).expect("create");
        q.try_push(b"aaaa").expect("push");
        q.try_push(b"bbbb").expect("push");
        assert!(q.is_full());
        assert!(q.try_push(b"cccc").is_err());
    }

    #[test]
    fn wraparound() {
        let q = SharedMemoryQueue::create("test_q_wrap", 4, 2).expect("create");
        for i in 0u8..4 {
            q.try_push(&[i, i]).expect("push");
        }
        for i in 0u8..4 {
            let mut got = [0u8; 2];
            assert!(q.pop_into(&mut got));
            assert_eq!(got, [i, i]);
        }
        q.try_push(b"xy").expect("push");
        let mut got = [0u8; 2];
        assert!(q.pop_into(&mut got));
        assert_eq!(&got, b"xy");
    }

    #[test]
    fn peek_does_not_consume() {
        let q = SharedMemoryQueue::create("test_q_peek", 4, 2).expect("create");
        q.try_push(b"ab").expect("push");
        let mut buf = [0u8; 2];
        assert!(q.peek_into(&mut buf));
        assert_eq!(&buf, b"ab");
        assert!(q.pop_into(&mut buf));
        assert_eq!(&buf, b"ab");
    }

    #[test]
    fn short_reads_preserve_the_token_and_long_reads_preserve_the_suffix() {
        let q = SharedMemoryQueue::create("test_q_read_width", 2, 4).expect("create");
        q.try_push(b"abcd").expect("push");

        let mut short = [0xee; 3];
        assert!(!q.peek_into(&mut short));
        assert!(!q.pop_into(&mut short));
        assert_eq!(short, [0xee; 3]);
        assert!(!q.is_empty());

        let mut uninit = [MaybeUninit::uninit(); 6];
        let front = q.read_into_uninit(&mut uninit, false).expect("peek");
        assert_eq!(front, b"abcd");

        let mut long = [0xee; 6];
        assert!(q.peek_into(&mut long));
        assert_eq!(&long, b"abcd\xee\xee");
        assert!(!q.is_empty());
        long.fill(0xee);
        assert!(q.pop_into(&mut long));
        assert_eq!(&long, b"abcd\xee\xee");
        assert!(q.is_empty());
    }

    #[test]
    fn open_rejects_invalid_header() {
        let seg = MmapSegment::create("test_q_invalid", 32).expect("create");
        let path = seg.path().to_owned();
        std::fs::write(&path, [0u8; 32]).expect("write invalid queue");
        let path_str = path.to_str().expect("utf8").to_owned();
        match SharedMemoryQueue::open(&path_str) {
            Ok(_) => panic!("open should fail"),
            Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::InvalidData),
        }
    }

    #[test]
    fn open_rejects_a_valid_header_with_truncated_payload() {
        let q = SharedMemoryQueue::create("test_q_payload_source", 2, 4).expect("create");
        let mut seg = MmapSegment::create("test_q_truncated_payload", q.seg.byte_len() - 1)
            .expect("create truncated segment");
        let len = seg.byte_len();
        seg.as_mut_slice().copy_from_slice(&q.seg.as_slice()[..len]);

        match SharedMemoryQueue::open(seg.path().to_str().expect("utf8")) {
            Ok(_) => panic!("a queue must contain every slot its header declares"),
            Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::InvalidData),
        }
    }

    /// Reject shapes that cannot address valid slots before creating a mapping.
    #[test]
    fn create_rejects_invalid_shapes() {
        for (depth, width) in [(0, 4), (2, 0), (u32::MAX, u32::MAX)] {
            match SharedMemoryQueue::create("test_q_invalid_shape", depth, width) {
                Ok(_) => panic!("depth={depth} width={width} must be rejected"),
                Err(err) => assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput),
            }
        }
    }

    #[test]
    fn create_uses_version_one() {
        let q = SharedMemoryQueue::create("test_q_version", 2, 4).expect("create");
        assert_eq!(q.hdr().version, 1);
        let reopened = SharedMemoryQueue::open(q.path().to_str().expect("utf8")).expect("open");
        assert_eq!(reopened.hdr().version, 1);
    }

    #[test]
    fn concurrent_full_probe_tolerates_queue_progress() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Barrier;

        let q = SharedMemoryQueue::create("test_q_concurrent_full", 1, 8).expect("create");
        let path = q.path().to_str().expect("utf8");
        let peer = SharedMemoryQueue::open(path).expect("open consumer");
        let observer = SharedMemoryQueue::open(path).expect("open observer");

        // The host shares a handle across workers. A simulator maps its own.
        for consumer in [&q, &peer] {
            let barrier = Barrier::new(3);
            let done = AtomicBool::new(false);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    barrier.wait();
                    for i in 0u64..20_000 {
                        while q.try_push(&i.to_le_bytes()).is_err() {
                            std::thread::yield_now();
                        }
                    }
                    done.store(true, Ordering::Release);
                });
                scope.spawn(|| {
                    barrier.wait();
                    let mut got = [0; 8];
                    let mut sequence = Vec::new();
                    for _ in 0..20_000 {
                        while !consumer.pop_into(&mut got) {
                            std::thread::yield_now();
                        }
                        sequence.push(u64::from_le_bytes(got));
                    }
                    assert!(sequence.into_iter().eq(0..20_000));
                });
                barrier.wait();
                while !done.load(Ordering::Acquire) {
                    let _ = observer.is_full();
                }
            });
        }
    }

    #[test]
    fn push_rejects_short_or_long_payloads() {
        let q = SharedMemoryQueue::create("test_q_exact", 2, 4).expect("create");
        assert!(q.try_push(b"abc").is_err());
        assert!(q.try_push(b"abcde").is_err());
        q.try_push(b"abcd")
            .expect("exact-width push should succeed");
    }
}
