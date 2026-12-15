#include "tapa/xilinx/hls/stream.h"

#include <gtest/gtest.h>

#include "tapa/base/mmap.h"

namespace tapa {
namespace {

// The HLS stream aliases conflict with the host stream types, so this lives
// in a separate translation unit of the existing vendor parity test.
TEST(VendorStreamTest, EmptyReadsReturnDefaultAfterDrainingATransaction) {
  tapa_stream<int> data_q;
  const auto& observer = data_q;
  EXPECT_TRUE(observer.empty());
  EXPECT_FALSE(observer.full());
  bool ok = true;
  EXPECT_EQ(observer.peek(ok), 0);
  EXPECT_FALSE(ok);
  ok = true;
  EXPECT_EQ(data_q.read(ok), 0);
  EXPECT_FALSE(ok);
  int unchanged = 42;
  EXPECT_FALSE(data_q.try_read(unchanged));
  EXPECT_EQ(unchanged, 42);
  EXPECT_EQ(data_q.read(nullptr), 0);
  EXPECT_EQ(observer.peek(nullptr), 0);

  data_q.write(2333);
  EXPECT_FALSE(observer.empty());
  EXPECT_EQ(data_q.read(nullptr), 2333);
  EXPECT_TRUE(observer.empty());
  EXPECT_EQ(data_q.read(nullptr), 0);
  EXPECT_EQ(observer.peek(nullptr), 0);

  data_q.close();
  data_q.open();
  EXPECT_TRUE(observer.empty());
  EXPECT_EQ(data_q.read(nullptr), 0);
  EXPECT_EQ(observer.peek(nullptr), 0);
}

// In the vendor simulator the primary and mirror FIFOs are distinct.
TEST(VendorStreamTest, PeeksNeedAMirrorTokenAndPreserveThePrimary) {
  tapa_stream<burst> q;
  q.write({23, 5});
  burst value{9, 4};
  bool eot = true;
  EXPECT_FALSE(q.try_eot(eot));
  EXPECT_TRUE(eot);
  EXPECT_FALSE(q.try_peek(value));
  EXPECT_EQ(value.offset, 9);
  EXPECT_EQ(value.n, 4);

  q._peek.write({{23, 5}, false});
  ASSERT_TRUE(q.try_peek(value));
  EXPECT_EQ(value.offset, 23);
  EXPECT_EQ(value.n, 5);
  const auto read = q.read(nullptr);
  EXPECT_EQ(read.offset, value.offset);
  EXPECT_EQ(read.n, value.n);
  EXPECT_TRUE(q.empty());
}

TEST(VendorStreamTest, RegistersForwardTheRecordEvenWithOverloadedAddress) {
  struct Word {
    int value;
    Word* operator&() volatile {
      static Word decoy[1]{};
      return decoy;
    }
  };
  tapa_stream<Word> stream;
  stream.write(tapa::reg<Word, 2>({42}));
  EXPECT_EQ(stream.read().value, 42);
}

// Vendor integers are not trivially copyable, and a bulk transfer still moves
// them, two to an element here.
TEST(VendorStreamTest, BulkTransfersMoveVendorIntegers) {
  tapa_stream<ap_uint<64>> data_q;
  const ap_uint<32> words[] = {1, 2, 3, 4};
  data_q.write(words, 4);
  ap_uint<32> read_back[4];
  data_q.read(read_back, 4);
  for (int i = 0; i < 4; ++i) EXPECT_EQ(read_back[i], words[i]);
}

}  // namespace
}  // namespace tapa
