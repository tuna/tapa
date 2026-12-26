# Tasks

**Purpose:** Understand TAPA's three task types and their constraints.

**Prerequisites:** [The Programming Model](programming-model.md)

---

## Why this exists

TAPA organizes an FPGA accelerator as a hierarchy of C++ functions called
tasks. This hierarchy lets the compiler assign each leaf task to an independent
HLS module synthesized in parallel, while upper-level tasks provide the wiring
between those modules. The result is a design whose parallel structure is
explicit in the source code rather than inferred from pragmas.

---

## Mental model

A TAPA design forms a tree of tasks:

```
Top-level task (entry point, kernel boundary)
├── Upper-level task (orchestration only)
│   ├── Leaf task A (computation)
│   └── Leaf task B (computation)
└── Leaf task C (computation)
```

Each level has a distinct role:

- **Leaf task** — performs computation: loops, arithmetic, stream reads/writes.
  May call ordinary C++ functions. Must NOT invoke other TAPA tasks.
- **Upper-level task** — orchestrates execution. Its body may only declare
  channels and invoke child tasks with `tapa::task().invoke(...)`. It contains
  no computation of its own.
- **Top-level task** — the kernel entry point invoked from the host via
  `tapa::invoke`. For the `xilinx-vitis` target (the default), the top-level
  task must itself be an upper-level task.

---

## Minimal correct example

The `VecAdd` top-level task from [the programming
model](programming-model.md) is an upper-level task: it instantiates three
streams, then invokes four leaf tasks, and nothing else:

```cpp
  tapa::task()
      .invoke(Mmap2Stream, a, n, a_q)
      .invoke(Mmap2Stream, b, n, b_q)
      .invoke(Add, a_q, b_q, c_q, n)
      .invoke(Stream2Mmap, c_q, c, n);
```

`Mmap2Stream`, `Add`, and `Stream2Mmap` are leaf tasks that each perform a
specific computation. `VecAdd` contains no computation — only stream
declarations and `.invoke(...)` calls.

---

## Detached tasks

By default a parent task waits for all child tasks to finish before it
terminates. A **detached** task is instead left running; the parent does not
wait for it. This is useful for purely data-driven tasks that have no natural
termination point (e.g., a constant data source or an infinite switch network).

```cpp
tapa::task().invoke<tapa::detach>(LeafTask, arg1, arg2);
```

Detached tasks are similar to `std::thread::detach` in the C++ STL. Because
their state does not need to be tracked, they avoid fan-out termination signals
and reduce area. The tasks a detached upper task invokes, joined or not, do not
hold up its parent either.

In hardware, each invocation of the parent starts a detached task once, and
nothing else starts it. A task that never returns, such as one whose body is a
loop with no way out, takes only the first of these starts: it runs from the
first invocation until the device is reset, keeping its state from one
invocation to the next, whereas software simulation ends it with each
invocation. A task that returns runs once per invocation of its parent, as in
software simulation, with that invocation's arguments. If it is still running
when its parent is invoked again, that start waits until it has finished and
then reads the arguments the parent holds at that time. One start waits at
most: invocations that begin while one is already waiting share it.

`tapa analyze` warns at the invoke of a detached PL leaf task that can
return. It follows the body's control flow: a loop with no condition, or a
constant true one, that no `break`, `return`, or `goto` leaves never returns,
and neither does a call to a function that is `[[noreturn]]` or whose own body
never returns. This rule also applies when helpers call each other
recursively. Recursion alone does not prove that a task runs forever.
The analyzer assumes a call with no visible body may return unless it
is marked `[[noreturn]]`. A task meant to run once per invocation may keep
the warning. One meant to run continuously must never return.

```admonish note
By default, TAPA tasks are joined: the parent waits for each child to complete.
Use `tapa::detach` only when the child task genuinely does not need to
terminate on program completion.
```

---

## Rules

- Leaf tasks receive streams by reference (`istream<T>&`, `ostream<T>&`) and
  mmap interfaces by value (`mmap<T>`).
- Every parameter of a task definition is a port named after the parameter,
  so `tapa analyze` rejects an unnamed one. When a parameter pack expands to
  several ports, each name gains the parameter's zero-based position in the
  full signature. For example, `int n, T... values` with two values gives
  `n`, `values_1`, and `values_2`. If a generated name is already taken,
  `tapa analyze` prefixes it with `tapa_` until it is unique.
- A task built with HLS must not have a name beginning with `_`: Vitis HLS
  renames such a module, so `tapa analyze` rejects it.
- An upper-level task body must contain only channel declarations,
  constants, local [sequences](../reference/api.md#tapaseq),
  `assert`s, and one `tapa::task()` statement chaining every
  `.invoke(...)` call. Hardware instantiates every child in the chain.
  Each invoke site must execute exactly once, before replication. This
  applies inside lambdas too. A lambda consumes stream lanes when called.
  `tapa analyze` rejects an early return before the chain and calls that
  control flow can skip or repeat, including calls in the arms of `?:` or
  the right operand of `&&` or `||`. Put runtime choices in a leaf task.
  An invoke in an unevaluated operand, such as
  `sizeof(t.invoke(A))` or `noexcept(t.invoke(A))`, or in the body of a
  discarded lambda never runs, so the analyzer rejects it too. A comma
  expression such as `(t.invoke(A), t.invoke(B))` runs both calls.
  The analyzer also rejects loops, arithmetic, other computation,
  and invokes outside that one statement (in a second `tapa::task()`
  statement, a nested block, or a leaf task). Hardware drops the `assert`s,
  as an `NDEBUG` build does.
- `async_mmap` channel operations (`read_addr`, `read_data`, etc.) are
  leaf-task-only.
- For the `xilinx-vitis` target (the default) and `xilinx-slash`, the
  top-level task must be an upper-level task — it cannot be a leaf task.
- An optional instance name follows the task function, as in
  `.invoke(Worker, "worker", n)`. The analyzer reads string literals and
  constant character arrays up to the first null character. Instance names
  in the graph use UTF-8. A malformed literal is an error. A named array
  that cannot supply a UTF-8 string leaves the instance unnamed.
  For repeated calls the analyzer appends `_0`, `_1`, and so on when the
  name array has more than one element. An empty literal `""` leaves each
  instance unnamed.
- Each upper task numbers its children in invocation order using zero-based
  32-bit positions. Every replica takes one position, so a single upper task
  can have at most `2^32` child instances.
- The top kernel uses 32-bit argument IDs, so it can have at most
  `2^32` arguments after expanding stream lanes and memory regions and
  adding three registers per Vitis frame ring.
- A leaf task can be a function template. Overloads such as `Scale<int>`
  and `Scale<2>` can use different definitions even when their port types
  match. An explicit specialization (`template <> void Scale<2>(...) {...}`)
  is a task of its own, leaf or upper, whether or not the primary template
  is defined. `tapa analyze` rejects upper tasks instantiated from a
  template. Write an explicit specialization for each upper task.
- `tapa analyze` generates names for template wrappers and AI Engine memory
  movers. It reserves a read and write name for each memory port and emits
  only the directions the kernel uses. If a generated name would share a
  definition guard, the compiler prefixes it with `tapa_` until it is unique.
- A task's RTL module takes the task's name, so a task cannot share a name
  with a Verilog module TAPA ships with the generated RTL (for example
  `fifo`, `arbiter`, `async_mmap`, `relay_station`, `tapa_axi_crossbar_path`,
  `tapa_axi_register_channel` or `axi_crossbar`).
  `tapa analyze` rejects such a task and names the module.

---

## Common mistakes

**Wrong** — computation inside an upper-level task body:

```cpp
// Wrong: hardware keeps only the channels and invokes of an upper-level task,
// so the loop would never run there; `tapa analyze` rejects it
void BadUpper(tapa::mmap<float> mem, uint64_t n) {
  tapa::stream<float> q("q");
  for (uint64_t i = 0; i < n; ++i) {  // <-- computation here
    q.write(mem[i]);
  }
  tapa::task().invoke(Consumer, q, n);
}
```

**Right** — move computation into a dedicated leaf task:

```cpp
void Loader(tapa::mmap<float> mem, uint64_t n, tapa::ostream<float>& q) {
  for (uint64_t i = 0; i < n; ++i) {
    q.write(mem[i]);
  }
}

void GoodUpper(tapa::mmap<float> mem, uint64_t n) {
  tapa::stream<float> q("q");
  tapa::task()
      .invoke(Loader, mem, n, q)
      .invoke(Consumer, q, n);
}
```

---

## See also

- [Streams](streams.md)
- [Memory Access: async_mmap](async-mmap.md)
- [C++ API](../reference/api.md)

---

**Next step:** [Streams](streams.md)
