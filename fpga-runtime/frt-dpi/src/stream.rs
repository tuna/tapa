use crate::context::{DpiContext, DpiStream, DpiStreamInner};
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, Ordering};

impl DpiStreamInner {
    /// Visit one PLIO beat, least significant first. Neither the queue's
    /// `EoT` byte nor the DPI TLAST byte belongs to the payload.
    fn plio_beat(&mut self, width: usize) -> Option<(&mut [u8], bool)> {
        let offset = self.plio_offset.as_mut()?;
        let end = *offset + (width - 1);
        let last = end == self.bytes.len() - 1;
        let beat = &mut self.bytes[*offset..end];
        *offset = if last { 0 } else { end };
        Some((beat, last))
    }

    fn read_miss(&self, port: &str) -> bool {
        READ_MISS.fetch_add(1, Ordering::Relaxed);
        maybe_report_progress(port, &self.queue);
        maybe_yield();
        false
    }

    unsafe fn read_to_dpi(&mut self, port: &str, out: *mut u8, width: usize, pop: bool) -> bool {
        // SAFETY: DPI provides width writable bytes, possibly uninitialized.
        let buf = unsafe { std::slice::from_raw_parts_mut(out.cast::<MaybeUninit<u8>>(), width) };
        if pop {
            if self.plio_offset == Some(0) && !self.queue.pop_into(&mut self.bytes) {
                return self.read_miss(port);
            }
            if let Some((beat, last)) = self.plio_beat(width) {
                buf[..beat.len()].write_copy_of_slice(beat);
                buf[beat.len()].write(u8::from(last));
                return true;
            }
        }
        let Some(prefix) = self.queue.read_prefix(buf, pop) else {
            return self.read_miss(port);
        };
        // The host token may omit EoT or have extra padding.
        let n = prefix.len();
        buf[n..].fill(MaybeUninit::new(0));
        true
    }

    unsafe fn push_from_dpi(
        &mut self,
        data: *const u8,
        dpi_width_bytes: usize,
    ) -> Result<bool, &'static str> {
        let n = self.bytes.len().min(dpi_width_bytes);
        // SAFETY: only the DPI prefix that fits the host token is read.
        let src = unsafe { std::slice::from_raw_parts(data, n) };
        // The sole producer owns the slot from the first beat through
        // the last. No partial element is visible to the host.
        if self.plio_offset == Some(0) && self.queue.is_full() {
            return Err("the queue is full");
        }
        if let Some((beat, last)) = self.plio_beat(dpi_width_bytes) {
            beat.copy_from_slice(&src[..beat.len()]);
            if !last {
                return Ok(false);
            }
            self.bytes[self.queue.width() - 1] = 0; // PLIO TLAST is never EoT.
        } else if n == self.bytes.len() {
            return self.queue.try_push_check_full(src);
        } else {
            self.bytes[..n].copy_from_slice(src);
            self.bytes[n..].fill(0);
        }
        self.queue.try_push_check_full(&self.bytes)
    }
}

pub(crate) fn stream_debug_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| frt_shm::env_bool(frt_shm::env::FRT_STREAM_DEBUG))
}

fn cosim_yield_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    // Opt-out: enabled unless the variable is set to an explicit falsy value.
    *ENABLED.get_or_init(|| match std::env::var(frt_shm::env::FRT_COSIM_YIELD) {
        Ok(v) => !matches!(v.as_str(), "0" | "false" | "FALSE" | "no" | "NO"),
        Err(_) => true,
    })
}

fn maybe_yield() {
    if cosim_yield_enabled() {
        // Sleep briefly to yield CPU to other cosim processes so they can
        // drain/fill shared queues.  Without this, 7+ xsim processes all
        // spinning on empty/full queues starve the productive processes.
        std::thread::sleep(std::time::Duration::from_micros(1));
    }
}

static READ_OK: AtomicU64 = AtomicU64::new(0);
static READ_MISS: AtomicU64 = AtomicU64::new(0);
static WRITE_OK: AtomicU64 = AtomicU64::new(0);
static WRITE_FULL: AtomicU64 = AtomicU64::new(0);
static LAST_REPORT: AtomicU64 = AtomicU64::new(0);
/// Counter-based pre-check: only call `SystemTime::now()` every N misses.
static MISS_COUNTER: AtomicU64 = AtomicU64::new(0);
const MISS_CHECK_INTERVAL: u64 = 1_000_000;

fn maybe_report_progress(port: &str, q: &frt_shm::SharedMemoryQueue) {
    // Fast path: only check the wall clock every MISS_CHECK_INTERVAL misses.
    if !MISS_COUNTER
        .fetch_add(1, Ordering::Relaxed)
        .is_multiple_of(MISS_CHECK_INTERVAL)
    {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let last = LAST_REPORT.load(Ordering::Relaxed);
    if now > last + 10
        && LAST_REPORT
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        let rok = READ_OK.load(Ordering::Relaxed);
        let rmiss = READ_MISS.load(Ordering::Relaxed);
        let wok = WRITE_OK.load(Ordering::Relaxed);
        let wfull = WRITE_FULL.load(Ordering::Relaxed);
        let (head, tail) = q.head_tail();
        if rok + rmiss + wok + wfull > 0 {
            eprintln!("frt-dpi: progress[{port}]: read_ok={rok} read_empty={rmiss} write_ok={wok} write_full={wfull} q_head={head} q_tail={tail}");
        }
    }
}

/// The stream for `port` with its state locked, or None after reporting.
fn lock_stream<'c>(
    ctx: &'c DpiContext,
    port: &str,
    op: &str,
) -> Option<(&'c DpiStream, std::sync::MutexGuard<'c, DpiStreamInner>)> {
    let Some(stream) = ctx.streams.get(port) else {
        eprintln!("frt-dpi: {op}: unknown port '{port}'");
        return None;
    };
    let Ok(s) = stream.inner.lock() else {
        return None;
    };
    Some((stream, s))
}

/// The can-write verdict after accounting for a full queue.
fn write_ready(s: &DpiStreamInner, port: &str, known_full: bool) -> bool {
    let can = !known_full && !s.queue.is_full();
    if !can {
        WRITE_FULL.fetch_add(1, Ordering::Relaxed);
        maybe_report_progress(port, &s.queue);
        maybe_yield();
    }
    can
}

/// # Safety
/// For the call, `out` must point to an exclusive writable buffer of
/// `dpi_width_bytes` bytes, separate from the stream's storage.
pub unsafe fn stream_try_read_impl(ctx: &DpiContext, port: &str, out: *mut u8) -> bool {
    let Some((stream, mut s)) = lock_stream(ctx, port, "stream_try_read") else {
        return false;
    };
    // SAFETY: the caller supplies one writable DPI beat.
    if !unsafe { s.read_to_dpi(port, out, stream.dpi_width_bytes, true) } {
        return false;
    }
    READ_OK.fetch_add(1, Ordering::Relaxed);
    if stream_debug_enabled() {
        eprintln!(
            "frt-dpi: stream_try_read '{port}': got {} bytes",
            s.queue.width()
        );
    }
    true
}

/// # Safety
/// The output must satisfy [`stream_try_read_impl`] even when `consume` is false.
pub unsafe fn stream_istream_step_impl(
    ctx: &DpiContext,
    port: &str,
    consume: bool,
    out: *mut u8,
) -> bool {
    let Some((stream, mut s)) = lock_stream(ctx, port, "stream_istream_step") else {
        return false;
    };

    // Retire the previous front before sampling the next one on this edge.
    if s.last_istream_valid && consume && s.queue.read_prefix(&mut [], true).is_some() {
        READ_OK.fetch_add(1, Ordering::Relaxed);
    }
    // SAFETY: the caller supplies one writable DPI beat.
    s.last_istream_valid = unsafe { s.read_to_dpi(port, out, stream.dpi_width_bytes, false) };
    s.last_istream_valid
}

/// # Safety
/// For the call, `data` must point to a separate, initialized buffer
/// readable for at least `min(dpi_width_bytes, inner.bytes.len())` bytes.
pub unsafe fn stream_try_write_impl(ctx: &DpiContext, port: &str, data: *const u8) -> bool {
    let Some((stream, mut s)) = lock_stream(ctx, port, "stream_try_write") else {
        return false;
    };
    // SAFETY: the caller provides the readable prefix of this beat.
    let ok = unsafe { s.push_from_dpi(data, stream.dpi_width_bytes) }.is_ok();
    if ok {
        WRITE_OK.fetch_add(1, Ordering::Relaxed);
        if stream_debug_enabled() {
            eprintln!(
                "frt-dpi: stream_try_write '{port}': wrote {} bytes",
                s.queue.width()
            );
        }
    }
    ok
}

/// # Safety
/// When `write` is true, `data` must satisfy [`stream_try_write_impl`].
pub unsafe fn stream_hls_ostream_step_impl(
    ctx: &DpiContext,
    port: &str,
    write: bool,
    data: *const u8,
) -> bool {
    let Some((stream, mut s)) = lock_stream(ctx, port, "stream_hls_ostream_step") else {
        return false;
    };

    // The testbench reports a write accepted on this edge. The queue
    // state after that write determines full_n for the next edge.
    let mut known_full = false;
    if write {
        // SAFETY: a write supplies the readable prefix of this beat.
        if let Ok(full_after) = unsafe { s.push_from_dpi(data, stream.dpi_width_bytes) } {
            WRITE_OK.fetch_add(1, Ordering::Relaxed);
            known_full = full_after;
            if stream_debug_enabled() {
                let (h, t) = s.queue.head_tail();
                eprintln!(
                    "frt-dpi: stream_hls_ostream_step '{port}': wrote {} bytes (h={h} t={t})",
                    s.queue.width()
                );
            }
        } else {
            known_full = true;
            let (h, t) = s.queue.head_tail();
            eprintln!(
                "frt-dpi: WARN '{port}': write=1 but queue full! h={h} t={t} depth={}",
                s.queue.depth()
            );
        }
    }

    write_ready(&s, port, known_full)
}

pub fn stream_can_write_impl(ctx: &DpiContext, port: &str) -> bool {
    let Some((_, s)) = lock_stream(ctx, port, "stream_can_write") else {
        return false;
    };
    write_ready(&s, port, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use frt_shm::config::{DpiConfig, StreamEntry};
    use frt_shm::SharedMemoryQueue;
    use std::collections::BTreeMap;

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
                path: q.path().display().to_string(),
                dpi_width_bytes,
                plio,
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
            self.ctx.streams[self.port].dpi_width_bytes
        }

        fn can_write(&self) -> bool {
            stream_can_write_impl(&self.ctx, self.port)
        }

        fn write(&self, data: &[u8]) -> bool {
            assert!(data.len() >= self.width().min(self.queue.width()));
            // SAFETY: the slice supplies the full prefix copied into the queue.
            unsafe { stream_try_write_impl(&self.ctx, self.port, data.as_ptr()) }
        }

        fn write_step(&self, data: &[u8]) -> bool {
            assert!(data.len() >= self.width());
            // SAFETY: the slice supplies one readable beat.
            unsafe { stream_hls_ostream_step_impl(&self.ctx, self.port, true, data.as_ptr()) }
        }

        fn read(&self, out: &mut [u8]) -> bool {
            assert!(out.len() >= self.width());
            // SAFETY: the slice supplies one writable beat.
            unsafe { stream_try_read_impl(&self.ctx, self.port, out.as_mut_ptr()) }
        }

        fn read_step(&self, consume: bool, out: &mut [u8]) -> bool {
            assert!(out.len() >= self.width());
            // SAFETY: the slice supplies one writable beat.
            unsafe { stream_istream_step_impl(&self.ctx, self.port, consume, out.as_mut_ptr()) }
        }
    }

    #[test]
    fn can_write_false_when_full() {
        let port = "stream_can_write_full";
        let stream = Stream::new(port, 2, 4, 4, false);
        assert!(stream.can_write());
        assert!(stream.write(&1u32.to_le_bytes()));
        assert!(stream.write(&2u32.to_le_bytes()));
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
    fn istream_step_holds_front_until_consumed_and_refills_same_cycle() {
        let port = "stream_istream_step_holds_front";
        for width in [5, 8] {
            let stream = Stream::new(port, 4, width, 5, false);
            let first = [1, 0, 0, 0, 0];
            let second = [2, 0, 0, 0, 1];
            assert!(stream.write(&first));
            assert!(stream.write(&second));

            let mut out = [0u8; 5];
            assert!(stream.read_step(false, &mut out));
            assert_eq!(out, first);

            out.fill(0);
            assert!(stream.read_step(false, &mut out));
            assert_eq!(out, first);

            out.fill(0);
            assert!(stream.read_step(true, &mut out));
            assert_eq!(out, second);

            out.fill(0);
            assert!(!stream.read_step(true, &mut out));
        }
    }

    #[test]
    fn hls_ostream_step_commits_immediately_when_queue_is_ready() {
        let port = "stream_hls_ostream_step_immediate";
        for width in [5, 8] {
            let stream = Stream::new(port, 1, width, 5, false);
            let first = [11, 0, 0, 0, 1];
            let mut out = [0u8; 5];
            assert!(!stream.read(&mut out));

            assert!(!stream.write_step(&first));

            assert!(stream.read(&mut out));
            assert_eq!(out, first);
        }
    }

    #[test]
    fn hls_ostream_step_does_not_drop_first_write_after_queue_recovers() {
        let port = "stream_hls_ostream_step_recovery";
        for width in [5, 8] {
            let stream = Stream::new(port, 1, width, 5, false);
            let first = [21, 0, 0, 0, 0];
            let second = [22, 0, 0, 0, 1];

            assert!(!stream.write_step(&first));

            let mut out = [0u8; 5];
            assert!(stream.read(&mut out));
            assert_eq!(out, first);

            assert!(!stream.write_step(&second));
            out.fill(0);
            assert!(stream.read(&mut out));
            assert_eq!(out, second);
        }
    }
}
