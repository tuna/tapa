<a id="memory-access-async_mmap"></a>

# Asynchronous memory

Use `tapa::async_mmap<T>&` when a task needs to issue another address
before receiving the previous result. The task owns the schedule for
five streams. It must also make progress on every outstanding request.

<a id="why-this-exists"></a>

## When to take control of requests

A plain [memory map](mmap.md) lets HLS schedule accesses and group
suitable patterns into bursts. Explicit request control can help with
irregular addresses or long memory latency. The extra control costs
logic. Compare throughput and resource use on your target.

<a id="mental-model-five-axi-channels"></a>

## Five independent channels

| Member | Direction at the task | One successful operation |
|---|---|---|
| `read_addr` | Write | Request an element or a range. |
| `read_data` | Read | Receive one `T` in request order. |
| `write_addr` | Write | Request a destination element or range. |
| `write_data` | Write | Supply one `T` in request order. |
| `write_resp` | Read | Acknowledge `unsigned(ack) + 1` written elements. |

![Read addresses flow toward memory and read data returns. Write addresses and data flow toward memory and acknowledgments return.](../figures/tapa-async-mmap.drawio.svg)

Addresses count **elements** of `T`. Send one index or a `tapa::burst`
with `{offset, n}` for `n` consecutive elements. The address type is
`int64_t` and the write response is `uint8_t`. See the
[channel reference](../reference/api.md#async_mmap-channels) for signatures.

## Minimal correct example

Count requests and responses separately. In this leaf each request
asks for exactly one float. The loop exits when it has stored every
response, even if the last address went out much earlier.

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

After an iteration, `i_req - i_resp` is the number of outstanding reads.
If a request fails, `i_req` stays put so the loop can retry it. The
response check runs independently. When both channels are ready, the
pipelined loop can issue an address and accept data together.

## Writes must drain `write_resp`

A write needs an address, data and an acknowledgment. This leaf checks
that the input is present and **both** output channels have space before
consuming any value. It checks acknowledgments even on iterations that
cannot issue a write.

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

A write response encodes the number of completed elements minus one.
For example, acknowledgments of `3` and `0` cover five elements. The
two checks must run together. If you issue all writes before draining
responses, a full response FIFO can stop further requests and deadlock
the task.

[Lab 2](../tutorials/lab-02-async-mmap.md) shows how to count both sides
with a real trace.

## Sequential accesses and bursts

A burst request names a whole range at once, so the loop issues one request
per range. Advance the request index only when the channel accepts it.

```cpp
if (mem.read_addr.try_write({i_req, len})) {
  i_req += len;
}
```

Use a nonnegative length below 2³². A zero-length request transfers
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

## Rules

### Element layout

- Pass `async_mmap<T>` **by reference**. Use `async_mmap<T>&` to issue
  requests. A `const async_mmap<T>&` can bind only to an existing
  `async_mmap<T>`. Passing by value or by `volatile` reference is a
  compile error.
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

### Port ownership and progress

- Channel operations (`try_read`/`try_write` on the five streams) are
  **leaf-task only**. An upper-level task may accept an `async_mmap<T>&`
  parameter and hand it to **one** port of one child task without operating
  on it. That port can take `async_mmap<T>&`, `mmap<T>` or `mmap<const T>`.
  To give several ports access to the same memory, forward an `mmap<T>`
  instead. Each port can then get its own `async_mmap`. Sharing a single
  `async_mmap` would share channels in simulation and give each port
  separate channels in hardware, so `tapa analyze` rejects that binding.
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

### Blocking operations and fences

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

## Common mistakes

| Symptom | Next check |
|---|---|
| Compilation fails at the parameter | Spell it `tapa::async_mmap<float>& mem`. A plain `mmap` passes by value. |
| Only longer writes hang | Keep draining `write_resp` and add `ack + 1` to the completed element count. |
| A loop stalls before it issues all addresses | Check for blocking reads. Use `try_read` and only advance on success. |
| A different task sharing the memory hangs | Inspect [undrained read responses](mmap.md#avoid-a-shared-read-stall) across all sharing tasks. |

## See also

- [Trace the request counts in Lab 2](../tutorials/lab-02-async-mmap.md)
- [Measure throughput](../howto/performance-tuning.md)
- [Look up the C++ API](../reference/api.md)
- [Follow the compilation stages](compile-pipeline.md)
