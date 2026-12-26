#ifndef TAPA_CODEGEN_CONVENTIONS_H_
#define TAPA_CODEGEN_CONVENTIONS_H_

#include <cstdint>
#include <map>
#include <optional>
#include <string>
#include <string_view>

namespace tapa::cc {

// The tapacc <-> tapa-rtl / tapa-ir textual ABI: the exact spellings the
// downstream tools expect in generated code and metadata. Changing any of these
// is a cross-tool break, so they live in one documented place.

// Build the short suffix first so long identifiers need one allocation.
inline std::string WithSuffix(std::string_view base, std::string suffix) {
  suffix.insert(0, base);
  return suffix;
}

// The scalar base-address parameter an mmap lowers to: "<base>_offset".
inline std::string OffsetName(std::string_view base) {
  return WithSuffix(base, "_offset");
}

// The registers of a top stream argument a device-memory ring carries, all
// after the top's last parameter: "<base>_host_frames" (frames the host has
// moved, written by the host), "<base>_kernel_frames" (frames the kernel has
// moved) and "<base>_ring_shape" (the frame and slot counts), both written
// by the kernel.
inline std::string RingHostFramesName(std::string_view base) {
  return WithSuffix(base, "_host_frames");
}
inline std::string RingKernelFramesName(std::string_view base) {
  return WithSuffix(base, "_kernel_frames");
}
inline std::string RingShapeName(std::string_view base) {
  return WithSuffix(base, "_ring_shape");
}

// The i-th channel of an array interface at the kernel boundary.
inline std::string ArrayElemName(std::string_view base, uint32_t i) {
  return WithSuffix(base, "_" + std::to_string(i));
}

// The i-th element of an array interface as a C++ subscript: "<base>[<i>]".
inline std::string ArrayNameAt(std::string_view base, uint32_t i) {
  return WithSuffix(base, "[" + std::to_string(i) + "]");
}

// The internal FIFO member of a stream: "<name>._".
inline std::string FifoVar(std::string_view name) {
  return WithSuffix(name, "._");
}

// The peek FIFO member of an istream: "<name>._peek".
inline std::string PeekVar(std::string_view name) {
  return WithSuffix(name, "._peek");
}

// The preprocessor define selecting one task definition in the rewritten
// tree. Graph-key bytes outside the identifier alphabet become underscores;
// ProgramBuilder rejects distinct keys that sanitize to the same define.
inline std::string GuardDefine(std::string define, std::string_view task_key) {
  define.reserve(define.size() + task_key.size());
  for (const unsigned char c : task_key) {
    const bool safe = (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') ||
                      (c >= '0' && c <= '9') || c == '_';
    define.push_back(safe ? static_cast<char>(c) : '_');
  }
  return define;
}

inline std::string TaskGuardDefine(std::string_view task_key) {
  return GuardDefine("TAPA_TASK_DEF_", task_key);
}

// The guard of the PL kernel an AI Engine top gets where only PL drives its
// graph (a VCK5000): the top's HLS stub, its frame arguments rings.
inline std::string PlKernelGuardDefine(std::string_view task_key) {
  return GuardDefine("TAPA_PL_KERNEL_", task_key);
}

// Reservations keep generated names distinct. Only discovered tasks
// claim a guard. Their names stay stable throughout the merge.
using TaskGuards = std::map<std::string, std::optional<std::string_view>>;

inline std::optional<std::string> TaskGuardCollision(TaskGuards& guards,
                                                     std::string_view key) {
  const std::string guard = TaskGuardDefine(key);
  auto& owner = guards[guard];
  if (owner && *owner != key)
    return "task keys '" + std::string(*owner) + "' and '" + std::string(key) +
           "' both sanitize to rewritten-tree guard '" + guard + "'";
  owner = key;
  return std::nullopt;
}

// Prefix for mangled task names, so an emitted symbol never starts with '_'
// (which Vitis rejects).
inline constexpr std::string_view kMangledPrefix = "tapa_mangled";

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_CONVENTIONS_H_
