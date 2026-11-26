// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#include "tapa/host/stream.h"

#include <charconv>
#include <cstdlib>

#include <memory>
#include <string>
#include <string_view>

#include <glog/logging.h>

#include "tapa/host/private_util.h"

namespace tapa {
namespace internal {
namespace {

constexpr char kLeftoverLogCountEnvVar[] = "TAPA_STREAM_LEFTOVER_LOG_COUNT";

int GetLeftoverLogCount() {
  constexpr int kDefault = 10;
  if (const char* env = getenv(kLeftoverLogCountEnvVar); env != nullptr) {
    const std::string_view value(env);
    int n = 0;
    const auto [end, error] =
        std::from_chars(value.data(), value.data() + value.size(), n);
    if (error == std::errc{} && end == value.data() + value.size() && n > 0) {
      return n;
    }
    LOG(ERROR) << "invalid " << kLeftoverLogCountEnvVar << " value '" << env
               << "'; expected a positive integer, logging up to " << kDefault;
  }
  return kDefault;
}

}  // namespace

std::unique_ptr<type_erased_queue::LogContext>
type_erased_queue::LogContext::New(std::string_view name) {
  if (name.empty()) return nullptr;

  const char* debug_stream_dir = getenv("TAPA_STREAM_LOG_DIR");
  if (debug_stream_dir == nullptr) return nullptr;

  const std::string file_path = StrCat({debug_stream_dir, "/", name, ".txt"});
  std::ofstream ofs(file_path);
  if (ofs.fail()) {
    LOG(ERROR) << "failed to log channel '" << name << "' in '" << file_path
               << "'";
    return nullptr;
  }

  LOG(INFO) << "channel '" << name << "' is logged in '" << file_path << "'";
  auto log_context = std::make_unique<type_erased_queue::LogContext>();
  log_context->ofs = std::move(ofs);
  return log_context;
}

const std::string& type_erased_queue::get_name() const { return this->name; }
void type_erased_queue::set_name(const std::string& name) { this->name = name; }

type_erased_queue::type_erased_queue(const std::string& name,
                                     const std::string& log_name)
    : name(name), log(LogContext::New(log_name)) {}

void type_erased_queue::check_leftover() {
  if (!this->empty()) {
    LOG(WARNING)
        << "channel '" << this->name
        << "' destroyed with leftover elements; hardware behavior may be "
           "unexpected in consecutive invocations";
    this->log_leftovers(GetLeftoverLogCount());
    if (!this->empty()) {
      LOG(WARNING) << "Set " << kLeftoverLogCountEnvVar
                   << " to log more leftovers";
    }
  }
}

}  // namespace internal
}  // namespace tapa
