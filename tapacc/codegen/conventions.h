#ifndef TAPA_CODEGEN_CONVENTIONS_H_
#define TAPA_CODEGEN_CONVENTIONS_H_

#include <cstdint>
#include <map>
#include <optional>
#include <string>
#include <string_view>
#include <vector>

namespace tapa::cc {

// The tapacc <-> tapa-rtl / tapa-ir textual ABI: the exact spellings the
// downstream tools expect in generated code and metadata. Changing any of these
// is a cross-tool break, so they live in one documented place.

// The scalar base-address parameter an mmap lowers to: "<base>_offset".
inline std::string OffsetName(std::string_view base) {
  return std::string(base) + "_offset";
}

// The registers of a top stream argument a device-memory ring carries, all
// after the top's last parameter: "<base>_host_frames" (frames the host has
// moved, written by the host), "<base>_kernel_frames" (frames the kernel has
// moved) and "<base>_ring_shape" (the frame and slot counts), both written
// by the kernel.
inline std::string RingHostFramesName(std::string_view base) {
  return std::string(base) + "_host_frames";
}
inline std::string RingKernelFramesName(std::string_view base) {
  return std::string(base) + "_kernel_frames";
}
inline std::string RingShapeName(std::string_view base) {
  return std::string(base) + "_ring_shape";
}

// The i-th channel of an `mmaps` port as a flat offset parameter:
// "<base>_<i>_offset".
inline std::string ArrayElemOffset(std::string_view base, uint32_t i) {
  return std::string(base) + "_" + std::to_string(i) + "_offset";
}

// The i-th element of an array interface as a C++ subscript: "<base>[<i>]".
inline std::string ArrayNameAt(std::string_view base, uint32_t i) {
  return std::string(base) + "[" + std::to_string(i) + "]";
}

// The internal FIFO member of a stream: "<name>._".
inline std::string FifoVar(std::string_view name) {
  return std::string(name) + "._";
}

// The peek FIFO member of an istream: "<name>._peek".
inline std::string PeekVar(std::string_view name) {
  return std::string(name) + "._peek";
}

// The preprocessor define selecting one task definition in the rewritten
// tree. Graph-key bytes outside the identifier alphabet become underscores;
// ProgramBuilder rejects distinct keys that sanitize to the same define.
inline std::string GuardDefine(std::string define, std::string_view task_key) {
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

// The hard diagnostic for two distinct graph keys selecting one guard after
// sanitization; duplicate sightings of the same key are one fact.
inline std::optional<std::string> TaskGuardCollision(
    const std::vector<std::string>& task_keys) {
  std::map<std::string, std::string> owners;
  for (const std::string& key : task_keys) {
    const std::string guard = TaskGuardDefine(key);
    const auto [owner, inserted] = owners.emplace(guard, key);
    if (!inserted && owner->second != key) {
      return "task keys '" + owner->second + "' and '" + key +
             "' both sanitize to rewritten-tree guard '" + guard + "'";
    }
  }
  return std::nullopt;
}

// Prefix for mangled task names, so an emitted symbol never starts with '_'
// (which Vitis rejects).
inline constexpr std::string_view kMangledPrefix = "tapa_mangled";

}  // namespace tapa::cc

#endif  // TAPA_CODEGEN_CONVENTIONS_H_
