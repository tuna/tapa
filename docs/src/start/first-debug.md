<a id="your-first-debug-cycle"></a>

# Debug a simulation

Trace a single wrong value from the inputs to the output. Start with
the unmodified [vector addition example](first-run.md) so you know what
a correct trace looks like.

## Prerequisites

Stay in the directory containing the `vadd` executable. The example takes
a vector length as its first positional argument, so four elements are
enough for a readable trace.

## Reduce scheduling concurrency

```bash
TAPA_CONCURRENCY=1 ./vadd 4
```

Expect `PASS!`. One worker still switches between tasks at blocking
operations. If a failure changes with the worker count, inspect your ordering
assumptions. The program must express dependencies through handshakes.
Changing the schedule alone cannot establish that an ordering is correct.

<a id="fix-patterns"></a>

## Dump stream contents

```bash
mkdir -p logs
TAPA_CONCURRENCY=1 TAPA_STREAM_LOG_DIR="$PWD/logs" ./vadd 4
paste logs/a.txt logs/b.txt logs/c.txt
```

Each column contains the values written to one named stream. The constructor
`tapa::stream<float> a_q("a")` gives `a_q` its log name, `a`.

```text
0   0   0
1   2   3
2   4   6
3   6   9
```

Read across a row to check that the third value equals the sum of the
first two. Rows show element order within each FIFO. They carry no cycle
or wall-clock timestamps. For nested tasks and custom types, see
[stream logging](../howto/software-simulation.md#stream-logging).

<a id="symptom"></a>

## Common mistakes to check

| Observation | Next check |
|---|---|
| The first or second column is wrong | Inspect the host inputs and the matching `Mmap2Stream` reader. |
| Both inputs look right but the sum is wrong | Inspect `Add` and how its inputs are connected. |
| The sums look right but the host reports `FAIL!` | Check `Stream2Mmap`, the output buffer and the host's comparison. |
| A column stops early and the process hangs | Count reads and writes and look for a [blocked task](../troubleshoot/deadlocks-and-hangs.md). |
| The build fails before any logs appear | Start with the [first compiler diagnostic](../troubleshoot/common-errors.md). |

## Attach GDB

Include debug information when rebuilding the host. Start GDB with a small
input, then enter the debugger commands at the GDB prompt.

```bash
tapa g++ -- -g -O0 vadd.cpp vadd-host.cpp -o vadd-debug
gdb --args ./vadd-debug 4
```

```text
break Add
run
bt
next
continue
```

For suspected out-of-bounds accesses, rebuild with AddressSanitizer.

```bash
tapa g++ -- -g -fsanitize=address vadd.cpp vadd-host.cpp -o vadd-asan
./vadd-asan 4
```

AddressSanitizer can warn that it has limited support for
`makecontext` and `swapcontext`. Check suspect reports against a small
reproducer and a debugger trace.

## Next step

Repeat the original run after the fix, with the normal worker count and
input size. Then [check the generated RTL](full-compilation.md).
