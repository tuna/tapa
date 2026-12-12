// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#include "tapa/host/task.h"

#include <atomic>
#include <chrono>
#include <filesystem>
#include <fstream>
#include <functional>
#include <future>
#include <memory>
#include <stdexcept>
#include <thread>

#include <gtest/gtest.h>

#include "tapa.h"
#include "tapa/scoped_set_env.h"

namespace tapa {
namespace {

TEST(HybridBindings, OnlyTheActiveBodyRecordsInvokes) {
  internal::record_invokes([] {
    auto* outer = internal::current_recording();
    ASSERT_NE(outer, nullptr);
    std::thread([] {
      EXPECT_EQ(internal::current_recording(), nullptr);
    }).join();
    EXPECT_THROW(
        internal::record_invokes([] { throw std::runtime_error("abort"); }),
        std::runtime_error);
    EXPECT_EQ(internal::current_recording(), outer);
  });
  EXPECT_EQ(internal::current_recording(), nullptr);
}

TEST(HybridBindings, InlinedBodiesResumeAtTheOriginalInvokePosition) {
  constexpr size_t kDepth = 4096;
  std::vector<internal::frt::InlinedTask> tasks;
  std::string parent;
  for (size_t i = 0; i < kDepth; ++i) {
    tasks.push_back({parent, 0, std::to_string(i)});
    parent = tasks.back().name;
  }
  // Each body calls the next, then a leaf of its own. The deepest calls
  // two leaves. Record the bodies without starting a worker pool.
  const std::function<void()> body = [&body] {
    auto& calls = *internal::current_recording();
    calls.resize(2);
    calls[0].functor = body;
  };
  const auto flat = internal::record_invokes(body, tasks);
  ASSERT_EQ(flat.size(), kDepth + 2);
  EXPECT_EQ(flat.front().scope, parent);
  EXPECT_EQ(flat.front().position, 0u);
  for (size_t i = 1; i <= kDepth; ++i) {
    EXPECT_EQ(flat[i].scope, tasks[kDepth - i].name);
    EXPECT_EQ(flat[i].position, 1u);
  }
  EXPECT_TRUE(flat.back().scope.empty());
  EXPECT_EQ(flat.back().position, 1u);
}

TEST(HybridBindings, LongScopedNamesReachEveryHostBindingIntact) {
  const auto package =
      std::filesystem::path(testing::TempDir()) / "hybrid-names";
  std::filesystem::create_directories(package);
  const std::string scope(1024, 'a');
  const auto requests = scope + "_requests";
  const auto data = scope + "_data";
  std::ofstream(package / "manifest.json")
      << R"({"simulator":"aiesim","runtime_parameters":[],"gmios":[],)"
      << R"("inlined":[{"parent":"","position":2,"name":")" << scope
      << R"("}],)"
      << R"("memories":[{"parent":")" << scope
      << R"(","position":3,"param":7,"read_requests":")" << requests
      << R"(","read_data":")" << data << R"("}],)"
      << R"("plios":[{"index":5,"name":")" << requests
      << R"(","input":true,"element_words":1,"beat_words":2,"transfer_words":2}]})";
  internal::frt::Instance instance(package.string());
  std::filesystem::remove(package / "manifest.json");
  std::filesystem::remove(package);
  ASSERT_EQ(instance.InlinedTasks().size(), 1u);
  ASSERT_EQ(instance.HostStreams().size(), 1u);
  ASSERT_EQ(instance.MemoryCrossings().size(), 1u);
  const auto& memory = instance.MemoryCrossings().front();
  EXPECT_EQ(instance.InlinedTasks().front().name, scope);
  EXPECT_EQ(instance.HostStreams().front().name, requests);
  EXPECT_EQ(memory.parent, scope);
  EXPECT_EQ(memory.read_requests, requests);
  EXPECT_EQ(memory.read_data, data);
  EXPECT_TRUE(memory.write_requests.empty());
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

// WARNING: This is not synthesizable.
TEST(TaskTest, DirectInvocationMixedWithTapaInvocationWorks) {
  tapa::stream<int, kN> data_q;
  DataSource(data_q, kN);
  tapa::task().invoke(DataSink, data_q, kN);
}

// WARNING: This is not synthesizable (yet).
TEST(TaskTest, InvokingTemplatedTaskWorks) {
  tapa::stream<int, kN> data_q;
  tapa::task()
      .invoke(DataSinkTemplated<int>, data_q, kN)
      .invoke(DataSource, data_q, kN);
}

// ---- Characterization tests for the scheduler (guards task.cpp refactors)
// ----

constexpr int kBoundedN = 200;

void BoundedProducer(tapa::ostream<int>& q, int n) {
  for (int i = 0; i < n; ++i) q.write(i);
}

void BoundedConsumer(tapa::istream<int>& in_q, tapa::ostream<int>& out_q,
                     int n) {
  for (int i = 0; i < n; ++i) out_q.write(in_q.read());
}

// Tasks communicating through a capacity-1 stream must yield and resume to
// make progress; this exercises the coroutine yield/resume cycle under
// back-pressure.
TEST(TaskTest, BoundedStreamForcesYield) {
  tapa::stream<int, 1> data_q("bounded");
  tapa::stream<int, kBoundedN> result_q("result");
  tapa::task()
      .invoke(BoundedProducer, data_q, kBoundedN)
      .invoke(BoundedConsumer, data_q, result_q, kBoundedN);
  for (int i = 0; i < kBoundedN; ++i) {
    ASSERT_FALSE(result_q.empty()) << "item " << i << " missing";
    EXPECT_EQ(result_q.read(), i);
  }
  EXPECT_TRUE(result_q.empty());
}

// TAPA_CONCURRENCY=1 forces a single coroutine worker; tasks must still
// make progress through cooperative yielding on the bounded stream.
TEST(TaskTest, TapaConcurrencyOneWorker) {
  tapa_testing::ScopedSetEnv env("TAPA_CONCURRENCY", "1");
  tapa::stream<int, 1> data_q("bounded1w");
  tapa::stream<int, kBoundedN> result_q("result1w");
  tapa::task()
      .invoke(BoundedProducer, data_q, kBoundedN)
      .invoke(BoundedConsumer, data_q, result_q, kBoundedN);
  for (int i = 0; i < kBoundedN; ++i) {
    ASSERT_FALSE(result_q.empty()) << "item " << i << " missing";
    EXPECT_EQ(result_q.read(), i);
  }
  EXPECT_TRUE(result_q.empty());
}

// A negative count must not turn into an unsigned one: it used to start
// threads until the process ran out.
TEST(TaskTest, TapaConcurrencyBelowOneFallsBackToOneWorker) {
  for (const char* concurrency : {"0", "-1"}) {
    tapa_testing::ScopedSetEnv env("TAPA_CONCURRENCY", concurrency);
    tapa::stream<int, 1> data_q("bounded0w");
    tapa::stream<int, kBoundedN> result_q("result0w");
    tapa::task()
        .invoke(BoundedProducer, data_q, kBoundedN)
        .invoke(BoundedConsumer, data_q, result_q, kBoundedN);
    for (int i = 0; i < kBoundedN; ++i) {
      ASSERT_FALSE(result_q.empty()) << "item " << i << " missing";
      EXPECT_EQ(result_q.read(), i);
    }
    EXPECT_TRUE(result_q.empty());
  }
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

// allocate/deallocate are mmap-backed; verify they return usable memory and
// release cleanly — these stay in task.cpp after any scheduler split.
TEST(TaskTest, AllocateDeallocateSharedMemory) {
  constexpr size_t kSize = 4096;
  void* addr = tapa::internal::allocate(kSize);
  ASSERT_NE(addr, nullptr);
  auto* data = static_cast<int*>(addr);
  data[0] = 0xDEAD;
  data[kSize / sizeof(int) - 1] = 0xBEEF;
  EXPECT_EQ(data[0], 0xDEAD);
  EXPECT_EQ(data[kSize / sizeof(int) - 1], 0xBEEF);
  tapa::internal::deallocate(addr, kSize);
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
