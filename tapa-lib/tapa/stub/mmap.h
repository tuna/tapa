// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include <cstddef>

#include "tapa/base/mmap.h"
#include "tapa/base/mmap_view.h"
#include "tapa/stub/stream.h"
#include "tapa/stub/vec.h"

namespace tapa {

namespace internal {

// An address channel of an async_mmap: an element index or a burst.
class request_ostream : public ostream<burst> {
  using index_arg = int64_t;

 public:
  explicit request_ostream(const ostream<burst>&);
  bool try_write(const burst& value);
  void write(const burst& value);

#include "tapa/base/request.inc"
};

}  // namespace internal

template <typename T>
class async_mmap {
  mmap<T> buffer_;

 public:
  using addr_t = int64_t;
  using resp_t = uint8_t;

  internal::request_ostream read_addr;
  istream<T> read_data;
  internal::request_ostream write_addr;
  ostream<T> write_data;
  istream<resp_t> write_resp;

  void operator()();
  static async_mmap schedule(mmap<T> mem);

 private:
  explicit async_mmap(const mmap<T>& mem);
};

}  // namespace tapa
