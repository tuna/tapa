#pragma once

#include <cstdint>
#include <type_traits>
#include <utility>
#include <vector>

// The host and parser must accept the same memory handles, including a
// writable view passed to a read-only helper. Analysis also folds constants
// such as sizeof(mmaps<T, S>) in child task arguments.
namespace tapa {

template <typename T, int N>
struct vec_t;

namespace internal {
template <typename, typename, typename>
struct accessor;

// A const (or volatile) pointer addresses equally qualified vector objects.
template <typename T, int N, typename V = vec_t<std::remove_cv_t<T>, N>,
          typename C = std::conditional_t<std::is_const<T>::value, const V, V>>
using mmap_vector =
    std::conditional_t<std::is_volatile<T>::value, volatile C, C>;
}  // namespace internal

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

  /// Groups N elements at a time. Preserves element qualifiers on the vector.
  template <uint64_t N>
  auto vectorized() const {
    return reinterpret<internal::mmap_vector<T, N>>();
  }

  /// Reinterprets element type as @c U. Both @c T and @c U must have standard
  /// layout; pointer must be properly aligned.
  template <typename U>
  mmap<U> reinterpret() const {
    static_assert(
        std::is_standard_layout<T>::value && std::is_standard_layout<U>::value,
        "both mmap element types must have standard layout");
    return {reinterpret_cast<U*>(get()), reinterpret_size<U>()};
  }

 private:
  template <typename U>
  uint64_t reinterpret_size() const;

 protected:
  T* ptr_;
  uint64_t size_;
};

/// An array of @c tapa::mmap.
template <typename T, uint64_t S>
class mmaps {
 protected:
  std::vector<mmap<T>> mmaps_;

 public:
  template <typename PtrContainer, typename SizeContainer>
  mmaps(const PtrContainer& pointers, const SizeContainer& sizes) : mmaps() {
    for (uint64_t i = 0; i < S; ++i) {
      mmaps_.emplace_back(pointers[i], sizes[i]);
    }
  }

  // Copy a memory array through its base, including a tagged host view.
  // The container constructor would restart it at the first region.
  template <typename Container,
            typename = std::enable_if_t<
                !std::is_convertible<Container*, const mmaps*>::value>>
  explicit mmaps(Container& container) : mmaps() {
    for (uint64_t i = 0; i < S; ++i) {
      mmaps_.emplace_back(container[i]);
    }
  }

  mmap<T>& operator[](uint64_t idx) { return mmaps_[idx]; }
  const mmap<T>& operator[](uint64_t idx) const { return mmaps_[idx]; }

  template <uint64_t offset, uint64_t length>
  mmaps<T, length> slice() const {
    static_assert(offset <= S && length <= S - offset, "invalid slice");
    mmaps<T, length> result;
    const auto first = mmaps_.begin() + offset;
    result.mmaps_.assign(first, first + length);
    return result;
  }

  /// Groups N elements at a time in each region.
  template <uint64_t N>
  auto vectorized() const {
    return reinterpret<internal::mmap_vector<T, N>>();
  }

  /// Reinterprets each element type as @c U.
  template <typename U>
  mmaps<U, S> reinterpret() const {
    mmaps<U, S> result;
    for (const auto& region : mmaps_) {
      result.mmaps_.push_back(region.template reinterpret<U>());
    }
    return result;
  }

 private:
  // Views build their destination directly, with a fresh invocation cursor.
  template <typename U, uint64_t N>
  friend class mmaps;
  mmaps() { mmaps_.reserve(S); }

  template <typename, typename, typename>
  friend struct internal::accessor;

  uint64_t access_pos_ = 0;

  mmap<T> access();
};

template <typename T, int chan_count, int64_t chan_size>
class hmap : public mmap<T> {
 public:
  hmap(const mmap<T>& mem);
};

}  // namespace tapa
