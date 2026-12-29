pub mod axi;
pub mod context;
pub mod ctrl;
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
        if stream::stream_debug_enabled() {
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

/// Emit the shared `tapa_*` DPI entry points with backend-specific marshalling.
///
/// The two backend cdylibs (frt-dpi-verilator, frt-dpi-xsim) expose the same
/// symbols to the simulators but differ in wire representation, so each
/// invokes this macro once with its own conversions:
///
/// - `mut arr` / `const arr` — FFI type of the byte-array parameter and the
///   function extracting its payload pointer (`*mut u8` / `*const u8`).
///   Verilator passes raw pointers through (`::core::convert::identity`);
///   xsim resolves an `svOpenArrayHandle` via `svGetArrayPtr`.
/// - `flag` / `ret` — the wire type carrying booleans in and out (`bool`
///   for Verilator, `u8` for xsim) and the lossless conversions.
///
/// A named port takes a leading C string. The control queues are shared
/// across the kernel. Each argument can specify its wire conversion, and
/// each boolean result uses `ret`.
#[macro_export]
macro_rules! dpi_export {
    (
        mut arr: $mut_arr:ty as $mut_ptr:expr;
        const arr: $const_arr:ty as $const_ptr:expr;
        flag: $flag:ty as $flag_of:expr;
        ret: $ret:ty as $ret_of:expr;
    ) => {
        // The caller has selected the segment with tapa_axi_memory.
        #[no_mangle]
        pub unsafe extern "C" fn tapa_axi_beat(memory: *mut u8, len: u64, base: u64,
            addr: u64, bytes: u32, width: u32, data: $mut_arr, mask: $const_arr, write: $flag) -> $ret {
            let width = width as usize;
            let data = ($mut_ptr)(data);
            // SAFETY: the testbench owns the initialized bus-sized payload.
            let payload = unsafe { std::slice::from_raw_parts_mut(data, width) };
            let strobes = ($flag_of)(write).then(|| {
                let mask = ($const_ptr)(mask);
                // SAFETY: the packed mask has one bit per lane.
                unsafe { std::slice::from_raw_parts(mask, width.div_ceil(8)) }
            });
            // SAFETY: the mapping stays live throughout this simulation.
            ($ret_of)(unsafe { $crate::axi::transfer((base, memory, len), addr, bytes, payload, strobes) })
        }

        $crate::dpi_export! {
            @exports
            // SAFETY: the DPI caller supplies a writable u64 for the segment size.
            tapa_axi_memory[port](size: *mut u64 as |ptr: *mut u64| unsafe { &mut *ptr })
                -> *mut u8 as ::core::convert::identity => { $crate::axi::axi_memory_impl };
            tapa_stream_try_read[port](out: $mut_arr as $mut_ptr)
                -> $ret as $ret_of => unsafe { $crate::stream::stream_try_read_impl };
            tapa_stream_try_write[port](data: $const_arr as $const_ptr)
                -> $ret as $ret_of => unsafe { $crate::stream::stream_try_write_impl };
            tapa_stream_can_write[port]()
                -> $ret as $ret_of => { $crate::stream::stream_can_write_impl };
            tapa_stream_istream_step[port](consume: $flag as $flag_of, out: $mut_arr as $mut_ptr)
                -> $ret as $ret_of => unsafe { $crate::stream::stream_istream_step_impl };
            tapa_hls_stream_ostream_step[port](write: $flag as $flag_of, data: $const_arr as $const_ptr)
                -> $ret as $ret_of => unsafe { $crate::stream::stream_hls_ostream_step_impl };
            tapa_ctrl_request(out: $mut_arr as $mut_ptr)
                -> $ret as $ret_of => unsafe { $crate::ctrl::ctrl_request_impl };
            tapa_ctrl_reply(data: $const_arr as $const_ptr)
                => unsafe { $crate::ctrl::ctrl_reply_impl };
        }
    };
    (@exports $(
        $name:ident $([$port:ident])? ($($arg:ident: $ty:ty $(as $decode:expr)?),*)
            $(-> $ret:ty as $encode:expr)? => $($safety:ident)? { $handler:path };
    )+) => {$(
        #[no_mangle]
        pub unsafe extern "C" fn $name(
            $($port: *const ::libc::c_char,)?
            $($arg: $ty),*
        ) $(-> $ret)? {
            // SAFETY: the DPI caller provides a C string valid for the call.
            $(let $port = unsafe { $crate::c_port_str($port) };)?
            let ctx = $crate::get_or_init();
            $($(let $arg = $decode($arg);)?)*
            // SAFETY: array transfers receive a separate simulator buffer
            // of the declared width and serialized access to the channel.
            $($encode)?($($safety)? { $handler(ctx $(, $port)? $(, $arg)*) })
        }
    )+};
}
