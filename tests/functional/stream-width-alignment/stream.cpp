#include "stream.h"

void Forward(tapa::istream<Wide>& wide_in, tapa::istream<Signed>& signed_in,
             tapa::istream<Small>& small_in, tapa::istream<Packed>& packed_in,
             tapa::istream<Flags>& flags_in, tapa::ostream<Wide>& wide_out,
             tapa::ostream<Signed>& signed_out, tapa::ostream<Small>& small_out,
             tapa::ostream<Packed>& packed_out,
             tapa::ostream<Flags>& flags_out) {
  for (int transaction = 0; transaction < kTransactions; ++transaction) {
    for (int i = 0; i < TransactionSize(transaction); ++i) {
      Wide wide;
      while (!wide_in.try_peek(wide)) {
      }
      wide_in.read();
      wide_out.write(wide);
      signed_out.write(signed_in.read());
      small_out.write(small_in.read());
      auto packed = packed_in.read();
      packed[0] += 1;
      packed_out.write(packed);
      flags_out.write(flags_in.read());
    }
    wide_in.open();
    signed_in.open();
    small_in.open();
    packed_in.open();
    flags_in.open();
    wide_out.close();
    signed_out.close();
    small_out.close();
    while (!packed_out.try_close()) {
    }
    flags_out.close();
  }
}

void StreamWidthAlignment(
    tapa::istream<Wide>& wide_in, tapa::istream<Signed>& signed_in,
    tapa::istream<Small>& small_in, tapa::istream<Packed>& packed_in,
    tapa::istream<Flags>& flags_in, tapa::ostream<Wide>& wide_out,
    tapa::ostream<Signed>& signed_out, tapa::ostream<Small>& small_out,
    tapa::ostream<Packed>& packed_out, tapa::ostream<Flags>& flags_out) {
  tapa::stream<Wide> wide("wide");
  tapa::stream<Signed> signed_values("signed_values");
  tapa::stream<Small> small("small");
  tapa::stream<Packed> packed("packed");
  tapa::stream<Flags> flags("flags");
  tapa::task()
      .invoke(Forward, wide_in, signed_in, small_in, packed_in, flags_in, wide,
              signed_values, small, packed, flags)
      .invoke(Forward, wide, signed_values, small, packed, flags, wide_out,
              signed_out, small_out, packed_out, flags_out);
}
