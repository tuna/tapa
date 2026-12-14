// Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
// All rights reserved. The contributor(s) of this file has/have agreed to the
// RapidStream Contributor License Agreement.

#pragma once

// `tapa/base/vec.h` uses CHECK_GE/CHECK_LE, so the target's logging must come
// first; `widthof` comes from util.h. The HLS pragmas inside the shared bodies
// are switched on by `TAPA_TARGET_XILINX_HLS_`, which the synthesis flow
// defines on the command line.
#include "tapa/xilinx/hls/logging.h"
#include "tapa/xilinx/hls/util.h"

namespace tapa {
namespace internal {

template <int W, bool S>
struct lane_value<ap_range_ref<W, S>> : lane_value<ap_int_base<W, false>> {};
template <int W, bool S>
struct lane_value<ap_bit_ref<W, S>> : lane_value<bool> {};

// Keep fixed-point overload resolution intact by taking the same bit or
// slice of a private copy. A copied Vitis proxy still aliases its parent.
template <int W, int I, bool S, ap_q_mode Q, ap_o_mode O, int N>
struct lane_value<af_bit_ref<W, I, S, Q, O, N>> : lane_value<bool> {
  using ref = af_bit_ref<W, I, S, Q, O, N>;
  struct snapshot {
    typename ref::ref_type parent;
    ref value;
    explicit snapshot(const ref& r)
        : parent(r.d_bv), value(parent[r.d_index]) {}
  };
};
template <int W, int I, bool S, ap_q_mode Q, ap_o_mode O, int N>
struct lane_value<af_range_ref<W, I, S, Q, O, N>> {
  using type = af_range_ref<W, I, S, Q, O, N>;
  struct snapshot {
    typename type::ref_type parent;
    type value;
    explicit snapshot(const type& r)
        : parent(r.d_bv), value(parent(r.h_index, r.l_index)) {}
  };
};

}  // namespace internal
}  // namespace tapa

#include "tapa/base/vec.h"
