pub mod axi;
pub mod context;
pub mod stream;

use context::DpiContext;
use std::sync::OnceLock;

fn load() -> Option<&'static DpiContext> {
    static CTX: OnceLock<Option<DpiContext>> = OnceLock::new();
    CTX.get_or_init(|| {
        let ctx = DpiContext::from_env()
            .inspect_err(|e| eprintln!("frt-dpi: failed to init DpiContext: {e}"))
            .ok()?;
        if *stream::DEBUG {
            eprintln!(
                "frt-dpi: init with {} buffers, {} streams",
                ctx.buffers.len(),
                ctx.streams.len()
            );
        }
        Some(ctx)
    })
    .as_ref()
}

fn context() -> &'static DpiContext {
    load().expect("testbench checked the DPI setup before simulation")
}

/// Decode a DPI port-name pointer; an undecodable name decodes to "".
///
/// # Safety
/// `port` must point to a valid, immutable C string for `'a`.
pub unsafe fn c_port_str<'a>(port: *const std::ffi::c_char) -> &'a str {
    // SAFETY: the caller guarantees a valid C string.
    unsafe { std::ffi::CStr::from_ptr(port) }
        .to_str()
        .unwrap_or("")
}

/// Both simulators use byte flags and low bytes first.
///
/// Packed vectors arrive as 32-bit words, least significant first
/// on either little-endian simulator host.
pub mod exports {
    use super::{axi, c_port_str, context, load};
    use frt_shm::control::REQUEST_BYTES;
    use std::ffi::c_char;

    #[no_mangle]
    pub extern "C" fn tapa_dpi_init() -> u8 {
        u8::from(load().is_some())
    }

    #[no_mangle]
    pub unsafe extern "C" fn tapa_axi_bind(port: *const c_char, bus: u32, base: u64) {
        // SAFETY: the testbench supplies a port name valid for this call.
        axi::axi_bind_impl(context(), unsafe { c_port_str(port) }, bus, base);
    }

    #[no_mangle]
    pub unsafe extern "C" fn tapa_axi_beat(
        bus: u32,
        addr: u64,
        bytes: u32,
        width: u32,
        data: *mut u8,
        mask: *const u8,
        write: u8,
    ) -> u8 {
        let width = width as usize;
        // SAFETY: the caller owns an initialized bus-sized payload.
        let payload = unsafe { std::slice::from_raw_parts_mut(data, width) };
        let strobes = (write != 0).then(|| {
            // SAFETY: the packed mask has one bit per lane.
            unsafe { std::slice::from_raw_parts(mask, width.div_ceil(8)) }
        });
        // SAFETY: the caller serializes access to the mapped lanes.
        u8::from(unsafe { axi::transfer(axi::regions(bus), addr, bytes, payload, strobes) })
    }

    #[no_mangle]
    pub unsafe extern "C" fn tapa_stream_bind(port: *const c_char, bytes: u32, input: u8) -> i32 {
        let Some(ctx) = load() else { return -1 };
        // SAFETY: the testbench supplies a port name valid for this call.
        let name = unsafe { c_port_str(port) };
        ctx.bind_stream(name, bytes, input != 0)
            .unwrap_or_else(|e| {
                eprintln!("frt-dpi: {e}");
                -1
            })
    }

    #[no_mangle]
    pub unsafe extern "C" fn tapa_stream_pull(port: u32, fifo: u8, retire: u8, out: *mut u8) -> u8 {
        // SAFETY: the testbench owns one writable frame of the bound width.
        u8::from(unsafe { context().stream(port).pull(fifo != 0, retire != 0, out) })
    }

    #[no_mangle]
    pub unsafe extern "C" fn tapa_stream_push(
        port: u32,
        data: *const u8,
        stall_if_full: u8,
    ) -> i32 {
        let mut stream = context().stream(port);
        let n = stream.dpi_width_bytes.min(stream.queue.width());
        // SAFETY: the testbench supplies the readable prefix of a bound frame.
        let src = unsafe { std::slice::from_raw_parts(data, n) };
        match stream.push(src, stall_if_full != 0) {
            Ok(ready) => i32::from(ready),
            Err(e) => {
                eprintln!(
                    "frt-dpi: stream '{}': dropped an accepted beat: {e}",
                    stream.name
                );
                -1
            }
        }
    }

    #[no_mangle]
    pub extern "C" fn tapa_stream_can_write(port: u32) -> u8 {
        u8::from(context().stream(port).can_write())
    }

    #[no_mangle]
    pub unsafe extern "C" fn tapa_ctrl_request(out: *mut [u8; REQUEST_BYTES]) -> u8 {
        let mut request = [0; REQUEST_BYTES];
        let Some((requests, _)) = &context().control else {
            return 0;
        };
        if !requests.pop_into(&mut request) {
            return 0;
        }
        // SAFETY: the testbench supplies three writable words.
        unsafe { out.write(request) };
        1
    }

    #[no_mangle]
    pub extern "C" fn tapa_ctrl_reply(reply: u64) {
        if let Some((_, replies)) = &context().control {
            while replies.try_push(&reply.to_le_bytes()).is_err() {
                std::thread::yield_now();
            }
        }
    }
}
