# Copyright (c) 2024 RapidStream Design Automation, Inc. and contributors.
# All rights reserved. The contributor(s) of this file has/have agreed to the
# RapidStream Contributor License Agreement.

load ../../simulate

@test "apps/graph: tapa c simulation passes" {
  run_host graph.txt
}

@test "apps/graph: tapa generates an xo file and its simulation passes" {
  run_xo Graph graph.txt
}
