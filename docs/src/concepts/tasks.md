# Tasks

A task is a function instantiated by a TAPA task group. The function
defines the interface and behavior. Each `.invoke` creates an instance
with its own connections.

## Why this exists

Read the [programming model](programming-model.md) in two ways. The
**hierarchy** tells you who creates each instance and owns its local
channels. The **dataflow graph** tells you which producer can unblock
which consumer. Siblings in the hierarchy can be connected by a FIFO
and run concurrently.

## Mental model

```text
Top
├── Stage                  upper task
│   ├── Read               leaf
│   └── Transform          leaf
└── Write                  leaf
```

| Role | What belongs in the function |
|---|---|
| Leaf | Loops, arithmetic, ordinary C++ helper calls and data movement. A leaf has no child tasks. |
| Upper | Channels and one chain of child invocations. Move computations to leaves. |
| Top | The function selected with `--top`. `xilinx-vitis` and `xilinx-slash` require an upper task. `xilinx-hls` also accepts a leaf. |

## Minimal correct example

Count the instances in this excerpt from [vector addition](../tutorials/lab-01-vadd.md).
The upper task has already declared the three FIFOs.

```cpp
  tapa::task()
      .invoke(Mmap2Stream, a, n, a_q)
      .invoke(Mmap2Stream, b, n, b_q)
      .invoke(Add, a_q, b_q, c_q, n)
      .invoke(Stream2Mmap, c_q, c, n);
```

There are four instances and three distinct leaf functions. The arguments
specify the memory and stream endpoints for each reader. Repeating an
invocation does not imply that the first reader has finished.

## Detached tasks

Use the default, `tapa::join`, when a parent must wait for the child.
Consider `tapa::detach` for a continuous service such as a packet switch.

```cpp
tapa::task().invoke<tapa::detach>(LeafTask, arg1, arg2);
```

The parent can complete without waiting for this child or any of its
descendants. Hardware can omit that completion path. Arrange for a joined
task to observe any output needed before the parent finishes.

### Lifetime across calls

Each invocation of a parent in hardware issues a start to each detached
child. The consequences depend on whether that child returns.

| Child | What happens at the next invocation |
|---|---|
| Runs forever | It accepts only the first start. In hardware it keeps its state until device reset. Software simulation ends the child with each invocation. |
| Has returned | It starts again with this invocation's arguments. |
| Still running but can return | One pending start waits. When the child finishes it takes the arguments held by the parent at that time. Other invocations while that start is pending share it. |

A detached task that must process every invocation needs a design that
accounts for this single pending start.

### Understand the analyzer warning

`tapa analyze` warns at the invocation of a detached programmable-logic
(PL) leaf that can return. For a deliberately finite service, check that
behavior against the table. For a continuous service, make sure every
control-flow path stays in the task.

The analyzer recognizes loops with no condition or a constant true
condition when no `break`, `return` or `goto` leaves them. It follows
visible helper bodies, including mutually recursive calls, and recognizes
`[[noreturn]]`. Only evaluated calls affect the path. For example,
`noexcept(stop())` does not call `stop`. Recursion alone is insufficient
evidence. A call with no visible body may return unless it is marked
`[[noreturn]]`. A helper visible in only some sources can therefore trigger
a warning. If a shared PL leaf can return in one translation unit and its
own body has no exit path in another, analysis rejects the conflicting
definitions.

## Rules

### Ports and task bodies

- Leaf tasks receive streams by reference (`istream<T>&`, `ostream<T>&`) and
  mmap interfaces by value (`mmap<T>`).
- Every parameter of a task definition is a port named after the parameter,
  so `tapa analyze` rejects an unnamed one. When a parameter pack expands to
  several ports, each name gains the parameter's zero-based position in the
  full signature. For example, `int n, T... values` with two values gives
  `n`, `values_1`, and `values_2`. If a generated name is already taken,
  `tapa analyze` prefixes it with `tapa_` until it is unique.
- A task built with HLS must not have a name beginning with `_`. Vitis HLS
  renames such a module, so `tapa analyze` rejects it.
- An upper-level task body must contain only channel declarations,
  constants, local [sequences](../reference/api.md#tapaseq),
  `assert`s, and one `tapa::task()` statement chaining every
  `.invoke(...)` call. Hardware instantiates every child in the chain.
  Each invoke site must execute exactly once, before replication. This
  applies inside lambdas too. Call each lambda directly, including
  copies. Passing a lambda to a helper can hide or repeat its invokes.
  A lambda consumes stream lanes and memory regions when called. A
  capture by reference shares the array's position. A capture by value
  starts at the position when the lambda is created and advances
  independently. Both still name the same channels.
  `tapa analyze` rejects an early return before the chain and calls that
  control flow can skip or repeat, including calls in the arms of `?:` or
  the right operand of `&&` or `||`. An initializer must not return from
  the upper task or throw an exception. A lambda can return to its caller,
  but it must not throw to bypass the chain. These rules also apply to
  default arguments and default member initializers when used. Put runtime
  choices in a leaf task.
  An invoke in an unevaluated operand, such as
  `sizeof(t.invoke(A))` or `noexcept(t.invoke(A))`, or in the body of a
  discarded lambda never runs, so the analyzer rejects it too. A comma
  expression such as `(t.invoke(A), t.invoke(B))` runs both calls.
  Keep the bindings unchanged, even when an initializer calls a lambda
  declared earlier. The initializer must not launch another task either.
  In `(++n, t.invoke(A, n))`, the increment runs only in simulation, so
  the analyzer rejects it. Hardware wires parent ports, channels and
  constants directly to the children.
  A helper may calculate a constant, but hardware cannot call it at run
  time to prepare an argument or initialize a sequence. Move that work
  into a leaf task. This also applies to calls inside a comma expression.
  The analyzer also rejects loops, arithmetic, other computation,
  and invokes outside that one statement (in a second `tapa::task()`
  statement, a nested block, or a leaf task). Hardware drops assertions.
  An assertion may call a software predicate, but it must leave the
  bindings unchanged. The analyzer rejects direct updates such as
  `assert(++n > 0)`, including overloaded updates, writes through bit or
  range selections and changes to a value that a surrounding lambda passes
  to a child. With `NDEBUG`, preprocessing removes standard assertions
  before analysis, so these checks require assertions enabled.
  Copying a stream handle inside an assertion still shares its queue, so
  the assertion must not read or write tokens through the copy. The analyzer
  cannot detect every write hidden behind pointers or inside predicates.
- `async_mmap` channel operations (`read_addr`, `read_data`, etc.) are
  leaf-task-only.

### Naming and replication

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

### Templates and generated names

- An ordinary task needs a unique unqualified name among ordinary function
  definitions with external linkage. A template specialization uses its
  generated name. Ordinary helpers may overload its source name.
- A leaf task can be a function template. Overloads such as `Scale<int>`
  and `Scale<2>` can use different definitions even when their port types
  match. An explicit specialization (`template <> void Scale<2>(...) {...}`)
  is a task of its own, leaf or upper, whether or not the primary template
  is defined. `tapa analyze` rejects upper tasks instantiated from a
  template. Write an explicit specialization for each upper task.
- `tapa analyze` generates names for template wrappers and AI Engine memory
  movers. It reserves a read and write name for each memory port and emits
  only the directions the kernel uses.
- TAPA shortens a generated name if it exceeds the 233 bytes available
  in an HLS report file name, has repeated or trailing underscores, or
  contains characters outside ASCII letters, digits and underscores.
  A short name uses `tapa_mangled_h` and a hexadecimal hash of the name,
  so adding unrelated tasks keeps target selections and tile pins stable.
  The prefix distinguishes it from regular wrappers (`tapa_mangled_Z`)
  and movers (`tapa_mover_`).
- TAPA reserves ordinary source names first. If a generated name would
  share a definition guard, TAPA adds `tapa_` prefixes until the guard
  is unique. Ordinary task names stay unchanged.
- A task's RTL module takes the task's name, so a task cannot share a name
  with a Verilog module TAPA ships with the generated RTL (for example
  `fifo`, `arbiter`, `async_mmap`, `relay_station`, `tapa_axi_crossbar_path`,
  `tapa_axi_register_channel` or `axi_crossbar`).
  `tapa analyze` rejects such a task and names the module.

## Common mistakes

An upper task that loops over memory to fill a FIFO mixes wiring and
computation. `tapa analyze` rejects the loop. Factor it into a producer
that runs alongside the consumer. Assuming an existing `Consumer` taking
`tapa::istream<float>&` and `uint64_t`, the split looks like this.

```cpp
void Loader(tapa::mmap<float> mem, uint64_t n, tapa::ostream<float>& q) {
  for (uint64_t i = 0; i < n; ++i) {
    q.write(mem[i]);
  }
}

void Pipeline(tapa::mmap<float> mem, uint64_t n) {
  tapa::stream<float> q("q");
  tapa::task()
      .invoke(Loader, mem, n, q)
      .invoke(Consumer, q, n);
}
```

Now `Loader` can block when `q` is full and `Consumer` can drain it.
Check that both agree on `n`.

## See also

- [Stream operations and backpressure](streams.md)
- [Explicit memory requests in a leaf](async-mmap.md)
- [The C++ task API](../reference/api.md)
