# Remote execution

Run the vendor tools on a Linux build machine while keeping the source
tree and final package on your workstation. Analysis still runs locally.
Choose a build host that can receive the source files, headers and
platform data used by the design.

## What you need

| Local machine | Remote tool host |
|---|---|
| TAPA with a working `tapacc` and SSH access | Vitis HLS, Vivado or the linker for the stages you plan to run |
| Kernel sources, included headers and a local work directory | `g++` and system C/C++ headers, even in a minimal container |
| The remote path to `settings64.sh` | An accessible tool installation and scratch space |

In the [commands below](#commands), replace the sample host, login,
key path and settings path with the values for your build machine.

## How remote execution works

A remote host can come from `--remote-host` or a persistent
[`~/.taparc`](#persistent-configuration-via-taparc) entry.

| Step | Runs where |
|------|------------|
| `tapa analyze` (runs `tapacc`) | Always local |
| `tapa synth` (Vitis HLS synthesis, AI Engine graph compile, Vivado utilization with `--enable-synth-util`) | Remote when `--remote-host` is set |
| `tapa compile --aie-sim` (AI Engine simulation package) | Remote when `--remote-host` is set |
| `tapa floorplan` with `--run-impl` or `--dse` (`v++ --link` or SLASH) | Remote when `--remote-host` is set |
| `tapa pack` for `xilinx-vitis` or `xilinx-slash` (XO / SLASH packaging) | Remote when `--remote-host` is set |
| `tapa pack` for `xilinx-hls`, or of a top on the AI Engine with no PL kernel (ZIP assembly) | Always local |
| `tapa link` (`v++` for Vitis, `slashkit`/Vivado for SLASH) | Remote when `--remote-host` is set |
| Remote job inputs and outputs | Transferred automatically by TAPA |

Planning-only `tapa floorplan` (no `--run-impl`, no `--dse`) needs no vendor tool and always runs locally, using the local `cbc` solver.

### Files sent to the build server

TAPA uploads inputs and downloads outputs as compressed tar streams.
A directory upload includes its subtree once, even when a job also lists
individual files or include directories inside it.
It reads SSH diagnostics while each archive is in flight and waits for the
transfer process to finish before cleanup, even if a local file fails.
Each job runs in its own directory under the remote `work_dir` (a
`~/.taparc` key, default `/tmp/tapa-remote`), which TAPA removes when the
job ends. Keep any needed results among the returned outputs.

When
`settings64.sh` is configured, TAPA also mirrors the remote's Vitis HLS
headers once into a local cache for `tapacc` and points `XILINX_HLS` and
`XILINX_VITIS` at it unless you set them. You do not need to copy source
trees or compiler artifacts by hand. The linker programs (`v++`, `slashkit`,
`vivado`) are looked up by name on the remote host — never on your local
`PATH` — and `tapa link`'s `--vpp`, `--slashkit`, and `--vivado` flags
rename them there. A SLASH link needs the V80 static shell installed
wherever `slashkit` runs; see [Alveo V80 with SLASH](v80.md).

For an AI Engine graph in `tapa synth` or `tapa compile --aie-sim`, TAPA
uploads the **entire local platform directory** selected by `--platform`.
The `.xpfm` descriptor refers to other files in that directory. Uploads
follow symbolic links, so keep unrelated files and links out of the platform
directory. A graph compiled by part number alone needs no platform upload.
For `tapa link` and VCK5000 controller builds, `v++` still needs the
platform on the build host. If you select a local directory for an
AI Engine ZIP link or controller build, its `.xpfm` and platform files
must also be available at the same absolute path on that host.

### Where the host program runs

Start the host executable on the machine with the resources for your test.
The compiler's `--remote-host` setting does not move a running application.

| Run | Required on the execution machine |
|---|---|
| Software simulation | The host and its TAPA runtime libraries |
| Fast cosimulation | Vivado for xsim, or Verilator |
| Vitis hardware emulation | XRT, the tool environment and the platform |
| Board run | The card and XRT, or `vrtd` and `libvrtd` for a [V80 VBIN](v80.md) |

## Commands

### Inline remote flags

In the [vector addition directory](../start/first-run.md#get-the-example),
use the global options **before** `compile`.

```bash
tapa \
  --work-dir work.out \
  --remote-host alice@build-server.example.com:22 \
  --remote-key-file ~/.ssh/id_ed25519 \
  --remote-xilinx-settings /opt/Xilinx/Vitis/2024.1/settings64.sh \
  compile \
  --top VecAdd \
  --part-num xcu55c-fsvh2892-2L-e \
  --clock-period 3.33 \
  -f vadd.cpp \
  -o vecadd.xo
```

### Parallel HLS jobs on the remote host

The example above leaves a graph in `work.out`. To repeat synthesis
with at most four simultaneous HLS jobs on the build server, use the
same directory.

```bash
tapa -w work.out \
  --remote-host alice@build-server.example.com:22 \
  --remote-key-file ~/.ssh/id_ed25519 \
  --remote-xilinx-settings /opt/Xilinx/Vitis/2024.1/settings64.sh \
  synth -j 4 --part-num xcu55c-fsvh2892-2L-e --clock-period 3.33
```

The default job count follows available parallelism on the **local**
machine. Set `-j` for the remote CPU and memory budget. After a new
synthesis, repack to update the package. `TAPA_CONCURRENCY` controls
CPU simulation workers only.

### Reusing the SSH connection

To share the connection between builds, add these two global options
before the subcommand. Select a socket directory private to your user.

```text
--remote-ssh-control-dir ~/.ssh/tapa-mux --remote-ssh-control-persist 4h
```

The master connection remains available for four hours after the last
client closes.

## Remote flags reference

The `--remote-*` flags are global options documented in [CLI
Commands](../reference/cli.md#global-options).

## Persistent configuration via `~/.taparc`

Put these settings in `~/.taparc` only if the host should apply to
**every** TAPA build. Replace the example values first.

```yaml
remote:
  host: build-server.example.com
  user: alice
  port: 22
  key_file: ~/.ssh/id_ed25519
  xilinx_settings: /opt/Xilinx/Vitis/2024.1/settings64.sh
  work_dir: /tmp/tapa-remote
  ssh_control_dir: ~/.ssh/tapa-mux
  ssh_control_persist: 4h
  ssh_multiplex: true
```

CLI flags override the corresponding `~/.taparc` values. `--remote-host`
replaces `host` and also replaces `user` and `port` only when they are present
in the command-line value; omitted fields retain the config values, or default
to the current username and port 22 without a config. When a host is set,
TAPA validates the merged host, user and port. It validates the other fields
in the file before applying their command-line overrides.

## Validation

After the inline `compile` command, check `ls -lh vecadd.xo` on the local
machine. Run [fast RTL cosimulation](fast-cosim.md) on a machine with the
matching host and a simulator.

## If something goes wrong

| Symptom | Next step |
|---|---|
| Connection refused or timed out | Check that your usual SSH session works with the same host, user, port and key. |
| `settings64.sh` is missing | Check the path in a shell on the tool host. |
| `features.h` is missing | Install `g++` and its system development headers in the remote environment. |
| ControlMaster fails | Use `--remote-disable-ssh-mux` if multiplexing is unavailable. |
| TAPA uses an unexpected user or port | Check which fields were inherited from [the config file](#persistent-configuration-via-taparc). |
