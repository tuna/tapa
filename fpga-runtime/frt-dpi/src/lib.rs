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

/// Emit the nine `tapa_*` DPI entry points with backend-specific marshalling.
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
/// Both backends use the same port signatures and handlers. Each argument
/// can specify its wire conversion, and each boolean result uses `ret`.
#[macro_export]
macro_rules! dpi_export {
    (
        mut arr: $mut_arr:ty as $mut_ptr:expr;
        const arr: $const_arr:ty as $const_ptr:expr;
        flag: $flag:ty as $flag_of:expr;
        ret: $ret:ty as $ret_of:expr;
    ) => {
        $crate::dpi_export! {
            @ports
            tapa_axi_read(addr: u64, width: u32, out: $mut_arr as $mut_ptr)
                => $crate::axi::axi_read_impl;
            tapa_axi_write(addr: u64, width: u32, data: $const_arr as $const_ptr)
                => $crate::axi::axi_write_impl;
            tapa_stream_try_read(out: $mut_arr as $mut_ptr)
                -> $ret as $ret_of => $crate::stream::stream_try_read_impl;
            tapa_stream_try_write(data: $const_arr as $const_ptr)
                -> $ret as $ret_of => $crate::stream::stream_try_write_impl;
            tapa_stream_can_write()
                -> $ret as $ret_of => $crate::stream::stream_can_write_impl;
            tapa_stream_istream_step(consume: $flag as $flag_of, out: $mut_arr as $mut_ptr)
                -> $ret as $ret_of => $crate::stream::stream_istream_step_impl;
            tapa_hls_stream_ostream_step(write: $flag as $flag_of, data: $const_arr as $const_ptr)
                -> $ret as $ret_of => $crate::stream::stream_hls_ostream_step_impl;
        }

        #[no_mangle]
        pub unsafe extern "C" fn tapa_ctrl_request(out: $mut_arr) -> $ret {
            let ctx = $crate::get_or_init();
            let out = $mut_ptr(out);
            // SAFETY: the simulator supplies a writable control request array.
            $ret_of(unsafe { $crate::ctrl::ctrl_request_impl(ctx, out) })
        }

        #[no_mangle]
        pub unsafe extern "C" fn tapa_ctrl_reply(data: $const_arr) {
            let ctx = $crate::get_or_init();
            let data = $const_ptr(data);
            // SAFETY: the simulator supplies a readable control reply array.
            unsafe { $crate::ctrl::ctrl_reply_impl(ctx, data) };
        }
    };
    (@ports $(
        $name:ident($($arg:ident: $ty:ty $(as $decode:expr)?),*)
            $(-> $ret:ty as $encode:expr)? => $handler:path;
    )+) => {$(
        #[no_mangle]
        pub unsafe extern "C" fn $name(
            port: *const ::libc::c_char,
            $($arg: $ty),*
        ) $(-> $ret)? {
            // SAFETY: the DPI caller provides a C string valid for the call.
            let port = unsafe { $crate::c_port_str(port) };
            let ctx = $crate::get_or_init();
            $($(let $arg = $decode($arg);)?)*
            $($encode)?($crate::dpi_export!(@call $handler, ctx, port $(, $arg)*))
        }
    )+};
    (@call $handler:path, $ctx:ident, $port:ident) => {
        $handler($ctx, $port)
    };
    (@call $handler:path, $ctx:ident, $port:ident, $($arg:ident),+) => {{
        // SAFETY: the simulator provides a separate array of the declared
        // width and serializes accesses to the port for this transfer.
        unsafe { $handler($ctx, $port, $($arg),+) }
    }};
}
