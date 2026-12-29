#include "stream.h"

#include <array>

enum Flag : bool { kOff, kOn };
using CodeRow = tapa::vec_t<Flag, Flags::length>;
using Codes = tapa::vec_t<const CodeRow, 1>;

// Both frame banks must have the same byte-wide lanes as the element
// streams on their other ends. Only the outer streams carry EoT.
void FrameFlags(tapa::iframes<Flags, 1>& in, tapa::oframes<Codes, 1>& out) {
  for (int transaction = 0; transaction < kTransactions; ++transaction) {
    for (int i = 0; i < TransactionSize(transaction); ++i) {
      auto src = in.acquire();
      auto dst = out.acquire();
      dst[0] =
          Codes(std::array<const CodeRow, 1>{static_cast<CodeRow>(src[0])});
    }
  }
}

void Forward(tapa::istream<Wide>& wide_in, tapa::istream<Signed>& signed_in,
             tapa::istream<Small>& small_in, tapa::istream<Packed>& packed_in,
             tapa::istream<Flags>& flags_in, tapa::ostream<Wide>& wide_out,
             tapa::ostream<Signed>& signed_out, tapa::ostream<Small>& small_out,
             tapa::ostream<Packed>& packed_out, tapa::ostream<Flags>& flags_out,
             tapa::ostream<Flags>& to_frames,
             tapa::istream<Codes>& from_frames) {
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
      to_frames.write(flags_in.read());
      tapa::fence();
      flags_out.write(static_cast<Flags>(from_frames.read()[0]));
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

void Exchange(tapa::async_mmap<MemoryRecord>& records) {
  records.read_addr.write(0);
  records.write_addr.write(1);
  tapa::fence();
  MemoryRecord peek;
  while (!records.read_data.try_peek(peek)) {
  }
  auto value = records.read_data.read();
  value.lanes[0] = peek.lanes[1];
  value.lanes[1] = peek.lanes[0];
  records.write_data.write(value);
  tapa::fence();
  records.write_resp.read();
}

void StreamWidthAlignment(
    tapa::istream<Wide>& wide_in, tapa::istream<Signed>& signed_in,
    tapa::istream<Small>& small_in, tapa::istream<Packed>& packed_in,
    tapa::istream<Flags>& flags_in, tapa::ostream<Wide>& wide_out,
    tapa::ostream<Signed>& signed_out, tapa::ostream<Small>& small_out,
    tapa::ostream<Packed>& packed_out, tapa::ostream<Flags>& flags_out,
    tapa::mmap<MemoryRecord> records) {
  tapa::stream<Wide> wide("wide");
  tapa::stream<Signed> signed_values("signed_values");
  tapa::stream<Small> small("small");
  tapa::stream<Packed> packed("packed");
  tapa::stream<Flags> flags("flags");
  tapa::streams<Flags, 2> to_frames("to_frames");
  tapa::streams<Codes, 2> from_frames("from_frames");
  tapa::task()
      .invoke(Exchange, records)
      .invoke(Forward, wide_in, signed_in, small_in, packed_in, flags_in, wide,
              signed_values, small, packed, flags, to_frames, from_frames)
      .invoke(Forward, wide, signed_values, small, packed, flags, wide_out,
              signed_out, small_out, packed_out, flags_out, to_frames,
              from_frames)
      .invoke<tapa::join, 2>(FrameFlags, to_frames, from_frames);
}
