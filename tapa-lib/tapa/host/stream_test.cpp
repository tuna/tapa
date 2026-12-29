// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#include "tapa/host/stream.h"

#include "tapa/host/tapa.h"

#include <array>
#include <cstdlib>
#include <cstring>
#include <functional>
#include <optional>
#include <ostream>
#include <string>
#include <string_view>
#include <type_traits>
#include <utility>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include <tapa/scoped_log_sink_mock.h>
#include <tapa/scoped_set_env.h>

#if __has_include(<filesystem>)
#include <filesystem>
namespace fs = std::filesystem;
#else
#include <experimental/filesystem>
namespace fs = std::experimental::filesystem;
#endif

namespace tapa {
namespace {

using namespace std::string_view_literals;

using ::tapa_testing::ScopedLogSinkMock;
using ::tapa_testing::ScopedSetEnv;
using ::testing::_;
using ::testing::AnyNumber;
using ::testing::HasSubstr;
using ::testing::InSequence;
using ::testing::NiceMock;

constexpr char kEnvVarName[] = "TAPA_STREAM_LOG_DIR";

class StreamLogTest : public testing::Test {
 protected:
  void SetUp() override {
    fs::create_directory(temp_dir_);
    ASSERT_TRUE(fs::is_directory(temp_dir_));
    ASSERT_EQ(setenv(kEnvVarName, temp_dir_.c_str(), /*replace=*/1), 0)
        << std::strerror(errno);
  }

  void TearDown() override {
    EXPECT_EQ(unsetenv(kEnvVarName), 0) << std::strerror(errno);
    fs::remove_all(temp_dir_);
  }

  std::string GetLogContent(std::string_view name) {
    std::ifstream ifs(temp_dir_ / (std::string(name) + ".txt"));
    return std::string((std::istreambuf_iterator<char>(ifs)),
                       std::istreambuf_iterator<char>());
  }

  template <typename T, size_t N>
  T CheckLog(const char (&name)[N], const T& value, std::string_view expected) {
    tapa::stream<T> queue(name);
    queue.write(value);
    auto result = queue.read();
    EXPECT_EQ(queue.get_name(), name);
    EXPECT_EQ(GetLogContent(name), expected) << name;
    return result;
  }

  const testing::TestInfo* const test_info_ =
      testing::UnitTest::GetInstance()->current_test_info();
  const fs::path temp_dir_ =
      fs::temp_directory_path() /
      (std::string(test_info_->test_suite_name()) + "." + test_info_->name());
};

// Primitive types are logged in text format.
TEST_F(StreamLogTest, LoggingPrimitiveTypeSucceeds) {
  CheckLog("data", 2333, "2333\n");
}

// If a type does not overload `operator<<`, values are logged in hex format.
struct Foo {
  int foo;
  // A value read must not assign from a mutable token. Even a trivial
  // record can overload that assignment.
  template <typename U>
  Foo& operator=(U& other) {
    foo = other.foo + 1;
    return *this;
  }
  bool operator==(const Foo& other) const { return foo == other.foo; }
  // A byte transfer must still use the record when unary & selects a decoy.
  int* operator&() const {
    static int other;
    return &other;
  }
  // As with std::bit_cast on C++20 array payloads, argument-dependent
  // lookup can find a different function during hexadecimal logging.
  template <typename To>
  friend To bit_cast(const Foo&) {
    return {};
  }
};
TEST_F(StreamLogTest, LoggingCustomTypeInHexFormatSucceeds) {
  // The hexadecimal log is little-endian.
  EXPECT_EQ(CheckLog("data", Foo{0x2333}, "0x33230000\n").foo, 0x2333);
}

TEST_F(StreamLogTest, VectorLoggingDependsOnLaneInsertion) {
  enum class Flag : bool { kOff, kOn };
  vec_t<Flag, 3> value{};
  value[0] = value[2] = Flag::kOn;
  EXPECT_EQ(CheckLog("flags", value, "0x010001\n")[1], Flag::kOff);

  CheckLog("numbers", make_vec<1>(make_vec<2>(17)),
           "{[0]: {[0]: 17, [1]: 17}}\n");
}

TEST_F(StreamLogTest, CompositeFormattingRequiresPrintableFields) {
  struct Code {
    uint8_t byte;
    operator int() && { return byte; }  // Logging cannot consume the value.
  };
  CheckLog("codes", Code{42}, "0x2a\n");
  CheckLog("packets", packet<Code, uint8_t>{{42}, 1}, "0x2a01\n");

  using Word = axis<packet<uint8_t, Code>>;
  tapa::stream<Word> words("words");
  Word word;
  word.set_data({42, {1}});
  words.write(word);
  words.read();
  EXPECT_EQ(GetLogContent("words").substr(0, 6), "0x2a01");
}

// If the value type overloads `operator<<`, values are logged in text format.
struct Bar {
  int bar;
};
std::ostream& operator<<(std::ostream& os, const Bar& bar) {
  return os << bar.bar;
}
TEST_F(StreamLogTest, LoggingCustomTypeInTextFormatSucceeds) {
  CheckLog("data", Bar{2333}, "2333\n");
}

TEST_F(StreamLogTest, LoggingEotSucceeds) {
  tapa::stream<int> data_q("data");
  data_q.write(233);
  data_q.read();
  data_q.close();
  data_q.open();
  data_q.write(2333);
  data_q.read();

  EXPECT_EQ(GetLogContent(data_q.get_name()), "233\n\n2333\n");
}

void LogSource(int base, tapa::ostream<int>& out) {
  for (int i = 0; i < 2; ++i) out.write(base + i);
}

void LogSink(tapa::istream<int>& in) {
  for (int i = 0; i < 2; ++i) in.read();
}

void LogMid(int base) {
  tapa::stream<int> mid("mid");
  tapa::task().invoke(LogSource, base, mid).invoke(LogSink, mid);
}

void LogOuter(int base) {
  tapa::task().invoke(LogMid, base).invoke(LogMid, base + 10);
}

void LogCopy(tapa::async_mmap<int>& src, tapa::async_mmap<int>& dst) {
  src.read_addr.write(0);
  dst.write_addr.write(0);
  dst.write_data.write(src.read_data.read());
  dst.write_resp.read();
}

// The two copies run concurrently, so they only read what they share.
void LogTop(tapa::mmap<int> src, tapa::mmap<int> dst, tapa::mmap<int> other) {
  tapa::stream<int> top("top");
  tapa::task()
      .invoke(LogSource, 0, top)
      .invoke(LogSink, top)
      .invoke(LogOuter, 100)
      .invoke(LogOuter, "named", 200)
      .invoke(LogCopy, src, dst)
      .invoke(LogCopy, "copy", src, other);
}

// Every task instance logs its streams under its own path, so two instances
// declaring the same stream cannot share a file; an async_mmap's channels
// log under the invoke and the parameter.
TEST_F(StreamLogTest, InstancesLogUnderTheirPaths) {
  int memory[3] = {7, 0, 0};
  tapa::invoke(LogTop, /*bitstream=*/"",
               tapa::read_write_mmap<int>(&memory[0], 1),
               tapa::read_write_mmap<int>(&memory[1], 1),
               tapa::read_write_mmap<int>(&memory[2], 1));
  EXPECT_EQ(GetLogContent("top"), "0\n1\n");
  EXPECT_EQ(GetLogContent("LogOuter_0.LogMid_0.mid"), "100\n101\n");
  EXPECT_EQ(GetLogContent("LogOuter_0.LogMid_1.mid"), "110\n111\n");
  EXPECT_EQ(GetLogContent("named.LogMid_1.mid"), "210\n211\n");
  EXPECT_EQ(GetLogContent("4.1.write_data"), "7\n");
  EXPECT_EQ(GetLogContent("copy.1.write_data"), "7\n");

  // A named call still counts toward the next call of the same functor.
  struct {
    int count = 0;
    const void* operator&() { return count++ ? nullptr : this; }
    void operator()(int base) const { LogMid(base); }
  } mid;
  tapa::task().invoke(mid, "first", 30).invoke(mid, 40);
  EXPECT_EQ(GetLogContent("LogMid_1.mid"), "40\n41\n");
}

TEST_F(StreamLogTest, ArgumentBindingSurvivesYieldsAndNestedInvokes) {
  ScopedSetEnv one_worker("TAPA_CONCURRENCY", "1");
  // Both the peer unblocking this conversion and the nested call bind
  // arguments while the copy's first argument is still being built.
  struct Delayed {
    stream<int>& ready;
    mmap<int> source;
    std::optional<async_mmap<int>> port{};
    operator async_mmap<int>&() {
      task().invoke([](int) {}, ready.read());
      return port.emplace(async_mmap<int>::schedule(source));
    }
  };
  int src = 17, dst = 0;
  mmap<int> output(&dst, 1);
  stream<int> ready;
  auto caller = [&] {
    task().invoke(LogCopy, "copy", Delayed{ready, {&src, 1}}, output);
  };
  auto peer = [&] {
    EXPECT_TRUE(internal::binding_log_prefix().empty());
    task().invoke([](ostream<int>& out) { out.write(1); }, ready);
  };
  task().invoke(caller, "caller").invoke(peer);
  EXPECT_EQ(dst, src);
  EXPECT_EQ(GetLogContent("caller.copy.0.read_data"), "17\n");
}

TEST_F(StreamLogTest, LoggingToNonexistentDirFails) {
  ASSERT_EQ(setenv(kEnvVarName, "/nonexistent", /*replace=*/1), 0)
      << std::strerror(errno);

  CheckLog("data", 233, "");
}

TEST(StringifyTest, TapaInternalElemToBinaryString) {
  // Queued values remain safe to reference even when the wire token is
  // five bytes wide and consecutive payloads would otherwise misalign.
  static_assert(alignof(internal::elem_t<float>) >= alignof(float));
  const internal::elem_t<float> val = {.val = 1.f, .eot = true};
  EXPECT_EQ(internal::frt::ToBinaryString(val), "\0\0\x80?\x1"sv);
}

TEST(StringifyTest, TapaInternalElemFromBinaryString) {
  const internal::elem_t<float> val =
      internal::frt::FromBinaryString<internal::elem_t<float>>(
          "\0\0\x80?\x1"sv);
  EXPECT_TRUE(val.eot);
  EXPECT_EQ(val.val, 1.f);
}

template <typename T>
void CheckStreamFrame() {
  constexpr int kBits = T::width;
  constexpr size_t kDataBytes = (kBits + 7) / 8;
  internal::elem_t<T> token{};
  token.val[0] = true;
  token.val[kBits - 1] = true;
  token.eot = true;
  const std::string bytes = internal::frt::ToBinaryString(token);
  ASSERT_EQ(bytes.size(), kDataBytes + 1);
  EXPECT_EQ(internal::frt::ToBinaryString(token.val),
            bytes.substr(0, kDataBytes));
  EXPECT_EQ(static_cast<unsigned char>(bytes[0]) & 1u, 1u);
  EXPECT_EQ(static_cast<unsigned char>(bytes[kDataBytes - 1]),
            (1u << ((kBits - 1) % 8)) | (kDataBytes == 1 ? 1u : 0u));
  EXPECT_EQ(bytes[kDataBytes], 1);
  const auto decoded =
      internal::frt::FromBinaryString<internal::elem_t<T>>(bytes);
  EXPECT_EQ(decoded.val, token.val);
  EXPECT_TRUE(decoded.eot);

  // Exercise the queue's allocation size, peek and both transfer directions.
  internal::frt_queue<T> queue(2, "");
  token.eot = false;
  queue.push(token);
  queue.push({T{}, true});
  EXPECT_EQ(queue.front().val, token.val);
  EXPECT_FALSE(queue.pop().eot);
  EXPECT_TRUE(queue.pop().eot);
  EXPECT_TRUE(queue.empty());
}

// The fixed-point format describes just the bits field.
template <int W, int I, int Q, int O, int N>
struct TaggedSample {
  static constexpr int width = W, iwidth = I, qmode = Q, omode = O;
  uint32_t bits, tag;
};

TEST(StringifyTest, StreamFramesKeepPayloadAndEotSeparate) {
  CheckStreamFrame<u<7>>();
  CheckStreamFrame<u<17>>();
  CheckStreamFrame<i<17>>();
  CheckStreamFrame<u<544>>();
  CheckStreamFrame<i<544>>();
  CheckStreamFrame<fixed<17, 5>>();
  CheckStreamFrame<ufixed<80, 32>>();
  CheckStreamFrame<u<512>>();

  using Sample = TaggedSample<32, 12, 1, 2, 0>;
  internal::elem_t<Sample> sample{{7, 42}, false};
  const auto frame = internal::frt::ToBinaryString(sample);
  ASSERT_EQ(frame.size(), sizeof(Sample) + 1);
  EXPECT_EQ(internal::frt::FromBinaryString<decltype(sample)>(frame).val.tag,
            42u);

#ifdef __BITINT_MAXWIDTH__
  using Native = _BitInt(17);
  static_assert(widthof<Native>() == 17);
  static_assert(widthof<unsigned _BitInt(7)>() == 7);
  const internal::elem_t<Native> token{-3, true};
  const auto bytes = internal::frt::ToBinaryString(token);
  EXPECT_EQ(bytes, "\xfd\xff\x01\x01"sv);
  const auto decoded =
      internal::frt::FromBinaryString<internal::elem_t<Native>>(bytes);
  EXPECT_EQ(static_cast<int>(decoded.val), -3);
  EXPECT_TRUE(decoded.eot);
#endif
}

TEST(StringifyTest, VectorLanesArePackedAcrossInnerVectorBoundaries) {
  using Vector = vec_t<vec_t<i<5>, 3>, 2>;
  internal::elem_t<Vector> token{};
  const int values[] = {-1, 1, -16, 3, 10, -7};
  for (int n = 0; n < 6; ++n) token.val[n / 3][n % 3] = values[n];
  token.eot = true;
  EXPECT_EQ(internal::frt::ToBinaryString(token), "\x3f\xc0\xa1\x32\x01"sv);
  EXPECT_EQ(internal::frt::ToBinaryString(token.val).size(), sizeof(Vector));

  // The final two padding bits have no effect on the last lane or EoT.
  const auto decoded = internal::frt::FromBinaryString<decltype(token)>(
      "\x3f\xc0\xa1\xf2\x01"sv);
  for (int n = 0; n < 6; ++n) {
    EXPECT_EQ(static_cast<int>(decoded.val[n / 3][n % 3]), values[n]);
  }
  EXPECT_TRUE(decoded.eot);
}

TEST(StringifyTest, ConstRowsKeepTheirMemoryStrideAndPackOnTheStream) {
  using Row = vec_t<u<4>, 4>;
  using Matrix = vec_t<const Row, 2>;
  using Token = internal::elem_t<Matrix>;
  using Bytes = std::array<uint8_t, 8>;
  const Matrix value(std::array<const Row, 2>{
      bit_cast<Row>(std::array<uint8_t, 4>{0xf1, 0xf2, 0xf3, 0xf4}),
      bit_cast<Row>(std::array<uint8_t, 4>{0xf5, 0xf6, 0xf7, 0xf8})});
  const auto bytes = internal::frt::ToBinaryString(Token{value, true});
  ASSERT_EQ(bytes, "\x21\x43\x65\x87\x01"sv);
  const auto decoded = internal::frt::FromBinaryString<Token>(bytes);
  EXPECT_EQ(decoded.val[1][0], 5);
  EXPECT_TRUE(decoded.eot);

  // A queue must construct the result, even on a miss or a close.
  stream<Matrix> data;
  bool ready, eot;
  data.read(ready);
  EXPECT_FALSE(ready);
  data.write(value);
  data.close();
  EXPECT_EQ(data.peek(ready)[1][0], 5);
  EXPECT_TRUE(ready);
  EXPECT_EQ(data.read(ready)[0][3], 4);
  EXPECT_TRUE(ready);
  data.peek(ready, eot);
  EXPECT_TRUE(ready && eot);
  data.open();

  // Either the stream or the source buffer can hold immutable rows.
  const Bytes lanes{1, 2, 3, 4, 5, 6, 7, 8};
  Bytes unpacked{};
  data.write(lanes.data(), lanes.size());
  data.read(unpacked.data(), unpacked.size());
  EXPECT_EQ(unpacked, lanes);

  const Matrix rows[1][1] = {{decoded.val}};
  stream<Bytes> chunks;
  chunks.write(rows, 1);
  EXPECT_EQ(chunks.read(), lanes);

  // Replay zeroes padding at the original offsets. Raw copies retain it.
  EXPECT_EQ(internal::StreamLayout<Matrix>::storage<Bytes>(value), lanes);
  EXPECT_EQ(internal::frt::ToBinaryString(value),
            "\xf1\xf2\xf3\xf4\xf5\xf6\xf7\xf8"sv);
}

TEST(StreamNameTest, StreamsHaveIndexedNames) {
  tapa::streams<int, 3> data_q("data");

  EXPECT_EQ(data_q[0].get_name(), "data[0]");
  EXPECT_EQ(data_q[1].get_name(), "data[1]");
  EXPECT_EQ(data_q[2].get_name(), "data[2]");
}

struct StreamRecorder {
  std::vector<std::pair<int, std::string>> streams;

  void SetStreamArg(int index,
                    const std::shared_ptr<internal::type_erased_queue>& queue) {
    streams.emplace_back(index, queue->frt_path());
  }
};

TEST(StreamAccessorTest, BitstreamArraySlicesAdvance) {
  tapa::streams<int, 4> data_q("data");
  std::vector<std::string> expected;
  for (int i = 0; i < 4; ++i) {
    expected.push_back(
        internal::stream_access::use(data_q[i], true).queue->frt_path());
  }

  StreamRecorder instance;
  auto software = std::move(data_q);
  internal::recorded_invoke call{};
  int index = 0;
  using In = tapa::istreams<int, 2>&;
  using Out = tapa::ostreams<int, 2>&;
  auto bind = [&](auto accessor) {
    accessor.access(instance, index, data_q);
    call.record_stream(accessor.access(software));
  };
  // Alternate the concrete array and references to its directional bases.
  bind(internal::accessor<In, decltype(data_q)&>{});
  bind(internal::accessor<In, tapa::istreams<int, 4>&>{});
  bind(internal::accessor<Out, tapa::ostreams<int, 4>&>{});
  bind(internal::accessor<Out, decltype(data_q)&>{});

  ASSERT_EQ(instance.streams.size(), 8);
  ASSERT_EQ(call.uses.size(), 8);
  for (int i = 0; i < 8; ++i) {
    EXPECT_EQ(call.uses[i].task_reads, i < 4);
    EXPECT_EQ(call.uses[i].queue->frt_path(), expected[i % 4]);
    EXPECT_EQ(instance.streams[i].first, i);
    EXPECT_EQ(instance.streams[i].second, expected[i % 4]);
  }
}

template <typename T>
void ReverseFrame(tapa::iframes<T, 2>& in, tapa::oframes<T, 2>& out) {
  auto src = in.acquire();
  auto dst = out.acquire();
  dst[0] = src[1];
  dst[1] = src[0];
}

TEST(StreamAccessorDeathTest, FrameViewsKeepTheAcquiredQueue) {
  stream<int, 2> data("data"), other;
  using Out = internal::accessor<oframes<int, 2>&, decltype(data)&>;
  using In = internal::accessor<iframes<int, 2>&, decltype(data)&>;

  auto out = Out::access(data);
  auto alias = out;
  auto held = alias.acquire();
  auto first = std::move(held);
  held.release();
  alias = Out::access(other);
  EXPECT_DEATH(out.acquire(), "frame port 'data' acquired while");
  first[0] = 4;
  first[1] = 5;
  first.release();
  ASSERT_TRUE(other.empty());

  // Opposite ends may hold views concurrently, even through temporary ports.
  auto input = In::access(data).acquire();
  auto second = out.acquire();
  second[0] = input[1];
  second[1] = input[0];
  second.release();
  EXPECT_DEATH(In::access(data).acquire(), "frame port 'data' acquired while");
  input.release();
  EXPECT_EQ(data.read(), 5);
  EXPECT_EQ(data.read(), 4);
}

TEST(StreamAccessorTest, OutputSlotsChainWritesWithoutReading) {
  tapa::stream<int, 2> data;
  using Access = internal::accessor<oframes<int, 2>&, decltype(data)&>;
  auto out = Access::access(data);
  auto view = out.acquire();
  using Slot = decltype(view[0]);
  static_assert(!std::is_assignable_v<Slot, Slot>);
  view[0] = 11;
  view[0] = view[1] = 22;
  std::invoke(&decltype(view)::release, view);
  EXPECT_EQ(data.read(), 22);
  EXPECT_EQ(data.read(), 22);
}

TEST(StreamAccessorTest, BooleanFrameElementsStayAddressable) {
  tapa::stream<bool, 2> in, out;
  tapa::ostream<bool> writer = std::move(in);
  writer.write(false);
  writer.write(true);
  tapa::task().invoke(ReverseFrame<bool>, in, out);
  EXPECT_TRUE(out.read());
  EXPECT_FALSE(out.read());
}

void ReverseLanes(const tapa::istreams<int, 3>& inputs,
                  tapa::ostreams<int, 3>& out) {
  auto in = inputs;
  // Explicit lanes leave the cursors for the two replicas untouched.
  tapa::task()
      .invoke(ReverseFrame<int>, in[2], out[2])
      .invoke<tapa::join, 2>(ReverseFrame<int>, in, out);
}

TEST(StreamAccessorTest, FrameViewsFollowIndexedAndSequentialLanes) {
  tapa::streams<int, 3, 2, 4> in, out;
  for (int base : {0, 10}) {
    for (int i = 0; i < 3; ++i) {
      in[i].write(base + 2 * i);
      in[i].write(base + 2 * i + 1);
    }
    tapa::invoke(ReverseLanes, /*bitstream=*/"", std::as_const(in), out);
    for (int i = 0; i < 3; ++i) {
      EXPECT_EQ(out[i].read(), base + 2 * i + 1);
      EXPECT_EQ(out[i].read(), base + 2 * i);
    }
  }
}

template <typename T>
void CheckEmptyStreamReads(const T& value) {
  tapa::stream<T, 1> data_q("empty_reads");
  // Observing a stream does not change it, so it works through a const
  // reference, as on the other targets.
  const tapa::istream<T>& observer = data_q;
  bool ok = true;
  EXPECT_EQ(observer.peek(ok), T{});
  EXPECT_FALSE(ok);
  ok = true;
  EXPECT_EQ(data_q.read(ok), T{});
  EXPECT_FALSE(ok);
  T unchanged = value;
  EXPECT_FALSE(data_q.try_read(unchanged));
  EXPECT_EQ(unchanged, value);
  EXPECT_EQ(observer.peek(nullptr), T{});
  EXPECT_EQ(data_q.read(nullptr), T{});

  data_q.write(value);
  EXPECT_EQ(observer.peek(nullptr), value);
  EXPECT_FALSE(observer.empty());
  EXPECT_TRUE(static_cast<const tapa::ostream<T>&>(data_q).full());
  EXPECT_EQ(data_q.read(nullptr), value);
  EXPECT_TRUE(observer.empty());
  EXPECT_EQ(observer.peek(nullptr), T{});
  EXPECT_EQ(data_q.read(nullptr), T{});

  data_q.close();
  bool is_eot = false;
  EXPECT_TRUE(observer.try_eot(is_eot));
  EXPECT_TRUE(is_eot);
  data_q.open();
  EXPECT_EQ(observer.peek(nullptr), T{});
  EXPECT_EQ(data_q.read(nullptr), T{});
}

// Only a finite stream copies its elements byte for byte; an infinite one,
// as `tapa::hls::stream` declares, keeps them as objects and takes any type.
TEST(StreamElementTest, InfiniteStreamsTakeElementsThatOwnMemory) {
  tapa::stream<std::string, 2, kStreamInfiniteDepth> words("words");
  words.write(std::string(100, 'a'));
  words.write(std::string(100, 'b'));
  EXPECT_EQ(words.read(), std::string(100, 'a'));
  EXPECT_EQ(words.read(), std::string(100, 'b'));

  tapa::streams<std::string, 2, 2, kStreamInfiniteDepth> rows;
  auto lane = rows[1];
  static_assert(std::is_same_v<decltype(lane), decltype(words)>);
  for (char c : {'x', 'y', 'z'})
    ASSERT_TRUE(lane.try_write(std::string(100, c)));
  for (char c : {'x', 'y', 'z'}) EXPECT_EQ(rows[1].read(), std::string(100, c));
}

TEST(StreamReadTest, EmptyReadsReturnValueInitializedElements) {
  CheckEmptyStreamReads(2333);
  CheckEmptyStreamReads(Foo{42});
  CheckEmptyStreamReads(std::array<int, 3>{1, 2, 3});
}

TEST(StreamBulkDeathTest, PartialElementsWouldOverrunTheBuffer) {
  tapa::stream<std::array<int, 4>, 1> stream("wide");
  // A re-executed death test creates its own queue and skips destruction.
  // The mapping stays usable after unlinking the file.
  fs::remove(internal::stream_access::use(stream, true).queue->frt_path());
  int row[3] = {};
  EXPECT_DEATH(stream.write(row, 3), "whole stream elements");
  stream.write({1, 2, 3, 4});
  EXPECT_DEATH(stream.read(row, 3), "whole stream elements");
  stream.read();
}

// A bulk transfer lines values up with elements byte for byte, whether a value
// spans elements, an element holds values, or the two are the same type.
TEST(StreamBulkTest, ValuesLineUpWithElementsByteForByte) {
  using pair_t = std::array<int, 2>;
  const int ints[] = {1, 2, 3, 4};
  const pair_t pairs[] = {{1, 2}, {3, 4}};

  tapa::stream<int, 4> narrow("narrow");
  narrow.write(ints, 4);
  pair_t read_pairs[2];
  narrow.read(read_pairs, 2);
  EXPECT_EQ(read_pairs[0], pairs[0]);
  EXPECT_EQ(read_pairs[1], pairs[1]);

  narrow.write(pairs, 2);
  int read_ints[4];
  narrow.read(read_ints, 4);
  EXPECT_THAT(read_ints, testing::ElementsAreArray(ints));

  tapa::stream<pair_t, 2> wide("wide");
  wide.write(ints, 4);
  EXPECT_EQ(wide.read(), pairs[0]);
  EXPECT_EQ(wide.read(), pairs[1]);

  wide.write(pairs[0]);
  wide.write(pairs[1]);
  wide.read(read_ints, 4);
  EXPECT_THAT(read_ints, testing::ElementsAreArray(ints));

  // A value that is itself an array, such as a row, moves as its elements.
  int grid[2][2];
  wide.write(ints, 4);
  wide.read(grid, 2);
  EXPECT_THAT(grid, testing::ElementsAre(testing::ElementsAre(1, 2),
                                         testing::ElementsAre(3, 4)));
  narrow.write(grid, 2);
  narrow.read(read_ints, 4);
  EXPECT_THAT(read_ints, testing::ElementsAreArray(ints));

  // A single element can span several rows; each row is not a transfer.
  tapa::stream<std::array<int, 4>, 1> wider("wider");
  wider.write(grid, 2);
  EXPECT_THAT(wider.read(), testing::ElementsAreArray(ints));
  EXPECT_TRUE(wider.empty());
  wider.write({5, 6, 7, 8});
  wider.read(grid, 2);
  EXPECT_THAT(grid, testing::ElementsAre(testing::ElementsAre(5, 6),
                                         testing::ElementsAre(7, 8)));
  EXPECT_TRUE(wider.empty());
}

TEST(StreamCompletionDeathTest, FinalTransferAfterBlockedPollRemainsUsable) {
  for (bool reads : {true, false}) {
    EXPECT_EXIT(
        {
          // Check for unread data after the FRT error slot is gone.
          static internal::frt_queue<int> queue(
              1, reads ? "completed_output" : "completed_input");
          fs::remove(queue.frt_path());
          queue.set_kernel_bound(true);
          // The peer either published a final output or consumed a final
          // input while the blocked poll was yielded.
          queue.push({reads ? 42 : 41, false});
          if (!reads) queue.pop();
          queue.mark_peer_done();
          queue.check_wait(reads);
          if (!reads) queue.push({42, false});
          std::exit(queue.pop().val == 42 ? 0 : 1);
        },
        testing::ExitedWithCode(0), "");
  }
}

TEST(StreamCompletionTest, OnlyTheBoundKernelCanEndATransfer) {
  internal::frt_queue<int> queue(1, "fresh");
  queue.set_kernel_bound(true);
  // Another kernel runs to completion before this one starts.
  internal::note_frt_instance_scheduled();
  internal::note_frt_instance_finished();
  queue.check_wait(/*reads=*/true);
  queue.mark_peer_done();
  EXPECT_TRUE(queue.peer_done());
  queue.set_kernel_bound(true);
  EXPECT_FALSE(queue.peer_done());
}

TEST(StreamCompletionTest, LastBeatPublishedAtCompletionIsForwarded) {
  struct Output : internal::frt_queue<int> {
    using frt_queue::frt_queue;
    bool empty() const override {
      const bool blocked = frt_queue::empty();
      if (blocked && !peer_done()) complete();
      return blocked;
    }
    std::function<void()> complete;
  } src(1, "kernel");
  src.complete = [&] {
    src.push({42, true});
    src.mark_peer_done();
  };
  internal::frt_queue<int> dst(1, "host");
  internal::stream_access::drain(src, dst, /*strip_eot=*/true);
  EXPECT_TRUE(src.empty());
  ASSERT_FALSE(dst.empty());
  const auto elem = dst.pop();
  EXPECT_EQ(elem.val, 42);
  EXPECT_FALSE(elem.eot);
}

TEST(StreamCompletionTest, HybridOutputCountsAndPadsTheLastFrame) {
  struct Word {
    uint32_t bits = 42;
  };
  auto src = std::make_shared<internal::frt_queue<Word>>(5, "producer");
  auto counts = std::make_shared<internal::frt_queue<uint32_t>>(1, "frames");
  for (uint32_t i = 1; i <= 5; ++i) src->push({{i}, false});
  src->mark_peer_done();
  std::function<void()> forward;
  auto data = std::static_pointer_cast<internal::base_queue<Word>>(
      src->forward(forward, {4, counts}));
  forward();
  ASSERT_FALSE(counts->empty());
  EXPECT_EQ(counts->pop().val, 2);
  for (uint32_t i = 1; i <= 8; ++i) {
    ASSERT_FALSE(data->empty());
    const auto elem = data->pop();
    EXPECT_EQ(elem.val.bits, i <= 5 ? i : 0);
    EXPECT_FALSE(elem.eot);
  }
  EXPECT_TRUE(data->empty());
}

TEST(StreamCompletionTest, ReplayOwnsBothEndsOfAFeedbackStreamForOneRun) {
  tapa::stream<int, 1> queue("feedback");
  queue.write(13);
  const auto record = [&](bool reads) {
    auto use = internal::stream_access::use(queue, reads);
    return std::static_pointer_cast<internal::base_queue<int>>(
        use.queue->copy(use.task_reads));
  };
  auto input = record(true);
  auto output = record(false);
  queue.write(queue.read() + 1);

  const auto finish = [](auto& copy, int expected) {
    ASSERT_FALSE(copy->empty());
    EXPECT_EQ(copy->pop().val, expected);
    copy->close();
    EXPECT_TRUE(copy->pop().eot);
    const auto path = copy->frt_path();
    copy.reset();
    EXPECT_FALSE(fs::exists(path));
  };
  finish(input, 13);
  finish(output, 14);
  EXPECT_EQ(queue.read(), 14);
}

TEST(StreamCompletionDeathTest, HybridForwarderMarksDestinationDone) {
  EXPECT_DEATH(
      {
        tapa::stream<int> stream("hybrid_done");
        auto use = internal::stream_access::use(stream, /*task_reads=*/true);
        std::function<void()> forward;
        auto beats = use.queue->forward(forward);
        fs::remove(use.queue->frt_path());
        fs::remove(beats->frt_path());
        beats->mark_peer_done();
        forward();
        (void)stream.read();
      },
      "'hybrid_done' is still empty after its peer finished the transaction");
}

// A depth past 32 bits used to wrap: 2^32 + 1 became 1.
TEST(StreamDepthDeathTest, DepthPast32BitsIsRejected) {
  using too_deep_t = tapa::stream<char, (uint64_t{1} << 32) + 1>;
  EXPECT_DEATH(
      { too_deep_t too_deep("too_deep"); },
      "is deeper than a shared-memory queue holds");
}

TEST(StreamCompletionDeathTest, StillBlockedAfterCompletionAborts) {
  EXPECT_DEATH(
      {
        internal::frt_queue<int> queue(1, "empty_after_completion");
        fs::remove(queue.frt_path());
        queue.set_kernel_bound(true);
        queue.mark_peer_done();
        queue.check_wait(/*reads=*/true);
      },
      "still empty after its peer finished");

  for (bool replay : {false, true}) {
    EXPECT_DEATH(
        {
          auto source = std::make_shared<internal::frt_queue<int>>(
              1, "full_after_completion");
          fs::remove(source->frt_path());
          auto sink = replay ? source->copy(false) : source;
          if (replay) fs::remove(sink->frt_path());
          sink->set_kernel_bound(true);
          while (!sink->full()) {
            source->push({42, false});
            if (replay) source->pop();
          }
          sink->mark_peer_done();
          sink->close();
        },
        "still full after its peer finished");
  }
}

TEST(LeftoverLogTest, SingleLeftoverIsReported) {
  NiceMock<ScopedLogSinkMock> log;

  tapa::stream<int> stream("foo");
  stream.write(2333);

  InSequence seq;
  EXPECT_CALL(log,
              Warning(HasSubstr("'foo' destroyed with leftover elements")));
  EXPECT_CALL(log, Warning(HasSubstr("'foo' leftover: 2333")));
}

TEST(LeftoverLogTest, ExcessiveLeftoverIsOmitted) {
  NiceMock<ScopedLogSinkMock> log;
  ScopedSetEnv env("TAPA_STREAM_LEFTOVER_LOG_COUNT", "3");

  tapa::stream<int, 10> stream("foo");
  for (int i = 0; i < 10; ++i) {
    stream.write(i);
  }

  InSequence seq;
  EXPECT_CALL(log,
              Warning(HasSubstr("'foo' destroyed with leftover elements")));
  EXPECT_CALL(log, Warning(HasSubstr("'foo' leftover: "))).Times(3);
  EXPECT_CALL(
      log, Warning("Set TAPA_STREAM_LEFTOVER_LOG_COUNT to log more leftovers"));
}

TEST(LeftoverLogTest, InvalidLeftoverLogCountIsReported) {
  for (const char* value : {"3x", "+3", " 3", "0", "2147483648"}) {
    NiceMock<ScopedLogSinkMock> log;
    ScopedSetEnv env("TAPA_STREAM_LEFTOVER_LOG_COUNT", value);
    tapa::stream<int> stream("foo");
    stream.write(2333);

    EXPECT_CALL(log, Error("invalid TAPA_STREAM_LEFTOVER_LOG_COUNT value '" +
                           std::string(value) +
                           "'; expected a positive integer, logging up to 10"));
    EXPECT_CALL(log, Warning(_)).Times(AnyNumber());
    EXPECT_CALL(log, Warning(HasSubstr("'foo' leftover: 2333")));
  }
}

}  // namespace
}  // namespace tapa
