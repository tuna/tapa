# Output Files

TAPA writes a final RTL archive and, by default, keeps intermediate results in
`work.out/`. Use the same work directory for every stage of one design; use a
different directory for independent designs.

## Final artifacts

The `--target` selected during analysis determines the output format.

### `xilinx-vitis` (default)

`tapa pack` produces an `.xo` file. Use it for fast cosimulation or run
`tapa link --package <name>.xo` on it to build an `.xclbin` bitstream. For
an AI Engine design, pack also writes `<name>.libadf.a` and `<name>.aie.cfg`
next to the XO, and `tapa link` links and packages all three. A VCK5000 build
also writes `<name>.aie_control.xo`, a PL kernel that controls the AI Engine
graph through two PLIOs of its own; link includes it in the same hardware
image. Repacking the same XO clears only these three sidecar paths,
including symbolic links, even when the new design needs none. If the XO
is a symbolic link, pack and link use the sidecars next to the requested
link name. Pack rejects a link through any of its own sidecars so clearing
them cannot break the XO.

For a Versal hardware link from an XO, the hardware archive is
`<work-dir>/link/artifacts/<name>.xsa`, where `<name>` is the output
xclbin's stem. Keep it with the graph to generate the
[VCK190 boot files](../howto/aie.md#vck190-boot-files).

A design whose top runs on the AI Engine has no PL kernel, so `tapa pack`
writes a `.zip` instead: `tapa.json`, the graph as `libadf.a`, and
`arguments.json`, the top's stream arguments, which `tapa link` records in
the xclbin for the runtime. Link writes `<name>.xsa` beside the `.xclbin`.
It checks that each stage produced its file before running the next one.
Link extracts the two inputs and builds `packaged.xclbin` in
`<work-dir>/link/`. If any of those names would overwrite the source ZIP or
an existing file passed with `--connectivity` or `--floorplan-xdc`, link
uses a private subdirectory. A graph-only link does not apply the PL
configuration or constraints. If the requested output itself is named
`<work-dir>/link/packaged.xclbin`, only the intermediate moves.
On a VCK5000 such a top gets a PL kernel TAPA builds for its rings, so pack
writes an `.xo` and its sidecars as above.

For [embedded AI Engine hardware emulation](../howto/aie.md#hardware-emulation),
`tapa link --sim` leaves the `.xsa` beside the `.xclbin` for both kinds of
package. The two files share the output stem, for example
`vadd.hw_emu.xsa` and `vadd.hw_emu.xclbin`.

`tapa compile --aie-sim` writes a directory at `--output` instead: the AI
Engine graph compiled for the simulator, and `manifest.json`, which tells
the runtime how the host's arguments and streams reach it. The manifest
lists each runtime parameter's host argument index and name in the order
the graph reads them, including repeated uses of the same argument. Stream
element, beat, and transfer sizes count 32-bit words and must be positive.
The host executable takes the directory as `--bitstream`. See [AI Engine
Tasks](../howto/aie.md).

### `xilinx-slash`

`tapa pack` produces a `.zip` package for SLASH linking and fast
cosimulation. A typical archive contains:

```text
work.zip
├── impl/ip/                 # packaged IP directory (component.xml, HDL, xgui)
├── hls_data.json            # register map and ABI metadata for slashkit
├── kernel.xml               # kernel description for packaging and cosim
├── report.yaml              # synthesis summary
└── tapa.json                # kernel interface and build metadata
```

The ZIP contains regular files from the IP directory. Vivado must save
`component.xml` as a regular file because the ZIP omits symbolic links.

Each entry in `hls_data.json` identifies an argument by its index and names
its registers in `impl/ip/component.xml`. If a scalar and a memory channel
share a flattened name, the scalar gets a distinct label in both files.
The host argument order and physical memory port stay the same.

`tapa link --package <name>.zip` builds the service-shell `.vbin` from it,
and the host executable accepts the same `.zip` as `--bitstream` for fast
cosimulation. See [Alveo V80 with SLASH](../howto/v80.md).

### `xilinx-hls`

`tapa pack` produces a `.zip` file for fast cosimulation or a downstream RTL
flow. A typical archive contains:

```text
work.zip
├── rtl/                    # generated RTL
├── report/TASK/            # per-task HLS reports, when available
├── report.yaml             # synthesis summary, when available
└── tapa.json               # kernel interface and build metadata
```

For an HLS top with reported FIFO bindings, `rtl/TOP.tapa-fifos.json`
maps host stream names to the synthesized data and peek groups. Keep
it alongside `TOP.v` for cosimulation. Packages without this file
use the port declarations and the conventional HLS names. In either
case, each primary FIFO needs its data pin and both handshake pins.
An optional input peek uses only its data and availability pins.

Every package format, the `.xo` included, is a ZIP archive that you can
inspect with standard archive tools. To replace a task's RTL, prefer the
supported [`--custom-rtl`](cli.md#tapa-pack) workflow over editing a packed
artifact by hand.

## Reproducibility

Both `tapa compile` and `tapa pack` omit an all-zero `self_area` or
`total_area` from the packaged `tapa.json`. An all-zero entry in the work
directory represents a missing measurement.

`tapa pack` removes timestamps, absolute paths, and random IDs from the `.xo`
and `.zip` packages it writes. Given the same sources, compiler options, and
tool versions, repeated packaging produces byte-identical archives. This
guarantee does not cover vendor-produced `tapa link` outputs (`.xclbin`,
`.xsa`, or `.vbin`) or AI Engine sidecars copied beside a package. Vendor-tool
upgrades can change artifact contents even when your source does not change.

## Work-directory contents

The exact files depend on the selected options:

```text
work.out/
├── rewritten/                 # sources prepared for synthesis
├── hls/TASK/                  # per-task HLS results
│   ├── report/
│   ├── verilog/
│   └── project/               # with --keep-hls-work-dir
├── rtl/                       # RTL prepared for packaging
├── report/                    # detailed utilization, with --enable-synth-util
├── report.json                # synthesis summary
├── report.yaml                # synthesis summary
├── template/                  # custom-RTL module shells, when needed
├── templates_info.json        # custom-RTL port information
├── pack_reports/              # HLS reports as tapa pack bundles them into the .xo
├── tapa.json                  # compiler state shared between stages
├── tapacc.json                # raw frontend output for debugging
├── tapacc_shim.h              # header tapa analyze force-includes into the frontend
├── aie/                       # with AI Engine tasks
│   ├── hw/                    # the AI Engine graph tapa synth compiles
│   └── pl-control/            # the VCK5000 PL controller tapa pack builds
├── floorplan.xdc              # with tapa floorplan
├── floorplan-connectivity.ini # with tapa floorplan --connectivity
├── floorplan-metrics.json     # with --run-impl or --dse
├── floorplan-timing.rpt       # with --run-impl or --dse
├── floorplan.xclbin           # implementation winner, Vitis backend
├── floorplan.vbin             # implementation winner, SLASH backend
├── link/                      # with tapa link (inputs, hook, metrics)
│   ├── link-metrics.json      # with a SLASH link
│   ├── hbm-slices.tsv         # generated HBM slices, SLASH hardware links
│   └── control-coverage.tsv   # high-fanout control requests, SLASH hardware links
└── dse/                       # with --run-impl or --dse
```

Vitis links reject an xclbin or XSA destination that would remove an input
or a symbolic link used to reach it. If an unrelated symbolic link
occupies an output path, the link command replaces that directory entry
and leaves the target file intact. This also applies to relative paths.
When an input occupies a generated configuration or timing path,
`tapa link` stages those files separately. It keeps the timing hook,
kernel clock and timing report together under `link/artifacts/`.
The Vitis projects in `link/vitis.tmp/` and `link/vitis.tmp.package/` stay
outside the downloaded artifacts. A link fails before running Vitis if a
symbolic link makes an active project overlap the artifacts, reports or logs.

[SLASH links](../howto/v80.md#the-flow) stage the IP, metadata and hooks
in a private subdirectory under `link/` if their usual paths would overwrite
an input or the requested output. The hook reports follow the hooks.
`link-metrics.json` moves only when an input occupies its own path.

### Files to use during development

| Path | What you use it for |
|---|---|
| `hls/TASK/report/` | HLS scheduling, initiation interval, latency, and estimated area for one task. |
| `hls/TASK/project/` | Full Vitis HLS project retained by `--keep-hls-work-dir` for debugging. Retries share this directory. Each retry moves the previous project under `failed-*/` so that old RTL and reports cannot enter the new result. The next fresh run with this flag clears the directory before invoking HLS. |
| `report.json` / `report.yaml` | Timing and resource summaries after a successful `tapa synth`. These contain the same data in JSON and YAML formats. |
| `report/` | Detailed per-task utilization reports produced by `--enable-synth-util`. |
| `template/` and `templates_info.json` | Port shells and interface information for tasks marked `[[tapa::target("ignore")]]`. `pack --custom-rtl` identifies these tasks from the saved graph and checks replacements against the shells in `template/`. `templates_info.json` is a reference for authors, always written as `{}` when no task is ignored. |
| `floorplan-metrics.json` | Frequency and utilization information for the selected floorplan after `--run-impl` or `--dse`. |
| `floorplan-timing.rpt` | Post-implementation timing report used to produce those metrics. |
| `floorplan.xclbin` / `floorplan.vbin` | The winning implementation's bitstream from `--run-impl` or `--dse` (`.xclbin` from the Vitis backend, `.vbin` from SLASH). |
| `link/link-metrics.json` | SLASH link record: `platform`, `shell_type`, `requested_mhz` vs `recorded_mhz`, kernel WNS and Fmax, `timing_closed`, and the fixed-shell domain's WNS. A `--sim` link records only platform identity and requested versus recorded MHz — simulation produces no routed timing report. |
| `link/hbm-slices.tsv` | SLASH hardware link: full AXI register-slice configuration on each HBM interface selected by the connectivity map. |
| `link/control-coverage.tsv` | SLASH hardware link: eligible high-fanout fabric controls requested for clock-region replication. |
| `dse/candidates.json` | Implementation results and ranking diagnostics for every candidate of `--run-impl` or `--dse`; final full-link metrics are in `floorplan-metrics.json`. |

The synthesis log and `performance.clock_period` in the reports use the
slowest HLS estimate among the top and the tasks it invokes directly or
indirectly. Empty invocation groups do not count. For a tie the log names
the lexicographically last measured task. Unmeasured tasks contribute
zero to the report. A zero period has no frequency estimate.

### Files TAPA manages for you

- **`rewritten/`** contains the sources used for synthesis. Regenerate it with
  `tapa analyze` after changing kernel sources instead of editing it manually.
  Once the frontend starts updating this tree, analysis must succeed before
  later stages can use the work directory. After an analysis error, correct
  the input and rerun `tapa analyze`, then `tapa synth`.
- **`rtl/`** contains the RTL prepared for packaging. TAPA replaces each
  upper task's HLS module with its connected implementation. Other files
  sharing a filename must have identical contents. A conflict leaves the
  previous RTL tree in place. `tapa pack --custom-rtl` applies the requested
  overlays here.
- **`tapa.json`** carries the task graph and compilation settings between
  stages. Keep it with the rest of the work directory and do not edit it
  manually. If TAPA reports an incompatible version, rerun `tapa analyze`.
- **`tapacc.json`** is raw frontend output retained for diagnostics. Later
  stages do not read it, so editing it has no effect.
- **`tapacc_shim.h`** is written by `tapa analyze` and force-included into the
  frontend only, so that it accepts the Vitis HLS headers; synthesis never
  sees it.
- **`pack_reports/`** holds the per-task HLS reports `tapa pack` bundles into
  the `.xo`. Each pack rewrites this directory and shortens absolute and
  parent-relative paths to generated sources to `rewritten/<path>`.
  The `.xo` also strips build prefixes before a `cpp/` or `rootfscpp/`
  directory in XML source attributes. A name such as `mycpp/` keeps
  its original path.
- **`floorplan.xdc`** contains the constraints produced by `tapa floorplan`.
  TAPA writes this file last. If publication stops after TAPA records
  a plan in `tapa.json`, rerun `tapa floorplan` before packing. The
  package omits these constraints. Pass them and
  `floorplan-connectivity.ini` to `tapa link` with `--floorplan-xdc`
  and `--connectivity`. You normally do not need to edit them.

The final archive includes the interface metadata needed by fast cosimulation,
so you can move the `.xo` or `.zip` to another machine without also copying the
work directory.
