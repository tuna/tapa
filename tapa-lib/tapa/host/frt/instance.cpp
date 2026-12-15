#include "tapa/host/frt/instance.h"

#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <limits>
#include <map>
#include <memory>
#include <string>
#include <utility>
#include <vector>

#include <glog/logging.h>

#include "tapa/host/frt/c_api.h"
#include "tapa/host/stream.h"

namespace tapa {
namespace internal {
namespace frt {

// Flag ownership lives entirely in C++ (flags.cpp). These forwarders are
// defined there; referencing them keeps flags.cpp linked so its gflags
// `DEFINE_*` registrations survive.
void ForwardFlagsToEnv();
const char* SimulatorFlag();

namespace {

const char* LastErr() {
  const char* msg = frt_last_error_message();
  return msg == nullptr ? "(unknown libfrt error)" : msg;
}

void CheckFfi(int rc, const char* action) {
  if (rc != 0) {
    LOG(FATAL) << action << " failed: " << LastErr();
  }
}

std::string Copy(FrtName name) { return {name.data, name.len}; }

int Index(uint32_t value) {
  CHECK_LE(value, static_cast<uint32_t>(std::numeric_limits<int>::max()))
      << "host argument index overflow";
  return static_cast<int>(value);
}

}  // namespace

struct Instance::Impl {
  void* handle;
  std::vector<HostStream> streams;
  std::map<int, std::shared_ptr<type_erased_queue>> queues;
  std::vector<HostTask> tasks;

  // The C callbacks own no borrowed data after returning and never unwind
  // through Rust.
  static void Stream(void* self, uint32_t index, FrtName name, bool reads,
                     const HostRing* ring) noexcept {
    auto& streams = static_cast<Impl*>(self)->streams;
    streams.push_back({Index(index), Copy(name), reads, std::nullopt});
    if (ring != nullptr) {
      CHECK_GT(ring->frame, 0u);
      streams.back().ring = *ring;
    }
  }
  static void Task(void* self, FrtTaskKind kind, FrtName name,
                   uint32_t invokes) noexcept {
    static_cast<Impl*>(self)->tasks.push_back({kind, Copy(name), invokes, {}});
  }

  static void Slot(void* self, FrtName name) noexcept {
    static_cast<Impl*>(self)->tasks.back().streams.push_back(Copy(name));
  }

  static void Memory(void* self, uint32_t param, FrtName read_requests,
                     FrtName read_data, FrtName write_requests,
                     FrtName write_responses) noexcept {
    static_cast<Impl*>(self)->tasks.back().memories.push_back(
        {param, Copy(read_requests), Copy(read_data), Copy(write_requests),
         Copy(write_responses)});
  }

  explicit Impl(const std::string& bitstream) {
    ForwardFlagsToEnv();
    handle = frt_instance_open(bitstream.c_str(), SimulatorFlag());
    LOG_IF(FATAL, handle == nullptr)
        << "failed to open '" << bitstream << "': " << LastErr();
    CheckFfi(frt_instance_bindings(handle, this, Stream, Task, Slot, Memory),
             "read hybrid bindings");
  }

  ~Impl() { frt_instance_close(handle); }
};

Instance::Instance(const std::string& bitstream)
    : impl_(std::make_unique<Impl>(bitstream)) {}

Instance::Instance(Instance&&) noexcept = default;
Instance& Instance::operator=(Instance&&) noexcept = default;
Instance::~Instance() = default;

void Instance::SetScalarArg(int index, const void* data, size_t size) {
  CheckFfi(
      frt_instance_set_scalar_bytes(
          impl_->handle, index, reinterpret_cast<const uint8_t*>(data), size),
      "set_scalar");
}

const std::vector<HostStream>& Instance::HostStreams() const {
  return impl_->streams;
}

const std::vector<HostTask>& Instance::HostTasks() const {
  return impl_->tasks;
}

AieSimulation Instance::SimulatesAie() const {
  const int mode = frt_instance_aie_simulation(impl_->handle);
  LOG_IF(FATAL, mode < 0 || mode > 2) << "aie_simulation failed: " << LastErr();
  return static_cast<AieSimulation>(mode);
}

void Instance::SetBufferArg(int index, const void* ptr, size_t bytes,
                            BufferAccess access) {
  // The FRT C ABI takes a mutable pointer even for a read-only mmap; the
  // direction is conveyed by `access`, not pointer constness.
  CheckFfi(frt_instance_set_buffer_arg_typed(
               impl_->handle, index,
               const_cast<uint8_t*>(reinterpret_cast<const uint8_t*>(ptr)),
               bytes, static_cast<int>(access)),
           "set_buffer");
}

void Instance::SetStreamArg(int index,
                            std::shared_ptr<type_erased_queue> queue) {
  CheckFfi(frt_instance_set_stream_arg(impl_->handle, index,
                                       queue->frt_path().c_str()),
           "set_stream");
  // A replay replaces each top stream with a recording queue.
  auto& bound = impl_->queues[index];
  if (bound) bound->set_kernel_bound(false);
  queue->set_kernel_bound(true);
  bound = std::move(queue);
}

std::shared_ptr<type_erased_queue> Instance::StreamArg(
    const HostStream& port) const {
  const auto it = impl_->queues.find(port.index);
  CHECK(it != impl_->queues.end()) << "no host stream for argument "
                                   << port.index << " ('" << port.name << "')";
  return it->second;
}

void Instance::WriteToDevice() {
  CheckFfi(frt_instance_write_to_device(impl_->handle), "write_to_device");
}

void Instance::ReadFromDevice() {
  CheckFfi(frt_instance_read_from_device(impl_->handle), "read_from_device");
}

void Instance::Exec() {
  CheckFfi(frt_instance_exec(impl_->handle), "exec");
  const int setup_only = frt_instance_cosim_setup_only(impl_->handle);
  CHECK_GE(setup_only, 0) << "cosim_setup_only failed: " << LastErr();
  if (setup_only) std::exit(0);
}

void Instance::Finish() {
  CheckFfi(frt_instance_finish(impl_->handle), "finish");
  for (const auto& [index, queue] : impl_->queues) queue->mark_peer_done();
}

void Instance::Kill() { CheckFfi(frt_instance_kill(impl_->handle), "kill"); }

bool Instance::IsFinished() const {
  int ret = frt_instance_is_finished(impl_->handle);
  CHECK_GE(ret, 0) << "is_finished failed: " << LastErr();
  return ret != 0;
}

int64_t Instance::ComputeTimeNanoSeconds() const {
  return frt_instance_compute_ns(impl_->handle);
}

}  // namespace frt
}  // namespace internal
}  // namespace tapa
