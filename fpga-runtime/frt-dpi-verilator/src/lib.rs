// Verilator marshalling: raw byte pointers, native `bool` flags/returns.
frt_dpi::dpi_export! {
    mut arr: *mut u8 as ::core::convert::identity;
    const arr: *const u8 as ::core::convert::identity;
    flag: bool as ::core::convert::identity;
    ret: bool as ::core::convert::identity;
}

/// The memory of the mmap argument `port`, with its size in `size`.
///
/// It is the host's segment, mapped in: the testbench's memory model, which
/// host and kernel then share as the run goes (a ring's frames move during
/// it).
///
/// # Safety
/// `port` is a C string and `size` a writable `u64`, both valid for the call.
#[no_mangle]
pub unsafe extern "C" fn tapa_axi_memory(port: *const ::libc::c_char, size: *mut u64) -> *mut u8 {
    // SAFETY: the caller passes a C string valid for the call.
    let port = unsafe { frt_dpi::c_port_str(port) };
    // SAFETY: the caller passes a writable `u64`.
    let size = unsafe { &mut *size };
    frt_dpi::axi::axi_memory_impl(frt_dpi::get_or_init(), port, size)
}

// Floating-point DPI support for Xilinx IP behavioral models.
// Called from generated SystemVerilog via `import "DPI-C"`.
macro_rules! fp_op {
    ($name:ident, $uint:ty, $float:ty, $op:tt) => {
        #[no_mangle]
        pub extern "C" fn $name(a: $uint, b: $uint) -> $uint {
            (<$float>::from_bits(a) $op <$float>::from_bits(b)).to_bits()
        }
    };
}
fp_op!(fp32_add, u32, f32, +);
fp_op!(fp32_sub, u32, f32, -);
fp_op!(fp32_mul, u32, f32, *);
fp_op!(fp64_add, u64, f64, +);
fp_op!(fp64_sub, u64, f64, -);
fp_op!(fp64_mul, u64, f64, *);

#[no_mangle]
pub extern "C" fn fp32_unfused_madd(a: u32, b: u32, c: u32) -> u32 {
    fp32_add(fp32_mul(a, b), c)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "The IP rounds the signed integer directly to binary32. An f64 intermediate can round twice."
)]
fn signed_to_single(value: i64) -> u32 {
    (value as f32).to_bits()
}

#[no_mangle]
pub extern "C" fn fp32_from_i32(a: u32) -> u32 {
    signed_to_single(a.cast_signed().into())
}

#[no_mangle]
pub extern "C" fn fp32_from_i64(a: u64) -> u32 {
    signed_to_single(a.cast_signed())
}

#[cfg(test)]
mod tests {
    #[test]
    fn signed_operands_round_once_at_their_original_width() {
        assert_eq!(super::fp32_from_i32(0xffff_fffa), (-6.0_f32).to_bits());
        // Just above and below two adjacent midpoints. A detour through
        // double precision rounds to the even neighbors instead.
        for value in [0x4000_0040_0000_0001_u64, 0x4000_00bf_ffff_ffff] {
            assert_eq!(super::fp32_from_i64(value), 0x5e80_0001);
            assert_eq!(super::fp32_from_i64(value.wrapping_neg()), 0xde80_0001);
        }
    }

    #[test]
    fn unfused_multiply_add_rounds_the_product_before_addition() {
        let result = super::fp32_unfused_madd(0x3f80_0001, 0x3f7f_fffe, 0xbf80_0000);
        assert_eq!(result, 0);
    }
}
