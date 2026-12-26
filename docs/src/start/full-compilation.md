<a id="full-fpga-compilation"></a>

# Compile for an FPGA

Take the [working vector addition program](first-run.md) from a CPU check
to an RTL simulation, then decide whether to build a bitstream. The first
two stages need vendor tools but no card.

<a id="when-to-use-this"></a>

## What you need

Continue in `vadd/` with `vadd.cpp`, `vadd.h` and the `./vadd` host
executable. This example targets an Alveo U55C. For another platform,
use the matching platform identifier from your installation. For an
[Alveo V80](#v80-slash-path) or [AI Engine](../howto/aie.md) design,
follow the device-specific path.

Source your Vitis environment (2022.2 or newer) in this shell and check
that the platform and RTL simulator are available.

```bash
command -v v++ vivado xsim
platforminfo -l
```

## Stage 1 — Synthesize to RTL

```bash
tapa compile \
  --top VecAdd \
  --platform xilinx_u55c_gen3x16_xdma_3_202210_1 \
  --clock-period 3.33 \
  -f vadd.cpp \
  -o vecadd.xo
```

Pass only the kernel source with `-f`. `--top` selects the task whose
children form the design. `--platform` supplies the part and records the
board target for linking. `3.33` is a requested clock period in nanoseconds.

`tapa compile` analyzes the graph, synthesizes each task and packages the RTL.
Check for `vecadd.xo` and the [reports](../reference/output-files.md)
in `work.out/report.json` and `work.out/report.yaml`. The HLS estimates
can change after placement and routing.

- **Only need an RTL check?** Without a platform, substitute
  `--part-num xcu55c-fsvh2892-2L-e`. To link later, rebuild with
  `--platform`.
- **Need placement constraints?** Follow the [floorplanning guide](../howto/floorplan.md)
  for the separate stages. The shortcut skips floorplanning.

## Stage 2 — Fast hardware simulation

Run the same host with the packaged RTL. The host forwards the path to
`tapa::invoke` and checks the result as before.

```bash
./vadd --bitstream=vecadd.xo 1000
```

Look for `PASS!` and exit status zero. This exercises generated RTL with
models for external memory and interconnect. You can stop here to iterate
on the kernel. A mismatch after a successful CPU run is a reason to
[debug cosimulation](../troubleshoot/cosim-issues.md) before linking.

The default backend uses Vivado xsim. For Verilator 5.044+ use
`./vadd --bitstream=vecadd.xo -cosim_simulator verilator 1000`.
See [fast RTL cosimulation](../howto/fast-cosim.md) for setup and limitations.

## Stage 3 — Link to xclbin

Run this step for a hardware build with the platform installed.
Allow several hours for implementation.

```bash
tapa link --package vecadd.xo -o vecadd.xclbin
```

`tapa link` calls `v++ --link` using the package's kernel and platform.
Check the link report and the resulting `vecadd.xclbin`. A
[platform compatibility error](../troubleshoot/common-errors.md) means
you need a platform your Vitis release accepts.

For platform-level simulation of this programmable-logic kernel,
[build for hardware emulation](../howto/vitis-cosim.md) instead.
Embedded designs with AI Engine tasks have a separate
[`tapa link --sim` flow](../howto/aie.md#hardware-emulation).

## Stage 4 — On-board execution

On the machine with the matching card and XRT installed, use the host and
the hardware bitstream. Make sure the XRT environment is set up.

```bash
./vadd --bitstream=vecadd.xclbin 1000
```

Check for `PASS!`. To select a specific card or supply a connectivity file,
see [run on an Alveo board](../howto/build-and-run.md).

## V80 SLASH path

The V80 packages a `.zip` and links a `.vbin`. Check the
[SLASH prerequisites](../howto/v80.md#prerequisites) and save the example
[`v80.cfg`](https://github.com/tuna/tapa/blob/main/tests/apps/vadd/v80.cfg)
next to `vadd.cpp` before running this separate flow.

```bash
tapa -w work analyze --top VecAdd --input vadd.cpp --target xilinx-slash
tapa -w work synth --platform slash_v80_service
tapa -w work floorplan --connectivity v80.cfg
tapa -w work pack --output vecadd.zip
tapa -w work link --package vecadd.zip \
  --connectivity v80.cfg --floorplan-xdc work/floorplan.xdc \
  --output vecadd.vbin
```

The service and compute shells default to 3.33 ns. Check the achieved
frequency recorded in the package if routing misses the requested clock.
The [V80 guide](../howto/v80.md) covers shell-specific memory banks and
running the result with VRT.

## Next step

Explore [how the task graph works](../concepts/programming-model.md) or
[read the timing and area reports](../howto/performance-tuning.md).
