use crate::context::{DpiContext, DpiStream};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

impl DpiStream {
    /// Visit one PLIO beat, least significant first. Neither the queue's
    /// `EoT` byte nor the DPI TLAST byte belongs to the payload.
    fn plio_beat(&mut self) -> Option<(&mut [u8], bool)> {
        let offset = self.plio_offset.as_mut()?;
        let end = *offset + (self.dpi_width_bytes - 1);
        let last = end == self.bytes.len() - 1;
        let beat = &mut self.bytes[*offset..end];
        *offset = if last { 0 } else { end };
        Some((beat, last))
    }

    fn retry_later(&self, port: &str, misses: &AtomicU64) -> bool {
        if report_due(&LAST_REPORT, misses.fetch_add(1, Ordering::Relaxed)) {
            let rok = READ_OK.load(Ordering::Relaxed);
            let rmiss = READ_MISS.load(Ordering::Relaxed);
            let wok = WRITE_OK.load(Ordering::Relaxed);
            let wfull = WRITE_FULL.load(Ordering::Relaxed);
            let (head, tail) = self.queue.head_tail();
            eprintln!("frt-dpi: progress[{port}]: read_ok={rok} read_empty={rmiss} write_ok={wok} write_full={wfull} q_head={head} q_tail={tail}");
        }
        if *YIELD {
            // Let the peer run. Several simulators can otherwise starve it.
            std::thread::sleep(Duration::from_micros(1));
        }
        false
    }

    fn read(&mut self, port: &str, buf: &mut [MaybeUninit<u8>], pop: bool) -> bool {
        if pop {
            if self.plio_offset == Some(0) && !self.queue.pop_into(&mut self.bytes) {
                return self.retry_later(port, &READ_MISS);
            }
            if let Some((beat, last)) = self.plio_beat() {
                buf[..beat.len()].write_copy_of_slice(beat);
                buf[beat.len()].write(u8::from(last));
                return true;
            }
        }
        let Some(prefix) = self.queue.read_prefix(buf, pop) else {
            return self.retry_later(port, &READ_MISS);
        };
        // The host token may omit EoT or have extra padding.
        let n = prefix.len();
        buf[n..].fill(MaybeUninit::new(0));
        true
    }

    fn push(&mut self, src: &[u8]) -> Result<bool, &'static str> {
        // The sole producer owns the slot from the first beat through
        // the last. No partial element is visible to the host.
        if self.plio_offset == Some(0) && self.queue.is_full() {
            return Err("the queue is full");
        }
        if let Some((beat, last)) = self.plio_beat() {
            beat.copy_from_slice(&src[..beat.len()]);
            if !last {
                return Ok(false);
            }
            self.bytes[self.queue.width() - 1] = 0; // PLIO TLAST is never EoT.
        } else if src.len() == self.queue.width() {
            return self.queue.try_push_check_full(src);
        } else {
            self.bytes.resize(self.queue.width(), 0);
            self.bytes[..src.len()].copy_from_slice(src);
            self.bytes[src.len()..].fill(0);
        }
        self.queue.try_push_check_full(&self.bytes)
    }
}

pub(crate) static DEBUG: LazyLock<bool> =
    LazyLock::new(|| frt_shm::env_bool(frt_shm::env::FRT_STREAM_DEBUG));
static YIELD: LazyLock<bool> =
    LazyLock::new(|| match std::env::var(frt_shm::env::FRT_COSIM_YIELD) {
        Ok(v) => !matches!(v.as_str(), "0" | "false" | "FALSE" | "no" | "NO"),
        Err(_) => true,
    });

static READ_OK: AtomicU64 = AtomicU64::new(0);
static READ_MISS: AtomicU64 = AtomicU64::new(0);
static WRITE_OK: AtomicU64 = AtomicU64::new(0);
static WRITE_FULL: AtomicU64 = AtomicU64::new(0);
static LAST_REPORT: Mutex<Option<Instant>> = Mutex::new(None);

// Sample the clock infrequently in a busy simulation, but often enough
// that yielding to a blocked peer cannot defer reports for a minute.
fn report_due(timer: &Mutex<Option<Instant>>, misses: u64) -> bool {
    if !misses.is_multiple_of(1024) {
        return false;
    }
    let Ok(mut last) = timer.try_lock() else {
        return false;
    };
    if last.is_some_and(|t| t.elapsed().as_secs() < 10) {
        return false;
    }
    *last = Some(Instant::now());
    true
}

/// The stream for `port` with its state locked, or None after reporting.
fn lock_stream<'c>(ctx: &'c DpiContext, port: &str, op: &str) -> Option<MutexGuard<'c, DpiStream>> {
    let Some(stream) = ctx.streams.get(port) else {
        eprintln!("frt-dpi: {op}: unknown port '{port}'");
        return None;
    };
    stream.lock().ok()
}

/// Refill the simulator's input slot. A FIFO peeks until the driver
/// reports an accepted read. AXIS transfers ownership to the slot.
///
/// # Safety
/// For the call, `out` must point to an exclusive writable buffer of
/// `dpi_width_bytes` bytes, separate from the stream's storage.
pub unsafe fn stream_pull_impl(
    ctx: &DpiContext,
    port: &str,
    fifo: bool,
    retire: bool,
    out: *mut u8,
) -> bool {
    lock_stream(ctx, port, "stream_pull").is_some_and(|mut s| {
        if fifo && retire && s.queue.read_prefix(&mut [], true).is_some() {
            READ_OK.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: the caller supplies one writable DPI beat.
        let buf = unsafe { std::slice::from_raw_parts_mut(out.cast(), s.dpi_width_bytes) };
        let have = s.read(port, buf, !fifo);
        if have && !fifo {
            READ_OK.fetch_add(1, Ordering::Relaxed);
            if *DEBUG {
                eprintln!(
                    "frt-dpi: stream_pull '{port}': got {} bytes",
                    s.queue.width()
                );
            }
        }
        have
    })
}

/// Commit an accepted beat. Return -1 on failure, 0 if the push filled
/// the queue or 1 if space remains. Only `XSim` FIFOs stall on that
/// snapshot. AXIS and Verilator can observe a subsequent host pop.
///
/// # Safety
/// For the call, `data` must point to a separate, initialized buffer
/// readable for at least `min(dpi_width_bytes, queue.width())` bytes.
pub unsafe fn stream_push_impl(
    ctx: &DpiContext,
    port: &str,
    data: *const u8,
    stall_if_full: bool,
) -> i32 {
    let Some(mut s) = lock_stream(ctx, port, "stream_push") else {
        return -1;
    };
    // SAFETY: the caller provides the readable prefix of this beat.
    let src = unsafe { std::slice::from_raw_parts(data, s.dpi_width_bytes.min(s.queue.width())) };
    let Ok(full) = s.push(src) else {
        return -1;
    };
    WRITE_OK.fetch_add(1, Ordering::Relaxed);
    if *DEBUG {
        let (h, t) = s.queue.head_tail();
        eprintln!(
            "frt-dpi: stream_push '{port}': wrote {} bytes (h={h} t={t})",
            s.queue.width()
        );
    }
    if full && stall_if_full {
        s.retry_later(port, &WRITE_FULL);
    }
    i32::from(!full)
}

pub fn stream_can_write_impl(ctx: &DpiContext, port: &str) -> bool {
    lock_stream(ctx, port, "stream_can_write")
        .is_some_and(|s| !s.queue.is_full() || s.retry_later(port, &WRITE_FULL))
}

#[cfg(test)]
mod tests {
    use super::*;
    use frt_shm::config::{DpiConfig, StreamEntry};
    use frt_shm::SharedMemoryQueue;
    use std::collections::BTreeMap;

    #[test]
    fn yielding_stalls_report_without_a_million_misses() {
        let mut timer = Mutex::new(None);
        let count = |timer: &_| (1..10_000).filter(|&n| report_due(timer, n)).count();
        assert_eq!(count(&timer), 1);
        assert_eq!(count(&timer), 0);
        *timer.get_mut().unwrap() = Instant::now().checked_sub(Duration::from_secs(11));
        assert_eq!(count(&timer), 1);
    }

    struct Stream {
        ctx: DpiContext,
        queue: SharedMemoryQueue,
        port: &'static str,
    }

    impl Stream {
        fn new(
            name: &'static str,
            depth: u32,
            width: u32,
            dpi_width_bytes: usize,
            plio: bool,
        ) -> Self {
            let q = SharedMemoryQueue::create(name, depth, width).expect("create stream queue");
            let entry = StreamEntry {
                dir: frt_shm::config::StreamDir::In,
                path: q.path().display().to_string(),
                dpi_width_bytes,
                plio,
                queue: (),
            };
            let ctx = DpiContext::from_config(DpiConfig {
                buffers: BTreeMap::new(),
                control: None,
                streams: [(name.to_owned(), entry)].into(),
            })
            .expect("open stream");
            Self {
                ctx,
                queue: q,
                port: name,
            }
        }

        fn width(&self) -> usize {
            self.ctx.streams[self.port].lock().unwrap().dpi_width_bytes
        }

        fn can_write(&self) -> bool {
            stream_can_write_impl(&self.ctx, self.port)
        }

        fn push(&self, data: &[u8], stall_if_full: bool) -> i32 {
            assert!(data.len() >= self.width().min(self.queue.width()));
            // SAFETY: the slice supplies the full prefix copied into the queue.
            unsafe { stream_push_impl(&self.ctx, self.port, data.as_ptr(), stall_if_full) }
        }

        fn write(&self, data: &[u8]) -> bool {
            self.push(data, false) >= 0
        }

        fn pull(&self, fifo: bool, retire: bool, out: &mut [u8]) -> bool {
            assert!(out.len() >= self.width());
            // SAFETY: the slice supplies one writable beat.
            unsafe { stream_pull_impl(&self.ctx, self.port, fifo, retire, out.as_mut_ptr()) }
        }

        fn read(&self, out: &mut [u8]) -> bool {
            self.pull(false, false, out)
        }
    }

    #[test]
    fn can_write_false_when_full() {
        let port = "stream_can_write_full";
        let stream = Stream::new(port, 2, 4, 4, false);
        assert!(stream.can_write());
        assert_eq!(stream.push(&1u32.to_le_bytes(), true), 1);
        assert_eq!(stream.push(&2u32.to_le_bytes(), true), 0);
        assert!(!stream.can_write());
    }

    #[test]
    fn can_write_true_after_pop() {
        let port = "stream_can_write_pop";
        let stream = Stream::new(port, 1, 4, 4, false);
        assert!(stream.write(&7u32.to_le_bytes()));
        assert!(!stream.can_write());
        let mut out = [0u8; 4];
        assert!(stream.read(&mut out));
        assert_eq!(u32::from_le_bytes(out), 7);
        assert!(stream.can_write());
    }

    #[test]
    fn plio_publishes_only_whole_elements_under_backpressure() {
        let port = "plio";
        for (width, count) in [(4, 1), (4, 3), (8, 1), (8, 2), (16, 1), (16, 4)] {
            let payload = width * count;
            let stream = Stream::new(port, 1, (payload + 1) as u32, width + 1, true);
            let mut beat: Vec<u8> = (0..=width as u8).collect();
            beat[width] = 1;
            for i in 0..count {
                assert!(stream.queue.is_empty());
                beat[0] = i as u8;
                assert!(stream.write(&beat));
            }
            assert!(!stream.write(&beat));
            let mut host = vec![0xff; payload + 1];
            assert!(stream.queue.peek_into(&mut host));
            assert_eq!(host[payload], 0, "incoming TLAST is never EoT");
            let mut out = vec![0; width + 1];
            for i in 0..count {
                assert!(stream.read(&mut out));
                beat[0] = i as u8;
                beat[width] = u8::from(i == count - 1);
                assert_eq!(out, beat);
            }
            assert!(!stream.read(&mut out));
        }
    }

    #[test]
    fn read_zero_fills_missing_eos_or_tlast_byte() {
        let port = "stream_try_read_zero_fills_tail";
        let stream = Stream::new(port, 1, 4, 5, false);
        let in_bytes = [1u8, 2, 3, 4];
        assert!(stream.write(&in_bytes));

        let mut out = [0xffu8; 5];
        assert!(stream.read(&mut out));
        assert_eq!(&out[..4], &in_bytes);
        assert_eq!(out[4], 0);
    }

    #[test]
    fn read_preserves_explicit_eos_or_tlast_byte() {
        let port = "stream_try_read_preserves_tail";
        for width in [5, 8] {
            let stream = Stream::new(port, 1, width, 5, false);
            let in_bytes = [1u8, 2, 3, 4, 1];
            let mut host_bytes = vec![0xee; width as usize];
            host_bytes[..5].copy_from_slice(&in_bytes);
            stream.queue.try_push(&host_bytes).expect("host push");

            let mut out = [0xffu8; 7];
            assert!(stream.read(&mut out[1..6]));
            assert_eq!(&out[1..6], &in_bytes);
            assert_eq!(out[0], 0xff);
            assert_eq!(out[6], 0xff);

            assert!(stream.write(&in_bytes));
            assert!(stream.queue.pop_into(&mut host_bytes));
            assert_eq!(&host_bytes[..5], &in_bytes);
            assert!(host_bytes[5..].iter().all(|&byte| byte == 0));
        }
    }

    #[test]
    fn fifo_peek_preserves_the_front_until_the_driver_retires_it() {
        let port = "fifo_front";
        for width in [5, 8] {
            let stream = Stream::new(port, 4, width, 5, false);
            let first = [1, 0, 0, 0, 0];
            let second = [2, 0, 0, 0, 1];
            assert!(stream.write(&first));
            assert!(stream.write(&second));

            let mut out = [0u8; 5];
            assert!(stream.pull(true, false, &mut out));
            assert_eq!(out, first);

            out.fill(0);
            assert!(stream.pull(true, false, &mut out));
            assert_eq!(out, first);

            out.fill(0);
            assert!(stream.pull(true, true, &mut out));
            assert_eq!(out, second);

            out.fill(0);
            assert!(!stream.pull(true, true, &mut out));
        }
    }

    #[test]
    fn a_full_fifo_distinguishes_a_committed_beat_from_a_rejected_one() {
        let port = "fifo_recovery";
        for width in [5, 8] {
            let stream = Stream::new(port, 1, width, 5, false);
            let first = [21, 0, 0, 0, 0];
            let second = [22, 0, 0, 0, 1];

            let mut out = [0u8; 5];
            assert!(!stream.read(&mut out));
            assert_eq!(stream.push(&first, true), 0);
            assert_eq!(stream.push(&second, true), -1);

            assert!(stream.read(&mut out));
            assert_eq!(out, first);
            assert!(stream.can_write());

            assert_eq!(stream.push(&second, true), 0);
            out.fill(0);
            assert!(stream.read(&mut out));
            assert_eq!(out, second);
        }
    }
}
