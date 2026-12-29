use crate::context::DpiContext;

/// The memory of the mmap argument `port`, mapped from the host's segment,
/// and its size in `size`; null when there is none.
pub fn axi_memory_impl(ctx: &DpiContext, port: &str, size: &mut u64) -> *mut u8 {
    let Some(buffer) = ctx.buffers.get(port) else {
        *size = 0;
        return std::ptr::null_mut();
    };
    *size = buffer.segment.byte_len() as u64;
    buffer.segment.shared_ptr()
}

/// Resolve the address for `addr` on `port`, reporting `op`'s
/// failure mode and returning None.
fn resolve_span(ctx: &DpiContext, port: &str, addr: u64, len: usize, op: &str) -> Option<*mut u8> {
    let Some(buffer) = ctx.buffers.get(port) else {
        eprintln!("frt-dpi: {op}: unknown port '{port}'");
        return None;
    };
    let Some(offset) = addr
        .checked_sub(buffer.base_addr)
        .and_then(|v| usize::try_from(v).ok())
    else {
        eprintln!("frt-dpi: {op}: invalid addr on '{port}'");
        return None;
    };
    if offset
        .checked_add(len)
        .is_none_or(|end| end > buffer.segment.byte_len())
    {
        eprintln!("frt-dpi: {op}: out of bounds on '{port}' offset={offset} len={len}");
        return None;
    }
    Some(buffer.segment.shared_ptr().wrapping_add(offset))
}

/// # Safety
/// For this call, provide exclusive write access to `width` bytes at `out`,
/// disjoint from the mapping. Synchronize against writes to the source.
pub unsafe fn axi_read_impl(ctx: &DpiContext, port: &str, addr: u64, width: u32, out: *mut u8) {
    let len = width as usize;
    let Some(src) = resolve_span(ctx, port, addr, len, "axi_read") else {
        return;
    };
    // SAFETY: `src` points into the mmap segment with at least `len` bytes
    // remaining, and `out` is a valid DPI-provided buffer of at least `len` bytes.
    unsafe { std::ptr::copy_nonoverlapping(src, out, len) }
}

/// # Safety
/// For this call, provide `width` readable, initialized bytes at `data`,
/// disjoint from the mapping, and exclusive access to the destination.
pub unsafe fn axi_write_impl(ctx: &DpiContext, port: &str, addr: u64, width: u32, data: *const u8) {
    let len = width as usize;
    let Some(dst) = resolve_span(ctx, port, addr, len, "axi_write") else {
        return;
    };
    // SAFETY: resolve_span checks the destination. DPI supplies len
    // readable bytes in a separate buffer.
    unsafe { std::ptr::copy_nonoverlapping(data, dst, len) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frt_shm::MmapSegment;
    use std::collections::HashMap;

    fn make_ctx_with_buf(name: &str, data: &[u8]) -> DpiContext {
        let mut seg = MmapSegment::create(name, data.len()).expect("create");
        seg.as_mut_slice().copy_from_slice(data);
        let buffer = frt_shm::config::BufferEntry {
            base_addr: 0x1000_0000,
            segment: seg,
        };
        DpiContext {
            buffers: HashMap::from([(name.to_owned(), buffer)]),
            streams: HashMap::new(),
            control: None,
        }
    }

    fn read(ctx: &DpiContext, port: &str, addr: u64, out: &mut [u8]) {
        // SAFETY: the slice supplies the requested bytes and the test owns the mapping.
        unsafe { axi_read_impl(ctx, port, addr, out.len() as u32, out.as_mut_ptr()) };
    }

    fn write(ctx: &DpiContext, port: &str, addr: u64, data: &[u8]) {
        // SAFETY: the slice supplies the requested bytes and the test owns the mapping.
        unsafe { axi_write_impl(ctx, port, addr, data.len() as u32, data.as_ptr()) };
    }

    #[test]
    fn read_at_base() {
        let ctx = make_ctx_with_buf("axi_test", b"hello");
        let mut out = [0u8; 5];
        read(&ctx, "axi_test", 0x1000_0000, &mut out);
        assert_eq!(&out, b"hello");
    }

    #[test]
    fn write_then_read() {
        let ctx = make_ctx_with_buf("axi_wr", &[0u8; 4]);
        write(&ctx, "axi_wr", 0x1000_0000, b"rust");
        let mut out = [0u8; 4];
        read(&ctx, "axi_wr", 0x1000_0000, &mut out);
        assert_eq!(&out, b"rust");
    }

    #[test]
    fn out_of_bounds_transfers_preserve_host_and_device_buffers() {
        let port = "axi_bounds";
        let mut ctx = make_ctx_with_buf(port, b"host");
        ctx.buffers.get_mut(port).expect("buffer").base_addr = 0;

        for (addr, width) in [(3, 2), (4, 1), (u64::MAX, 2), (u64::MAX - 1, 4)] {
            let mut out = [0xee; 4];
            read(&ctx, port, addr, &mut out[..width]);
            assert_eq!(out, [0xee; 4], "invalid read must preserve its output");
            write(&ctx, port, addr, &b"oops"[..width]);
            assert_eq!(
                ctx.buffers[port].segment.as_slice(),
                b"host",
                "invalid write must preserve mapped memory"
            );
        }

        write(&ctx, port, 2, b"ok");
        let mut out = [0u8; 4];
        read(&ctx, port, 0, &mut out);
        assert_eq!(&out, b"hook", "transfers ending at the boundary are valid");
    }

    #[test]
    fn unknown_port_is_noop() {
        let ctx = DpiContext {
            buffers: HashMap::new(),
            streams: HashMap::new(),
            control: None,
        };
        let mut out = [0xffu8; 4];
        read(&ctx, "missing", 0, &mut out);
        assert_eq!(out, [0xff; 4]);
    }
}
