// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

#include "tapa/base/stream.h"

#include <cstddef>
#include <cstdint>

namespace tapa {

template <typename T>
class istream {
  // As on every target, a stream needs its element type complete, so tapacc
  // sees it complete even where a task only moves it in bulk.
  static_assert(sizeof(T) > 0, "a stream element must be a complete type");

 public:
  bool empty() const;
  bool try_eot(bool& is_eot) const;
  bool eot(bool& is_success) const;
  bool try_peek(T& value) const;
  T peek(bool& is_success) const;
  T peek(std::nullptr_t) const;
  T peek(bool& is_success, bool& is_eot) const;
  bool try_read(T& value);
  T read();
  istream& operator>>(T& value);
  T read(bool& is_success);
  T read(std::nullptr_t);
  template <typename U>
  void read(U* dst, int n);
  bool try_open();
  void open();
};

template <typename T>
class ostream {
  // As on every target, a stream needs its element type complete, so tapacc
  // sees it complete even where a task only moves it in bulk.
  static_assert(sizeof(T) > 0, "a stream element must be a complete type");

 public:
  bool full() const;
  bool try_write(const T& value);
  void write(const T& value);
  ostream& operator<<(const T& value);
  template <typename U>
  void write(const U* src, int n);
  bool try_close();
  void close();
};

template <typename T, uint64_t N>
class iframes {
  static_assert(sizeof(T) > 0, "a stream element must be a complete type");

 public:
  class view {
   public:
    view(view&&) noexcept;
    const T& operator[](int i) const;
    void release();
  };
  view acquire();
};

template <typename T, uint64_t N>
class oframes {
  static_assert(sizeof(T) > 0, "a stream element must be a complete type");

 public:
  class view {
   public:
    view(view&&) noexcept;
    class slot {
     public:
      slot() = default;
      slot(const slot&) = default;
      slot& operator=(const slot&) = delete;
      const T& operator=(const T& value);
    };
    slot operator[](int i);
    void release();
  };
  view acquire();
};

template <typename T, uint64_t N = kStreamDefaultDepth,
          uint64_t SimulationDepth = N>
class stream : public istream<T>, public ostream<T> {
 public:
  constexpr static uint64_t depth = N;
  stream();
  template <size_t S>
  stream(const char (&name)[S]);
};

template <typename T, uint64_t S>
class istreams {
 public:
  constexpr static uint64_t length = S;
  istream<T> operator[](int pos) const;
};

template <typename T, uint64_t S>
class ostreams {
 public:
  constexpr static uint64_t length = S;
  ostream<T> operator[](int pos) const;
};

template <typename T, uint64_t S, uint64_t N = kStreamDefaultDepth,
          uint64_t SimulationDepth = N>
class streams : public istreams<T, S>, public ostreams<T, S> {
 public:
  constexpr static uint64_t length = S;
  constexpr static uint64_t depth = N;
  streams();
  template <size_t name_length>
  streams(const char (&name)[name_length]);
  stream<T, N> operator[](int pos) const;
};

}  // namespace tapa
