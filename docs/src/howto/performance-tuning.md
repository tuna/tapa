<a id="performance-tuning"></a>

# Find a throughput bottleneck

Start with a passing kernel. Decide how many **useful results per second**
you need, then compare that goal with the rate of each task, channel and
memory interface. A faster clock helps only if the pipeline can stay busy.

## What you need

Keep the [compiled kernel](../start/full-compilation.md) and its
`work.out/` directory. Record your input size, requested period, platform,
tool versions and measured runtime. Compare the same workload after each
change. Separate kernel time from host setup and transfers.

### Work out a target for VecAdd

Each result needs two 4-byte reads and one 4-byte write. Suppose every
task can start one iteration per cycle, every memory request completes
in time, and the design achieves a 3.33 ns clock period.

| Quantity | Calculation | Ideal steady state |
|---|---|---|
| Clock frequency | 1 / 3.33 ns | About 300 MHz |
| Results | 1 addition per cycle | About 300 million/s |
| External traffic | 12 bytes per result | About 3.6 GB/s total |

These are upper bounds under those assumptions. They exclude pipeline
fill and drain, memory stalls and host overhead. If one reader starts
a new element only every two cycles, the entire graph can produce at
most about 150 million results/s at that clock.

## Prioritized checklist

<a id="1-check-initiation-interval-ii-in-synthesis-reports"></a>

### 1. Read the loop schedule

Open `work.out/hls/Add/report/csynth.rpt` for VecAdd. In the loop row,
find the **achieved initiation interval (II)**. Repeat for the reader and
writer. In one U55C build with Vitis 2025.2, the addition loop took
10 cycles per iteration but had an II of 1. Its iterations overlap, so
it can accept a pair each cycle while inputs and output stay ready.

If a loop is sequential, request `[[tapa::pipeline(1)]]`. If the achieved
II stays above one, inspect scheduling warnings for a dependency, memory
port conflict or long operation. Resolve the named constraint and check
the new report.

<a id="2-check-memory-throughput--consider-async_mmap"></a>

### 2. Check the memory path

Compare bytes per second at the target rate with the bandwidth available
to each port. Verify the bank assignments in your [connectivity file](floorplan.md#assign-memory-banks).
Two readers sharing a bank can contend even if the board has plenty of
aggregate bandwidth.

With `tapa::mmap`, HLS schedules the requests. If request latency leaves
the compute task idle, try [asynchronous memory](../concepts/async-mmap.md)
to overlap requests and responses. Check the counters in
[Lab 2](../tutorials/lab-02-async-mmap.md) before timing the result.

<a id="3-check-stream-depths--fifos-too-shallow"></a>

### 3. Look for a blocked stream

Record a [fast cosimulation](fast-cosim.md) waveform with
`-xsim_save_waveform`. Find the first edge that stops transferring.

- A continuously empty FIFO points toward the producer or its inputs.
- A continuously full FIFO points toward the consumer or its outputs.
- If bursts stall a producer but the consumer can keep up on average,
  try a larger `tapa::stream<T, Depth>`. Check the storage cost afterward.

For a run that never finishes, first check [counts and termination](../troubleshoot/deadlocks-and-hangs.md).
A deeper FIFO cannot supply a missing element.

<a id="4-find-resource-hotspots-with---enable-synth-util"></a>

### 4. Check which tasks use the fabric

Open `work.out/report.yaml` or use `work.out/report.json` for scripts.
For VecAdd, `area.breakdown.Mmap2Stream.count` is 2 because both inputs
use the same reader. Look at the instance count as well as per-instance
LUT, FF, BRAM, URAM and DSP use. A `performance.source` of `hls` means
the reported `clock_period` is an HLS estimate. Use post-route timing to
check the achieved clock.

HLS can undercount control and interconnect logic. For tighter estimates,
rerun synthesis after analysis with the original platform and clock.

```bash
tapa -w work.out synth \
  --enable-synth-util \
  --platform xilinx_u55c_gen3x16_xdma_3_202210_1 \
  --clock-period 3.33
```

Vivado performs out-of-context synthesis once per distinct direct child
of the emitted top. With `--flatten-hierarchy`, the children are selected
after flattening. Both reports present the original PL hierarchy.
Repeat any floorplanning and packaging after a new synthesis.

## Improving Fmax with `tapa floorplan`

For routing congestion or slow paths that cross SLR boundaries, try
[floorplanning](floorplan.md) between `synth` and `pack`. Compare the
post-implementation timing report and throughput with your baseline.
If the path lies inside a single task, return to its HLS schedule.

## If something goes wrong

Missing reports usually mean synthesis stopped before reporting. Find
the first error in the `tapa synth` output. To retain the HLS project,
rerun with `--keep-hls-work-dir` and inspect
`work.out/hls/<task>/project/`. See [common errors](../troubleshoot/common-errors.md)
for synthesis failures and resource overflows.
