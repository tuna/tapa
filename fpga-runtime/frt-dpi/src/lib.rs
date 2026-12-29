pub mod axi;
pub mod context;
pub mod stream;

use context::DpiContext;
use std::sync::OnceLock;

static CTX: OnceLock<DpiContext> = OnceLock::new();

pub fn get_or_init() -> &'static DpiContext {
    CTX.get_or_init(|| {
        let ctx = DpiContext::from_env().unwrap_or_else(|e| {
            eprintln!("frt-dpi: failed to init DpiContext: {e}");
            #[allow(clippy::exit, reason = "fatal: no recovery path inside a DPI callback")]
            std::process::exit(1);
        });
        if *stream::DEBUG {
            eprintln!(
                "frt-dpi: init with {} buffers, {} streams",
                ctx.buffers.len(),
                ctx.streams.len()
            );
        }
        ctx
    })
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
/// on the little-endian `XSim` host.
pub mod exports {
    use super::{axi, c_port_str, get_or_init, stream};
    use frt_shm::control::REQUEST_BYTES;
    use std::ffi::c_char;

    #[no_mangle]
    pub unsafe extern "C" fn tapa_axi_bind(port: *const c_char, bus: u32, base: u64) {
        // SAFETY: the testbench supplies a port name valid for this call.
        axi::axi_bind_impl(get_or_init(), unsafe { c_port_str(port) }, bus, base);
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
    pub unsafe extern "C" fn tapa_stream_pull(
        port: *const c_char,
        fifo: u8,
        retire: u8,
        out: *mut u8,
    ) -> u8 {
        // SAFETY: the port name lives for this call.
        let port = unsafe { c_port_str(port) };
        // SAFETY: the testbench owns one writable frame.
        u8::from(unsafe {
            stream::stream_pull_impl(get_or_init(), port, fifo != 0, retire != 0, out)
        })
    }

    #[no_mangle]
    pub unsafe extern "C" fn tapa_stream_push(
        port: *const c_char,
        data: *const u8,
        stall_if_full: u8,
    ) -> i32 {
        // SAFETY: the port name lives for this call.
        let port = unsafe { c_port_str(port) };
        // SAFETY: the testbench owns one readable frame.
        unsafe { stream::stream_push_impl(get_or_init(), port, data, stall_if_full != 0) }
    }

    #[no_mangle]
    pub unsafe extern "C" fn tapa_stream_can_write(port: *const c_char) -> u8 {
        // SAFETY: the testbench supplies a port name valid for this call.
        let port = unsafe { c_port_str(port) };
        u8::from(stream::stream_can_write_impl(get_or_init(), port))
    }

    #[no_mangle]
    pub unsafe extern "C" fn tapa_ctrl_request(out: *mut [u8; REQUEST_BYTES]) -> u8 {
        let mut request = [0; REQUEST_BYTES];
        let Some((requests, _)) = &get_or_init().control else {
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
        if let Some((_, replies)) = &get_or_init().control {
            while replies.try_push(&reply.to_le_bytes()).is_err() {
                std::thread::yield_now();
            }
        }
    }
}
