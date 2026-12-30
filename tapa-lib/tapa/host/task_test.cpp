// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#include "tapa/host/task.h"

#include <algorithm>
#include <array>
#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <fstream>
#include <functional>
#include <future>
#include <memory>
#include <stdexcept>
#include <thread>
#include <utility>

#include <gtest/gtest.h>

#include <sys/stat.h>
#include <unistd.h>

#include "tapa.h"
#include "tapa/host/private_util.h"
#include "tapa/scoped_set_env.h"

namespace tapa {
namespace {

using internal::frt::AieSimulation;
using internal::frt::HostTask;

TEST(HybridBindings, OnlyTheActiveBodyRecordsInvokes) {
  // Two tasks on one worker must also have independent recordings.
  tapa_testing::ScopedSetEnv env("TAPA_CONCURRENCY", "1");
  stream<int, 1> ready, done;
  const std::vector<HostTask> top{{FrtTaskKind::Inline, "", 0, {}}};
  const auto body = [&] {
    auto* outer = internal::current_recording();
    EXPECT_NE(outer, nullptr);
    std::thread([] {
      EXPECT_EQ(internal::current_recording(), nullptr);
    }).join();
    EXPECT_THROW(
        internal::record_invokes([] { throw std::runtime_error("abort"); }, top,
                                 AieSimulation::kReplay),
        std::runtime_error);
    EXPECT_EQ(internal::current_recording(), outer);
    ready.write(1);
    EXPECT_EQ(done.read(), 2);
    EXPECT_EQ(internal::current_recording(), outer);
  };
  const auto record = [&] {
    internal::record_invokes(body, top, AieSimulation::kReplay);
    EXPECT_EQ(internal::current_recording(), nullptr);
  };
  task().invoke(record).invoke([&] {
    EXPECT_EQ(ready.read(), 1);
    EXPECT_EQ(internal::current_recording(), nullptr);
    done.write(2);
  });
}

TEST(HybridBindings, InlinedBodiesResumeAtTheOriginalInvokePosition) {
  constexpr size_t kDepth = 4096;
  std::vector<HostTask> tasks{{FrtTaskKind::Inline, "", 2, {}}};
  for (size_t i = 0; i < kDepth; ++i) {
    tasks.push_back({FrtTaskKind::Inline, std::to_string(i), 2, {}});
  }
  // Each body calls the next, then a PL leaf of its own. Only the
  // innermost body starts with an AI Engine call. No stream gives this away.
  tasks.push_back({FrtTaskKind::Aie, "", 0, {}});
  tasks.insert(tasks.end(), kDepth + 1, {FrtTaskKind::Pl, "", 0, {}});
  size_t level = 0;
  std::vector<size_t> order;
  const std::function<void()> body = [&] {
    auto& calls = *internal::current_recording();
    auto& nested = calls.emplace_back();
    // Detach one subtree. Its joined leaves inherit detach, siblings do not.
    nested.detach = level == kDepth / 2;
    if (level < kDepth)
      nested.functor = body;
    else
      nested.functor = [&] { order.push_back(kDepth + 1); };
    calls.emplace_back().functor = [&, i = level++] { order.push_back(i); };
  };
  for (auto mode :
       {AieSimulation::kReplay, AieSimulation::kLive, AieSimulation::kNone}) {
    level = 0;
    order.clear();
    for (const auto& call : internal::record_invokes(body, tasks, mode)) {
      call.functor();
      EXPECT_EQ(call.detach, order.back() > kDepth / 2);
    }
    const size_t first = mode == AieSimulation::kLive ? kDepth : kDepth + 1;
    ASSERT_EQ(order.size(), mode == AieSimulation::kNone ? 1 : first + 1);
    for (size_t i = 0; i < order.size(); ++i) EXPECT_EQ(order[i], first - i);
  }
}

TEST(HybridBindings, MissingOrStaleOwnershipStopsBeforeScheduling) {
  const auto body = [] { internal::current_recording()->emplace_back(); };
  EXPECT_DEATH(internal::record_invokes(body, {}, AieSimulation::kNone),
               "compiler host plan");
  const std::vector<HostTask> stale{{FrtTaskKind::Inline, "", 0, {}}};
  EXPECT_DEATH(internal::record_invokes(body, stale, AieSimulation::kLive),
               "wrong call count");
  const std::vector<HostTask> changed{{FrtTaskKind::Inline, "", 1, {}},
                                      {FrtTaskKind::Pl, "", 0, {}, {"out"}}};
  EXPECT_DEATH(internal::record_invokes(body, changed, AieSimulation::kLive),
               "wrong stream count");

  int value = 0;
  mmap<int> data(&value, 1);
  const auto read = [&] {
    task().invoke([](int, async_mmap<int>&) {}, 0, data);
  };
  const internal::frt::MemoryCrossing port{1, "req", "data", {}, {}};
  std::vector<HostTask> tasks{{FrtTaskKind::Inline, "", 1, {}},
                              {FrtTaskKind::Aie, "", 0, {port}}};
  EXPECT_EQ(internal::record_invokes(read, tasks, AieSimulation::kLive).size(),
            1u);
  tasks.back().memories.push_back(port);
  EXPECT_DEATH(internal::record_invokes(read, tasks, AieSimulation::kLive),
               "async_mmap parameter 1");
}

TEST(HybridBindings, TemporaryMemoryRetiresBeforeReuse) {
  tapa_testing::ScopedSetEnv env("TAPA_CONCURRENCY", "1");
  int word = 0;
  auto mem = async_mmap<int>::unscheduled({&word, 1});
  task().invoke([&] {
    mem.serve_while([](auto& port) {
      // Yield twice to suspend the server between its two address polls.
      EXPECT_TRUE(port.read_data.empty());
      EXPECT_TRUE(port.read_data.empty());
    });
    mem.serve_while([](auto& port) {
      port.write_addr.write(0);
      port.write_data.write(17);
      // A stale server could consume the write and exit before responding.
      const auto end =
          std::chrono::steady_clock::now() + std::chrono::seconds(10);
      while (port.write_resp.empty())
        ASSERT_LT(std::chrono::steady_clock::now(), end);
      EXPECT_EQ(port.write_resp.read(), 0);
      port.read_addr.write({0, 0});
      port.write_addr.write({0, 0});
    });
    for (const auto* port : {&mem.read_addr, &mem.write_addr})
      EXPECT_TRUE(internal::stream_access::use(*port, false).queue->empty());
  });
  EXPECT_EQ(word, 17);
}

TEST(HybridBindings, IndependentFabricsRunWithoutBoundaryStreams) {
  // The AI Engine has no external I/O in this graph. Substitute a process
  // that completes immediately and observe the independent PL call.
  auto package = testing::TempDir() + "/hybrid-tasks-XXXXXX";
  ASSERT_NE(mkdtemp(package.data()), nullptr);
  const auto manifest = package + "/manifest.json";
  tapa_testing::ScopedSetEnv tools("PATH", package.c_str());
  for (const std::string mode : {"x86sim", "aiesim"}) {
    const auto simulator = package + "/" + mode + "ulator";
    std::ofstream(simulator) << "#!/bin/sh\nexit 0\n";
    ASSERT_EQ(chmod(simulator.c_str(), S_IRWXU), 0);
    std::ofstream(manifest)
        << R"({"simulator":")" << mode
        << R"(","runtime_parameters":[],"gmios":[],"plios":[],)"
        << R"("host_tasks":[{"inline":{"name":"","invokes":2}},)"
        << R"({"aie":{"streams":[],"memories":[]}},{"pl":{"streams":[]}}]})";
    internal::kernel_run kernel(package);
    std::atomic<int> ran{0};
    // Both modes need a running scheduler for the PL memory server.
    int two = 2;
    mmap<int> memory(&two, 1);
    const auto pl = [&](async_mmap<int>& mem) {
      mem.read_addr.write(0);
      ran += mem.read_data.read();
    };
    const auto top = [&](mmap<int> mem, int i, int j) {
      EXPECT_EQ(i, 0);
      EXPECT_EQ(j, 1);
      // The enclosing package already assigns the AI Engine task.
      task().invoke([&] { ++ran; }, executable("unused")).invoke(pl, mem);
    };
    const auto body = [&] { top(memory, 0, 1); };
    EXPECT_DEATH(
        {
          task outer;
          kernel.execute(0, body);
        },
        "hybrid tapa::invoke must run outside");
    kernel.execute(0, body);
    EXPECT_EQ(ran.load(), mode == "aiesim" ? 3 : 2);
    ran = 0;
    seq next;
    task().invoke(top, executable(package), read_only_mmap<int>(memory),
                  std::move(next), std::move(next));
    EXPECT_EQ(next.pos, 2);
    EXPECT_EQ(ran.load(), mode == "aiesim" ? 3 : 2);
    EXPECT_EQ(std::remove(simulator.c_str()), 0);
  }
  EXPECT_EQ(std::remove(manifest.c_str()), 0);
  EXPECT_EQ(std::remove(package.c_str()), 0);
}

TEST(HybridBindings, LongScopedNamesReachEveryHostBindingIntact) {
  auto package = testing::TempDir() + "/hybrid-names-XXXXXX";
  ASSERT_NE(mkdtemp(package.data()), nullptr);
  const auto manifest = package + "/manifest.json";
  const std::string scope(1024, 'a');
  const auto requests = scope + "_requests";
  const auto data = scope + "_data";
  std::ofstream(manifest)
      << R"({"simulator":"aiesim","runtime_parameters":[],"gmios":[],)"
      << R"("host_tasks":[{"inline":{"name":"","invokes":1}},)"
      << R"({"inline":{"invokes":1,"name":")" << scope
      << R"("}},{"aie":{"streams":[null,")" << scope
      << R"("],"memories":[{"param":7,"read_requests":")" << requests
      << R"(","read_data":")" << data << R"("}]}}],)"
      << R"("plios":[{"index":5,"name":")" << requests
      << R"(","input":true,"element_words":1,"beat_words":2,"transfer_words":2}]})";
  internal::kernel_run kernel(package);
  auto& instance = kernel.instance;
  EXPECT_EQ(std::remove(manifest.c_str()), 0);
  EXPECT_EQ(std::remove(package.c_str()), 0);
  const auto& tasks = instance.HostTasks();
  ASSERT_EQ(tasks.size(), 3u);
  ASSERT_EQ(instance.HostStreams().size(), 1u);
  EXPECT_EQ(tasks[1].name, scope);
  EXPECT_EQ(tasks[1].invokes, 1u);
  EXPECT_EQ(tasks[2].kind, FrtTaskKind::Aie);
  EXPECT_EQ(tasks[2].streams, (std::vector<std::string>{"", scope}));
  ASSERT_EQ(tasks[2].memories.size(), 1u);
  const auto& memory = tasks[2].memories.front();
  EXPECT_EQ(memory.param, 7u);
  EXPECT_EQ(instance.HostStreams().front().name, requests);
  EXPECT_EQ(memory.read_requests, requests);
  EXPECT_EQ(memory.read_data, data);
  EXPECT_TRUE(memory.write_requests.empty());

  // A PLIO name belongs to an independent queue even for a sliced port.
  streams<int, 2> host("host");
  using Lane = istreams<int, 1>;
  using Take = internal::accessor<Lane&, decltype(host)&>;
  (void)Take::access(host);
  auto slice = Take::access(host);
  host[1].write(17);
  kernel.data_ports.emplace(0, &instance.HostStreams().front());
  internal::top_argument<const Lane&, Lane&> port{slice};
  const auto& plio = port.recorded(0, kernel.data_ports);
  EXPECT_EQ(plio[0].get_name(), requests);
  EXPECT_TRUE(plio[0].empty());
  EXPECT_EQ(slice[0].read(), 17);
}

constexpr int kN = 5000;

void DataSource(tapa::ostream<int>& data_out_q, int n) {
  for (int i = 0; i < n; ++i) {
    data_out_q.write(i);
  }
}

template <typename T>
void DataSinkTemplated(tapa::istream<T>& data_in_q, int n) {
  for (int i = 0; i < n; ++i) {
    data_in_q.read();
  }
}

void DataSink(tapa::istream<int>& data_in_q, int n) {
  DataSinkTemplated(data_in_q, n);
}

// WARNING: This is not synthesizable.
TEST(TaskTest, YieldingWithoutCoroutineWorks) {
  tapa::stream<int, 2> data_q;
  auto data_out_q_out =
      tapa::internal::template accessor<tapa::ostream<int>&,
                                        tapa::stream<int, 2>&>::access(data_q);
  auto data_out_q_in =
      tapa::internal::template accessor<tapa::istream<int>&,
                                        tapa::stream<int, 2>&>::access(data_q);
  std::thread t1(DataSource, std::ref(data_out_q_out), kN);
  std::thread t2(DataSink, std::ref(data_out_q_in), kN);
  t1.join();
  t2.join();
}

void StoreLane(istream<int>& in, mmap<int> out) { out[0] = in.read(); }

void StoreFirst(istreams<int, 2>& in, mmaps<int, 2> out) {
  task().invoke(StoreLane, in, out);
}

TEST(TaskTest, TopStartsArraysAtZeroAndPreservesTheCallersPositions) {
  streams<int, 2> channels;
  channels[0].write(3);
  channels[0].write(5);
  channels[1].write(8);
  istreams<int, 2>& in = channels;
  std::array<std::array<int, 1>, 2> data{};
  mmaps<int, 2> out(data);

  task().invoke(StoreLane, in, out);
  EXPECT_EQ(data[0][0], 3);
  int first = 0;
  const auto observe = [&](const istreams<int, 2>& lanes) {
    first = lanes[0].peek(nullptr);
  };
  task().invoke(observe, executable(""), in);
  EXPECT_EQ(first, 5);
  // A completed kernel left one element and an EoT on its first lane.
  channels[0].close();
  auto peer = internal::stream_access::use<int>(channels[0], true).queue;
  peer->mark_peer_done();
  tapa::invoke(StoreFirst, "", in, out);
  EXPECT_FALSE(peer->peer_done());
  ASSERT_EQ(data[0][0], 5);
  ASSERT_TRUE(channels[0].try_open());
  ASSERT_EQ(data[1][0], 0);
  task().invoke(StoreLane, in, out);
  EXPECT_EQ(data[1][0], 8);
}

void StorePair(int first, int second, mmap<int> out) {
  out[0] = first;
  out[1] = second;
}

TEST(TaskTest, TopTakesSequenceValuesInArgumentOrder) {
  seq next;
  std::array<int, 2> out{};
  tapa::invoke(StorePair, "", std::move(next), std::move(next),
               write_only_mmap<int>(out));
  EXPECT_EQ(out, (std::array<int, 2>{0, 1}));
  EXPECT_EQ(next.pos, 2);
}

template <typename T>
void ForwardInteger(T value, ostream<u<widthof<T>()>>& out) noexcept {
  using Word = u<widthof<T>()>;
  task().invoke([](Word x, ostream<Word>& q) noexcept { q.write(x); }, value,
                out);
}

template <typename T>
void CheckIntegerForwarding() {
  using Word = u<widthof<T>()>;
  Word bits = 5;
  bits[Word::width - 1] = true;
  stream<Word, 1> out;
  // Cross integer families at both the top and the nested task boundary.
  tapa::invoke(ForwardInteger<T>, "", bits, out);
  ASSERT_FALSE(out.empty());
  EXPECT_EQ(out.read(), bits);
}

TEST(TaskTest, EqualWidthScalarsRetainAllBits) {
  CheckIntegerForwarding<unsigned>();
#ifdef __SIZEOF_INT128__
  CheckIntegerForwarding<unsigned __int128>();
#endif
#ifdef __BITINT_MAXWIDTH__
  CheckIntegerForwarding<unsigned _BitInt(67)>();
#endif
}

// WARNING: This is not synthesizable.
TEST(TaskTest, DirectInvocationMixedWithTapaInvocationWorks) {
  tapa::stream<int, kN> data_q;
  DataSource(data_q, kN);
  tapa::task().invoke(DataSink, data_q, kN);
}

// WARNING: This is not synthesizable (yet).
TEST(TaskTest, InvokingTemplatedTaskWorks) {
  tapa::stream<int, kN> data_q;
  const auto software = []() -> const executable { return executable(""); };
  tapa::task()
      .invoke(DataSinkTemplated<int>, software(), data_q, kN)
      .invoke(DataSource, data_q, kN);
}

// ---- Characterization tests for the scheduler (guards task.cpp refactors)
// ----

constexpr int kBoundedN = 200;

void BoundedConsumer(tapa::istream<int>& in_q, tapa::ostream<int>& out_q,
                     int n) {
  for (int i = 0; i < n; ++i) out_q.write(in_q.read());
}

// A capacity-1 stream forces the producer to yield under back-pressure.
void CheckBoundedTransfer(tapa::stream<int, 1> data_q,
                          tapa::stream<int, kBoundedN> result_q) {
  tapa::task()
      .invoke(DataSource, data_q, kBoundedN)
      .invoke(BoundedConsumer, data_q, result_q, kBoundedN);
  for (int i = 0; i < kBoundedN; ++i) {
    ASSERT_FALSE(result_q.empty()) << "item " << i << " missing";
    EXPECT_EQ(result_q.read(), i);
  }
  EXPECT_TRUE(result_q.empty());
}

TEST(TaskTest, BoundedStreamForcesYield) {
  CheckBoundedTransfer("bounded", "result");
}

// TAPA_CONCURRENCY=1 forces a single coroutine worker; tasks must still
// make progress through cooperative yielding on the bounded stream.
TEST(TaskTest, TapaConcurrencyOneWorker) {
  tapa_testing::ScopedSetEnv env("TAPA_CONCURRENCY", "1");
  CheckBoundedTransfer("bounded1w", "result1w");
}

// A negative count must not turn into an unsigned one: it used to start
// threads until the process ran out.
TEST(TaskTest, TapaConcurrencyBelowOneFallsBackToOneWorker) {
  for (const char* concurrency : {"0", "-1"}) {
    tapa_testing::ScopedSetEnv env("TAPA_CONCURRENCY", concurrency);
    CheckBoundedTransfer("bounded0w", "result0w");
    if (HasFatalFailure()) return;
  }
}

TEST(TaskTest, ConcurrentHostScopesReserveDistinctRootInvokeSlots) {
  tapa_testing::ScopedSetEnv env("TAPA_CONCURRENCY", "1");
  task root;
  auto next = [&] { return internal::next_invoke_slot("Top", &root, ""); };
  next();  // All hosts invoke the same, already known task.
  constexpr int kHosts = 4;
  constexpr int kCalls = 1000;
  std::array<std::thread, kHosts> hosts;
  std::array<std::pair<int, int>, kHosts * kCalls> slots;
  std::atomic<int> ready{0};
  for (int h = 0; h < kHosts; ++h) {
    hosts[h] = std::thread([&, h] {
      task scope;
      ++ready;
      while (ready != kHosts) std::this_thread::yield();
      for (int i = 0; i < kCalls; ++i) {
        const auto slot = next();
        slots[h * kCalls + i] = {slot.index, slot.task_index};
      }
    });
  }
  for (auto& host : hosts) host.join();
  std::sort(slots.begin(), slots.end());
  for (int i = 0; i < kHosts * kCalls; ++i)
    ASSERT_EQ(slots[i], std::make_pair(i + 1, i + 1));
}

void NestedJoinNoOp() {}

void NestedJoinDelay() {
  std::this_thread::sleep_for(std::chrono::milliseconds(100));
}

void NestedJoinProducer(tapa::ostream<int>& q) {
  NestedJoinDelay();
  q.write(42);
}

void NestedJoinConsumer(tapa::istream<int>& q, tapa::mmap<int> result) {
  result[0] = q.read();
}

void NestedJoinUpper(tapa::mmap<int> result) {
  tapa::stream<int> q("nested_join");
  tapa::task()
      .invoke(NestedJoinConsumer, q, result)
      .invoke(NestedJoinNoOp)
      .invoke(NestedJoinProducer, q);
}

TEST(TaskTest, JoinsChildrenScheduledOntoAnEarlierIdleWorker) {
  tapa_testing::ScopedSetEnv env("TAPA_CONCURRENCY", "2");
  int result = 0;
  // Worker 0 becomes idle while worker 1 is delayed. The upper task then
  // schedules both producer and consumer on worker 0. The consumer yields
  // before the producer writes, so shutdown must let it resume afterwards.
  tapa::task()
      .invoke(NestedJoinNoOp)
      .invoke(NestedJoinDelay)
      .invoke(NestedJoinNoOp)
      .invoke(NestedJoinUpper, tapa::write_only_mmap<int>(&result, 1));
  EXPECT_EQ(result, 42);
}

TEST(TaskTest, AllocateDeallocateSharedMemory) {
  // Present a mapping one page past an object boundary, independent of
  // where the kernel placed it. Both ends will need trimming.
  const size_t page = ::getpagesize();
  const size_t kSize = 4 * page;
  const size_t mapped = 3 * kSize;
  auto* raw = static_cast<char*>(internal::allocate_aligned(mapped, page));
  const size_t offset = reinterpret_cast<uintptr_t>(raw) % kSize;
  const size_t skip = (kSize + page - offset) % kSize;
  auto* start = raw + skip;
  if (skip) internal::deallocate(raw, skip);
  void* addr = internal::trim_mapping(start, mapped - skip, kSize, kSize);
  ASSERT_NE(addr, nullptr);
  EXPECT_EQ(reinterpret_cast<uintptr_t>(addr) % kSize, 0u);
  auto* data = static_cast<int*>(addr);
  data[0] = 0xDEAD;
  data[kSize / sizeof(int) - 1] = 0xBEEF;
  EXPECT_EQ(data[0], 0xDEAD);
  EXPECT_EQ(data[kSize / sizeof(int) - 1], 0xBEEF);
  tapa::internal::deallocate(addr, kSize);

  using Wide = tapa::u<65536>;
  tapa::aligned_allocator<Wide> alloc;
  auto* words = alloc.allocate(2);
  EXPECT_EQ(reinterpret_cast<uintptr_t>(words) % alignof(Wide), 0u);
  EXPECT_EQ(reinterpret_cast<uintptr_t>(words) % page, 0u);
  alloc.deallocate(words, 2);
}

// Detached invocations must not block task completion; the top-level task
// destructor must not wait for detached children.
void DetachedNoOp() {}

TEST(TaskTest, DetachedInvokeCompletesWithoutWaiting) {
  // The tapa::task destructor must return promptly without deadlocking,
  // even when detached tasks were scheduled.  No assertion on side effects —
  // the test passes if no deadlock or crash occurs.
  tapa::task().invoke<tapa::detach>(DetachedNoOp);
}

// The device releases both kernels only after the scheduler reaches the
// requested event on each. A timeout diagnoses a deadlock and lets the parent
// join even when the scheduler is broken.
struct MockFrtInstance {
  void WriteToDevice() {}
  void Exec() { started.set_value(); }
  void ReadFromDevice() {}
  bool IsFinished() {
    if (++polls == 2) repolled.set_value();
    return ready;
  }
  void Finish() { finished = true; }
  void Kill() { ready = true; }

  std::promise<void> started;
  std::promise<void> repolled;
  std::atomic<bool> ready{false};
  std::atomic<bool> finished{false};
  int polls = 0;
};

void ExpectProgress(std::promise<void>& event) {
  EXPECT_EQ(event.get_future().wait_for(std::chrono::seconds(10)),
            std::future_status::ready);
}

TEST(TaskTest, TapaConcurrencyOneRunsBothConcurrently) {
  tapa_testing::ScopedSetEnv env("TAPA_CONCURRENCY", "1");
  auto first = std::make_shared<MockFrtInstance>();
  auto second = std::make_shared<MockFrtInstance>();
  {
    tapa::task parent;
    tapa::internal::schedule_frt_instance(first);
    tapa::internal::schedule_frt_instance(second);
    ExpectProgress(first->started);
    ExpectProgress(second->started);
    EXPECT_FALSE(first->finished);
    EXPECT_FALSE(second->finished);
    first->ready = true;
    second->ready = true;
  }
  EXPECT_TRUE(first->finished);
  EXPECT_TRUE(second->finished);
}

TEST(TaskTest, FrtYieldOnlyAllowsConcurrentProgress) {
  tapa_testing::ScopedSetEnv env("TAPA_CONCURRENCY", "1");
  auto first = std::make_shared<MockFrtInstance>();
  auto second = std::make_shared<MockFrtInstance>();

  // Each unfinished kernel must yield and resume while the parent joins.
  std::thread device([&] {
    ExpectProgress(first->repolled);
    ExpectProgress(second->repolled);
    first->ready = true;
    second->ready = true;
  });
  {
    tapa::task parent;
    tapa::internal::schedule_frt_instance(first);
    tapa::internal::schedule_frt_instance(second);
  }
  device.join();
  EXPECT_TRUE(first->finished);
  EXPECT_TRUE(second->finished);
}

}  // namespace
}  // namespace tapa
