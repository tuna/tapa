#include "tapa/host/frt/instance.h"

#include <cstddef>
#include <cstdint>
#include <cstdlib>
#include <limits>
#include <memory>
#include <string>
#include <utility>

#include <glog/logging.h>

#include "tapa/host/frt/c_api.h"
#include "tapa/host/stream.h"

namespace tapa::internal::frt {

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

std::string Copy(FrtName name) { return {name.data, name.len}; }

int Index(uint32_t value) {
  CHECK_LE(value, static_cast<uint32_t>(std::numeric_limits<int>::max()))
      << "host argument index overflow";
  return static_cast<int>(value);
}

}  // namespace

[[noreturn]] void FailFfi(const char* action) {
  LOG(FATAL) << action << " failed: " << LastErr();
}

Instance::Instance(const std::string& bitstream) {
  ForwardFlagsToEnv();
  impl_->handle = frt_instance_open(bitstream.c_str(), SimulatorFlag());
  LOG_IF(FATAL, !impl_->handle)
      << "failed to open '" << bitstream << "': " << LastErr();

  // The C callbacks own no borrowed data after returning and never unwind
  // through Rust.
  const auto on_stream = [](void* self, uint32_t index, FrtName name,
                            bool reads, const HostRing* ring) noexcept {
    auto& streams = static_cast<Impl*>(self)->streams;
    streams.push_back({Index(index), Copy(name), reads, std::nullopt});
    if (ring != nullptr) {
      CHECK_GT(ring->frame, 0u);
      streams.back().ring = *ring;
    }
  };
  const auto on_task = [](void* self, FrtTaskKind kind, FrtName name,
                          uint32_t invokes) noexcept {
    static_cast<Impl*>(self)->tasks.push_back({kind, Copy(name), invokes, {}});
  };

  const auto on_slot = [](void* self, FrtName name) noexcept {
    static_cast<Impl*>(self)->tasks.back().streams.push_back(Copy(name));
  };

  const auto on_memory = [](void* self, uint32_t param, FrtName read_requests,
                            FrtName read_data, FrtName write_requests,
                            FrtName write_responses) noexcept {
    static_cast<Impl*>(self)->tasks.back().memories.push_back(
        {param, Copy(read_requests), Copy(read_data), Copy(write_requests),
         Copy(write_responses)});
  };

  CheckFfi(frt_instance_bindings(impl_->handle, impl_.get(), on_stream, on_task,
                                 on_slot, on_memory),
           "read hybrid bindings");
}

Instance::Impl::~Impl() { frt_instance_close(handle); }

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

void Instance::Exec() {
  CheckFfi(frt_instance_exec(impl_->handle), "exec");
  const int setup_only = frt_instance_cosim_setup_only(impl_->handle);
  if (CheckFfi(setup_only, "cosim_setup_only", 1)) std::exit(0);
}

void Instance::Finish() {
  CheckFfi(frt_instance_finish(impl_->handle), "finish");
  for (const auto& bound : impl_->queues) bound.second->mark_peer_done();
}

}  // namespace tapa::internal::frt
