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
class request_ostream {
  using index_arg = int64_t;

 public:
  bool full() const;
  bool try_write(const burst& value);
  void write(const burst& value);

#include "tapa/base/request.inc"
};

}  // namespace internal

template <typename T>
struct async_mmap {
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

template <typename T, uint64_t S>
class mmaps {
 public:
  template <typename PtrContainer, typename SizeContainer>
  mmaps(const PtrContainer& pointers, const SizeContainer& sizes);

  template <typename Container>
  explicit mmaps(Container& container);

  mmap<T>& operator[](uint64_t idx);
  const mmap<T>& operator[](uint64_t idx) const;

  template <uint64_t offset, uint64_t length>
  mmaps<T, length> slice() const;

  template <uint64_t N>
  mmaps<vec_t<T, N>, S> vectorized() const;

  template <typename U>
  mmaps<U, S> reinterpret() const;
};

template <typename T, int chan_count, int64_t chan_size>
class hmap : public mmap<T> {
 public:
  hmap(const mmap<T>& mem);
};

}  // namespace tapa
