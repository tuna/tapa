# Memory Access: async_mmap

**Purpose:** Use async_mmap to overlap DRAM access latency with computation.

**Prerequisites:** [Memory Access: mmap](mmap.md)

---

## Why this exists

`mmap` leaves memory transaction scheduling to Vitis HLS. HLS can pipeline
and burst suitable access patterns, but `mmap` does not expose explicit
request and response channels for you to schedule yourself.

`async_mmap` exposes the five AXI channels as individual streams. You can keep
multiple requests outstanding and overlap address issuance with data receipt,
which is useful for random access and other latency-sensitive patterns. As with
any interface change, measure throughput and resource usage on your own design.

---

## Mental model: five AXI channels

`async_mmap<T>` is a struct whose fields are streams corresponding to the five
AXI channels:

```cpp
template <typename T>
struct async_mmap {
  using addr_t = int64_t;
  using resp_t = uint8_t;

  /* request */          read_addr;   // issue read requests
  tapa::istream<T>      read_data;   // receive read data
  /* request */          write_addr;  // issue write requests
  tapa::ostream<T>      write_data;  // send write data
  tapa::istream<resp_t> write_resp;  // receive write acknowledgments
};
```

![async_mmap diagram](../figures/tapa-async-mmap.drawio.svg)

A request on `read_addr` or `write_addr` is an element index (`i`, one
element) or a `tapa::burst` (`{offset, n}`, `n` consecutive elements from
`offset`). Data moves on `read_data` and `write_data` in request order.

The key insight is that `read_addr` and `read_data` are decoupled: you can
issue many requests into `read_addr` before any data arrives on `read_data`,
hiding latency by keeping multiple requests in flight simultaneously.

---

## Minimal correct example

The pattern for overlapping read requests and responses in a single pipelined
loop:

```cpp
void ReadKernel(tapa::async_mmap<float>& mem, tapa::mmap<float> result,
                uint64_t n) {
  [[tapa::pipeline(1)]]
  for (uint64_t i_req = 0, i_resp = 0; i_resp < n;) {
    if (i_req < n && mem.read_addr.try_write(i_req)) {
      ++i_req;
    }
    float value;
    if (mem.read_data.try_read(value)) {
      result[i_resp] = value;
      ++i_resp;
    }
  }
}
```

Two loop counters (`i_req`, `i_resp`) track outstanding requests. Because both
checks are non-blocking, the loop can issue a new address and receive a
response in the same clock cycle.

---

## Writes must drain `write_resp`

Writes coordinate three channels: `write_addr`, `write_data`, and
`write_resp`. Extend the two-counter loop so issue and drain both progress
every cycle:

```cpp
void WriteKernel(tapa::async_mmap<float>& mem,
                 tapa::istream<float>& data, uint64_t n) {
  [[tapa::pipeline(1)]]
  for (uint64_t i_req = 0, i_resp = 0; i_resp < n;) {
    if (i_req < n && !data.empty() &&
        !mem.write_addr.full() && !mem.write_data.full()) {
      mem.write_addr.try_write(i_req);
      mem.write_data.try_write(data.read(nullptr));
      ++i_req;
    }
    uint8_t ack;
    if (mem.write_resp.try_read(ack)) {
      i_resp += unsigned(ack) + 1;  // ack encodes burst length - 1
    }
  }
}
```

Before issuing a write, all three preconditions must hold: the input stream
must have data, and neither the address nor the data channel may be full.
Checking them together prevents partial commits. `write_resp` must be drained
even when the count is unused: once its FIFO fills, the hardware stops
accepting new write addresses and the kernel deadlocks. Splitting writes and
response drain into separate loops risks the same deadlock if the FIFO fills
before all writes are issued. Because `ack` encodes `burst_length - 1`, one
response can acknowledge a whole coalesced burst, hence
`i_resp += unsigned(ack) + 1`.

---

## Sequential accesses and bursts

A burst request names a whole range at once, so the loop issues one request
per range instead of one per element:

```cpp
mem.read_addr.try_write({i_req, len});  // len elements from i_req
```

Use a nonnegative length below 2^32. A zero-length request transfers
no data. Data moves at up to one element per cycle. The PL bridge splits
requests at 4 KiB boundaries and at 256 elements. It merges consecutive
pieces into AXI bursts within those same limits.

- A burst made entirely of single elements has a further limit of 1 KiB.
  A request of one element and a single element left by a split both
  count as single elements. The bridge can wait a few cycles for the next
  element. Output backpressure pauses the timer, as does a full write
  data buffer while an earlier burst has data to send.
- A burst containing a piece of two or more elements can exceed 1 KiB.
  It goes out at the first gap. Adjacent element requests can join it
  if they fit.

Each write response acknowledges `ack + 1` elements, at most 256. One
request can take several responses and one response can cover several
requests. Software simulation serves host memory element by element and
can group writes to unrelated addresses in one response. Count acknowledged
elements without relying on how hardware or simulation groups them.

---

## Rules

- Pass `async_mmap<T>` **by reference**. A task takes `async_mmap<T>&` to
  issue requests. A `const async_mmap<T>&` can only bind to an existing
  `async_mmap<T>`. Passing by value or by `volatile` reference is a compile
  error.
- Each element of `async_mmap<T>` fills one AXI memory beat. The width
  of `T` must be a power of two from 8 to 1024 bits on the PL, or from
  32 to 1024 bits on the [AI Engine](../howto/aie.md#memory).
  `tapa analyze` and the saved graph loader reject other widths.
  For example, use `alignas(16)` to pad a 96-bit struct to 128 bits.
  Split a 2048-bit value into two 1024-bit elements and count both in
  the request. A request counts elements even when each takes several
  transfers across the PLIO.
- `read_data` and `write_data` preserve the C++ byte offsets
  of record fields and vector lanes. A beat occupies `sizeof(T)` bytes.
  For example, `tapa::vec_t<tapa::i<17>, 4>` uses a 128-bit beat with
  lanes starting at bits 0, 32, 64 and 96. The values of unused padding
  bits are unspecified. An ordinary PL [stream](../reference/api.md#streams)
  packs the same four lanes into 68 bits.
- Channel operations (`try_read`/`try_write` on the five streams) are
  **leaf-task only**. An upper-level task may accept an `async_mmap<T>&`
  parameter and hand it to **one** port of one child task without operating
  on it. That port can be an `async_mmap<T>&`, `mmap<T>` or `mmap<const T>`.
  To give several ports the memory, of one task or of several, take
  an `mmap<T>` and hand that on: each port takes it as its own
  `async_mmap`. (Ports sharing one `async_mmap` would share its channels in
  software simulation but each get their own on hardware, so `tapa analyze`
  rejects it.)
- An `mmap<T>` or the next region of an `mmaps<T, N>` can supply an
  `async_mmap<T>&`. The handle must be mutable and the element type must
  match exactly. The channels transfer values in both directions, so an
  `async_mmap` element cannot be `const` or `volatile`. An `hmap` has no
  such conversion.
- In the two-counter pipelined pattern, use non-blocking `try_read` and
  `try_write` on the five channels so a stall on one channel does not prevent
  progress on another.
- Drain `write_resp` while writes are in flight. Its value encodes
  `burst_length - 1`, so one response can complete multiple writes, and a
  long burst request can take several responses.
- On a memory several tasks share, keep draining `read_data` for the reads
  you requested: unread data stall the read channel every sharer uses (see
  [Shared mmap](mmap.md#shared-mmap)).

```admonish warning
A PL task can deadlock even without a loop. HLS may schedule a blocking
read from `read_data` before the first write to `read_addr` or in the
same cycle. The task then waits for data from a request it never sends.
```

For one blocking read, use a [fence](../reference/api.md#tapafence) to
send the request before waiting for data.

```cpp
mem.read_addr.write(0);
tapa::fence();
auto value = mem.read_data.read();
```

For a blocking write of one element, send the address and data, call
`tapa::fence()`, then read `write_resp`. A fence cannot drain a full FIFO.
In pipelined loops, use the non-blocking patterns above unless you have
checked the channel dependencies.

---

## Common mistakes

**Wrong** — `async_mmap` passed by value (compile error):

```cpp
void Kernel(tapa::async_mmap<float> mem) { /* ... */ }  // missing &
```

**Right** — `async_mmap` passed by reference:

```cpp
void Kernel(tapa::async_mmap<float>& mem) { /* ... */ }
```

**Risky** — blocking read inside the two-counter pipelined loop:

```cpp
// Can prevent further address issuance while no data is available.
float val = mem.read_data.read();
```

**Preferred** — non-blocking read with availability check:

```cpp
float val;
if (mem.read_data.try_read(val)) {
  // process val
}
```

---

## See also

- [Lab 2: High-Bandwidth Memory](../tutorials/lab-02-async-mmap.md)
- [Performance Tuning](../howto/performance-tuning.md)
- [C++ API](../reference/api.md)

---

**Next step:** [Software Simulation](../howto/software-simulation.md)
