<a id="lab-2-high-bandwidth-memory-with-async_mmap"></a>

# Lab 2 — High-bandwidth memory

Trace requests and responses in a four-bank memory copy. You need
[TAPA and g++](../start/installation.md) for this exercise. The CPU run
lets you check how the program accounts for memory transfers. Use a board
to measure physical memory bandwidth.

## Run a copy

Start in a fresh directory. If you have the repository, go straight to
`tests/apps/bandwidth` and skip the download.

```bash
curl -fsSLO https://tapa.build/examples/bandwidth.tar.gz
tar -xzf bandwidth.tar.gz
cd bandwidth
```

```bash
tapa g++ -- bandwidth.cpp bandwidth-host.cpp -o bandwidth
./bandwidth 1000 6
```

Look for `4 channels, flags 6` and `PASS!`. Open `bandwidth.h`. An
`Elem` contains 16 floats, so each of the four banks reads 1,000
**vectors** (64,000 bytes) and writes the same number back. The host
reports a total rate for both directions.

## When explicit request scheduling matters

A plain [memory map](../concepts/mmap.md) lets HLS schedule the access
behind `mem[i]`. The `Copy` task in `bandwidth.cpp` uses the
[five channels of async_mmap](../concepts/async-mmap.md) to issue new
addresses while older requests are still in flight. Look for this line
in the top task.

```cpp
tapa::task().invoke<tapa::join, kBankCount>(Copy, chan, n, flags);
```

It instantiates four copies of the same function. Each receives its own
memory bank. Follow a single instance through one loop iteration.

## The two-counter read pattern

In `Copy`, locate `i_rd_req` and `i_rd_resp`. Subtract the second from
the first to find the number of outstanding reads.

| Action | Condition | Count that advances |
|---|---|---|
| Issue a read | The address stream accepts another index within the request window. | `i_rd_req` |
| Consume a read | Data is ready and, in copy mode, both write channels can accept the result. | `i_rd_resp` |
| Send a write | Both the address and the value are accepted. | `i_wr_req` |
| Complete writes | A response arrives. | `i_wr_resp` advances by the response value plus one. |

In this design the read window is 50 outstanding requests. The source
explains why that bound helps with Vitis cosimulation on some platforms.
The request and response checks are independent, so the loop can make
progress on both in one iteration.

## Count the events

Reduce the length to two and enable the example's verbose trace. The
program writes diagnostics to standard error.

```bash
TAPA_CONCURRENCY=1 GLOG_v=3 ./bandwidth 2 6 2>trace.log
grep -E '(RD|WR) (REQ|RSP)|PASS!' trace.log
```

Expect eight `RD REQ` lines and eight `RD RSP` lines across four tasks.
There should also be eight `WR REQ` lines. The order can vary.

**Why might there be fewer than eight `WR RSP` lines?** A response can
acknowledge several elements. The example prints the last acknowledged
index, starting at zero. For example, a task that receives one acknowledgment
for both elements prints `WR RSP #00001`. Each task must account for both
elements before it exits. Never assume one response per address. Keep
[draining responses](../concepts/async-mmap.md#writes-must-drain-write_resp)
while issuing requests.

## Change the access pattern

The second argument combines bits defined in `bandwidth.h`. Bit values
1, 2 and 4 select pseudorandom addresses, reads and writes respectively.

```bash
./bandwidth 8 2
./bandwidth 8 7
```

The first run reads only. It prints a rate and returns without comparing
outputs. The second copies using the pseudorandom address generators and
should print `PASS!`. Find the two matching seeds in `Copy` and explain why
the read and write sequences must agree for this in-place check.

For a larger experiment, see the [HBM benchmarks](examples-catalog.md#full-scale-benchmarks).
To adapt an existing HLS program, continue to [Lab 3](lab-03-vitis-hls.md).
