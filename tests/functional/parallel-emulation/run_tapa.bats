# Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
# All rights reserved. The contributor(s) of this file has/have agreed to the
# RapidStream Contributor License Agreement.

load ../../simulate
host_src=../../apps/cannon/cannon-host.cpp
kernel_src=cannon.cpp

@test "functional/parallel-emulation: tapa c simulation passes" {
  run_host
}

@test "functional/parallel-emulation: tapa generates a zip file and its simulation passes" {
  local bitstream="$BATS_TEST_TMPDIR/element.zip"
  compile_kernel tapa ProcElem "$bitstream" --target xilinx-hls
  run_host --proc_elem_bitstream "$bitstream"
}
