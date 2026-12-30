// Guards the simulator's blocked-poll path against two regressions it has
// already had. A producer/consumer pair sharing a shallow channel blocks on
// nearly every element, so anything charged per blocked poll scales with the
// transferred data rather than with the design.
//
//  1. Allocation. A blocked poll yields with a human-readable reason that is
//     only formatted when stream debugging is on. Built eagerly, every poll
//     paid for a `std::string`. Asserted exactly: blocking must cost no more
//     allocations than the same transfer through a channel deep enough never
//     to block.
//
//  2. Sleeping. A thread that cannot proceed backs off. When that backoff was
//     a flat one-millisecond sleep, every blocked poll hit a 1 kHz ceiling --
//     which without coroutines (the macOS default) was the entire runtime of a
//     simulation: 20000 elements took over ten seconds instead of ten
//     milliseconds. Asserted coarsely, since separating microseconds from
//     milliseconds needs no precision.
//
// Both configurations are covered: `:stream-alloc-test` links the coroutine
// scheduler, `:stream-alloc-test-sim` the thread-per-task one.
//
// This target replaces global `operator new`, which is process-wide, so it is
// deliberately kept out of the catch-all `tapa-lib-test` binary.

#include <glob.h>

#include <cstddef>
#include <cstdint>
#include <cstdlib>

#include <array>
#include <atomic>
#include <chrono>
#include <csignal>
#include <iostream>
#include <new>
#include <string>
#include <utility>

#include <gtest/gtest.h>

#include "tapa.h"
#include "tapa/scoped_set_env.h"

namespace {

std::atomic<std::size_t> g_alloc_count{0};
std::atomic<bool> g_counting{false};
thread_local std::size_t g_fail_at = 0;

// Inject only on the constructing thread. Let destruction run normally.
template <typename T, typename... Args>
bool ConstructionFailsAt(std::size_t nth, Args... args) {
  g_fail_at = nth;
  try {
    T object(args...);
    g_fail_at = 0;
    return false;
  } catch (const std::bad_alloc&) {
    return true;
  }
}

void CountAllocation() {
  if (g_counting.load(std::memory_order_relaxed)) {
    g_alloc_count.fetch_add(1, std::memory_order_relaxed);
  }
}

// Counts allocations made while `g_counting` is set, and returns the total.
class AllocationScope {
 public:
  AllocationScope() {
    g_alloc_count.store(0, std::memory_order_relaxed);
    g_counting.store(true, std::memory_order_relaxed);
  }
  std::size_t Stop() {
    g_counting.store(false, std::memory_order_relaxed);
    return g_alloc_count.load(std::memory_order_relaxed);
  }
};

constexpr int kElements = 20000;

void Producer(tapa::ostream<int>& out_q, int n) {
  for (int i = 0; i < n; ++i) out_q.write(i);
}

void Consumer(tapa::istream<int>& in_q, int n) {
  for (int i = 0; i < n; ++i) in_q.read();
}

// Allocations charged to moving `kElements` through a channel of `Depth`.
// A depth of 2 blocks on nearly every element; a depth past `kElements` never
// blocks at all. Everything else about the two runs is identical, so the
// difference isolates what blocking itself costs.
template <int Depth>
std::pair<std::size_t, double> Transfer() {
  tapa::stream<int, Depth> q;
  const auto start = std::chrono::steady_clock::now();
  AllocationScope scope;
  tapa::task().invoke(Producer, q, kElements).invoke(Consumer, q, kElements);
  const std::size_t allocations = scope.Stop();
  const std::chrono::duration<double, std::milli> elapsed =
      std::chrono::steady_clock::now() - start;
  return {allocations, elapsed.count()};
}

TEST(StreamAllocTest, BlockingDoesNotAllocatePerPoll) {
  const auto [blocking, blocking_ms] = Transfer<2>();
  const auto [non_blocking, non_blocking_ms] = Transfer<kElements + 1>();

  // Reported unconditionally so a regression shows the actual numbers.
  std::cerr << "elements=" << kElements << "\n"
            << "  blocking(depth=2):            " << blocking
            << " allocations, " << blocking_ms << " ms\n"
            << "  non_blocking(depth=" << (kElements + 1)
            << "): " << non_blocking << " allocations, " << non_blocking_ms
            << " ms\n";

  ASSERT_GT(blocking + non_blocking, 0u)
      << "the allocation hook never fired; the counting build is broken";

  // Scheduling differs slightly between the two shapes, so allow a fixed
  // slack -- but nothing proportional to kElements. Before the blocked-poll
  // path stopped formatting its reason eagerly, `blocking` exceeded
  // `non_blocking` by roughly two allocations per element.
  constexpr std::size_t kSlack = 2000;
  EXPECT_LE(blocking, non_blocking + kSlack)
      << "blocking cost " << blocking << " allocations vs " << non_blocking
      << " when never blocking, over " << kElements
      << " elements: the blocked-poll path is allocating per poll again";

  // Deliberately coarse. This does not measure throughput -- it separates a
  // microsecond-scale backoff from a millisecond-scale sleep, which are two
  // orders of magnitude apart, so machine speed and load cannot bridge them.
  // Sleeping a millisecond per blocked poll costs upwards of ten seconds here;
  // yielding costs tens of milliseconds.
  constexpr double kMillisecondSleepWouldExceedMs = 2000.0;
  EXPECT_LT(blocking_ms, kMillisecondSleepWouldExceedMs)
      << "moving " << kElements << " elements through a depth-2 channel took "
      << blocking_ms
      << " ms: a blocked poll is sleeping again instead of backing off";
}

template <typename T>
void CheckWideStreamAllocations(const T& value) {
  tapa::internal::frt_queue<T> queue(1, "");
  bool matched = true;
  AllocationScope scope;
  for (int i = 0; i < kElements; ++i) {
    const bool eot = i % 2 == 0;
    queue.push({value, eot});
    const auto front = queue.front();
    const auto popped = queue.pop();
    matched &= front.val == value && popped.val == value && front.eot == eot &&
               popped.eot == eot;
  }
  const auto allocations = scope.Stop();
  EXPECT_TRUE(matched);
  EXPECT_EQ(allocations, 0u);
}

TEST(StreamAllocTest, WideTransfersDoNotAllocatePerElement) {
  // Exercise both raw-object and compact-integer encodings with payloads
  // larger than a string's inline storage, including peek and EOT bytes.
  CheckWideStreamAllocations(std::array<uint64_t, 8>{1, 2, 3, 4, 5, 6, 7, 8});
  tapa::u<512> value{};
  value[0] = true;
  value[511] = true;
  CheckWideStreamAllocations(value);
}

TEST(StreamAllocTest, PathAllocationFailureReleasesTheQueue) {
  using Queue = tapa::internal::frt_queue<int>;
  const Queue sample(1, "");
  const auto& path = sample.frt_path();
  if (path.size() <= std::string().capacity()) GTEST_SKIP() << "inline path";

  // Linux queues share a literal /dev/shm prefix up to the final nonce.
  const auto prefix = path.substr(0, path.rfind('_') + 1);
  ASSERT_FALSE(prefix.empty());
  const auto live = [&] {
    glob_t entries{};
    EXPECT_EQ(
        glob((prefix + "*").c_str(), GLOB_ERR | GLOB_NOSORT, nullptr, &entries),
        0);
    const auto count = entries.gl_pathc;
    globfree(&entries);
    return count;
  };
  const auto before = live();
  EXPECT_TRUE(ConstructionFailsAt<Queue>(1, 1, ""));
  EXPECT_EQ(live(), before);
}

TEST(StreamAllocTest, FailedSchedulerSetupPreservesTheInterruptHandler) {
  // Cover a partially constructed pool with one worker already running.
  tapa_testing::ScopedSetEnv concurrency("TAPA_CONCURRENCY", "2");
  for (std::size_t nth = 1;; ++nth) {
    const auto previous = std::signal(SIGINT, SIG_IGN);
    const bool failed = ConstructionFailsAt<tapa::task>(nth);
    EXPECT_EQ(std::signal(SIGINT, previous), SIG_IGN) << "allocation " << nth;
    if (!failed) break;
  }
}

}  // namespace

// Replacing the global allocation functions has to be done as a consistent
// set, or memory taken from one allocator is returned to another. The aligned
// (`align_val_t`) forms are deliberately left to the default implementations:
// they pair only with each other, so not replacing them keeps them consistent.
void* operator new(std::size_t size) {
  if (g_fail_at != 0 && --g_fail_at == 0) throw std::bad_alloc();
  CountAllocation();
  void* p = std::malloc(size == 0 ? 1 : size);
  if (p == nullptr) throw std::bad_alloc();
  return p;
}
void* operator new[](std::size_t size) { return ::operator new(size); }
void* operator new(std::size_t size, const std::nothrow_t&) noexcept {
  CountAllocation();
  return std::malloc(size == 0 ? 1 : size);
}
void* operator new[](std::size_t size, const std::nothrow_t& tag) noexcept {
  return ::operator new(size, tag);
}
// Use one out-of-line delete hook. Inlining free at a call site that used
// new makes GCC report a mismatched pair despite the matching malloc.
[[gnu::noinline]] void operator delete(void* p) noexcept { std::free(p); }
void operator delete[](void* p) noexcept { ::operator delete(p); }
void operator delete(void* p, std::size_t) noexcept { ::operator delete(p); }
void operator delete[](void* p, std::size_t) noexcept { ::operator delete(p); }
void operator delete(void* p, const std::nothrow_t&) noexcept {
  ::operator delete(p);
}
void operator delete[](void* p, const std::nothrow_t&) noexcept {
  ::operator delete(p);
}
