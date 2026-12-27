// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include <string>

#include "tapa/base/stream.h"
#include "tapa/stub/logging.h"

namespace tapa {
namespace internal {

std::string instance_path(const char*);
std::string binding_log_prefix();
std::string join_path(const std::string&, const std::string&);
extern thread_local bool task_cancelled;

// Only the simulation queue is absent in analysis.
template <typename T>
class base_queue {
 public:
  bool poll_blocked(bool) const;
  void check_wait(bool) const;
  void wait_for_space() const;
  elem_t<T> front() const;
  elem_t<T> pop();
  void push(const elem_t<T>&);
  void close();
  const std::string& get_name() const;
  void set_name(const std::string&);
  void acquire_frame(bool);
  void release_frame(bool);
};

}  // namespace internal
}  // namespace tapa

#include "tapa/base/stream_view.h"
