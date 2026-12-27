# The C simulation and cosimulation can run independently or in parallel.
# Build once per design, before either test can run the host.
host_src="${BATS_TEST_DIRNAME##*/}-host.cpp"
kernel_src="${BATS_TEST_DIRNAME##*/}.cpp"

setup_file() {
  cd "$BATS_TEST_DIRNAME"
  tapa g++ "$host_src" "$kernel_src" -o "$BATS_FILE_TMPDIR/host"
  [[ -x "$BATS_FILE_TMPDIR/host" ]]
}

setup() {
  cd "$BATS_TEST_DIRNAME"
}

run_host() {
  "$BATS_FILE_TMPDIR/host" "$@"
}

compile_kernel() {
  local compiler="$1" top="$2" bitstream="$3"
  shift 3
  "$compiler" -w "$BATS_TEST_TMPDIR/work" compile --jobs 2 \
    --platform xilinx_u250_gen3x16_xdma_4_1_202210_1 \
    -f "$kernel_src" -t "$top" "$@" -o "$bitstream"
  [[ -f "$bitstream" ]]
}

run_xo() {
  local bitstream="$BATS_TEST_TMPDIR/kernel.xo"
  compile_kernel "$TAPA_HOME/usr/bin/tapa" "$1" "$bitstream"
  shift
  run_host --bitstream "$bitstream" "$@"
}
