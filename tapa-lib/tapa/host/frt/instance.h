#pragma once

#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>
#include <string>
#include <vector>

#include "tapa/host/frt/c_api.h"

namespace tapa {
namespace internal {
class type_erased_queue;
namespace frt {

// Commands return zero. Queries can also return a flag or a mode.
[[noreturn]] void FailFfi(const char* action);
inline int CheckFfi(int rc, const char* action, int max = 0) {
  if (rc < 0 || rc > max) FailFfi(action);
  return rc;
}

// A stream argument the host binds, as the kernel metadata declares it.
struct HostStream {
  int index;
  std::string name;
  bool kernel_reads;  // the host writes it
  // A frame or count PLIO of an AI Engine top's ring in the PL kernel.
  std::optional<HostRing> ring;
};

// An AI Engine task's async_mmap port and its channels. Unused
// channels have empty names.
struct MemoryCrossing {
  uint32_t param;  // the parameter's index
  std::string read_requests;
  std::string read_data;
  std::string write_requests;  // each followed by its data
  std::string write_responses;
};

// One entry in the compiler's preorder plan, starting with the top body.
struct HostTask {
  FrtTaskKind kind;
  std::string name;  // local instance name of an inline body
  uint32_t invokes;  // number of immediate calls in that body
  std::vector<MemoryCrossing> memories;
  std::vector<std::string> streams =
      {};  // PLIO per stream slot, empty for internal channels
};

// How an instance that runs only the design's AI Engine graph meets the
// host's software tasks (see `kernel_launch::execute`).
enum class AieSimulation {
  kNone,    // not an AI Engine simulator
  kLive,    // relays every stream while the simulator runs
  kReplay,  // replays a finished software run of the whole design
};

// Thin RAII handle over the Rust `frt_instance_*` C ABI. Argument lowering is
// performed once by tapa-lib's accessors, which call the three `Set*Arg`
// methods directly; there is no additional templated marshalling layer here.
class Instance {
 public:
  explicit Instance(const std::string& bitstream);
  Instance(Instance&&) noexcept;
  Instance& operator=(Instance&&) noexcept;
  ~Instance();

  // Copies `size` bytes from `data` as a scalar argument at `index`.
  void SetScalarArg(int index, const void* data, size_t size);
  // Passes a buffer of `bytes` bytes at `ptr`; `access` states what the
  // kernel does with it, which is what decides the transfers.
  void SetBufferArg(int index, const void* ptr, size_t bytes,
                    BufferAccess access);
  // Keep the bound queue alive and publish completion to its host peer.
  void SetStreamArg(int index, std::shared_ptr<type_erased_queue> queue);
  // The queue currently bound to this port, including a replay copy.
  std::shared_ptr<type_erased_queue> StreamArg(const HostStream& port) const;
  // The stream arguments the host binds, in argument order; none on
  // hardware.
  const std::vector<HostStream>& HostStreams() const;
  // Empty for an instance without a hybrid execution plan.
  const std::vector<HostTask>& HostTasks() const;
  // How the instance meets the host's software tasks if it runs only the
  // design's AI Engine graph. Live, the host runs every task off the
  // graph's side in software and closes each stream the instance reads
  // once its software producer returns; replaying, the host runs the whole
  // design in software and binds a copy of each stream, closed once the
  // software run ends.
  AieSimulation SimulatesAie() const;

  void WriteToDevice();
  void ReadFromDevice();
  void Exec();
  void Finish();
  void Kill();
  bool IsFinished() const;

  int64_t ComputeTimeNanoSeconds() const;

 private:
  struct Impl;
  std::unique_ptr<Impl> impl_;
};

}  // namespace frt
}  // namespace internal
}  // namespace tapa
