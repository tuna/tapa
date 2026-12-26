<a id="build--run-on-board"></a>

# Run on an Alveo board

Link a tested kernel for a U-series card and use XRT to run it. This
guide uses the Alveo U55C. For the V80, follow the [SLASH guide](v80.md).
That path uses a `.vbin` package and the VRT runtime.

## What you need

- **Build host** — Linux, Vitis, a compatible platform, the
  [vector addition kernel and host](../start/first-run.md) and enough
  time for implementation. A full link can take hours.
- **Execution host** — a matching Alveo card, XRT, the TAPA runtime, and
  a host binary built for the system. Source the XRT environment.
- **Baseline** — the same input should pass
  [software simulation](software-simulation.md) and
  [fast RTL cosimulation](fast-cosim.md).

The two hosts can be different machines. The
[remote build guide](remote-execution.md) explains which files return
to your workstation.

## Stage 1. Compile the kernel with TAPA

If you already have `vecadd.xo` from a [platform build](../start/full-compilation.md),
reuse it. Otherwise check `platforminfo -l` and use the matching
platform identifier in this command.

```bash
platform=xilinx_u55c_gen3x16_xdma_3_202210_1
tapa -w work.out compile --top VecAdd \
  --platform "$platform" --clock-period 3.33 \
  -f vadd.cpp -o vecadd.xo
./vadd --bitstream=vecadd.xo 1000
```

Check for `PASS!` before starting a link. The clock period is a synthesis
target in nanoseconds. A part-only package lacks the platform needed
for the link.

## Stage 2. Link into an FPGA bitstream

```bash
tapa -w work.out link --package vecadd.xo -o vecadd.xclbin
```

`tapa link` reads the kernel and platform from the package and runs
`v++ --link`. Inspect the implementation report and the resulting
`vecadd.xclbin`. Use a different name for any
[hardware emulation build](vitis-cosim.md).

| If your design uses… | Add to `link` |
|---|---|
| Explicit memory bank assignments | `--connectivity connectivity.ini` |
| A TAPA floorplan | [The staged connectivity file and XDC](floorplan.md#package-and-validate) from the same build |
| An override to the synthesized clock | `--clock-mhz` with the requested frequency in MHz |

## Stage 3. Execute on the FPGA

On the execution host, run the same application with the hardware image.
Use the same vector length so you can compare the check with simulation.

```bash
./vadd --bitstream=vecadd.xclbin 1000
```

On a machine with multiple cards, the runtime tries them in index order
until one accepts the image. To select one explicitly, add
`-xocl_bdf=<BDF>` with its PCIe address. Check that a previous emulation
session has left no `XCL_EMULATION_MODE` override in this shell.

## Expected output

Look for the host's `kernel time` line and `PASS!`. XRT can print
additional messages. A timing number alone tells you nothing about
whether the result matched.

## Validation

Confirm the expected card loaded the image, the host completed its
comparison and the process exited with status zero. For performance
measurements, repeat at the intended input size and
[check the bottleneck](performance-tuning.md).

## If something goes wrong

| Observation | Action |
|---|---|
| Platform unavailable during link | Match the installed platform and Vitis release, then rebuild the XO for that platform. |
| XRT cannot load the image | Check card selection, XRT setup and the shell targeted by the build. |
| XRT reports an unaligned host pointer | Consider [page-aligned host buffers](../concepts/mmap.md#aligned-allocator) to avoid an extra copy. |
| The host sees incorrect results | Check buffer transfer directions and compare with the same input in [hardware emulation](vitis-cosim.md). |

For specific diagnostics, see [common errors](../troubleshoot/common-errors.md).
