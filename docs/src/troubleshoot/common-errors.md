# Common errors

Find the first failing command. A later error about a missing output
often means that an earlier stage stopped.

| Where you are | First check |
|---|---|
| `tapa g++` rejects a task call | [Argument types and order](#check-the-call-site) |
| `tapa analyze` rejects a graph | [Upper-task body](#computation-in-upper-level-task-body) or [missing definitions](#task-has-no-definition-in-any-scanned-translation-unit) |
| The CPU run never returns | [Identify the blocked channel](deadlocks-and-hangs.md) |
| The CPU passes and RTL fails | [Cosimulation issues](cosim-issues.md) |
| `v++` rejects a board or warns about an XO | [Linker messages](#linker-messages) |

## Check the call site

Compare the number, order, types and directions of the arguments after
the task name in `.invoke()` with the C++ declaration and definition.

| Port | Declaration | Rule |
|---|---|---|
| Read a stream | `tapa::istream<int>& in` | Reference |
| Write a stream | `tapa::ostream<int>& out` | Reference |
| Read memory | `tapa::mmap<const int> mem` | Value |
| Access asynchronous memory | `tapa::async_mmap<int>& mem` | Reference |

### Stream passed by value

When `tapacc` says `tapa::istream parameter 'in' must be passed by reference`,
add `&` to the stream parameter in every declaration and in its definition.
The same rule applies to `ostream` and frame endpoints. The reference
preserves the identity of the endpoint.

```cpp
void Copy(tapa::istream<int>& in, tapa::ostream<int>& out) {
  out.write(in.read());
}
```

### `mmap` passed by reference

For `mmap, mmaps and hmap task parameters must be passed by value`,
remove `&` from the parameter. Passing the map by value still gives the
task access to the underlying memory.

```cpp
void Store(tapa::istream<int>& in, tapa::mmap<int> mem) {
  mem[0] = in.read();
}
```

### Raw pointer used as a task memory port

When migrating from Vitis HLS, replace a parameter like `const int* mem`
with a value of type `tapa::mmap<const int>`. The type describes the
interface, so remove the corresponding `m_axi` pragma.

```cpp
void Load(tapa::mmap<const int> mem, tapa::ostream<int>& out) {
  out.write(mem[0]);
}
```

### `async_mmap` passed by value

If `tapa g++` reports `stream, frame and async_mmap task parameters must be passed by lvalue reference`,
check the memory port too. An [asynchronous map](../concepts/async-mmap.md)
exposes channels. Use `tapa::async_mmap<int>& mem` on the task that
consumes them. An ordinary `tapa::mmap<int>` at the top still passes by
value.

## Check the task graph

### Argument is a reserved keyword

Synthesis checks every **upper task** for port names that can cause
inconsistent interface names in Vitis HLS. Avoid `begin`, `end`, `in`,
`input`, `out`, `output`, `reg` and `wire` on those interfaces.
For example, name the source and destination `src` and `dst`.
A successful CPU run or analysis can precede this diagnostic.

Update declarations, definitions and any connectivity entries that
refer to the renamed ports. Rerun analysis and synthesis, or repeat
the full `tapa compile` command. See the [two-task example](../reference/cheatsheet.md).

### Computation in upper-level task body

Two diagnostics point to the same boundary.

- `upper task '<name>' computes outside its invokes`
- `cannot bind a <Clang expression kind> here`

An upper task can declare channels, constants and local sequences, use
`assert` and connect tasks with one `.invoke()` chain. Check initializers
too. A declaration that reassigns a stream, changes a parameter,
increments an earlier sequence or exits the task can trigger this
error.

Put computation and branches in leaves.
For instance, `.invoke(Task2, s, n * 2, out)` tries to compute an argument in
the parent. Use `.invoke(Task2, s, n, out)` and compute the bound in `Task2`. The
producer must emit the same number of elements.

```cpp
void Task2(tapa::istream<int>& in, int n, tapa::mmap<int> out) {
  for (int i = 0; i < n * 2; ++i) {
    out[i] = in.read();
  }
}
```

Bind channels, parent scalar parameters and integer constants as
[task arguments](../concepts/tasks.md).

<a id="stream-array-declared-as-stream-instead-of-streams"></a>

### Replicated tasks receive the wrong stream

Use `tapa::streams<int, 4>` for four channels. A raw C++ array such as
`tapa::stream<int> q[4]` lacks TAPA's lane distribution. With the
single-element `Load` and `Store` above, this upper task connects four
independent reader/writer pairs.

```cpp
void Top(tapa::mmaps<const int, 4> src, tapa::mmaps<int, 4> dst) {
  tapa::streams<int, 4> q("q");
  tapa::task()
      .invoke<tapa::join, 4>(Load, src, q)
      .invoke<tapa::join, 4>(Store, q, dst);
}
```

For a fixed lane, use a constant index within the
[stream array](../concepts/streams.md#stream-arrays).

### Task has no definition in any scanned translation unit

`tapacc` lists the files it scanned. Pass each **kernel** translation
unit with its own `-f`, including the one defining the missing task.
One frontend process parses them with the same flags. A definition in
an included header works too.

If the message points to a function with the same name but a different
signature, compare the declaration and definition. Check type qualifiers,
template arguments and references. Try the [multi-file example](../howto/multi-file.md).

### Task builds a different task graph in two translation units

When `tapacc` lists two files and their child tasks, check the macros
that affect the shared upper task. Even if the children match by name,
their invocation modes, lane counts, instance names, port bindings and
channel dimensions must agree. A macro that changes only a FIFO depth
can trigger this diagnostic.

Give each graph-defining macro the same value in every file. For
intentional variants, define separate tasks and select the one you need
at the parent's invoke site.

### Task with internal linkage

If the error mentions `externally linked free function` or
`externally linked global function`, move the task out of the anonymous
namespace, remove `static` or turn the member function into a free
function. A static class member is still a member. TAPA needs a task
that its parent can reference across translation units.

## Check behavior across targets

### `ap_wait` is not declared in software simulation

Use `tapa::wait()` or `tapa::wait(n)` for a synthesis cycle boundary.
These lower to `ap_wait` or `ap_wait_n` in HLS and do nothing in
transaction-based software simulation. When sharing code with a build
that requires the vendor intrinsic, isolate that call.

```cpp
#ifdef __SYNTHESIS__
  ap_wait();
#endif
```

Only an explicit handshake, such as a stream token, can tell another
task that a phase is complete. Preserve it on both targets.

<a id="static-variables-behave-differently-in-simulation-vs-hardware"></a>

### Task instances disagree about state

A function-local `static` belongs to a single function in the host
process. Two concurrent instances that increment that variable can
share state or race. In hardware, each synthesized task instance has
its own storage. Avoid relying on a particular result from the shared
counter in simulation.

Keep per-call state in an automatic variable. For state that must pass
between tasks, make ownership and ordering explicit through streams or
memory maps.

## Linker messages

<a id="v-60-1299-platform-not-supported"></a>

### `v++ 60-1299` — platform not supported

`tapa synth` can read the platform and target its part even if the
installed linker rejects that platform's version. Check the tools in
your current shell.

```bash
v++ --version
platforminfo -l
```

Choose a platform supported by both this Vitis release and the physical
board. Use it consistently from [compilation](../start/full-compilation.md)
through [linking](../howto/build-and-run.md). Rebuild if it changes.

<a id="v-17-1396-xo-container-failed-integrity-check"></a>

### `v++ 17-1396` — XO container failed integrity check

You may see `The specified XO container failed integrity check` followed
by a continuing link. Vivado's `package_xo` records a signature over the
exact ZIP bytes in the archive comment. `tapa pack` then removes timestamps,
absolute paths and random IDs for reproducibility and adds `tapa.json`
and HLS reports. This changes those bytes.

For a package you just built successfully with TAPA, that rewrite explains
the warning. Check the final link exit status and any later errors.
If the origin of an XO is unclear, rebuild it from trusted source before
using it.
