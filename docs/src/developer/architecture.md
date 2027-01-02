# Architecture

Trace one kernel through four representations. The frontend extracts a
task graph, the compiler stores typed state, the backend emits connected
RTL and a package, and the host runtime binds the package to an execution
backend. For the commands and files, see
[compilation stages](../concepts/compile-pipeline.md) and
[output files](../reference/output-files.md).

## Component map

| If the first unexpected result is… | Start at | Check next |
|---|---|---|
| A missing task or an argument in `tapacc.json` | [C++ frontend](https://github.com/tuna/tapa/tree/main/tapacc/frontend) | [Declaration and invocation binding](#frontend-and-ir-conformance) |
| A rejected graph or stale checkpoint | [WorkState](https://github.com/tuna/tapa/blob/main/tapa-core/tapa-ir/src/work_state.rs) | [State versions and endpoints](#one-typed-state-document) |
| A wrong pin, FIFO or control signal | [Code generation passes](https://github.com/tuna/tapa/tree/main/tapa-core/tapa-codegen/src/passes) | [Pin resolution](#resolve-hls-pins) and [RTL declarations](#edit-the-verilog-interface) |
| A placement or crossing width | [Floorplanning](https://github.com/tuna/tapa/tree/main/tapa-core/tapa-floorplan/src) | [Placement inputs](#plan-with-the-physical-widths) and [storage](#serialize-placement-and-select-fifo-storage) |
| An unexpected tool invocation | [CLI steps](https://github.com/tuna/tapa/tree/main/tapa-core/tapa-cli/src/steps) | [Tool drivers](https://github.com/tuna/tapa/tree/main/tapa-core/tapa-xilinx/src/tools) |
| A simulation that disagrees with C++ | [Host library](https://github.com/tuna/tapa/tree/main/tapa-lib) and [FRT](https://github.com/tuna/tapa/tree/main/fpga-runtime) | [Register layout](#interpret-kernelxml) and [sampled transfers](#sample-stream-and-control-handshakes) |

The CLI owns the compilation sequence. The engines share contracts
through `tapa-protocol` and `tapa-ir`. Runtime code can read the resulting
package without importing the compiler engines.

```text
C++ sources ──► tapacc ──► task-graph JSON
                                 │
                         tapa-cli + tapa-ir
                                 │
                     HLS, RTL, placement, pack
                                 ▼
C++ host ──► tapa-lib ──► frt ◄── package or linked image
```

For CPU simulation the C++ host and kernel run together. Start with
[`tapa::invoke`](../reference/api.md#tapainvoke) and the
[task scheduler](../howto/software-simulation.md) when debugging that path.

## Pipeline stages

### Analyze and synthesize

1. `tapa analyze` runs `tapacc` locally. The frontend rewrites the
   required source tree and emits the task graph. The CLI keeps the raw
   graph in `tapacc.json` and saves a typed `WorkState` in
   `<work-dir>/tapa.json`.
2. `tapa synth` runs Vitis HLS on the non-ignored PL tasks, collects
   reports and Verilog and asks `tapa-codegen` to connect the RTL.
   In a mixed design, HLS and code generation see only the PL partition.
   The same stage invokes `aiecompiler` for the AI Engine graph unless
   `--skip-aie` is set. With `--aie-place`, `tapa-floorplan` assigns
   kernels to VC1902 tiles on the derived partition before graph emission.
   Only explicit pins persist in the analyzed graph.

Analysis stays local. Synthesis can use the
[remote runner](../howto/remote-execution.md). `LocalToolRunner` and
`SshSession` implement `tapa_xilinx::ToolRunner`. Workers in a remote
step share an SSH session. Each attempt gets a separate directory on
the tool host.

### Place and package

An optional `tapa floorplan` consumes the synthesized graph and per-task
areas. It computes placement and routes, inserts pipeline stages, saves
a typed `FloorplanResult` in `tapa.json` and writes `floorplan.xdc`. The
planner invokes the external CBC solver directly. For `--run-impl` or
`--dse` it also runs the platform's implementation flow.

`tapa pack` gathers generated RTL, metadata and accepted custom RTL
overlays. For XO and SLASH packages, it reads the saved part and clock
before copying replacements. IP generation uses those settings.
The packer checks the staged bytes and installs them under their final
names so custom Tcl sees the original directory. It keeps hard links to
replaced files beside the resolved RTL tree until the ZIP or XO is
published. On a packaging error, it restores those files and removes
new overlays. If restoration fails, the error names the backup directory.
The packer stages regular files with buffered writes, preserves permissions
and leaves files already in place untouched, including hard links on Unix.

| Target | Package | Consumer |
|---|---|---|
| `xilinx-vitis` with a PL kernel | XO, plus a separate AI Engine graph when present | `v++` via `tapa link` for an `.xclbin` |
| `xilinx-vitis` with only an AI Engine graph | ZIP of work state, compiled graph and argument list | `v++` via `tapa link` for an `.xclbin` |
| `xilinx-slash` | SLASH ZIP | SLASH via `tapa link` for a `.vbin` |
| `xilinx-hls` | HLS ZIP | RTL consumer |

VCK5000 adds a PL kernel for an AI Engine top, so it uses the XO path.
XO and SLASH packaging can run remotely. TAPA assembles an HLS ZIP
locally. Check [fast cosimulation](../howto/fast-cosim.md) for packages
that can run without linking.

### Pass state between steps

By default, `tapa compile` passes the typed state from analysis to
synthesis to packaging. Use [individual commands or a chain](../reference/cli.md#command-order-and-state)
to insert floorplanning between synthesis and packaging.

`analyze`, `synth` and `floorplan` each publish `tapa.json`. An immediately
following `synth`, `floorplan` or `pack` in the same chain reads the
checkpoint in memory. A separate invocation or an intervening command
such as `version` makes the next consumer load it from the work directory.

## Crate responsibilities and layer rule

Point dependencies toward contract and model crates. Put orchestration
in the CLI so engines stay independent of the CLI and of one another.
Use typed values for cross-component data. The
[protocol crate](https://github.com/tuna/tapa/tree/main/tapa-core/tapa-protocol)
defines the shared signals and [the IR](https://github.com/tuna/tapa/tree/main/tapa-core/tapa-ir)
defines their place in a design.

| Component | Owns | Must not own |
|---|---|---|
| `tapa-protocol` | Port names, directions, widths, and handshake constants | Compiler state or vendor-tool policy |
| `tapa-ir` | Task graph, work state, AI Engine package and SLASH system map schemas, bindings, transforms, clock/area types, `FloorplanResult` | File layout, RTL text, tool invocation |
| `tapa-rtl` | Verilog CST/parsing, typed mutation, and emission | Task graph orchestration or packaging |
| `tapa-floorplan` | Device models, placement, routing, pipelining, DSE, and XDC rendering | Verilog rewriting or CLI policy |
| `tapa-codegen` | Conversion from IR and parsed modules to a complete RTL artifact manifest | Process execution and output packaging |
| `tapa-xilinx` | Xilinx tool discovery and invocation, platform/XML handling, XO packaging, local/remote runners, SSH transport | Vendor-neutral transforms or floorplan algorithms |
| `tapa-cli` | Command parsing, step ordering, work-directory layout, state I/O, reports, and user-facing errors | Duplicate engine algorithms |

The CLI maps flag values directly to the model types. `FloorplanArgs`
stores `partition_strategy` as `tapa_floorplan::PartitionStrategy` and
`pp_scheme` as `tapa_ir::PipelineScheme`. Both `CompileArgs::aie_sim` and
`aie_sim::package` use `tapa_ir::aie::package::AieSimulation`. The optional
`--aie-sim` flag maps `x86sim` to `Live` and `aiesim` to `Replay`.

### Map memory banks and port declarations

The connectivity parser, floorplanner and RTL generator share
`tapa_ir::MemoryBank`. Its four forms match the
[platform memory tags](../reference/cli.md#connectivity-file). Persisted
plans use `hbm`, `ddr` or `lpddr` for `kind`. The unsigned 32-bit `index`
is required for HBM and for DDR banks on Alveo. The VCK190 platform uses
DDR and LPDDR without an index.
The planner resolves each bank once. Each port on the hard NoC takes a
local NoC master unit, including bridges with no enabled channels. A
fabric bank gets one shared placement vertex at its first enabled AXI
channel. RTL generation, XDC rendering and packaging call
`FloorplanResult::routed` to check AXI directions against known child
placements. All routed ports for one bank must agree on its terminal
slot. XDC also checks the slot against the device table's fabric bank
tags. Only codegen can check the channels enabled by the attached RTL.

Code generation and placement each build one `PortDeclarations` index for
FIFO, memory and control bindings. Ring movers and their data and count
PLIOs use that same index. Memory passes select arguments in
`Task::arguments` order before `PortDeclarations::binding` resolves
their parent and child declarations. Exact declarations take precedence
over indexed stream channels. The hierarchy walk reuses the index for
the same graph. A projected datapath checks both its own declarations
and the source declarations used for RTL pins. The floorplanner reports
missing, unknown and duplicate memory bindings as `GraphError` variants
carrying the full `AxiEndpoint` (child instance, child port and top port).

### Plan with the physical widths

Synthesis owns its design in `TopologyWithRtl`. Its `attach_module` method
uses the Verilog identifier as the task name, including when escaped.
Synthesis and XML projection use `VerilogModule::parse_task` to require
the named declaration in a file that can also contain helper modules.
Conditional alternatives must agree on port order, names, directions
and widths. Upper replacement emits the generated task in each branch.
Packaging adds master aliases in every branch and preserves its logic.
`parse_top` prefers a named module and falls back to the first one for
advisory checks on custom files.

A device table's `planned_resources` lists the resource classes that
constrain placement. The planner checks the selected classes in solver
order, regardless of their order in the table. Omitting the field selects
all five classes (`lut`, `ff`, `dsp`, `bram_18k` and `uram`).

Device tables give each slot a grid column and row. Each slot's `tags`
map associates a terminal with its physical site and offsets, or with
`null` for the slot center. A tag with a site must identify one slot.
Repeated keys in a slot are invalid. A family tag such as `HBM` can
appear without a site on multiple slots.

The planner derives a region's center from its opposite corners using
100 units per column and 150 per row. The `centroid_quarters` function
in `device::model` returns the center in quarter units so site offsets and
region centers share a scale. The objective doubles the vertical distance
before weighting by wire count.

The placement and routing models sum each column's coefficients in
insertion order, drop zero sums and move each row's constant to the right.
The LP writer, model fingerprints and incumbent checks use those same
rows. A canceled offset cannot hide an extra wire or enlarge the
tolerance on a continuous constraint.

The LP writer reserves `xN` for variable N. CBC can report columns in any
order. `LpSolution::value` returns `Some` for a reported value, including
zero. An incumbent must supply every model column exactly once. Unknown
columns fail even when the solver reports no incumbent.

Placement reads one region per vertex in graph order. A multilevel run
keeps the selected rows to constrain refinement. The final pass records
each selected slot and sums resources for placed instances. Co-located
instances share a vertex and therefore a slot.

Floorplanning borrows the checkpoint graph or the PL part of a mixed
design and shares one flat projection and one set of parsed HLS modules
across candidates. For implementation, `dse::implementation_candidates`
takes `None` for one plan with retries or `Some(DseOptions)` for an
exact sweep. Each attempt keeps its original index and requested limits.
Only feasible attempts carry a floorplan and measured utilization.
Pass each placement directly to `render_rtl`. Passing `None` to the
renderer always renders without placement.

Staging checks each task's Verilog against the source used to resolve its
pins. A change to a leaf or upper module during a sweep fails staging
before the compiler replaces the published RTL. Before implementation,
floorplan also copies each unparsed HLS input to a private temporary file.
Candidate workers and the final RTL render read the same helper modules,
IP generators and data. The input table owns these copies until staging
finishes.

Use `tapa_ir::vbin::ShellType` for the V80 shell at synthesis, placement,
link and runtime. The two variants share a part, default clock and HBM
count. Each has its own platform name and DDR count. The floorplanner
normalizes the recorded platform name once for both device selection and
validation. The SLASH tools require the exact built-in platform name.

A SLASH sweep stamps the cosimulation ports once. Each candidate borrows
this checkpoint and its own placement to write the ZIP's `tapa.json`
with the same serializer as the work directory.

Generated Verilog expressions use `tapa_rtl::builder::Expr`. Its constructors
preserve grouping and identifier separators. Equality compares the emitted
source, and wide completion checks group six inputs at a time. Parsed
parameter and range expressions use `Expression` to normalize spacing.

`Declarations::drive` connects a whole net and `assign` also accepts a
part-select. `register` samples one expression into a named output on
a rising clock edge. The module emits instances, continuous assignments
and clocked assignments in that order, preserving insertion order within
each group. Named parameters and ports share the `NamedArg` representation
with fields `name` and `value`. `ParamArg` and `PortArg` remain distinct types.
Module, instance and argument names must be nonempty. An instance can set
each parameter and bind each port once. Escaping an identifier gives it
the same identity as its ordinary spelling.

The RTL manifest owns the generated files for one candidate. All candidates
share one table of Verilog sources embedded from `assets/verilog/` at build time.
Packaging borrows both sets in relative path order.

Each call to `tapa_codegen::render_rtl` resolves physical pins once per
original module. Temporary custom RTL shells take part in that render and
leave the prepared HLS headers untouched. When a task graph omits a
port, its RTL header can supply the pins. Each argument must agree with
the kind of every declared endpoint. Forwarded streams preserve direction
and element width. Source graphs require equal widths for named scalars.
The lower-level RTL API also accepts scalar registers of different widths
and sizes the value at each destination. A local controller requires
a scalar binding when the declared child input would otherwise be
left open in the RTL. A partial header may omit that input. Distributed
and flattened controllers capture every declared scalar, so each needs
an argument even when HLS omits the corresponding pin.

Use the shared `Interfaces` index for memory connections and direct
AXI interfaces.
The planner and RTL catalog use `PortBinding::direct_mmap` to check
a leaf's connection to a plain top-level memory port. Their element
widths must agree and occupy whole bytes. A plain `mmap` can still
use a wider AXI bus.
`Interfaces::connections` keys each connection by its logical parent
argument and borrows child bindings from the graph. For a key `name`,
`task.control_names(target).memory(name)` gives the physical bus base.
Use the original parent task and `Target::XilinxHls` for nested tasks.
Each connection exposes `bus_width`, `id_width`,
`slave_id_width`, `slave_count` and `total_threads`. Its
`geometry.channel_count()` gives the number of master channels.
HLS aliases match the Verilog identifier, so an escaped
pin such as `\ap_start_r ` still belongs to the scalar named `ap_start`.
Child scalar and FIFO connections preserve the declared spelling. For
scalar and frame memory pins the index resolves parameter bounds once
for all invocations that need the width. Frame wires and inactive input
constants use the same physical pin widths. The writer owns `_buf_d0`
and the reader owns `_buf_q0`. Both data pins must agree with the bank
payload width. Each known address width must reach every element in every
bank, including at a leaf behind a relay. Address widths may differ.
`frame_address_width` supplies the default when no local address pin
gives a width.

Placement and utilization sweeps query one `tapa_codegen::Interfaces`
index for memory and stream pins. The planner checks the declared
endpoint widths before consulting RTL. It uses the producer's FIFO data
pin including EoT, or the frame channel's data bus plus EoT. A frame
writer's data pin takes precedence over a reader's. Custom task shells
and unresolved pins use the declared widths. The planner uses this data
width for storage estimates and adds two handshake wires for crossings.
The graph and its saved port widths stay unchanged.

In `FloorGraph`, the `nets` field lists directed connections in routing
order. Streams come first, followed by enabled fabric AXI channels and
then distributed control in child order. Each `DirectedNet` records the
source, destination and physical width of one routing choice. Its
`NetKind` identifies a FIFO and its depth, an AXI channel with a shared
endpoint and bank, or a controller connection. `LaunchReset` carries
the launch word and one reset bit to the child. A joined child returns
`Completion` on its own net. Internal FIFO storage uses the FIFO key. External
frame views can use a separate storage alias. Stream and AXI payloads
exclude the two handshake wires. Each unordered vertex pair in
`placement_edges` has a total width and a forward width. The reverse
width is the difference. Each direction charges Head registers at its
source.

`route_nets` takes `RouteNet` values in solver order. Nets with the same
directed endpoints share the candidate paths. `RegisterBudget` pairs the
available flip-flops per slot with a `PipelineScheme`. Each scheme gives
the number of Body registers in each slot for one bit of the net. If even
the shortest route moves a FIFO into block memory, the planner can use
the freed flip-flops for Body registers. It reserves enough of these
savings for every Head and Tail in the slot before doing so. The
router and the published plan use that same count. The planner charges
each crossing at its directed width before writing the separate Launch
and Reset paths to the saved plan.

The planner validates ordinary utilization limits and exact DSE ranges
before device selection. It resolves the partition strategy and
whole-channel boundary budgets once per sweep. An exact candidate
starts placement at its routing cap. In multilevel placement, column
refinement and any flat retry reuse the utilization limits still feasible
after the row search. Placement, Body register budgets and final checks
use `ExactDseResourceCaps` to admit the largest whole count whose
fraction of available resources fits the cap. For example, the default
70% cap on a U280 slot with 1,440 DSPs admits 1,008 DSPs. Ordinary
routing uses the retry ceiling. Multilevel DSE allows block resources
ten percentage points above the logic cap, up to full capacity, even
on a flat retry. To choose the next cap, DSE rounds each utilization
fraction down to a multiple of `0.000000001` using integer arithmetic
before subtracting the margins. A rounded report cannot make the sweep
skip its last candidate.

### Wire frames and asynchronous memory

`TaskGraph::try_summarize_hierarchy` returns `(summaries, ports)`.
The first item maps task names to callback results. The second is a
`ForwardedPorts` table for the selected roots and their descendants.
Pass `None` for summaries alone. With `Some(&declarations)`, call
`ports.fifo_bindings(owner)` to resolve a checked caller. The table
borrows the source index and the physical graph together. A flat
projection's frame declaration takes precedence. Either graph can
supply a missing declaration. Each reachable interface must have a
valid channel shape in both graphs when present.

Upper ports, child connections and FIFO storage use the same terminal
port for each forwarded lane. `ports.rings()` uses those records when
the checked tasks include the top. Rings also accept a frame size on
an ordinary leaf stream. `PortDeclarations::fifo_bindings` and
`TaskGraph::rings` support independent queries on unchecked graphs.
An ambiguous or cyclic path gives no frame. Only bound array lanes
contribute rings. A frame size on an array cannot fill missing lanes,
even before validation. The PL projection stores the frame size on each
individual stream. A large channel count alone allocates no edges.

An upper task drops the replaced FIFO pins together before adding
any frame ports. This lets a frame signal reuse the name of
another obsolete FIFO pin regardless of argument order. Check the
leaf's frame pins for direction and width. Bank indices use eight bits
and the control signals each use one. The address must reach every
element in every bank.

Each `AxiChannelInfo` in `tapa-protocol` sets the RTL name and payload
direction for master pins, routing and pipeline hierarchy. VALID follows
the payload and READY travels back. Custom shells, bridge wiring and HLS
report lookup use the same record's `async_mmap` FIFO and offset or peek
name. For an array lane the primary signal starts with `q_2_s` and its
peek starts with `q_peek_2`.

Bridge wiring and floorplanning index `async_mmap` FIFO pins by memory and
AXI channel on the first bridge lookup per module. Leave each selected
stream pin to its lane, including unused lanes present in the header.
An array named `mem_read_data` can coexist with the unindexed read
channel of `mem`. Only a singleton or a bound lane zero can take its
unindexed pins, and only when that lane actually selects them.

Reserve the resolved address input of each direct memory first. For
instance, in a custom shell with `mem_read_addr_aux` and an asynchronous
`mem`, the direct input `mem_read_addr_aux_offset` stays separate from
`mem_read_addr_offset` in either declaration order. Only unconditional
constant zeros on every activity output prove a channel idle. A
preprocessor guard, an explicit drive strength or a `supply1` net
prevents a zero assignment
from proving a tie-off. Missing activity pins keep the channel live.

Both paths check the direction and known width of each selected FIFO
pin. Handshakes use one bit. Addresses and offsets need at least 64 bits,
data pins must hold the element and write responses need eight bits.
On reads and responses, zero-fill each input above the payload, including
a peek with its own padding. On writes, pass only the element to AXI.

Editing a local copy of each upper task keeps wiring independent of
emission order and repeated generation.

#### Private bridge signals

Each async bridge and its user share one set of private FIFO wires.
An ordinary memory named `out_ring` and the ring mover for `out` have
separate bundles. A direct bridge keeps the instance name used by XDC,
even when the AXI data path goes through a pipeline. On a shared master,
each bridge takes its crossbar slave's private name.

#### Transfer size and burst formation

The `async_mmap` bridge transfers one element per AXI beat. The three-bit
`ARSIZE` and `AWSIZE` fields encode the base-two logarithm of the byte
count, so graph validation caps an element at 128 bytes (1024 bits).
The minimum is one byte on PL and one 32-bit word on the AI Engine.
The base must be beat-aligned so that a burst split at a 4 KiB boundary
always has room for at least one beat.
Loading a saved graph checks these limits even for definitions with
no live calls.

Each address FIFO keeps the width of its connected data output up to the
bridge. An unused peek pin cannot set the request width.
A 64-bit byte address requests one element. Wider requests carry an
unsigned element count above the address. Both bridge pipelines use the
wider request format, so codegen supplies a count of one for a bare
address and zero-extends an explicit count. Zero still requests no
elements. If a width is unresolved, the bridge uses the other FIFO’s
format or 64 bits if both are unknown.
The ring mover and bridge share a pin map with opposite directions.
Each inactive input receives a zero of its physical width. Requests
include the count field, write responses occupy eight bits and the
ring's element FIFO adds one end marker bit. Outputs stay open.

The bridge instantiates the same pipeline independently for reads and
writes. Each side splits requests at 4 KB boundaries and
merges adjacent pieces subject to its burst limit. Each write burst sends
the same length to two independent queues. One drives `WLAST` and the other
returns the completed length when the write response arrives.

### Resolve HLS pins

Both HLS cosimulation testbenches use the same pin resolver. A scalar
keeps its declared pin when its name merely resembles a memory offset or
FIFO signal. A resolved direct scalar pin must be an input wide enough
for the graph's scalar, including when HLS renamed the pin. Both
simulators accept extra high bits and leave unresolved ranges to elaboration.
When a master declares both direct address pins, codegen and
cosimulation prefer `<bus>_offset` to `<bus>_r`, even on a renamed bus.

Floorplanning and RTL generation project the same upper address inputs
before resolving HLS aliases. A child's direct offset must be an input
wide enough for the supplied base. An AXI-Lite control register supplies
64 bits. A direct parent pin supplies up to 64 of its own bits. A plain
view into an `hmap` starts at zero and each numbered channel receives
its own constant byte offset.
Unknown pin widths remain subject to elaboration.

HLS can add a numeric suffix to disambiguate an offset. It allocates
names case-insensitively in signature order, repeating or numbering
`_r` as needed. A leaf's direct memory claims two names in turn, one
for its AXI master and one for its address. If the declared masters
match the complete set of memory argument names, keep those names
even when HLS renames the address inputs. Otherwise, claim each
master only once, even when its name matches a later argument.

After reserving explicit offsets, match a complete group of memory
addresses with the same stem in declaration order. Use that assignment
before probing individual `<bus>_r` inputs. A later master's usual input
can already belong to an earlier memory. An address candidate remains
usable only if no scalar resolves to that pin.

An upper HLS task fixes the bus name and passes its address to HLS as a
scalar. Floorplanning, wiring and cosimulation use the declared master.
The graph and host buffer keep the logical port name.

#### Scalars and AXI-Lite registers

Upper task ports and the top's AXI-Lite slave share the same ordered
scalar and address inputs. The slave adds ring counters at the end.
Each module can assign different aliases to those inputs.
Resolve each against its own declarations before wiring the task.
When the shell has a control slave, the original HLS signals identify
its pins. Replace those signals with private wires for each scalar,
address and ring register. This lets a scalar named `in_TDATA` coexist
with the data pin of the `in` AXIS stream. Both local and distributed
controllers take the same register values.
Packaging and cosimulation both resolve the full sequence of scalar,
address and ring registers. This keeps a counter distinct from an earlier
scalar when the slave's address constants fold their names to the same case.
A kernel-written counter tied to a constant in the HLS shell retains its
physical name on the corresponding `_ap_vld` signal.

Handshake pins and AXI-Lite pins keep their protocol names. HLS can
append `_r` to a scalar that collides with one of these pins, a complete
FIFO or an AXI master pin, repeating it for reserved spellings. A declared
`m_axi_<bus>_ARADDR` output identifies the master even when a scalar has
that name. This also protects input pins such as `m_axi_<bus>_RDATA` and
the extra `WID` and `USER` pins of a native HLS master.

A generated master may reuse an existing bus pin of matching width and
direction. A direct scalar or address input needs its own physical pin.
Synthesis and HLS cosimulation reject a direct scalar wired to an active master
signal, even when both pins are inputs of the same width.

#### Aliases and reserved names

An HDL keyword can shift every name in a group. For example, `logic` and
`LOGIC` can become `logic_r` and `LOGIC_r_r`. A pin can also be the source
name of a different argument. An earlier argument can claim `ap_done_r`
for `ap_done`, moving the argument `ap_done_r` to `ap_done_r_r_r`. Preserve
exact declarations that have no case collision. Match the remaining
arguments with the same stem in interface order only when the counts
and all spellings agree. Every suffix must account for earlier uses of
the same case-folded name. A direct memory with a separate `<bus>_offset`
input takes its address there and occupies no slot among the `_r` pins.
An address in the group must match its position. Keep an existing
assignment only when every scalar and address has its own input. For
example, after a memory named `ap_start_r`, HLS can place its address on
`ap_start_r_r` and a scalar named `ap_start` on `ap_start_r_r_r`.
The task still uses `ap_start` for the handshake.

In non-ANSI modules the header sets the interface order. Grouping
declarations by direction or width in the body cannot reorder arguments.
`tapa_protocol::verilog::module_interface` reports each bare name as a
`Port` with `header_only` set. Keep its position and take the direction
and packed dimensions from its declaration. A bare name alone does not
declare a usable pin.

If a scalar itself is named `s_axi_control_AWVALID`, the matching `AWREADY` output
distinguishes a control slave from a direct HLS input. A collision with
the FIFO base can number the entire interface.

#### Data and peek signals

Codegen uses the task's declaration index to resolve each FIFO and
break ties between overlapping names. All lanes of an array share
their declaration position. Each header records the selected data,
status and transfer pins independently for each requested primary or
peek. Synthesis, codegen and HLS cosimulation use the same
`fifo_signals` iterator for reported pins.

Native HLS names the FIFO data and peek groups independently. The
aggregate `hls/TASK/report/csynth.xml` lists a stream argument's data
groups in channel order followed by its peek groups. This location stays
fixed even when `TASK.v` is nested under `hls/TASK/verilog/`. Before replacing
HDL or reports, a fresh run must supply that exact task file. A helper
module alone cannot certify the output.

Use the source name and channel to select each pair. Reserve the pair
before assigning scalar or address aliases only if the top module name,
lane count and every pin direction match the RTL. Both report readers
trim surrounding whitespace and use the first nonempty name in
`TopModelName` or `TopModuleName`.
The FIFO reader also accepts an exact literal name from a Rust caller.
If the optional report is absent or unreadable, resolve by declaration.
In a matching report, repeated arguments must give the same hardware
references. Two lanes cannot claim the same physical FIFO pin or AXIS
interface. Either conflict stops synthesis before RTL publication.
When a report repeats an input group as its own peek, the RTL and
both simulators connect the primary pins once. An output's extra input
has no suffix, so even an identical group name selects a distinct pin.
A scalar can have the same name as a data pin after HLS normalizes two
different identifiers. A connected upper task uses the physical group
directly and its child uses its own bindings. Unused output-stream and
write-data peek inputs receive zero at the declared pin width, including
padding. An output named `mem_write_data` beside an async `mem` owns
its selected `mem_write_data_peek` input. The bridge leaves that pin to
the stream. Unresolved ranges use an unsized zero.

For a Vitis or SLASH kernel the replacement shell exports the AXIS names
in the kernel signature. For example, HLS may assign `in_r` to `in` and
`in_r_r` to `in_r`. Resolve the two groups together from the same report
before replacing the body. Check the data, valid, ready and last directions
and carry the optional keep pin with its group. The control slave and
the discarded HLS body require no edits.

For a PL leaf with `async_mmap`, use that same report to bind the two
address bases and the unused write-data peek together with the leaf's
scalars and direct memory ports. For example, a scalar named
`mem_read_addr_offset` can take that pin or `mem_read_addr_offset1`,
depending on whether the scalar or `mem` comes first. Check the reported
role, spelling and direction of each input against the declared pins.
The AXI master and its address can have different suffixes. If the
report does not establish a complete set of distinct inputs, use the
declarations for the whole set.

#### Custom RTL and fallback bindings

For a custom RTL top, cosimulation uses the same pin names as the generated
template. For example, a two-channel array binds `q_0` to `q_0_s_dout`,
while a one-channel array binds it to `q_s_dout`. Both simulators require
the data, status and transfer pins of one FIFO in the expected directions.
This applies to reported names and conventional names alike. Both
drivers reject a selected status or transfer pin whose resolved width
exceeds one bit. For example, a two-bit read strobe of `2'b10` can
be true in Verilator and truncate to zero in XSim. Only a unique group
can replace a missing primary. Resolve all primaries before
optional peeks. For example, if `q_peek` supplies another input's primary
pins, `q` cannot use those pins for a peek. Conflicting claims on one pin
fail before simulation, including claims in a synthesis report. A peek
needs data and `empty_n`, and the simulator ignores its read strobe.
In native HLS, the primary for `q[0]` prefers the bare indexed stem `q_0`.
A separate stream named `q_0` uses `q_0_s`, in either declaration order.
A one-channel array uses the unindexed group when present. An upper task
binds each native FIFO pin by its actual name, even at the top. For
example, HLS can supply `in_dout`, `in_s_empty_n` and `in_s_read`.
A scalar called `in_read` stays independent at either level, whatever its
width.

When a module header is present, each primary FIFO connection must have
a matching pin in the expected direction. The HLS report takes precedence.
For a single stream, try its conventional `_s` spelling before other HLS
infixes. A bare primary such as `q_peek` belongs to its own stream when
needed there. Resolve longer declared names first. For example,
`q_peek_s` can force `q_peek` to retain its bare pins, leaving none
for the optional peek of `q`. No instance can connect the same named
pin twice.
The writer sets the word width of an internal FIFO. All resolved data
and peek pins must match the width of the connecting wire. Status and
transfer pins each carry one bit. A forwarded native stream with a FIFO
record must match its declared payload width plus the end-of-transmission
bit. Without a FIFO record, the first resolved data pin supplies the width.

An upper Vitis shell passes each AXIS lane as a separate byte-aligned
stream. For example, `q[0]` binds to `q_0` even when it is the only lane.
If a parameter already uses that name, append `_tapa` until the name is
free. This check includes memory arguments, whose names remain in
`kernel.xml` after their C++ parameters become address registers.
The shell must expose `TDATA`, `TVALID`, `TREADY` and `TLAST` for each
AXIS adapter. The compiler supplies these pins for PLIO connections.
An optional `TKEEP` pin follows the direction of `TDATA` and carries
one bit per byte. Inputs transfer complete elements regardless of
`TKEEP`, so an unused input may retain a symbolic width. The adapter
drives all bits high on outputs, including the last beat of a PLIO.
An AXIS adapter owns the entire element stream. An extra header pin
named `q_dout` or `q_empty_n` cannot also drive the stream connected
to `q_TDATA`. A direct scalar cannot also use a pin that carries AXIS
traffic. A scalar called `q_TVALID` can use its own AXI-Lite register
while the adapter consumes the physical `q_TVALID` pin.
Two external streams cannot share an HLS FIFO pin or an AXIS group.
This check includes streams bound directly through an RTL header.
Code generation reports a missing or shared pin by name, including
when a stream connects to frame storage.

Peek lookup prefers the stream's own name before aliases such as
`q_s_peek`, which can belong to a stream named `q_s`.
The peek for `q[0]` and the primary for `q_peek[0]` can both request
`q_peek_0`. When the RTL supplies both complete groups, the first declaration
owns `q_peek_0` and the second owns `q_peek_0_r`. A lone primary cannot also
serve as another stream's peek. A stream can use its own primary pins
when HLS supplies no separate peek. Replacing a forwarded stream with
frame pins preserves every pin another stream still uses.

### Reserve names for generated RTL

Each parent reserves one prefix for private RTL names. It starts with
`__tapa_` and adds underscores until it is distinct from declarations,
child bindings and instance names. Separate roles identify child signals,
distributed controls, buses, FIFO bundles and ring completion. For
example, `__tapa_i0_ap_start` starts the first invocation. The ordinal
follows invocation order or, in a flattened hierarchy, the original
non-root occurrences. Scalar and address wires have distinct suffixes.
Private names may change when an unrelated declaration changes.

RTL, floorplanning and XDC use the same nonempty instance name.
A saved call with an omitted or empty `name` gets `<task>_<index>`,
just like a C++ invoke with an empty literal. RTL escapes names that
start with `$` or match a literal token in the SystemVerilog grammar.
Escaping preserves identity. A conflicting fixed declaration is an error.

Private FIFO bundles have their own ordinals in graph key order.
For example, `__tapa_q0_read` reads the first private queue. Both
endpoints and the storage share the bundle, including frame views and routed copy
streams. `FrameChannel::views` identifies the producer and consumer
ends that own banks. Placement and RTL use those same ends to charge and
instantiate each split bank. `FifoBindings::stream_depth` supplies the
copy FIFO depth. A queue named `q_send` keeps its own handshake when
`q` uses a routed copy. Direct RTL generation keeps the instance names `q_send`,
`q_recv` and `q_send_fifo`. A frame port exposes only the element side
of its channel. A scalar named `out_w_buf_we0` can coexist with the
writer's private frame strobe and storage called `out_fifo`.

After resolving top-port collisions, flattening checks the resulting
split frame bank names. A bank that would share a placement key with a
task or another stream's storage needs a fresh queue base.
For example, a ring named `q_Top_recv` keeps its name while the flattened
queue `q_Top` moves. This prevents the bank's XDC pattern from also
selecting the ring's unplaced element FIFO. Both queue endpoints and
the route use the new base.

A Vitis ring uses the same private signals for the mover, storage and
child. The mover and controller share the completion wire even when a
scalar or child owns `out_drained`. The planner leaves a ring's element
FIFO unplaced. It can use its private bundle if a declaration or another
instance owns its usual name, even when a placed task shares the ring's
logical name. A frame view keeps its storage beside the connected task.
AI Engine rings also keep their data and count PLIOs separate.

When two internal queues have the same RTL spelling, an indexed lane
such as `q[0]` keeps `q_0_fifo`. A literal `q_0` uses its private
bundle for storage. Flattening uses the `__tapa_fifo_` prefix to assign
distinct physical keys to the two connections before placement, so saved
routes and constraints agree with the generated storage. The source graph
retains both logical names.

An external frame bank yields to an internal queue with the same RTL
spelling. For example, a flattened queue `q[0]_Top` keeps its route key
and `q_0_Top_fifo`, while a frame bank on `q_0_Top` gets a private name.
When two external banks collide, the planner keeps `q[0]` and places the
other bank by its full private instance name, such as
`__tapa_fifo_1_q_0_fifo`. Public pins and ring bindings still use the
original streams. A sparse plan fixes only the banks it names. Selecting
one bank by both keys is an error. Without a placement, a fixed
declaration or ring takes priority, then banks in FIFO key order.
A displaced bank uses its private bundle. Code generation records one
storage base per bundle. `stream_instance_name` derives the local cell,
copy pipeline or split bank from that base.

A task named `q_0_Top` and a stream named `q[0]_Top` can share the same
identifier stem. The selected plan and implementation candidates use the
flattened top to constrain `q_0_Top` and `q_0_Top_fifo` separately.
`Task::storage_keys` identifies internal queues and bound frame views,
including frame banks for external lanes without a FIFO entry. A
passthrough reserves no storage key, even with a depthless record.
Tasks named `foo` and `foo_fifo` use their literal hierarchy names,
so a sparse plan placing one leaves the other free. When a saved key names
both a FIFO and a child, the colocated local controller confirms whether
the key also places the child. A route
identifies a split FIFO even without a separate placement key. Standalone
XDC rendering rejects a shared stem when the saved plan cannot distinguish
the owners. Pass the flattened top to identify local storage.

Each region pairs its hierarchy patterns with diagnostic labels in a Tcl
dictionary. Vivado selects the union in one query and checks each pattern
before assigning the cells. A missing task or stage still causes an error
when its neighbors match. SLR assignments select hierarchy roots. TAPA
creates soft Pblocks that include descendants and allow shared placement
and routing. A separate query checks the sequential registers in Body
stages marked for SLL guidance.

### Route shared memory through a crossbar

A parent allocates lanes only for bound arguments, in graph order. A leaf
contributes one thread per lane. An `hmap` port consumes consecutive lanes.
A memory without a child has no crossbar. Each address still has
a physical master, including when flattening removes the last user.
The master holds `ARVALID`, `AWVALID` and `WVALID` low. This preserves
parent connections and host argument order. Idle masters round the
element width up to a power of two within the platform range of 32 to
1024 bits. Each parent uses the same bus width as its child.

Child wiring looks up the first lane by task definition, invocation index and formal
port. Physical bus aliases and the order of RTL emission leave this
assignment unchanged.

Each crossbar slave, pipeline and raw `hmap` address has a private name.
For example, a scalar `m_axi_mem_0_ARADDR_raw` cannot drive the crossbar's
address before the base offset is added. An implicit master introduced
by a child binding keeps its public name even when the original shell
omits it.

Each AXI pin in `tapa-protocol` carries its width rule and an optional
`tie_off` value. A pin without a tie-off travels through the compact
fabric. The full master drives the catalog defaults on the other pins.
The packer splits the identifier at its last underscore and looks up
the suffix in the port catalog. It also recognizes external `REGION`
pins through `m_axi_suffixes()`. The packer and simulators use the
`Data` rule to identify data pins.

RTL planning, Vitis packaging and SLASH packaging check the direction of
each declared compact pin. On leaf connections and published masters,
they check resolved address and control widths too. For example, a master
must carry the 64-bit addresses advertised by the kernel interface.
Optional attributes outside the compact fabric keep their vendor widths,
including either lock width.

Planning requires a known width for each declared ID pin. Packaging
checks known pairs and can defer symbolic IDs to elaboration.
`AxiWidth::Id { write }` groups
`ARID` with `RID` and `AWID` with `BID`. Each pair must agree. The
child's `id_widths` records read and write widths in that order. A bus
carries the wider ID, plus source bits at a crossbar. Drive unused
request bits low and return only the matching bits to the child.
The connection plan records the declared compact pins in protocol order.
A direct offset selects the full bundle. Without an offset, an asynchronous
child connects its declared AXI pins, or its FIFO bridge if there are none.
The direct floorplan catalog requires a complete compact master or a
generated bridge. `AxiBus::compact` in `tapa-ir` derives all five channel
widths from those transport widths and the pins in `tapa-protocol`.
`AxiBus::bridge` uses one bit for each ID and one element per beat.
Only a bridge can omit a read or write group. `MemoryInterface` pairs
the same bus with a bank. The planner checks the generated bridge's
element width and instance name against the flattened top, including
any memory aliases. Direct HLS buses retain their physical widths.

The parent instantiates `axi_crossbar` directly as `axi_crossbar__<memory>`.
Each AXI field is packed in interface order with lane zero in the low
bits. The same order applies to thread counts, region widths, base
addresses and issue limits. Constraints use the path to this instance.
Standalone builds use the packaged core and the dependencies listed
below. A task can use a shape-specific name such as `axi_crossbar_2x1`.

The read and write crossbar modules each instantiate
`tapa_axi_crossbar_path` for address arbitration, admission and response
routing. Each path selects a complete AXI payload, including its USER
sideband, and uses `tapa_axi_register_channel` on both sides. The read
instance ties off the write data inputs. Vivado can report these inputs
as unused when it removes the write logic.

TAPA includes the support files in generated packages. Run Icarus
Verilog from the package's RTL directory or from the
[Verilog source directory](https://github.com/tuna/tapa/tree/main/tapa-core/tapa-codegen/assets/verilog)
to check standalone elaboration.

```bash
iverilog -g2005 -tnull -s axi_crossbar \
  axi_crossbar.v axi_crossbar_rd.v axi_crossbar_wr.v \
  tapa_axi_crossbar_path.v tapa_axi_register_channel.v \
  axi_crossbar_addr.v arbiter.v priority_encoder.v
```

#### Arbitration and return IDs

Address decoding supplies the region. The arbiter tags the selected ID
with its source, and the return path drops that tag after routing.
A single source adds no tag bits. A single-port selector still has
two physical bits, both zero for a valid selection. When an upper task
shares its one `mmap` across children, the bank crossbar for the
enclosing `hmap` keeps the child IDs and the combined thread count on
that source.
The standalone `axi_register_rd` and `axi_register_wr` modules expose the
same register slices on separate field pins.
Register type 0 bypasses storage, 1 inserts a
single slot and higher values use a skid buffer. Synchronous reset clears
the handshake state while the payload registers keep their clock enables.
Both sides of the crossbar honor their per-channel register settings.
Return traffic follows the ID of the beat leaving the master-side register.
The memory can already be presenting another ID at that point.
Read bursts from different IDs may interleave. If a memory has no
beat for the granted task, another memory with a waiting beat can
take that grant. A stalled valid beat keeps its grant until accepted.

The address decoder holds each command valid until its own handshake.
It acknowledges the input once all commands for that address have left.
Each master limits reads and writes independently. Its arbiter accounts
for the address accepted this cycle before granting the next one. A final
read beat or write response frees a slot for that grant in the same cycle.
An active ID stays on one destination until its outstanding count reaches
zero. A new ID takes the first free slot.

An unmapped address selects the local decode-error responder. It consumes
the same transaction capacity as a memory access. A failed read returns
the requested number of beats. A failed write drains through the last
data beat before offering its response.

### Edit the Verilog interface

Child controllers, memory bridges, FIFOs, rings and AXI wiring share one
declaration index per parent. A separate index covers the local FSM.
Each records the first port and first storage declaration for a Verilog
identifier, including escaped spellings. A fresh declaration must be unique
in its namespace. A wire or an explicit storage range cannot conflict
with its port, whichever is added first. A separate `reg` with no range
takes the port width. To require a physical port, its direction and width
must match. The range must be identical or resolve to the same bit count.
For internal wires only a proven width difference prevents reuse.
Use `MutableModule::declarations()` to add ports, signals, instances
and logic. Its exclusive borrow keeps names stable. `claim_pin` reserves
one Verilog identifier for one connection in the batch. The declaration
can come before or after the claim. `require_wire` returns the optional
synthesis attribute for editing after the width and storage checks pass.
Rename or remove declarations between batches.
The next index sees those changes. In both ANSI and body port declarations,
`MutableModule::from_parsed` keeps inline storage, including procedural
`output bit` ports and the pull-down on `tri0`. ANSI inputs retain their
qualifiers and default values. Separate `wire` and `reg` declarations
take precedence. Replacing the upper-task body demotes registered outputs
to nets for child and controller wiring.
HLS cleanup recognizes escaped and ordinary spellings of the same signal.
It clears old assignments to `ap_done`, `ap_idle` and `ap_ready` so the
task controller can drive those nets.

`MutableModule::from_parsed` keeps the order of ports and of leading
standalone `wire` and `reg` declarations.
RTL bounds and parameter defaults use the same Verilog tokens as the
simulator. `Expression::from` stores the source once, including spaces
that separate operators or end escaped identifiers. `Expression::as_str`
borrows this spelling. Each `Parameter` retains the whole declared type
in `data_type`, including signedness and all packed dimensions. Defaults
supply widths only when storage preserves their value. For example,
`parameter [3:0] W=17` stores 1. Neither the compiler nor the simulator
can use 17. Each default retains the number of bits guaranteed to hold
nonnegative results. A bare `signed` declaration needs room for a sign
bit in the inferred width. Otherwise the default stays unresolved.

`Width::as_str` gives all packed ranges in declaration order. Reuse one
`tapa_rtl::port::Widths` per module. It resolves parameter defaults once
in declaration order. Each batch of edits borrows the current parameters
and shares their values across all port and wire checks. The compiler
and simulators use `tapa_protocol::verilog::Parameters::packed_width`
to multiply the ranges of bit vectors. The compiler treats integer atoms,
typedefs and aggregates as opaque. Neither a member range nor a range inside
`$bits` in an initializer can establish the width of a pin. Alias pins
and replacement interfaces keep symbolic ranges and opaque types.

A whole-module edit can replace the first range of a bit vector. Ports and
standalone signals retain their declared type, other dimensions and
initializers, including names grouped under one type.
Standalone signals also retain synthesis attributes. For non-ANSI ports,
separate nets and variables such as `tri`, `logic`, `var logic` and `bit`
stay in the body with their port declarations. Emission uses the current
`body_text` to choose the header form. It rejects an added wire or
register that redeclares storage still in the body. Declare
variable inputs such as `input logic` in an ANSI header. Only standalone
`wire` and `reg` declarations enter the editable signal list. A port with
separate storage supplies its own width.

Custom RTL shells and local controllers start from typed ports with
`MutableModule::from_ports`. Module and pin names must be nonempty.
Each pin must have a unique Verilog identifier. The builder checks
contextual keywords and unusual spellings in the full declaration.
A generated shell has no original source for `with_port_aliases`.

`MutableModule::from_interface` rebuilds an existing interface, using
registers for `bit`, `logic`, `reg` and `var` vector outputs. For an
upper task, `MutableModule::from_upper_task` also removes HLS controller
artifacts and makes driven outputs nets. A top with AXI-Lite control
rebuilds its internal signals. Neither path inherits wire drivers or
register initializers from the original body.

### Coordinate launch and completion

`TaskInstance::launch_fields` lists each scalar or memory argument
in child argument name order, with its width per lane. Local FSMs and
distributed controllers use the original invocation after flattening.
Placement checks scalar declarations in source order and counts one
address per direct memory, including an async bridge.

For an indexed scalar such as `p[0]` in a task graph, use the reported or
exact input pin first, then the shell spelling `p_0` or its HLS alias.
Distinct scalar inputs must keep distinct physical pins. Private argument
wires retain subscripts using escaped Verilog identifiers.
Distributed control requires a positive declared scalar width that
agrees with any resolved RTL width. A local FSM forwards each scalar and
base address through a one-cycle output register. The port and its parent
wire preserve self-contained ranges. For a range that refers to a child's
parameters or constant functions, both use the resolved pin width or fall
back to the graph width.

Local and floorplanned control use the same two modules from
`tapa_control.v`. Compile each generated `<task>_fsm.v` with the support
file from the **same build**. TAPA packages include both files. From the
[VecAdd work directory](../start/full-compilation.md), check the generated
controller with Icarus Verilog in Verilog 2005 mode.

```sh
iverilog -g2005 -s VecAdd_fsm -tnull rtl/VecAdd_fsm.v rtl/tapa_control.v
```

For both local and floorplanned control, the external ports and timing
stay the same. To [inspect waveforms](../howto/fast-cosim.md), look
inside the controller instances for the state registers. The local
FSM lets synthesis optimize across the controllers.
It accepts start while idle and releases its joined children on done.
A floorplanned controller keeps its placement boundary, waits for the
reset pipeline to clear and can remember one new start during a run.
It waits for the routed release to clear all completions before
reporting done. In both modes, a detached child can hold a start and
queue one more while waiting for ready.

In distributed control, each retained upper scope registers its scalars
and base addresses for one cycle. A child in the same slot takes these
values, start and any release directly from its owner. For a child in
another slot, Launch and Reset follow one route through separate pipeline
stages. Launch carries start in bit 0, release in bit 1 for joined children,
then the scalars and base addresses. Each scalar uses the child's declared
width and each base address occupies 64 bits. Only joined children send
Completion back.

#### Tool process ownership

`tapa-floorplan` owns the external CBC process. Keep the `tapacc`
frontend process in the analysis step. The drivers in `tapa-xilinx`
own Xilinx tool invocations.

## Work-state and frontend contracts

Use the [local analysis example](build.md#use-the-built-tapa) to produce
both graph files from the same C++ source. If a binding differs between
those files, start at the schema boundary. If it differs only in the
emitted RTL, check [hierarchy lowering](#preserve-the-logical-hierarchy).

### One typed state document

Start from `<work-dir>/tapa.json` when a step cannot resume. It is the
single JSON file that passes graph and flow state between steps. Check
both the version stamp on `WorkState` and the frontend schema version on
its nested `TaskGraph`. Checkpoint version 7 keeps the original hierarchy
as the source of execution order and distinguishes absent resource counts
from measured zeros. Readers reject unsupported versions.
Reanalyze and rebuild packaged kernels and hosts together.

Use strings for task levels and synthesis policies, route channels
and register schemes, and the simulator in an AI Engine manifest.
For example, write `"synth": "hls"`. A one-key object such as
`{"hls": null}` is invalid.

An argument's JSON path includes its index within the child group. For example,
`tasks.Top.tasks.Add[1].args.x` identifies port `x` of the second `Add`.
The same path in a work state starts with `graph.`.

Every `istreams` and `ostreams` declaration carries `chan_count` in
the graph, including an array of one channel. That channel keeps its
index in both graph bindings and kernel argument names. An empty
array has no bindings, PL shell parameters or kernel argument IDs.
A single `istream` or `ostream` is a distinct declaration. An hmap is
a `mmap` port with a positive `chan_count` and `chan_size` on the same
declaration. Other ports carry neither dimension.

The AI Engine build checks the entire 32-bit argument span, including
Vitis ring registers, before assigning indices. In Rust, pass an iterator
of first indices and port references to `kernel_arg_index`. The graph
renderer borrows scalar names in `GraphOptions::rtp_args`. Both steps
work per declaration even for a large stream array.

#### Record the platform

For `xilinx-vitis` builds with `--platform`, synthesis records
`flow.versal` from the same hardware archive as the part and clock.
The archive's `xsa.json` selects a single `HPFM` file. For archives
without that manifest, TAPA requires exactly one `.hpfm` entry.
A part or clock override leaves this flag unchanged. Linking an `.xo`
and implementing a Vitis floorplan both require the recorded value,
including `false`. The field is absent before synthesis, for other
targets and for builds without a platform.

#### Check FIFO endpoints

Every `produced_by` or `consumed_by` reference must name a child instance
that binds the stream in that direction. A stored FIFO needs a reference
for each bound direction. An unbound direction has none. A depthless
external port such as a projected PLIO can omit its references.
Each stream still has at most one reader and one writer when there
is no FIFO entry. The compiler checks both directions on graph loading
and before a hierarchy transformation can discard a conflicting reference.

The `producer` and `consumer` of each `FifoBindings` are the child
`PortBinding` values. Their invocations identify the placement vertices.
Their ports supply element widths and frame sizes, including on forwarded
streams without explicit references. The external declaration gives the
direction for matching the HLS pins.

A bound external stream can omit its FIFO entry. In that case
`FifoBindings::definition` is `None` and the compiler infers a depthless
binding from the child arguments. Nested tasks forward the pins,
including frame views. The kernel still instantiates any frame banks,
ring movers and AXIS adapters the stream needs. An ordinary HLS stream
without an entry uses the measured pins directly. For a flattened design,
the FIFO entry in the physical projection determines this choice.

#### Identify the AI Engine entry point

An AI Engine kernel includes the translation unit that defines its entry
point. For an explicit specialization this is the definition's own file.
When a frame changes a template task's signature, `tapacc` records the
qualified symbol of its concrete entry in `aie_entry`. An explicit
specialization defines that entry directly. An implicit instantiation uses
its wrapper so other specializations still see the original declaration.

For other templates, `tapacc` can record a call in `aie_entry` with global
qualifiers on type arguments. Target selection and placement still use
`readable_name`. If qualification would also expose a default argument
or change a member pointer declarator, the original spelling must be
unambiguous at the generated call site.

Kernels without an `aie_entry` call `readable_name` directly. The wrapper
looks up either entry from global scope with `::`. Its function, parameter
and frame counter names avoid hiding the task or the names in its
template arguments.

The kernel wrapper passes one tuple of ADF ports per stream array, including
an empty tuple for zero lanes. An `async_mmap` tuple holds the read request,
read data, write and response ports. Unused ports are `nullptr`.
For an unused memory parameter, `tapacc` records `"aie_movers": {}` and
the wrapper supplies four null pointers. An absent `aie_movers` field on
an AI Engine kernel's memory parameter means channel analysis is missing. The
`write_addr` and `write_data` channels share the same ADF output. A GMIO
or ring output passes the frame buffer by reference together with a pointer
to its release counter.

### Preserve the logical hierarchy

The original task hierarchy remains authoritative. `flow.flatten_hierarchy`
selects physical RTL lowering without replacing that semantic graph.

C++ calls can pass a whole stream array or a slice. The frontend records
each binding explicitly. For example, passing two channels starting at
`q[4]` to `in` binds `in[0]` to `q[4]` and `in[1]` to `q[5]`. An array name
by itself cannot stand for a binding on either side. Graph loading and
direct lowering of a typed graph check the declared channel count and lane
indices, even when an argument claims to be a scalar or carries a constant.
A stored FIFO has one logical element width. Both declared endpoints
must agree before flattening or RTL generation, even if the module
headers use the same padded pin width. A physical graph may omit
intermediate port declarations. A known stream width and frame size still
apply through those calls. The FIFO must hold a whole frame and its two
ends must agree on the frame size whenever both move frames. A forwarded
frame view needs a declared stream port at each level for the width and
direction of its bank pins.
RTL can supply missing pin information, and a destination register can
resize a named scalar.

A depthless FIFO cannot extend an array. Exact port declarations
and local FIFOs with storage keep their own names. Frame and ring
inference, AI Engine partitioning, host scheduling and RTL generation use
these same bindings. A custom RTL shell exposes every declared port.
Before generating its pins, the compiler checks every invocation for a
binding to each port and each lane of a stream array.

Every call to a nested task must bind each name that its body forwards.
Even when a port declaration is absent, every use must agree with the
incoming binding. For example, a top-level RTL header can expose both
`q_din` and `q_dout` bundles. A nested `istream` argument supplies only
the read side.
Unused ports and lanes can remain unbound. A local FIFO with storage
supplies only stream connections. Scalars and memories with the same
name keep their incoming bindings. A frame lookup inside a task can
follow a local FIFO. A lookup through a call stops at the child port if
a local FIFO with that name supplies the frame.
The hierarchy walk checks bindings
before flattening, so a missing argument cannot capture a same-named
kernel port. A kernel argument such as `q[0]` keeps its identity beside
a local FIFO called `q`, even if the graph omits the argument's depthless
FIFO entry. If lifting a local queue would reuse a top port's name,
flattening gives the queue a private key. This also protects an external
stream identified only by its bindings. Two explicit FIFO declarations
that lift to the same key still conflict.

Flattening counts task occurrences before visiting individual calls.
These counts check the endpoint indices and size each leaf's call list.
An invocation is identified by its child definition and its index within
the parent. `FlatProjection::occurrences` lists calls in preorder, starting at
zero. Each `TaskOccurrence` records the `definition` and `source_index`.
Its `owner` indexes the invoking scope, or is absent for a call directly
from the top. A leaf's `flat_index` selects a call to the same definition
in the flattened top. The original invocation
owns the arguments and join policy. Each controller collects completions
from its own joined children. The root also waits for output rings to
drain. Generated RTL, constraints, reports, and metadata are fixed-name
artifacts around the state file, not additional task-graph schemas.

### Serialize placement and select FIFO storage

In `FloorplanResult`, placement regions are inclusive `Coor` rectangles and
route stages are individual `Slot` coordinates. The state file encodes them
as tags. An instance placed at `SLOT_X1Y0` shares a region with one placed at
`SLOT_X1Y0_TO_SLOT_X1Y0`. Both serialize as the full rectangle.

RTL generation, XDC rendering and packaging share a `RoutedFloorplan`
index. Placements, slot usage and every pipeline stage must fit the grid
stored in the plan. `FloorplanResult::referenced_regions` lists these
regions for device checks. Each channel has at most one path. A crossing
has distinct endpoint slots and each Body register sits on its path.
Saved plans can repeat slots and list registers in any order. All
stream, memory and control routes to a known child must agree on its
slot even when the placement is missing. Control paths share the global
controller slot. A local controller shares its child's slot. Both
controllers for a nested upper task share the global slot.
When a placement spans several slots, the controllers and their route
endpoints must share a slot inside all applicable rectangles. Packaging
uses `FloorplanResult::routed_projection` to include the original upper
scopes. A supplied path constrains its endpoints even when the plan omits
a placement. A supplied route fixes the slot inside a larger declared
region when checking for missing stream or control routes.
Checking for missing control channels requires both the
child and global placements. Every placed child without a control route
must fit the same slot as the global controller and all other unrouted
children. Overlap with the global rectangle alone is insufficient.
When checking for missing stream routes, these children use the common
controller region. A local controller also narrows its child's declared
region when a global placement or a control route establishes distributed
control. Missing child placements remain unknown.
When both Launch and Reset are present, their paths, schemes and
register placements must agree. The reset guard
covers each child's reset latency plus the longer of its completion
latency and the longest stream or AXI latency.

When the flattened PL top is available, a stream route must name an
internal FIFO. A control route names a child invocation. A direct AXI
route must identify that child's memory argument and the top port bound
to it. These checks apply even without placement information. Without a
graph, a plan can establish only path and placement constraints.

A child placed apart from the global controller needs Launch
and Reset routes. A joined child also needs a Completion route back to its
owner. A detached child never sends completion. Detaching an enclosing
scope leaves the child's own policy intact.

For streams, the known producer region must contain the first slot and
the known consumer region the last. Disjoint placements require a route.
Two endpoints assigned to the same single slot cannot have a route.
Tasks linked by unrouted streams must have a slot in common. A missing
or ambiguous task placement breaks the chain. A FIFO's own region
identifies its storage. Loading a checkpoint leaves the plan intact so
`tapa floorplan` can replace it.

Ordinary FIFOs and pipeline tails share the storage selection in `fifo.v`.
A one-entry ordinary FIFO uses a forwarding register. Deeper FIFOs use
shift registers below 128 entries, then block RAM, with UltraRAM from
36 bits by 4,096 entries. RAM FIFOs size the last address to the pointer
width so both the address wrap and the full check use depth minus one,
including at power-of-two depths. A pipeline tail lowers ready early to
cover the return path and accepts writes already in flight. Its
shift-register read address has a separate fanout-limited register.

A floorplanned FIFO of depth 64 or less with no crossing uses the same
storage with one cycle of ready feedback. The local producer can hold a
pending write while ready is low. The compiler connects the write enable
to that registered ready signal so the FIFO accepts the word only on a
handshake.

The [JSON writer](https://github.com/tuna/tapa/blob/main/tapa-core/tapa-cli/src/state/json.rs)
atomically publishes state and small JSON side files. Vendor tools write
their own projects and reports directly.

<a id="tapacc--tapa-ir-conformance"></a>

### Frontend and IR conformance

`//tests/apps:analyze_test` checks each sample's graph with
`tapa_ir::TaskGraph` and verifies the rewritten source manifests.
The saved graph must explicitly include an upper task's `fifos` map,
even when empty. The bandwidth and GEMV kernels use portable TAPA
integers, so the analysis test can run both without vendor headers.
The multi-file capability tests share one analysis of the two input
translation units. A separate single-file vector addition checks that
the frontend produces the expected four tasks.

Compare [frontend output](https://github.com/tuna/tapa/blob/main/tapacc/frontend/program_builder.cpp)
with [graph bindings](https://github.com/tuna/tapa/blob/main/tapa-core/tapa-ir/src/bindings.rs)
when changing a schema field or invocation. `tapacc` tracks one port
per C++ parameter position, so a forward declaration can rename a
parameter or omit its name. The first definition supplies the port
names and owns body analysis. Each later definition and its calls must
agree with that owner. Matching definitions share one record.
Differences stay in input order until task targets determine which
checks apply. Each syntax tree links canonical
Clang declarations to the same program-wide keys. An unannotated forward
declaration alone needs no task record. An invoke or annotation binds
the task even if a later file supplies its definition.

For a single Clang command, the rewrite reuses the syntax tree and the
index of declarations, ports and invokes. The vendor scan and macro
rewriter share pragma tokens. With multiple commands, even for the same file,
the frontend indexes all translation units before merging. It then
reparses them one at a time so only one syntax tree needs to stay live.

On replay the rewriter checks every selected definition, including the
owner's. Graph ports and generated parameters must keep the names the
index assigned after template pack expansion.
A mangled template name can retain a dependent parameter type. Every
visible specialization of a selected task must agree on the substituted
signature, including channel directions. Type aliases may differ.
Whenever two files can both determine a port width, the scalar or
payload widths must agree. A declaration can leave a record incomplete.
A conflicting signature or width stops expansion and rewriting of that
translation unit. A caller's operands depend on the interface it saw.
The rewriter uses this index to distinguish tasks from same-name
helpers. The stream-close check uses it to locate each PL leaf definition.

An implicit specialization links to its primary template and records
which parameter each expanded port came from. Discovery selects reachable
functions in place. Each owns its graph signature and resolved target.
Only upper tasks have a graph of instances, streams and forwarded ports.
Generated movers have no source declaration.

Hierarchy checks use canonical declaration order and keep overloads
distinct until name validation, which uses a specialization's generated
name. The same invocation list supplies both
the selected definitions and the calls that issue hardware instances.
Only positive-count calls reachable from the top propagate synthesis
targets and frame routes. Cycle checks also cover dormant definitions.
The guard table reserves source names when choosing generated names.
Only discovered tasks can conflict over the same guard.

#### Template selection and replay

The merged graph selects helper guards once. Each template's guards
belong to the function that spells its body. Each variant uses the
task's synthesis target and the enclosing flow to select its signature,
interface shell and pragma rules. The rewriter binds the indexed
signature to local Clang declarations. Only a primary template needs a
local signature. It combines the selected specialization's name and target
with the template's own unexpanded parameters. Unselected upper tasks
keep their middle HLS interface. Only the translation unit defining the
selected invoker emits the wrapper. The rewriter checks selected calls
in every visible definition. The owner rechecks each direct call against
its indexed callee, C++ argument count and hardware bindings before
expanding replicas. Empty names and host-only executables can shift
positions between translation units. Replay borrows the owner's expressions
for type checks and diagnostics. A whole `mmaps` preserves its region
indices, while a single memory port takes the next region. The parser
tracks accesses by parameter position or local handle name. Only direct
stream construction creates local storage. The parser traces copies and
references through statically selected operands and diagnoses unresolved
handles at the invoke. Stream arrays advance independently for readers
and writers. A reference shares its source's cursor, and a copied handle
advances its own. An `async_mmap` can pass to only one child port. Each
local FIFO has a link to its declaration for diagnostics until the parser
checks its endpoints.

#### Sequences and replicas

Each active `tapa::seq` argument must identify a counter with a known
start. The index records its first position and uses per replica, keeping
large repeats compact and preserving the host's left-to-right binding
order. The owner checks for `int` overflow before converting each position
to the child port type. Shared upper definitions must agree on each
converted value.

#### Namespaces and generated movers

When a wrapper or mover crosses namespaces, the rewriter qualifies
its parameter types from Clang declarations. A definition can use an
alias unavailable at an earlier declaration. When the two spellings
differ, every copy of the wrapper uses the type spelling common to the
declaration and definition. This preserves shared public aliases of
private types. The graph keeps the original payload spellings.

Each AI Engine kernel's `async_mmap` reserves a read and a write mover.
Only the directions the kernel uses join the task index. Movers follow
the kernel definition. An implicit specialization of a shared template
puts its movers with the wrapper because a translation unit can include
the template without instantiating it. Shared definitions must agree on
directions and response ports. For a mover in a shared header, the HLS
source list contains only its owner so the generated top function links
once. The retained graph holds no AST pointers. JSON emission uses the
task index and groups instances by child task identity in hardware name
order.

#### Emit formal port bindings

A call reuses its indexed arguments in formal port order. The owner
checks every replica, sharing source names and literals across replicas.
Only a sequence needs a converted value for each replica. The task index
owns the ports and the rewrite fills them in place. JSON emission expands
each call, computes source lanes from the first index and stride, and
derives each argument's name and category from its formal port. The
AI Engine end-of-transmission check follows FIFO endpoints through
forwarding tasks by parameter position and lane. In a PL leaf or a helper,
each stream alias can refer to several ports. The visitor follows both
arms of a runtime choice and applies a fixed subscript to each possible
array. The JSON FIFO records only the immediate producer and consumer as
task and instance pairs.

A shared table of the five `async_mmap` channels drives both HLS FIFO
emission and the selection of read, write and response paths for
AI Engine movers. Each concrete kernel definition contributes the channel
set for each memory port, including an empty set for an idle port. The
interface check compares these sets before the rewriter inserts movers.
Only the owner follows helper bodies to size the kernel stack.

Before writing the rewritten tree, `tapacc` serializes the graph as UTF-8
JSON. A serialization error leaves the previous tree intact. The CLI
prints the graph only after the source files have been written.

### Rewrite source files and includes

The mirror records one relative file path per line in
`.tapa-tree-manifest`. A path cannot contain a newline. Before pruning
old files or writing new ones, `tapacc` checks the paths from both runs.
It leaves unrelated files and directories alone. Inside the output tree,
a parent directory must be a real directory. An obsolete file or symlink
owned by the previous run can give way to a new directory.

Within each translation unit, a header is user code if any lookup reaches
the same file through a user search path, even when a system lookup came
first and a guard skips the later visit. The mirror follows nested
quoted includes whenever Clang resolves them relative to the header,
even when a macro supplies the name. Headers found only through separate
system search paths stay outside the mirror.

The index collects mirror paths across translation units. Within a
translation unit, literal includes of a header protected by `#pragma once`
or `#import` use the copy Clang entered, even through hard links.
Other hard links keep separate paths so a new visit after `#undef`
can resolve its own relative includes.
A macro that selects a header through system search keeps its operand
because another expansion may select a different header. System
`#include_next` directives keep their spelling.

AI Engine kernel wrappers include each task's translation unit by its
relative path from `kernels/` to the rewritten tree. This keeps a source
named `graph.cpp` or `kernels/<instance>.cc` distinct from the generated
files. The graph declares its wrappers directly in `graph.cpp` so a user
header named `kernels.h` stays visible to the kernel compiler.
Remote builds mirror both directories with the same relative layout.
A build fails before replacing a directory that contains a selected source.

HLS and AI Engine search the mirror root before the sorted external
include directories.
If a bare angle include would find another header first, the rewriter
names the target's external directory explicitly. Quoted includes try
the including file's directory first. If a rewritten tree key would select
another file there, the rewriter uses the target's relative path from
that directory. Otherwise, when Clang has quote-only directories
(`-iquote`), a new tree key written from a subdirectory uses angle
brackets so the mirror root takes precedence over those directories.
An unchanged operand can still reach an original header through `-iquote`
or system search. `#pragma once` sees the original and its mirror as
separate files.
These checks leave `#include_next` alone because its search resumes after
the directory that supplied the including file. Moving that file can
change which same-named header is selected.

Each translation unit indexes edits by original source location. Backend
variants copy only replacements inside the selected definition. They
compose their own insertions before the file adds line markers. Include
operands are relocated first, so each retained copy uses the new path
and removing a task body also removes its nested includes.
All visits to a computed include such as `#include HEADER` must keep
the macro or require the same replacement. Use separate include lines
when the expansions need different rewrites.
Repeated inclusions can contribute disjoint edits. Overlapping edits
must agree, and all translation units that share a header must produce
identical bytes. Backend variants share the recorded macro tokens but
compose their edits independently. Guards and edits use Clang's full
spelling of an expansion, including arguments after a macro alias.
Insertions and replacements share token boundaries inside an expansion.
Each original token can be replaced once, and the expansion retains its
`_Pragma` operators.

A conditional can select a task signature and share the body after
`#endif`. When a replacement or generated guard would split a conditional,
the rewriter moves the affected directives and skipped alternatives
around that edit. Complete groups inside the body or signature keep
their position. Use the same selectors for split declarations in analysis
and synthesis. Keep device-dependent alternatives in complete declarations
or inside the task body.

At a shared token boundary, a task's closing guard and generated wrappers
precede the next declaration. Its leading attribute lists start at the
expanded opening brackets, even when a macro supplies only the name.
A Vitis or SLASH PL top gives its definition and fallback declaration
the same C linkage. Vendor stream headers stay outside that block.

Generated `#line` directives preserve user locations and identify
inserted lines with a `tapa:` prefix.

### Represent arrays and vectors

In the graph, `mmaps<T, N>` expands into `N` individually named memory
ports. Stream arrays and `hmap` each keep one port with a channel count.
A stream carrying `vec_t<T, N>` packs integer and fixed-point lanes at
their declared precision, recursively for nested vectors. The FIFO adds
one EoT bit to the whole payload. Scalar vector parameters and memory
elements retain the C++ object layout. A forwarded memory binding must
preserve this element width. A parent `mmap` can supply an `async_mmap`,
and an upper `async_mmap` can supply one child with either view. HLS can
still transfer multiple elements per AXI beat.

Port names must be unique within a task because each invocation binds
its arguments by port name. `tapa-ir` uses strict deserialization,
including unknown-field rejection and full-document validation.
Only `upper` tasks can invoke children. The hierarchy walk rejects any
invocation under a `lower` task, even a call with no arguments, so that
flattening cannot silently discard work. An empty list of instances
invokes no task.

### Assign control names

An upper PL task keeps scalars and single non-ring streams by name.
`Task::control_names` resolves a memory or ring from its source
name before flattening brackets. A numbered lane such as `a[0]` or channel
zero of an `hmap` named `a` owns `a_0`. A direct address named `a_0`
appends `_tapa` until the base is free of declared parameters. Compare
these names as they will appear in RTL. For example, channel zero of
`c[1]_bank` in a saved graph owns `c_1_bank_0`. Alongside a parameter
`c[1]_bank_0_tapa`, a direct address named `c_1_bank_0` therefore takes
`c_1_bank_0_tapa_tapa` in either declaration order. The frontend, RTL,
placement, packer, linker and simulator use this same base.

Each lane contributes a `<base>_offset` control. A ring also contributes `<base>_host_frames`,
`<base>_kernel_frames` and `<base>_ring_shape` after the last argument.
Only parameters left in the signature can occupy a generated control name.
Vitis and SLASH kernels expand stream arrays to AXIS lanes first. A stream
array `mem_offset` leaves `mem_offset` free for the address of `mem`.
Nested tasks and HLS kernels keep the array parameter. HLS cosimulation
recovers each stream parameter by dropping the final `_s` or lane number
from its logical FIFO argument. A definition shares one layout across
its signature, interface pragmas and body.
Forward declarations use their own parameter spellings. On a collision,
append `_tapa` until the name is free. No natural control ends in that
suffix. For example, a memory `mem` alongside a scalar `mem_offset`
gets the control `mem_offset_tapa`. Graph names and host
argument positions stay unchanged.

The AI Engine partition determines which files accompany a Vitis XO.
For a hardware link, `VitisLinkMode::Full` takes a PL-only kernel and
`WithAie` requires a graph and connectivity. VCK5000 always requires
a controller with its graph. Direct Rust callers can request one on a
custom platform with `WithAie { pl_control: true }`. Hardware emulation
requires host graph control. Only PL-only candidates can stop at
`PostRouteTiming`. Set the job's `work_dir` and query
`VitisLinkJob::artifacts_dir`, `report_dir`, `log_dir` and `temp_dir` for
its layout. A timing probe's output must stay inside its artifacts tree.

The Vitis linker and cosimulator reconstruct the same PL kernel from
`tapa.json` as the packager. A crossing PLIO can occupy the first alias of
a memory address. The bus then takes the next free alias. In `kernel.xml`
the ring registers use that final bus name and avoid all argument names,
including memory lanes and PLIOs. The packager and simulator decode their
addresses using the original HLS controls, where the crossing FIFO was
local. Floorplan candidates already have this kernel in memory.
For a saved plan,
`render_xdc(result, Some(flat_top))` resolves the pipeline and FIFO
hierarchy even when source names collide. Use `None` only when the
hierarchy is unambiguous without the graph.

#### Distinguish rings from ordinary memory lanes

The Vitis packager marks each ring in `kernel.xml` with its logical
`tapa::stream<T>` type and the memory address qualifier `1`. Ordinary memory
lanes keep their pointer types. The bus, bank placement and offsets follow
the same rules for both. The marker survives linking, so XRT can find the
ring arguments without the task graph. Cosimulation also checks the ring
owners against the graph, including during setup and resume. For hand-written
XML without markers, the graph identifies the rings.

In argument ID order, TAPA appends one register triple per ring in memory
argument order. Each triple contains two 32-bit counters (host, then kernel)
and the 64-bit shape. XRT and cosimulation verify the names, order and
widths against the ring arguments before starting the pumps. Both runtimes
reserve these registers for the pumps and expose all other scalars to the host.

#### Run the conformance test

On Linux, [run the frontend conformance test](contributing.md#testing).
It invokes `tapacc` on reference kernels and parses their graphs with
production Rust types. A fixture written by hand can miss a disagreement
between the C++ producer and its Rust consumer.

## Runtime boundaries

The public task, stream and memory interfaces live in `tapa-lib`.
When the host supplies a package or a bitstream, the library enters
`frt` through its C ABI. For CPU simulation the host uses the same
C++ interfaces.

Each thread owns its FRT error message until its next call or thread
exit. C++ static destructors can still check and release queues after
that storage is gone. Those calls return their usual status and
`frt_last_error_message` returns null.

The analyzer, host and HLS headers share the `task` and `executable`
declarations in `tapa/base/invoke.h`. Template selection can affect a port
type, so the same copy restrictions apply in all three builds. C++14
analysis and HLS bind an executable override by rvalue reference. The
C++17 host constructs the parameter in place, including when a factory
returns a const value. Only the host creates a scheduling scope and uses
the enclosing function name for stream logs.

The host headers and library share private C++ types for recording task
calls. Use both from the same TAPA build. After an upgrade, recompile all
host and kernel objects linked into the executable and relink it.

### Divide responsibility across runtime crates

- `frt-shm` owns shared-memory queue geometry and the DPI configuration
  exchanged with simulator processes. Argument names stay in that
  configuration. A segment filename identifies the process and a counter,
  so long names never have to fit in a filesystem component.
  Only the creator unlinks a segment.
  Once cleanup removes a name or finds it missing, the mapping stays
  live and subsequent cleanup leaves any replacement file intact.
  Other errors keep the name owned so a later cleanup can retry.
  If a reused process ID encounters an occupied name, the creator tries
  the next counter value without touching the existing file.
  Ownership starts when the file is created, so a failure while sizing,
  mapping or handing the path to C++ also releases the name.
- `frt-cosim` reads the packed `WorkState`, derives kernel argument and stream
  metadata, generates testbenches, and launches XSim or Verilator.
  `CosimContext` keeps each segment with its bus address and each
  default queue with its active stream binding. The ordered maps write
  the DPI configuration directly. Each automatic run keeps a private
  `dpi_config.json` until the simulator exits and passes its absolute
  path in `TAPA_DPI_CONFIG`. Setup writes the same format in the work
  directory for manual runs and resume. Binding a host queue changes
  the path sent to the simulator and keeps the default queue alive. Each stream
  records its kernel direction as `dir` (`in` or `out`). The host checks
  each queue's reader and writer at launch. DPI repeats the check on
  the files it maps, since a path can change after setup.
- `frt-dpi` exports one set of AXI, stream and control callbacks through
  both simulator libraries. At startup each driver binds its streams by
  logical name. DPI checks each direction and frame size against the
  configuration and returns an index into the open streams. Transfers
  use those indices so names cross the simulator boundary only once.
  On failure the callback reports the problem and returns an error to
  the driver. XSim needs its engine alive to report failure to Tcl.
  Both simulators pass packed two-state vectors with the least
  significant 32-bit word first. On the little-endian simulation host
  this places the low byte first. Every import of one DPI function has
  the same signature. The shared SystemVerilog testbench sizes AXI
  vectors to the widest master and stream frames to
  the largest padded payload plus one marker byte. Each call transfers
  only its port's low bytes, including its own marker for a stream.
  The simulator keeps the buffer live and separate from mapped storage
  for the call and synchronizes access to the transferred bytes.
  The testbench holds a peeked HLS FIFO token until the DUT accepts it.
  One DPI call retires that token and peeks the next one on this edge.
  AXIS transfers the token into the slot on refill.
  Ordinary DPI reads and writes copy the common prefix directly and
  clear any remaining destination bytes. Only PLIOs need a temporary
  token to assemble or split beats.
- `frt` selects fast cosim (`.xo`/`.zip`), XRT (`.xclbin`), VRT (`.vbin`),
  or AI Engine simulation (a `tapa compile --aie-sim` package) from the
  artifact path and tracks buffer transfer, execution, completion, and
  timing. Fast cosimulation releases temporary work and extraction
  directories on kill or drop. Cleanup can retry a failed removal.
  It leaves user-specified work directories and any replacements of
  released directories untouched.
  On Unix, FRT preserves native path bytes for XRT's `.xclbin`, explicit
  library paths, extracted SLASH PDI files and the simulator IPC socket.
  The C entry point requires UTF-8 artifact paths.
  FRT selects XRT on first use. GMIO calls use device and buffer handles
  from that installation, so FRT resolves their extra symbols in the same
  library when it first opens an AI Engine top.

The linker and VRT deserialize the same `tapa_ir::vbin::SystemMap`.
It contains one kernel, the execution platform, the shell (service by
default) and the positive clock frequency in hertz. Both readers
validate the kernel address, arguments and memory connections. VRT
binds the scalar values and buffers. On hardware, it checks writable
register addresses again after mapping them into BAR0.

#### SLASH completion and cleanup

The VRT board and SLASH simulator share argument checks, register writes,
completion polling and the 60-second wait in `frt/src/vrt/ctrl.rs`. Each
backend supplies its memory transfers and register access.
The scalar register image uses the same little-endian bits as fast
cosimulation and XRT. For example, a 12-bit argument passed as `fb ff`
writes `0x00000ffb`. VRT rejects values longer than the declared byte size.
For simulation, the controller sends `exit` only after `vpp_sim` has
acknowledged `start`. The backend closes the socket and reaps the child
before releasing the extracted files, even if startup failed.

#### Shared compiler contracts

`frt-cosim` depends on `tapa-ir` and `tapa-protocol` as its contract crates,
so archive schema changes are checked by Rust types across the two Cargo
workspaces. It does not depend on compiler engines or the CLI.

### Package memory and stream interfaces

The Vivado packer treats the HDL directory as a literal path and adds
source paths in lexical order. It runs Tcl scripts from the root first,
then scripts one directory below it, sorting each group by path. The
order affects the IP manifest and the XO content ID.

The packer identifies an M-AXI pin by its Verilog identifier, including
both the prefix and the channel suffix. Escape markers belong to the
source spelling and are ignored for lookup. A declared AXI stream can
have a name such as `m_axi_queue`.
Its `TDATA`, `TVALID`, `TREADY`, `TKEEP` and `TLAST` pins stay on that
stream, including when the packer renames a memory master.

For each `hmap` channel, project the master named by
`ControlNames::kernel_arg_names` in host argument order. A single-channel
`hmap` can use an unnumbered master if its numbered master is absent.
Every required master needs at least one recognized M-AXI pin. Report
a missing channel before installing custom RTL so that later arguments
keep their host indices and register addresses.

For XO and SLASH packaging, `AxiParameters::Tapa` sets `HAS_BURST`
and `SUPPORTS_NARROW_BURST` to zero once per physical M-AXI master.
The Rust `PackageXoInputs` builder leaves attributes unchanged by default.
With `AxiParameters::ByArgument`, supply an ordered list of parameters
under each logical argument name. Shared masters merge those lists in
argument order and reject conflicting values for the same key.

Vivado folds case when inferring interfaces and individual pins.
Reserve the clock, active-low reset, interrupt and AXI-Lite control
interface first. Then claim streams in argument order, followed by
memory masters. When names overlap, assign the later interface a
`_tapa` suffix and repeat until the name is free. Reserve every XML
interface before choosing aliases, even when the RTL header omits its
pins. For example, two streams named `q` and `Q` can use physical
ports `q` and `Q_tapa`. AI Engine connectivity still names the original
arguments, which the linker maps to these ports.

Skip names used by the top module in any conditional branch,
including instance and named block identifiers. A helper module's own
ports and names after a dot do not occupy the top's namespace.
Only the packaging copy of the top RTL and the XML port binding
use the new name. Argument names, IDs, offsets and the synthesis tree
stay unchanged. The packer bridges each renamed pin at the module
boundary and reuses its storage. Both ends keep the element type and
unpacked dimensions. An initializer stays on the original signal. A
signed output keeps its sign when a wider parent consumes it, even when
only the separate storage declaration supplies the sign. Copying an
inline enum to the local signal would redeclare its literals, so the
packer reports the affected pin. Use a named type instead. For example,
put `typedef enum logic [1:0] {Idle, Busy} State;` in an included
SystemVerilog header and declare the pin as `output State status`.
When a separate net or variable declaration inherits `signed` from all
its ports, the packer makes that sign explicit. Vivado and XSim can
apply one port’s sign to an entire comma group, while Verilator and
Icarus apply it to that port alone. If a renamed signed pin depends
on such a mixed declaration or conflicts with its storage type, packing
reports the pin. A port that inherits its sign from conditional storage
declarations needs the same sign in every branch. Give the pin its own
explicitly signed declaration if it should always be signed.
Unrelated groups, parameters, initializers and procedural logic stay in
source order.

### Interpret kernel.xml

In `kernel.xml`, the AXI-Lite control port spans at least 4 KiB. Larger
register maps extend through the word HLS reserves after the final
argument, including any ring counters at explicit offsets. AXI stream
arguments take no space in this map. In `KernelXmlPort`, leave the
scalar interface empty or name `s_axi_control`. The packager declares
only that control port. An explicit register offset changes the address
alone. Automatic and explicit scalars both reserve whole 32-bit words
and use the host object's power-of-two size.

The XML reader shared by fast cosimulation and XRT orders kernel arguments
by numeric ID. IDs may have gaps. Two arguments with the same ID would
share one host binding, so the reader rejects the package. Fast cosimulation
uses the XML port to bind M-AXI and AXIS signals and keeps the argument name
for the host buffer or queue. It prefers the exact port name and accepts
a case-insensitive match only when unique. If neither name exists, it
checks the conventional pins derived from the argument name. Arguments
on one M-AXI bus share its handshake and retain distinct base addresses,
whether programmed through control registers or wired to direct HLS pins.
AXIS arguments each need a distinct host queue name and a distinct
resolved port. Two queues cannot share one stream handshake.
In an HLS wrapper each scalar and memory address needs its own input.
Cosimulation reports the pin if it also carries a task handshake, a
selected FIFO or peek signal, or another direct argument. A FIFO binding
report can select a group but cannot give it a second driver.

For a scalar, an explicit bit width takes precedence. Otherwise the
reader uses `hostSize` in bytes, capped by `size` when present. Without
`hostSize` it tries the primitive C type, then `size`. Integer specifiers
can occur in any order. The qualifier `const` and signs `signed` and
`unsigned` must be separate words. An alias such as `constint` therefore
needs width or size metadata.

XRT passes up to eight bytes per PL scalar in little-endian order through
the Vitis `xrtRunSetArgV` extension. XRT copies up to the register size,
so a padded 16-bit argument keeps its two value bytes and gets zero
padding. The kernel and AI Engine runtime parameters receive the same
bits, including floating-point NaN payloads.

The XML reader decodes character references before selecting the
platform, emulation target and kernel, just as it does for arguments.
When a separate user kernel exists, it treats
`tapa_aie_pl_control` as the AI Engine controller. A PL top can use
that name if it is the only kernel with that name, no other user kernel
exists and its vendor, library, name and version (VLNV) match
`tapa:xrtl:tapa_aie_pl_control:1.0`.
XRT checks that the controller can reach every runtime parameter and
iteration count before the first successful graph launch. Later launches
reuse the same tile assignment and program the current scalar values.

### Prepare the simulator

The DUT port scanner treats `state$end` as one identifier. Escaped names
extend to the next whitespace, even across `//` or `/*`. When matching
modules, instances and registers, the scanner skips macro definitions,
including continued lines and register comments inside them. It does
not expand macro calls. It borrows the top module's declarations and
resolves ranges after collecting module-level parameter defaults.
A shadow in a task, function or generate block cannot set a port width.
The compiler and simulator resolve a default and its storage range
against earlier parameters in the module. This applies to stream,
control and AXI pins.
The renderer releases the RTL source before expanding the template.
Both simulators resolve the master wire ranges with `$bits` on DUT
pins. The memory interface takes separate read and write ID parameters
from the request or response pin on each channel. A width that the
scanner cannot resolve uses `$bits` on the local request wire.

Both runners use the same SystemVerilog stream, memory and AXI-Lite models.
XSim writes `tb_<top>.sv` and uses the same path in `run_cosim.tcl`.
Verilator writes the wrapper in `tb.sv` and drives its clock from
`tb.cpp`. The wrapper instantiates the kernel as `dut`.
Its usual name is `tb_<top>`. The Verilator wrapper omits leading
underscores from the kernel part of this name. A conflict in the
packaged RTL adds enough trailing `x` characters to keep the wrapper
and its AXI interface distinct. Each render inspects the HDL files in
order for name conflicts. When it needs a DUT declaration, it uses
the first match from that same pass.

With an `XsimRunner`, Rust callers use
`runner.render(&spec, &context, tb_dir)` to get the matching
`(wrapper, script)` strings.
`frt_cosim::tb::xsim::render_tb(&spec, &context)` renders just the
SystemVerilog.

The testbench escapes the DUT module name and direct HLS scalar pin
names so SystemVerilog keywords can identify Verilog modules and ports.
Generated signal names use the kernel argument ID. Both renderers require
strictly increasing IDs and accept gaps. Stream 7 uses `stream_valid_7`
and `stream_ready_7` for its handshake. The high bit of `stream_token_7`
holds the marker and the low bits hold the payload. A shared AXI master
uses its first argument's ID. DUT pins and host queue names keep their
package spellings.

The Tcl script carries the target part, DPI library and XSim options.
It adds the RTL, headers and data to Vivado as one list in archive order.
It sources the package's Tcl scripts in order before adding the XCI files
as a second list and upgrading the IP. Empty lists are skipped.
Package scripts should look up included headers by name. Vivado can
discover them during the scan, so their positions in `get_files` can vary.
In batch mode it checks that the testbench reached its own finish point.
XSim can report a successful process exit after a fatal assertion or a
premature `$finish` in the DUT. The GUI stays open for inspection.

The renderer escapes each input path as a single Tcl word. `xelab` passes
the DPI search directory to the linker without quotes, so the renderer
uses the nearest parent that needs no quotes for `-sv_root`. It puts the
remaining path without its extension in `-sv_lib`, preserving shell escapes
inside Tcl braces.

Both backends carry 32-bit register offsets to the DUT boundary.
The wrapper sizes each address to the corresponding pin and checks
the elaborated write address width before starting the kernel. This
zero-extends addresses on wider pins. The renderer also checks the write
port when its width is known from the RTL or Verilator header.
An eight-bit address port would send a
write at `0x100` to the start register at zero. Ring requests also check
the offset against the active channel before each transfer. A narrow
read port can serve a low counter even when writes need more bits.

#### Verilator input files

A relative `VERILATOR_BIN` is searched first under `RUNFILES_DIR`
(or `TEST_SRCDIR` when unset), then in the launch directory. FRT
resolves a relative `VERILATOR_ROOT` against the launch directory.
`VerilatorRunner::commands()` selects the executable and headers once
and returns a function that prepares a fresh command for each build pass.

Verilator searches both its working directory and the directory for
generated C++ when a module or include is missing. FRT builds and runs
in a fresh directory with its own testbench so neither Verilator nor
Make can use files left by another design. Both backends pass the RTL
files in archive order so macros and packages can precede their users.
FRT recognizes file extensions regardless of case and retains the original
filenames. Verilator compiles `.v`, `.sv` and `.vh` files in order and
stages `.svh` headers for explicit includes.
Both inspect HDL declarations even when comments contain non-UTF-8 bytes.
ROM data files are separate from those declarations. XSim setup restores
the implicit wire default between sources unless a file starts with
`default_nettype`. It keeps the source bytes after the directive.

Both runners check the testbench output paths before preparing sources.
An input cannot depend on a generated wrapper, driver, `run_cosim.tcl`
or `xsim_init.tcl`, even through a symbolic link. The runners replace
old testbench files without writing through links to other files.
A symbolic link can select the work directory. Directories FRT creates
beneath it for publication or the XSim project must be real directories.

Use `SimRunner::prepare` for setup only. To run a simulation, call
`SimRunner::spawn` directly with the work directory. It builds the
current design and returns a `Simulation` containing the child and
any private directory the child needs. Keep that directory alive
until the child exits.

Verilator resolves missing modules from an IP library generated from
supported `*_ip.tcl` files. Packaged RTL takes precedence. Malformed IP
settings produce a warning naming the model. Elaboration fails if a
required module has no implementation. Setup includes unused models.

FRT publishes the current inputs in `rtl/` and the generated build files
in `obj_dir/`. Automatic and manual builds look up each IP model by
its extensionless module name in `ip/` under the RTL directory. A file
of the same stem can implement another module. For explicit includes,
FRT also writes `<module>.sv` beside the RTL unless a supplied file
already has that name. It publishes the staged files by rename, preserving
unrelated files and the targets of old links. It uses hard links where
possible and streams a copy otherwise.

Verilator handles nonblocking assignments in combinational processes.
FRT preserves assignments and comparisons in the supplied RTL.

Setup uses the packaged declarations without invoking Verilator.
A live launch first runs `verilator --cc` on the DUT alone. Its public
header gives port directions and bounds even for conditional pins.
The renderer decodes those names to Verilog spellings and checks the
bindings. A second pass builds the wrapper and the driver together with
`--no-timing`. The executable remains `obj_dir/V<top>`.
`verilator::render_tb` returns the wrapper module name, its source and
the C++ driver. See [manual execution](../howto/fast-cosim.md#manual-verilator-run).

Escaping a pin never renames its host buffer or stream. The model
preserves the original UTF-8 bytes of each DPI lookup key by casting
packed bytes to a string for names that need escaping.

### Sample stream and control handshakes

The package selects one stream protocol for the whole kernel. An HLS
ZIP uses HLS FIFOs, including for custom RTL. An XO or a SLASH ZIP
with a root `kernel.xml` uses AXI streams. Each stream needs a distinct
host argument name and a distinct group of DUT pins, even when
constructing a `KernelSpec` directly. Both testbenches check these
bindings against the DUT when rendering.

A direct Rust caller uses `CosimContext::new` to create live register queues
for rings. Rendering checks ownership and rejects scalar values for the
reserved registers. For manual Vitis register access without rings, set
`context.control` to a shared `frt_cosim::control::Control` before rendering.

During reset neither simulator accepts an interrupt or commits a
transfer on a memory or stream port. XSim can still peek at a FIFO
and check output space.

Both testbenches hold an HLS kernel's `ap_start` until the rising edge
that samples `ap_ready` or completion. They retire stream transfers on
the completion edge before finishing. A stream output transfers with
`write` and `full_n` asserted for an HLS FIFO, or `TVALID` and `TREADY`
asserted for AXIS. A held write keeps its place until the handshake.
Both simulators stop if an accepted beat cannot be queued.

One scratch frame serves all stream transfers. The FIFO pin packs EoT
directly above the payload. The host queue stores EoT or AXIS `TLAST`
in the last byte after any padding. A read pin and its peek pin receive
the same packet. The model commits outputs only on an accepted transfer.

XSim samples on the rising edge. Nonblocking updates to each input
take effect together. For HLS the push records when it fills the FIFO,
even if the host drains it immediately. AXIS checks a full queue again
after the write to see if space opened.

The Verilator driver settles inputs before the rising edge. It services
AXIS streams before each active cycle and HLS FIFOs after the falling
edge, including the final retirement. An HLS FIFO can consume and
refill on the same cycle. After completion Verilator and the XSim AXIS
model wait for four quiet output samples. Ten million cycles without
draining indicate a host and kernel count mismatch. XSim HLS waits
for one quiet rising edge.

#### AXI-Lite register transfers

The AXI-Lite master transfers 32-bit words on the low four byte lanes.
Before the first transfer, the wrapper checks the active handshake pins
for one bit each and the data and strobe pins for at least 32 and four
bits respectively. It zero-extends writes on wider pins and reads the
low word of a wider response.

The wrapper programs the kernel from a table of address and data pairs.
The first request runs that table. Later requests service the host's ring
commands. Each write holds the address, data and response channels until
their individual rising-edge handshakes. The wrapper updates the master on
the falling edge and leaves an idle cycle between writes.
Packaging and cosimulation check the same AXI-Lite register layout.
Arguments start at word-aligned offsets from `0x10` onward. The first
four words hold control and interrupt state. Memory addresses and wide
scalars occupy multiple words, each written with all four byte strobes.
No two arguments can claim the same word, even on a shared memory bus.

Each simulated argument carries the address decoded by the selected
slave. An offset in `kernel.xml` must agree with the slave and cannot
supply a missing address. Both drivers and the ring pump use that binding.

Packaging and cosimulation look for control maps in files ending in
`_control_s_axi.v` or `s_axi_control.v`. Ring packaging requires
`<top>_control_s_axi.v` and checks the staged replacements. When several
files or modules qualify, both readers prefer modules instantiated by the
top, including arrays of instances and Verilog's `macromodule` spelling.
Helpers without a register map contribute no addresses. All selected
maps must agree. With no matching instance, both readers prefer the
conventional filename. Ring packaging also looks for the named
`<top>_control_s_axi` module within a shared file.

A low-word address comes from a module-level `localparam`, including
the shared type of a comma-separated group. Declarations outside the
selected module, in a conditional generate or in a procedural block
cannot supply the address. The reader checks the full expression and
its storage with the same arithmetic as a packed range. For example,
`8'h1_c`, `8'h10 + 8'h0c` and `8'h10 + 3 * 4` select byte 28. An identifier
such as `_12` leaves the address unresolved.

A conditional declaration needs an unconditional declaration of the same
physical name, including case and the `_DATA` suffix. An unpacked address
array has no single offset. If a new declaration or the end of the
module interrupts a low word before its delimiter, the address is
unresolved. The reader stops before HLS alias recovery for any unresolved
or conflicting low word on the selected slave. A slave without low-word
declarations can supply offsets in HLS register comments, including a
single module's preamble. For a multiword argument, the lowest byte
address gives its first word regardless of comment order.

A frame ring can also issue a read during the run. The wrapper samples
address acceptance after stream signals settle and captures data on the
response edge. The simulation timeout covers stalled control transfers.

### Size and bind host buffers

An HLS ZIP stores each mmap element's width in the graph.
RTL generation, Vitis packaging and HLS ZIP simulation use the master's
`RDATA` and `WDATA` pins to size its byte lanes. Each declared data pin
must have a known whole-byte width. Both must agree when present. If
the master also declares `WSTRB`, its width must be one bit per data byte.
Only when both data pins are absent does the graph supply the width.
Packages with `kernel.xml` use the bus width in that file. A port's
`dataWidth` takes precedence over the argument width. Each resolved
data pin must hold that payload and `WSTRB` must have at least one bit
per byte. Extra high lanes are padding. Reads zero them and writes
ignore them. Both simulators reject a resolved data width of zero for
a memory or stream argument.

For AXI streams, fast cosimulation checks the resolved RTL pins against
the same directions and handshake widths that RTL generation uses.
`TVALID`, `TREADY` and `TLAST` each carry one bit. `TDATA` must hold the
declared payload and fit in its whole-byte frame. For example, nine bits
in XML permit a 9-bit or 16-bit custom RTL pin. For missing or
unresolved widths, XML supplies the payload width.

Both simulators check an explicit pin direction even when a packed
bound needs elaboration. A conditional declaration or a macro in the
port type can also change the direction, including one inherited from
a preceding comma group. Verilator checks the directions and exact
bounds again after elaboration.

For bounds, defaults and addresses, the reader evaluates parentheses,
unary plus, `$clog2`, products, integer divisions, sums and differences.
Binary arithmetic uses checked nonnegative signed 32-bit values. The
reader also checks that every intermediate fits the width guaranteed by
the operands. With four-bit parameters `W=15` and `K=3`, the unsized
decimal in `[W*K-1:0]` widens the product, giving a 45-bit vector.
In `$clog2(W*K)+0`, the zero cannot widen the argument. The product can
wrap, so the reader leaves the width unresolved. With eight-bit
parameters holding those same values, `localparam N = W*K` stores 45 and
`[N-1:0]` has 45 bits. Register addresses allow no parameter references.

HLS can transfer a 96-bit record on a 128-bit bus. With
`parameter DATA_BITS = 64 + 64`, the compiler and simulators recognize
`[127:0]`, `[2*64-1:0]`, `[DATA_BITS-1:0]` and `[1:0][63:0]` as the
same width. They multiply packed dimensions of bit elements. A typedef
with an unknown element width, an unpacked array or a conditionally
declared data port cannot establish a single bus width.

For nonempty host mmaps, `frt` rounds simulated storage up to 4 KiB pages
to accommodate the last beat. Upload and readback copy only the bytes in
the host buffer. Automatic runs can keep an owned segment when the new
binding needs the same allocation size. Once kill releases a filename,
rebinding uses a new one. Setup-only runs replace the segment so an
earlier manual configuration cannot use a later binding.

Fast cosimulation and XRT issue host buffer transfers in increasing
kernel argument ID order. In fast cosimulation, XML arguments with the
same memory name share one segment at its first ID. The last successful
binding supplies its host buffer. XRT binds each ID separately, even
when several buffers use the same memory bank. Transfer order does
not order accesses inside the kernel.

Fast cosimulation and PL kernels on XRT reject buffer replacement and
upload while the simulator or kernel is running. A resumed cosimulation
needs no simulator or DPI library. It reopens the saved segments and
skips uploads. Rebinding a shorter host buffer leaves all simulated
bytes intact. The host byte count must fit the mapped segment, including
its page padding. The saved configuration does not record the original
host byte count.
Calling `read_from_device` during a run schedules a copy at `finish`
for each bound output buffer.
Polling leaves these requests pending. Replacing a buffer after polling
cancels only its own copy. The replacement receives no data from the
pending request, and `finish` still copies the other outputs.
A successful explicit download after polling satisfies the pending
requests too. Otherwise `finish` retires them even if a transfer fails.
Killing an active run or failing to complete it cancels its requests.
Each new run needs its own readback request. A launch rejected before
startup leaves existing requests in place.

Killing an XRT PL run stops the AI Engine graph without waiting for
the PL kernel. The XRT C interface cannot cancel the PL command.
Before reusing the instance, the runtime checks that the driver has
retired the command and the output pumps have delivered the final
frames. Until then it rejects a new launch, transfers and changes to
buffer or ring bindings.

#### Shared memory buses

When memory arguments share a physical M-AXI interface, the simulators
use one set of AXI handshakes and route each beat by address. Each
argument keeps its control register. Arguments sharing a host buffer
name use one segment. The host takes the initial base of the first
such argument in ID order and keeps only bits available on every
attached bus. Each segment must fit the declared address width, even
when it has its own bus. After binding, the host moves an overlapping
segment to the next free boundary shared by all its buses. The alignment
is at least 64 bytes and covers a full beat on the widest bus (128 bytes
for a 1024-bit master).
The host commits new addresses only after every segment fits.
A resumed map must already fit without overlaps.

Each declared read and write address pin must reach the last byte of
every segment on its bus. A direct HLS offset pin only needs to hold
the corresponding base address. For example, a 12-bit address pin
can carry a 16-byte mapping at `0xff0`. One more byte would wrap to zero.
The simulators check resolved declarations and leave symbolic address
widths to elaboration.

At startup both testbenches register each master's buffers in ascending
base order. The DPI library resolves each host name once. On the first
beat it freezes these tables for the rest of the simulation. For each
beat it selects the greatest base at or below the address, falling back
to the first buffer below its base. It clips the beat to that segment's
mapped size. Bytes outside the segment read as zero and ignore writes.
A write touches only the mapped bytes
enabled by `WSTRB`, preserving host updates to other lanes. The host and
device still need to synchronize access to the same bytes.
Both generators use the same M-AXI pin catalog and crossbar queue limit
from `tapa-protocol`. Both simulate the same 26 pins. Each resolved
pin must face the direction specified by the catalog. The DUT drives
the master addresses and consumes direct offsets. Each simulated pin
with a known fixed width must match the catalog.
This includes one-bit `VALID`, `READY` and `LAST`, two-bit responses,
three-bit transfer sizes and eight-bit `ARLEN`. Verilator uses the
elaborated widths in the generated C++ header,
including for FIFO handshakes. The wrapper connects the remaining
outputs when declared, preserving their waveform names and independent
read and write lock widths. It spells out every pin of an escaped master.
A compact master with a bare prefix reuses the 26-pin macro and adds
any declared waveform outputs.

Each physical bus owns its request and response queues. Both simulators
sample handshakes on the rising edge and process buses in order.
XSim offers the next responses using nonblocking assignments on that
edge. The Verilator driver requests all offers before the next rising
edge, so each read sees the storage preceding writes on that edge.

The read queue returns `ARID` on `RID` and the write queue
returns `AWID` on `BID`. Read and write IDs can differ in width. Within
each pair, both pins must have the same width. Packaging and XSim
check known RTL widths. Verilator uses its elaborated header because
unequal pin widths can share a C++ type. A symbolic ID can await
elaboration in either simulator.
Both drivers model incrementing bursts. Each data handshake advances the address by the
transfer size. `ARLEN` determines `RLAST`. `WLAST` triggers the write
response, so the drivers need neither `AWLEN` nor the burst-type outputs.
A stalled read holds its offered data even across concurrent writes.

### Manage frame rings across launches

Both runtimes check scalar and memory bindings against the argument kind
before changing device state. When opening an XO, fast cosimulation
resolves each frame ring to its argument ID. Only an AI Engine top has
a PL shell that binds data and frame-count PLIOs to those IDs. A PL top
can use the same stream names for independent crossings.
[`frt/src/ring.rs`](https://github.com/tuna/tapa/blob/main/fpga-runtime/frt/src/ring.rs)
owns each pump and joins it before releasing the mapping.
An input pump fills its next frame before waiting for a free slot. An
output pump drains the synchronized slot directly. The kernel can reuse
that slot only after the pump advances the host counter.

At launch, FRT checks each ring and GMIO queue for at most one reader
and one writer. One argument in each direction can share a feedback
queue. The check uses the opened file's identity, including for pumps
retained across launches. For simulated rings it also checks the
direct simulator streams at their configured paths.

XRT retains pumps across launches and restores each host counter on close.
Rebind an XRT ring only between runs. The queue stays bound even after
PL completion while the pump drains its final output frame.
An input pump can keep a partial frame between launches. Explicitly
rebinding its stream starts a new transmission, even at the same queue
path. The pump discards any partial input frame and retains completed
frames and counters. A replacement waits for launch. FRT opens and
checks the final bindings before any pump can use a replacement.
Each slot must have room for one element and its end flag. An invalid
path, a narrow slot or a role conflict leaves the new queues untouched.

If a pump fails, polls and waits report an error while the kernel is
still running or the pump has undelivered output.

Cosimulation reserves the fixed-size ring segments when opening the
device. Each launch uses those segments with fresh pumps, stream queue
attachments and counters. The host closes the register queues before
joining the pumps. Only the pump samples the final kernel count in
cosimulation, so a pending register reply cannot block host polling.
Before starting the next simulation, the host discards any pending ring
register requests and replies from the previous run. This leaves the
host stream queues and their bindings intact.

### Run an AI Engine graph

[`tapa_ir::aie::package`](https://github.com/tuna/tapa/blob/main/tapa-core/tapa-ir/src/aie/package.rs)
defines the AI Engine simulator manifest and the
top-level GMIO arguments shared by `tapa-cli` and `frt`. Both package
readers check that each GMIO transfer carries one frame of whole elements.
When FRT opens a package, it checks that each stream has its own
logical name and kernel argument index. Names must be nonempty file
stems without a slash or NUL byte. Multiple runtime parameters can read the same
scalar index. A stream cannot share that index. The host can still
bind a producer and a consumer to one feedback queue.
The simulator checks that PLIO transfers contain whole 32-, 64- or
128-bit beats before starting either input or output workers. The AI Engine
wrapper assigns ADF port indices as it declares the parameters in
`graph.cpp`. The kernel definition reuses that exact signature.
`tapa-xilinx/templates/aie_graph.cpp.j2` renders port declarations,
constructors and nets from the same ordered connections. The graph binds
external interfaces before kernel pins. Each GMIO and its kernel buffer
must agree on a positive frame length in words. The NoC burst choice
and simulator transfers use this checked length.
For PLIOs, GMIOs and rings, the AI Engine leaf determines the frame size
even when upper tasks forward the stream.
The partition records the checked size of each kernel buffer in
`AiePortKind::Streams::frame_words`. The two ends of an internal net
can have different framing. The stream keeps the element width and
frame length for transfers outside the kernel.
`AiePortKind::Streams` uses `AieChannels::Array` for the tuple passed to
an array parameter, including a one-lane array. `AieChannels::Single`
holds one stream index and, for an output ring, the index of its
count PLIO. The wrapper writes the count when the producer returns.
The count uses a physical output without taking a host argument slot.

In Rust, `Port::aie_movers` holds a boxed `AieMovers` with optional
read and write task names (`Box<str>`). The graph JSON stores them in
`aie_movers`. Each `AieMemoryPort` in the partition carries the same pair,
the memory name, the first stream index and whether the write mover
returns acknowledgements. The active channels occupy consecutive stream
indices in tuple order. When reads are absent the write request takes
the first index. `AieMemoryPort::channels()` gives the stream index and
direction for each active slot.

The `value` of `AiePortKind::Scalar` keeps the argument resolved through
the enclosing tasks. `ArgSource::Name` selects a top-level runtime
parameter. ADF names each use `rtp_<argument>_<kernel>_<input>`.
The kernel's position in the partition and its ADF input index
distinguish repeated uses of the same argument. All three indices
start at zero. The ADF template uses this address in port declarations,
connections and simulation updates.

When FRT opens an XRT image, it reads the complete decimal argument
index to select the scalar and checks that the parameter occupies 1,
2, 4 or 8 bytes. It prepares native parameter and drain names once.
Before starting GMIO transfers it checks every scalar binding and
validates the host queues just as it does for frame rings.
The drain flag has its own ADF input and no scalar argument. The runtime
writes `rtp.txt` in the order the simulator entry point reads host arguments.
`ArgSource::Literal` supplies the converted bits in the generated wrapper.

#### Mixed PL and AI Engine partitions

The compiler walks mixed bodies in depth-first graph order to derive the
AI Engine partition and physical PL kernel. It rewrites only retained
callers of mixed tasks. Direct calls keep their indices within a child
definition. Lifted calls append to those lists. For each rewritten owner,
ranges into the lists preserve the original graph order for kernel
generation and tile pins. The host still follows C++ invoke positions.
A lifted call inherits the outer position and any enclosing detach.
An illegal sequential step names the original caller and callee.
If an inlined FIFO would reuse a top argument's name, it gets a private
key before its endpoints are rebound. A crossing with that key uses
the same private PLIO naming rule as the memory channels below.

Like hierarchy flattening, the partitioner keeps call arguments in formal
name order for lookup. Local FIFOs take precedence over those bindings.
A leaf consumes its arguments immediately. An upper call keeps its own
list until all its children have been visited.

The compiler checks tile pins and PLIO annotations across the complete
source graph. PLIO width requests follow the original stream bindings.
The partition and PL projection share the port index built while checking
the reachable hierarchy. For a ring shell, the compiler looks up the
expanded top lanes separately. For each selected AI Engine net or PLIO,
it keeps the FIFO depth and the first binding in each direction. PL
storage planning also adds implicit external bindings and computes
the number of frame banks.
If no crossing enters a subtree, the compiler visits it only to lift
internal FIFOs. A retained AI Engine scope emits no net for a FIFO with
neither endpoint. Inlining a mixed PL scope lifts even unused local
FIFOs and checks their names.
The hierarchy check also resolves forwarded scalar names in empty
AI Engine subtrees. The compiler can skip those bodies during inlining.
A forwarded stream or memory can still require a binding at the top.

Cycle detection, tile placement and crossing reports read the same
`AiePartition::stream_endpoints()` table in partition stream order.
Each entry gives the optional producer and consumer as a kernel index
and a `ChannelRole`. The table rejects unknown streams and duplicate
claims, including claims on the side owned by a PLIO or GMIO.
Stream and frame ports contribute edges to the cycle graph. Memory
channels and output ring counts have the auxiliary role. They count
toward external traffic but cannot create application FIFO cycles.

The source graph and host schedule keep the original invocation labels.
The PL graph must expose the AXIS identifier used by ADF and the link
configuration. For a mixed call named `stage-0`, the local crossing
`mid` becomes `stage_0_mid` on the PL side. After adding the memory
movers, the compiler renames a conflicting private FIFO and its child
bindings together. The compiler reserves top ports, FIFOs and ADF
stream names before assigning generated memory channels in partition
order. If the preferred name is taken, the channel gets the private
pin `tapa_mover_s<index>` using its partition stream index. Memory
channels and FIFO crossings also use this pin for names with consecutive
underscores, which Vivado forbids in block-design nets. If the prefix
is taken, the compiler appends `x` characters to it. The host plan,
ADF graph and PL kernel use the same pin. Private names cannot resolve
collisions between public arguments, including individual memory lanes.

A lifted PLIO and a local queue can have distinct graph names but the
same RTL spelling. For example, `x[0]_mid` and `x_0_mid` both become
`x_0_mid`. The PLIO retains its AXIS interface and the local queue keeps
its storage instance. The adapter and its child or frame channel share
a private FIFO bundle. The adapter's instance name comes from that bundle.
Each instance keeps its name through emission. The RTL builder rejects a
conflict with another instance or a declared port, parameter or signal.

#### Host scheduling

The compiler counts AI Engine kernels and host calls separately in the
original task graph. It reserves space for each list before expanding
the calls. Synthesis checks the schedule before launching vendor tools.
When cosimulation opens an XO, it derives the schedule and the PL shell
from the same graph in `tapa.json`. A standalone AI Engine simulator
receives the schedule as `host_tasks` in `manifest.json`.
The plan starts with the top body and lists calls in source preorder. Each
entry assigns a call to PL or AI Engine, or expands an upper body with a
local instance name and its direct call count. When the host expands a
detached call, all of its descendants inherit detach just as they do in
the PL kernel and software simulation. Only diagnostics reconstruct
the full source path from these names. Each PL or AI Engine call lists
stream arguments in declaration order, expanding each bundle in ascending
channel order. A slot holds the PLIO name for a crossing and `null` for
a private stream. The top resolves names against the crossing table.
Nested tasks use their own bindings. The host plan, PLIO width checks
and physical projection join the same instance names with underscores,
independent of which body expands first.
All width requests along a crossing must agree, including requests on
inlined ports.
Each recorded `async_mmap` has one binding at its parameter index.
An AI Engine memory crossing takes that binding once.
The remaining bindings start host memory servers with their tasks.
When a PL memory mover runs in software, it uses a temporary host
server. The mover waits for the server to consume even zero-length
requests and stop polling before it releases the channels.

The host checks call and stream counts before scheduling. Stream labels
remain available for logging. When a task yields, the worker suspends
both the current recording and the argument being bound. Another task
on that worker can record or schedule its own calls independently.
Hybrid launches use the same stream lanes, memory views and sequence
values for device binding and host recording. For each PLIO backed by
a host ring, the recorded body gets a private stream view.

A synchronous hybrid `tapa::invoke` creates the outermost `tapa::task`,
joins the scheduled work and restores the previous SIGINT handler
before closing the device. A `tapa::task` call with a `tapa::executable`
override records the same plan and schedules it beside the other calls
in the active task. The device and recorded calls share ownership of
the launch, including the selected stream views and replay queues.
This keeps them alive even when a detached caller returns first.

FRT checks queue ownership before starting any AI Engine relay or recorder.
A live input and output can share a queue. Replay reads every port,
including the expected outputs, so each recorder needs its own queue.

#### Hybrid PLIO transfers

Hybrid cosimulation visits the host plan once to mark the AI Engine
stream slots and memory channels as PLIOs in the DPI configuration.
A shared queue holds whole C++ elements while
the kernel XML gives the AXIS beat width. `frt-dpi` splits or assembles
one element at a time, least significant beat first. Even on a one-beat
PLIO, it sets outgoing TLAST on the last beat of each element and ignores
incoming TLAST. PLIO TLAST does not terminate the TAPA stream.

### Keep the C ABI consistent

When tapa-lib opens a device, `frt_instance_bindings` visits the streams and
plan once. The device lends each name and optional ring to the callback
directly from the manifest or kernel metadata. The C++ instance copies
the names, ring information, stream slots and memory bindings before
the callback returns.

[`frt/tests/c_api_header_test.rs`](https://github.com/tuna/tapa/blob/main/fpga-runtime/frt/tests/c_api_header_test.rs)
compares the checked-in `c_api.h` with fresh cbindgen output. From the
repository root, generate a candidate outside the source tree and review
the diff.

```bash
mkdir -p build
(cd fpga-runtime && cargo run -p frt --example gen_c_api) > build/c_api.h
diff -u tapa-lib/tapa/host/frt/c_api.h build/c_api.h
```

A clean comparison prints nothing. For an intentional change, update
the consumers and copy the reviewed header into `tapa-lib/tapa/host/frt/`.
Run the header test again.

## Implementation conventions

- Give reusable logic one typed implementation. Add a local alias for
  colliding names, such as `tapa_ir::Port as IrPort` and
  `tapa_rtl::Port as RtlPort`.
- Return structured errors from engines. Render diagnostics at the CLI.
- Keep a unit test near the behavior it checks. Use `tests/functional/`
  for interactions and `tests/regression/` for larger designs. Review
  golden changes for their effect on semantics and byte equality.
- Keep functions focused. Introduce an abstraction only when it simplifies
  a real use case.

## Public API surface audit

[Development CI](https://github.com/tuna/tapa/blob/main/.github/workflows/dev-branches.yml)
compares the public Rust API of `tapa-protocol`, `tapa-ir` and `tapa-rtl`
with the baselines in [`docs/api/`](https://github.com/tuna/tapa/tree/main/docs/api).
Use the same versions as CI to distinguish a tool change from an API
change. These are the pins for the audit only.

```bash
rustup toolchain install nightly-2026-07-30 \
  --profile minimal --component rust-docs-json
cargo +nightly-2026-07-30 install cargo-public-api --locked --version 0.52.0
```

Generate candidate listings in `build/`. The first command runs from the
repository root. Each Cargo invocation runs from its own subshell.

```bash
mkdir -p build/public-api
for crate in tapa-protocol tapa-ir tapa-rtl; do
  (cd tapa-core && cargo +nightly-2026-07-30 public-api --package "$crate") \
    > "build/public-api/$crate.public-api.txt"
  diff -u "docs/api/$crate.public-api.txt" "build/public-api/$crate.public-api.txt"
done
```

An empty diff means the listing matches. Revert an accidental API change
in the implementation. For an intentional change, review every difference,
copy the affected listings into `docs/api/` and update the relevant
documentation in the same commit.
