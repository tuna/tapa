# Output files

Use one work directory per independent build. Pass `-w DIR` before each
stage to keep using it. The default is `work.out/`. A package can travel to
another machine for [fast RTL cosimulation](../howto/fast-cosim.md)
without the original work directory.

## Find the right file

| Task | File or directory |
|---|---|
| Inspect the frontend's task graph | `work.out/tapacc.json` |
| Resume compilation | `work.out/tapa.json` and its work directory |
| Check scheduling for a leaf called `Add` | `work.out/hls/Add/report/csynth.rpt` |
| Compare timing and area estimates | `work.out/report.yaml` for reading, `work.out/report.json` for scripts |
| Replace a leaf with custom RTL | `work.out/template/` and `work.out/templates_info.json` |
| Link a floorplanned design | The matching package, `work.out/floorplan.xdc` and `work.out/floorplan-connectivity.ini` |
| Inspect a selected implementation | `work.out/floorplan-metrics.json` and `work.out/floorplan-timing.rpt` |

## Final artifacts

The flow selected by `tapa analyze --target` determines what `tapa pack`
writes. For the [VecAdd build](../start/full-compilation.md), list the
archive contents or read its summary without unpacking the RTL.

```bash
unzip -Z1 vecadd.xo
unzip -p vecadd.xo report.yaml
```

### `xilinx-vitis` (default)

Use the `.xo` for fast cosimulation. To build a bitstream with the
platform recorded in the package, run `tapa link --package vecadd.xo -o vecadd.xclbin`.

| Additional file beside `<name>.xo` | When you need it |
|---|---|
| `<name>.libadf.a` | Hardware AI Engine graph |
| `<name>.aie.cfg` | Connectivity between the AI Engine and PL kernel |
| `<name>.aie_control.xo` | VCK5000 PL controller. It controls the graph through two PLIOs. |

Keep these files with their matching XO. `tapa link` checks the companion
files against the packaged task graph and platform before replacing an
existing output. A PL-only XO accepts none. A mixed XO requires the graph
and connectivity, plus the controller on VCK5000. Packing again clears
exactly these three companion paths, including symbolic links, even if
the new design needs none of them.

If the XO is a symbolic link, `pack` and `link` use the companion files
beside the link name you supplied. `pack` rejects a link through any of
its own companion paths because clearing them would break the XO.

#### Hardware archives

For a Versal hardware link from an XO, the hardware archive is
`<work-dir>/link/artifacts/<name>.xsa`, where `<name>` is the output
xclbin's stem. Keep it with the graph to generate the
[VCK190 boot files](../howto/aie.md#vck190-boot-files).

#### Graph-only designs

When the AI Engine top has no PL kernel, `tapa pack` writes a ZIP with
`tapa.json`, the graph (`libadf.a`) and the top's stream arguments
(`arguments.json`). The linker records those arguments in the xclbin. Link writes `<name>.xsa` beside the `.xclbin`.
It checks that each stage produced its file before running the next one.

The linker extracts the two inputs and builds `packaged.xclbin` in
`<work-dir>/link/`. If any of those names would overwrite the source ZIP or
an existing file passed with `--connectivity` or `--floorplan-xdc`, link
uses a private subdirectory. A graph-only link does not apply the PL
configuration or constraints. If the requested output itself is named
`<work-dir>/link/packaged.xclbin`, only the intermediate moves.

On a VCK5000, TAPA generates a PL kernel for the frame rings. The output
is an XO and its companion files as above.

#### Emulation and simulation

For [embedded AI Engine hardware emulation](../howto/aie.md#hardware-emulation),
`tapa link --sim` leaves the `.xsa` beside the `.xclbin` for both kinds of
package. The two files share the output stem, for example
`vadd.hw_emu.xsa` and `vadd.hw_emu.xclbin`.

`tapa compile --aie-sim` creates a directory at `--output`. It contains
the simulator graph and `manifest.json`. This file maps host arguments
and streams to the graph. The manifest
lists each runtime parameter's host argument index and name in the order
the graph reads them, including repeated uses of the same argument. Stream
element, beat, and transfer sizes count 32-bit words and must be positive.
The host executable takes the directory as `--bitstream`. See [AI Engine
Tasks](../howto/aie.md).

### `xilinx-slash`

`tapa pack` produces a `.zip` package for SLASH linking and fast
cosimulation. A typical archive has this layout.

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

Supply the ZIP and connectivity file to `tapa link` for the selected
service or compute shell's `.vbin`. For fast cosimulation, pass the ZIP
directly to the host with `--bitstream`. See [Alveo V80 with SLASH](../howto/v80.md).

### `xilinx-hls`

`tapa pack` produces a `.zip` file for fast cosimulation or a downstream RTL
flow. A typical archive has this layout.

```text
work.zip
├── rtl/                    # generated RTL
├── report/TASK/            # per-task HLS reports, when available
├── report.yaml             # synthesis summary, when available
└── tapa.json               # kernel interface and build metadata
```

For an HLS top with reported FIFO bindings, `rtl/TOP.tapa-fifos.json`
maps each host stream name to its synthesized data and peek groups.
Keep the file alongside `TOP.v`. Cosimulation looks beside the top
source even when a header or ROM shares its name. It rejects duplicate
stream names.
Packages without this file use the port declarations and conventional
HLS names. Each primary FIFO needs its data pin and both handshake pins.
An optional input peek uses only its data and availability pins.
If an input lists the same group for data and peek, the simulator
connects those pins once.

To replace a task's RTL, pass the original replacement file to
[`tapa pack --custom-rtl`](cli.md#tapa-pack). Keep the generated archive intact.

## Reproducibility

Compare repeated packages from identical inputs with `cmp`. A zero exit
status means the two files match byte for byte.

```bash
tapa -w work.out pack -o copy.xo
cmp vecadd.xo copy.xo
```

The work directory and packaged `tapa.json` both retain measured zeros
in `self_area` (HLS estimate) and `total_area` (post-synthesis usage).
An absent field or an empty object means the measurement is unavailable.
The report uses `total_area` when available. Otherwise, it adds the task's
`self_area` to the available child totals, counting every instance. Without
either field the report shows `{}` for `area.total`. Once a report provides
at least one recognized count, omitted resource classes count as zero.
With `--enable-synth-util`, a utilization table without any recognized
resource columns is an error.

`tapa pack` removes timestamps, absolute paths, and random IDs from the `.xo`
and `.zip` packages it writes. Given the same sources, compiler options, and
tool versions, repeated packaging produces byte-identical archives. This
guarantee does not cover vendor-produced `tapa link` outputs (`.xclbin`,
`.xsa`, or `.vbin`) or AI Engine sidecars copied beside a package. Vendor-tool
upgrades can change artifact contents even when your source does not change.

## Work-directory contents

Use the tree below to locate intermediate files. Optional stages create
only the corresponding subset.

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

### Link staging and path conflicts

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
An active project link must resolve. A post-route timing probe also checks
that the output directory resolves inside the downloaded artifacts.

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
| `link/link-metrics.json` | SLASH records `platform`, `shell_type`, `requested_mhz` vs `recorded_mhz`, kernel WNS and Fmax, `timing_closed`, and the fixed-shell domain's WNS. A `--sim` link records only platform identity and requested versus recorded MHz — simulation produces no routed timing report. |
| `link/hbm-slices.tsv` | Full AXI register-slice configuration in a SLASH hardware link on each HBM interface selected by the connectivity map. |
| `link/control-coverage.tsv` | Eligible high-fanout fabric controls selected for clock-region replication in a SLASH hardware link. |
| `dse/candidates.json` | Implementation results and ranking diagnostics for every candidate of `--run-impl` or `--dse`. Final full-link metrics are in `floorplan-metrics.json`. |

#### Read the clock estimate

The synthesis log and `performance.clock_period` in the reports use the
slowest HLS estimate among the top and the tasks it invokes directly or
indirectly. Empty invocation groups do not count. For a tie the log names
the lexicographically last measured task. Unmeasured tasks contribute
zero to the report. A zero period has no frequency estimate.

### Files TAPA manages for you

When a stage fails, correct its inputs and rerun it. The following files
are managed by the compiler and may be overwritten.

- **`rewritten/`** contains the sources used for synthesis. Regenerate it with
  `tapa analyze` after changing kernel sources instead of editing it manually.
  Once the frontend starts updating this tree, analysis must succeed before
  later stages can use the work directory. After an analysis error, correct
  the input and rerun `tapa analyze`, then `tapa synth`.
- **`rtl/`** contains the RTL prepared for packaging. TAPA replaces each
  upper task's HLS module with its connected implementation. Other files
  sharing a filename must have identical contents. A conflict leaves the
  previous RTL tree in place. `tapa pack --custom-rtl` applies the requested
  overlays here. A failed ZIP or XO build restores the replaced files
  and removes newly added overlays. Once the XO is published, a later
  error building an AI Engine sidecar leaves the overlays in place.
- **`tapa.json`** carries the task graph and compilation settings between
  stages. Keep it with the rest of the work directory and do not edit it
  manually. If TAPA reports an incompatible version, rerun `tapa analyze`.
- **`tapacc.json`** is raw frontend output retained for diagnostics. Later
  stages do not read it, so editing it has no effect.
- **`tapacc_shim.h`** is written by `tapa analyze` and force-included into the
  frontend only, so that it accepts the Vitis HLS headers. Synthesis never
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
