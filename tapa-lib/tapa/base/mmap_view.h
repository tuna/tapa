#pragma once

#include <cstdint>
#include <type_traits>
#include <utility>

// The host and parser must accept the same memory handles, including a
// writable view passed to a read-only helper. HLS uses a plain pointer.
namespace tapa {

template <typename T, int N>
struct vec_t;

/// Defines a view of a piece of consecutive memory with synchronous random
/// accesses.
template <typename T>
class mmap {
 public:
  /// Constructs a @c tapa::mmap with unknown size.
  explicit mmap(T* ptr) : ptr_{ptr}, size_{0} {}

  /// Constructs a @c tapa::mmap with the given element count @c size.
  mmap(T* ptr, uint64_t size) : ptr_{ptr}, size_{size} {}

  /// Constructs a @c tapa::mmap from a container implementing @c data()/@c
  /// size().
  template <typename Container,
            typename = decltype(mmap{std::declval<Container&>().data(),
                                     std::declval<Container&>().size()})>
  explicit mmap(Container& container)
      : mmap{container.data(), container.size()} {}

  /// The same memory, read-only, as a `U*` converts to a `const U*`.
  template <typename U, typename std::enable_if<std::is_same<T, const U>::value,
                                                int>::type = 0>
  mmap(const mmap<U>& other)  // NOLINT
      : ptr_{other.data()}, size_{other.size()} {}

  /// Implicitly casts to a raw pointer.
  operator T*() const { return ptr_; }

  mmap& operator++() {
    ++ptr_;
    return *this;
  }
  mmap& operator--() {
    --ptr_;
    return *this;
  }
  mmap operator++(int) { return mmap(ptr_++, size_); }
  mmap operator--(int) { return mmap(ptr_--, size_); }

  T* data() const { return ptr_; }
  T* get() const { return ptr_; }
  uint64_t size() const { return size_; }

  /// Reinterprets as @c mmap<vec_t<T,N>>. Size must be a multiple of @c N.
  template <uint64_t N>
  mmap<vec_t<T, N>> vectorized() const {
    return reinterpret<vec_t<T, N>>();
  }

  /// Reinterprets element type as @c U. Both @c T and @c U must have standard
  /// layout; pointer must be properly aligned.
  template <typename U>
  mmap<U> reinterpret() const;

 protected:
  T* ptr_;
  uint64_t size_;
};

}  // namespace tapa
