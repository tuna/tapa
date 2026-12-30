// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#include "tapa/host/stream.h"

#include <climits>
#include <cstdlib>

#include <array>
#include <iomanip>
#include <limits>
#include <memory>
#include <string>
#include <string_view>

#include <glog/logging.h>

namespace tapa {
namespace internal {

constexpr char kLeftoverLogCountEnvVar[] = "TAPA_STREAM_LEFTOVER_LOG_COUNT";

int type_erased_queue::begin_leftover_report() const {
  LOG(WARNING)
      << "channel '" << name
      << "' destroyed with leftover elements; hardware behavior may be "
         "unexpected in consecutive invocations";
  constexpr int kDefault = 10;
  if (const char* env = getenv(kLeftoverLogCountEnvVar); env != nullptr) {
    // Some supported libstdc++ versions lack integer from_chars. Accept
    // only decimal digits, with no sign, whitespace, trailing text or overflow.
    int n = 0;
    for (char c : std::string_view(env)) {
      const int digit = c - '0';
      if (digit < 0 || digit > 9 || n > (INT_MAX - digit) / 10) {
        n = 0;
        break;
      }
      n = n * 10 + digit;
    }
    if (n > 0) return n;
    LOG(ERROR) << "invalid " << kLeftoverLogCountEnvVar << " value '" << env
               << "'; expected a positive integer, logging up to " << kDefault;
  }
  return kDefault;
}

void type_erased_queue::report_truncated() {
  LOG(WARNING) << "Set " << kLeftoverLogCountEnvVar << " to log more leftovers";
}

shared_queue_storage::shared_queue_storage(uint64_t depth, uint32_t bytes) {
  CHECK_LE(depth, std::numeric_limits<uint32_t>::max())
      << "a stream of depth " << depth
      << " is deeper than a shared-memory queue holds";
  std::array<char, 4096> path_buf;
  handle.reset(frt_shmq_create(static_cast<uint32_t>(depth), bytes,
                               path_buf.data(), path_buf.size()));
  CHECK(handle != nullptr) << "failed to create shared-memory stream";
  path = path_buf.data();
}

std::unique_ptr<type_erased_queue::LogContext>
type_erased_queue::LogContext::New(std::string_view name) {
  if (name.empty()) return nullptr;

  const char* debug_stream_dir = getenv("TAPA_STREAM_LOG_DIR");
  if (debug_stream_dir == nullptr) return nullptr;

  const std::string_view dir(debug_stream_dir);
  constexpr std::string_view suffix = ".txt";
  std::string file_path;
  file_path.reserve(dir.size() + 1 + name.size() + suffix.size());
  file_path.append(dir).append("/").append(name).append(suffix);
  auto log = std::make_unique<LogContext>();
  log->ofs.open(file_path);
  if (log->ofs.fail()) {
    LOG(ERROR) << "failed to log channel '" << name << "' in '" << file_path
               << "'";
    return nullptr;
  }

  LOG(INFO) << "channel '" << name << "' is logged in '" << file_path << "'";
  return log;
}

const std::string& type_erased_queue::get_name() const { return this->name; }
void type_erased_queue::set_name(const std::string& name) { this->name = name; }

type_erased_queue::type_erased_queue(const std::string& name,
                                     const std::string& log_name)
    : name(name), log(LogContext::New(log_name)) {}

// Log the record in place so a copy cannot change it or lose its padding.
void log_record(std::ostream& os, const volatile void* data, size_t size) {
  const auto* bytes = static_cast<const volatile unsigned char*>(data);
  const auto flags = os.flags();
  os << "0x" << std::hex;
  for (size_t i = 0; i < size; ++i)
    os << std::setfill('0') << std::setw(2) << static_cast<unsigned>(bytes[i]);
  os.flags(flags);
}

}  // namespace internal
}  // namespace tapa
