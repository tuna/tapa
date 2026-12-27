// Test that software simulation works on macOS via tapa-sim.

#include "tapa/host/tapa.h"

#include <array>
#include <atomic>
#include <chrono>
#include <csignal>
#include <cstdint>
#include <cstdlib>
#include <memory>
#include <thread>
#include <type_traits>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

void Add(tapa::istream<int>& in, tapa::ostream<int>& out) {
  int val = in.read();
  out.write(val + 1);
}

void Top(tapa::mmap<int> data, int n) {
  tapa::stream<int> in("in");
  tapa::stream<int> out("out");

  // Write input data to stream
  for (int i = 0; i < n; ++i) {
    in.write(data[i]);
  }

  // Process
  tapa::task().invoke(Add, in, out);

  // Read output
  data[0] = out.read();
}

TEST(TapaSimTest, BasicStreamSimulation) {
  std::vector<int> data = {41};
  Top(tapa::mmap<int>(data.data(), data.size()), 1);
  EXPECT_EQ(data[0], 42);
}

TEST(TapaSimTest, InvokeWithEmptyBitstream) {
  std::vector<int> data = {99};
  auto ns =
      tapa::invoke(Top, /*bitstream=*/"",
                   tapa::read_write_mmap<int>(data.data(), data.size()), 1);
  EXPECT_EQ(data[0], 100);
  EXPECT_GT(ns, 0);
}

void Nop() {}

// A detached upper task still starting when every joined task has finished:
// it constructs its `task` while the invoke shuts the scheduler down.
void LateDetachedUpper() {
  std::this_thread::sleep_for(std::chrono::milliseconds(100));
  tapa::task().invoke<tapa::detach>(Nop);
}

void LateDetachedUpperTop() {
  tapa::task().invoke<tapa::detach>(LateDetachedUpper).invoke(Nop);
}

TEST(TapaSimTest, InvokeEndsWhileADetachedUpperTaskStarts) {
  tapa::invoke(LateDetachedUpperTop, /*bitstream=*/"");
}

void NeverFed(tapa::istream<int>& in) { in.read(); }

void Unfed(tapa::ostream<int>&) {}

// A detached upper task whose joined child never finishes, as a free-running
// switch does.
void DetachedUpper() {
  tapa::stream<int> q("never_fed");
  tapa::task().invoke(NeverFed, q).invoke<tapa::detach>(Unfed, q);
}

void Increment(tapa::mmap<int> data) { ++data[0]; }

void DetachedUpperTop(tapa::mmap<int> data) {
  tapa::task().invoke<tapa::detach>(DetachedUpper).invoke(Increment, data);
}

// Hardware waits on no instance under a detached one; neither may an invoke.
TEST(TapaSimTest, DetachedUpperTaskDoesNotHoldUpCompletion) {
  std::vector<int> data = {6};
  tapa::invoke(DetachedUpperTop, /*bitstream=*/"",
               tapa::read_write_mmap<int>(data.data(), data.size()));
  EXPECT_EQ(data[0], 7);
}

std::atomic<bool> idle_task_ended{false};

void Idle(tapa::istream<int>& in, tapa::ostream<int>& ready,
          tapa::oframes<int, 3>& out, bool block_on_read) {
  struct OnEnd {
    ~OnEnd() { idle_task_ended = true; }
  } on_end;
  // Keep a nested task alive at the blocked poll. Its lifetime must
  // not count as joined work or the invoke can never end.
  tapa::task nested;
  nested.invoke(Nop);
  // Leave room for just the first element of the next frame.
  {
    auto first = out.acquire();
    first[0] = first[1] = first[2] = 7;
  }
  auto frame = out.acquire();
  static_assert(std::is_nothrow_destructible_v<decltype(frame)>);
  static_assert(std::is_nothrow_move_constructible_v<decltype(frame)>);
  frame[0] = frame[1] = frame[2] = 42;
  ready.write(1);
  if (block_on_read) {
    in.read();
  } else {
    frame.release();
  }
  ADD_FAILURE() << "detached task resumed after cancellation";
}

void IdleTop(bool block_on_read) {
  idle_task_ended = false;
  tapa::stream<int, 1> q("idle"), ready("ready");
  tapa::stream<int, 4> out("out");
  {
    tapa::task parent;
    parent.invoke<tapa::detach>(Idle, q, ready, out, block_on_read);
    ready.read();
  }
  for (int i = 0; i < 1000 && !idle_task_ended; ++i) {
    std::this_thread::sleep_for(std::chrono::milliseconds(1));
  }
  ASSERT_TRUE(idle_task_ended);
  for (int i = 0; i < (block_on_read ? 3 : 4); ++i) {
    int value;
    ASSERT_TRUE(out.try_read(value));
    EXPECT_EQ(value, i < 3 ? 7 : 42);
  }
  EXPECT_TRUE(out.empty());

  // Cancellation also releases the queue when a write is already blocked.
  using Out = tapa::internal::accessor<tapa::oframes<int, 3>&, decltype(out)&>;
  auto frame = Out::access(out).acquire();
  frame[0] = frame[1] = frame[2] = 9;
  frame.release();
  for (int i = 0; i < 3; ++i) EXPECT_EQ(out.read(), 9);
}

// A detached task unwinds at its blocked operation, even when holding a
// frame or explicitly releasing it. A held frame must not block cleanup.
TEST(TapaSimTest, DetachedTasksEndWithTheirInvoke) {
  tapa::invoke(IdleTop, /*bitstream=*/"", true);
  tapa::invoke(IdleTop, /*bitstream=*/"", false);
}

TEST(TapaSimDeathTest, FirstHostTaskOwnsTheScheduler) {
  EXPECT_DEATH(
      {
        auto first = std::make_unique<tapa::task>();
        tapa::task sibling;
        first.reset();
      },
      "keep the first host task alive");
}

volatile std::sig_atomic_t interrupted = 0;

void OnInterrupt(int) { interrupted = 1; }

void NopTop() { tapa::task().invoke(Nop); }

// The scheduler handles SIGINT only while an invoke runs.
TEST(TapaSimDeathTest, InvokeRestoresTheProgramsInterruptHandler) {
  EXPECT_EXIT(
      {
        std::signal(SIGINT, OnInterrupt);
        tapa::invoke(NopTop, /*bitstream=*/"");
        std::raise(SIGINT);
        std::exit(interrupted ? 0 : 1);
      },
      testing::ExitedWithCode(0), "");
}

void AddAt(int idx, tapa::mmap<int> mem) { mem[idx] += 1; }

TEST(TapaSimDeathTest, EmptyMmapsCanOnlySupplyZeroReplicas) {
  std::array<std::vector<int>, 0> buffers;
  tapa::mmaps<int, 0> empty(buffers);
  tapa::task().invoke<tapa::join, 0>(AddAt, 0, empty);
  EXPECT_DEATH(tapa::task().invoke(AddAt, 0, empty),
               "cannot select a region from empty mmaps");
}

void MmapsUpper(tapa::mmaps<int, 2> mems) {
  tapa::task().invoke(AddAt, 1, mems);
}

// An upper task hands its whole mmaps on to another upper task, which hands
// its regions out afresh from the first, as the hardware binds them: here
// the first region again, although the top already handed it out.
void MmapsTop(tapa::mmaps<int, 2> mems) {
  tapa::task().invoke(AddAt, 0, mems).invoke(MmapsUpper, mems);
}

TEST(TapaSimTest, UpperTaskHandsItsMmapsToAnother) {
  std::vector<int> first = {1, 10};
  std::vector<int> second = {2, 20};
  const std::array<int*, 2> buffers = {first.data(), second.data()};
  const std::array<uint64_t, 2> sizes = {2, 2};
  tapa::invoke(MmapsTop, /*bitstream=*/"",
               tapa::read_write_mmaps<int, 2>(buffers, sizes));
  EXPECT_EQ(first, (std::vector<int>{2, 11}));
  EXPECT_EQ(second, (std::vector<int>{2, 20}));
}

void Double(const tapa::mmap<const int> in, const tapa::mmap<int> out) {
  out[0] = in[0] * 2;
}

// A task that only reads a memory may take it as `mmap<const T>` whatever
// its invoker holds, as `T*` converts to `const T*` in hardware.
void ConstMmapUpper(tapa::mmap<int> in, tapa::mmaps<int, 2> ins,
                    tapa::mmaps<int, 3> outs) {
  tapa::task()
      .invoke(Double, in, outs)
      .invoke<tapa::join, 2>(Double, ins, outs);
}

TEST(TapaSimTest, ReadOnlyMmapParametersTakeWritableMemory) {
  std::vector<int> in = {1};
  std::vector<int> ins = {2, 3};
  std::vector<int> outs(3);
  const std::array<int*, 2> in_ptrs = {&ins[0], &ins[1]};
  const std::array<int*, 3> out_ptrs = {&outs[0], &outs[1], &outs[2]};
  const std::array<uint64_t, 3> sizes = {1, 1, 1};
  tapa::invoke(ConstMmapUpper, /*bitstream=*/"", tapa::read_only_mmap<int>(in),
               tapa::read_only_mmaps<int, 2>(in_ptrs, sizes),
               tapa::write_only_mmaps<int, 3>(out_ptrs, sizes));
  EXPECT_EQ(outs, (std::vector<int>{2, 4, 6}));
  // The top itself may take one from the host's writable buffer.
  std::vector<int> out(1);
  tapa::invoke(Double, /*bitstream=*/"", tapa::read_only_mmap<int>(in),
               tapa::write_only_mmap<int>(out));
  EXPECT_EQ(out[0], 2);
}

void ReadEach(tapa::async_mmap<int>& mem, int n, tapa::mmap<int> out) {
  for (int i = 0; i < n; ++i) {
    mem.read_addr.write(i);
    out[i] = mem.read_data.read();
  }
}

void ReadEachTop(tapa::mmap<int> in, int n, tapa::mmap<int> out) {
  tapa::task().invoke(ReadEach, in, n, out);
}

// `mmap(T* ptr)` leaves the size unknown; an async_mmap over it reads past
// the first element, as the raw pointer HLS sees would.
TEST(TapaSimTest, AsyncMmapOverMemoryOfUnknownSize) {
  std::vector<int> in = {1, 2, 3};
  std::vector<int> out(3);
  tapa::invoke(ReadEachTop, /*bitstream=*/"",
               tapa::read_only_mmap<int>(in.data()), 3,
               tapa::write_only_mmap<int>(out));
  EXPECT_EQ(out, in);
}

TEST(TapaSimTest, AlignedAllocatorSupportsContainerReallocation) {
  using Vector = std::vector<int, tapa::aligned_allocator<int>>;
  Vector data = {1, 2, 3};
  data.shrink_to_fit();
  Vector moved;
  moved = std::move(data);
  EXPECT_EQ(moved, (Vector{1, 2, 3}));
}
