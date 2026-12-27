# Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
# All rights reserved. The contributor(s) of this file has/have agreed to the
# RapidStream Contributor License Agreement.

load ../../simulate

@test "apps/vadd: tapa c simulation passes" {
  run_host
}

@test "apps/vadd: tapa generates an xo file and its simulation passes" {
  run_xo VecAdd 1000
}
