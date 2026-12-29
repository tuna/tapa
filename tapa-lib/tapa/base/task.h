// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

namespace tapa {

namespace internal {
enum class InvokeMode {
  kJoin = 0,
  kDetach = -1,
};

template <bool Selected = false>
inline void discarded_branch() {
  static_assert(
      Selected,
      "if constexpr selected a branch discarded during TAPA analysis");
}

template <int Expected, int Actual>
constexpr int checked_stream_selector() {
  static_assert(Actual == Expected,
                "stream selector changed since TAPA analysis");
  return Actual;
}
}  // namespace internal

inline constexpr auto join = internal::InvokeMode::kJoin;
inline constexpr auto detach = internal::InvokeMode::kDetach;

struct seq {
  seq() = default;
  seq(const seq&) = delete;
  seq(seq&&) = delete;
  seq& operator=(const seq&) = delete;
  seq& operator=(seq&&) = delete;
  int pos = 0;
};

}  // namespace tapa
