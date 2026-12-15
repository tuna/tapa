// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.

#pragma once

#include <array>
#include <cstddef>
#include <cstdint>
#include <limits>
#include <string>

#include <glog/logging.h>

#include "tapa/host/frt/c_api.h"
#include "tapa/host/frt/types.h"

namespace tapa {
namespace internal {
namespace frt {

template <typename T>
class Stream {
 public:
  // Delegate so ~Stream releases the queue if copying its path throws.
  explicit Stream(uint64_t depth) : Stream() {
    // The queue's depth is 32 bits; a deeper one must not silently wrap.
    CHECK_LE(depth, std::numeric_limits<uint32_t>::max())
        << "a stream of depth " << depth
        << " is deeper than a shared-memory queue holds";
    std::array<char, 4096> path_buf;
    handle_ =
        frt_shmq_create(static_cast<uint32_t>(depth), StreamCodec<T>::kBytes,
                        path_buf.data(), path_buf.size());
    CHECK(handle_ != nullptr) << "failed to create shared-memory stream";
    path_ = path_buf.data();
  }

  ~Stream() { frt_shmq_destroy(handle_); }

  Stream(const Stream&) = delete;
  Stream& operator=(const Stream&) = delete;

  // Shared-memory path used to hand this stream to the FRT C ABI.
  const std::string& path() const { return path_; }

  bool empty() const {
    int ret = frt_shmq_empty(handle_);
    CHECK_GE(ret, 0) << "frt_shmq_empty failed";
    return ret != 0;
  }

  bool full() const {
    int ret = frt_shmq_full(handle_);
    CHECK_GE(ret, 0) << "frt_shmq_full failed";
    return ret != 0;
  }

  void push(const T& val) {
    const auto bytes = StreamCodec<T>::Encode(val);
    CHECK_EQ(
        frt_shmq_push(handle_, reinterpret_cast<const uint8_t*>(bytes.data()),
                      bytes.size()),
        0)
        << "frt_shmq_push failed";
  }

  T pop() { return read(/*consume=*/true); }
  T front() const { return read(/*consume=*/false); }

 private:
  Stream() = default;

  T read(bool consume) const {
    std::array<char, StreamCodec<T>::kBytes> bytes;
    auto* data = reinterpret_cast<uint8_t*>(bytes.data());
    if (consume) {
      CHECK_EQ(frt_shmq_pop(handle_, data, bytes.size()), 0)
          << "frt_shmq_pop failed";
    } else {
      CHECK_EQ(frt_shmq_front(handle_, data, bytes.size()), 0)
          << "frt_shmq_front failed";
    }
    return StreamCodec<T>::Decode(bytes);
  }

  std::string path_;
  void* handle_ = nullptr;
};

}  // namespace frt
}  // namespace internal
}  // namespace tapa
