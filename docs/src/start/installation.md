# Installation

Install the published Linux x86-64 release as your normal user. You can
run the first example without a board, a Vitis installation or a license
server.

## What you need

For CPU simulation, check `uname -m` and `g++ --version`. The release
requires **x86-64 Linux** and **GCC 7.5.0 or newer**. The commands here use
`curl`, `tar` and `gzip`. [Install missing tools](#install-g) first.

## Install from release

```bash
curl -fsSL https://tapa.sh | sh -s -- -q
```

This runs the [installer](https://tapa.sh/) and downloads `tapa.tar.gz`
from [GitHub Releases](https://github.com/tuna/tapa/releases).
`-q` skips confirmation, including the prompt to replace an existing install.
Keep personal files outside the installation directory.

| Run as | Installation | Shell changes |
|---|---|---|
| Your user | `~/.tapa` | Adds `PATH` and `TAPA_HOME` to existing Bash, Zsh and login profiles |
| Root | `/opt/tapa` | Creates links in `/usr/local/bin` and sets `TAPA_HOME` in `/etc/profile.d/tapa.sh` when available |

### Inspect the script first

Download a copy, compare it to the [repository source](https://github.com/tuna/tapa/blob/main/install.sh)
and read it before running it. The interactive form asks you to confirm
the destination.

```bash
curl -fsSL https://tapa.sh -o install.sh
less install.sh
sh install.sh --help
```

```bash
sh install.sh
```

To keep your profiles unchanged, use `sh install.sh --no-modify-path`.
For a separate installation, pass `--target "$HOME/tools/tapa"` as well.
Use that directory in place of `$HOME/.tapa` in the exports below.

## Verify installation

Open a new terminal. For an immediate check of the default user install in
the current shell, run these commands.

```bash
export TAPA_HOME="$HOME/.tapa"
export PATH="$TAPA_HOME/usr/bin:$PATH"
tapa --version
```

Expect `tapa` followed by a version number. If you see an older copy, use
`command -v tapa` to check which binary your shell found. For a system
install, just run `tapa --version` in the new terminal.

**Ready to try it?** [Build and run vector addition](first-run.md).

## Pin or update a release

Use the version number from a [published release](https://tapa.build/releases/).
A nightly `VERSION` on `main` may have no downloadable archive.

```bash
curl -fsSL https://tapa.sh | TAPA_VERSION=0.1.20261212 sh -s -- -q
```

For an offline install, download the installer and archive on a connected
machine. [Verify both files](https://tapa.build/releases/#verify) before
transferring them. For the latest release, place `install.sh`,
`tapa.tar.gz` and [SHA256SUMS](https://tapa.build/releases/SHA256SUMS) in
one directory and run `sha256sum -c SHA256SUMS`. Both files should print
`OK`. For an older archive, use its own digest from the
[release history](https://tapa.build/releases/#history).

Stop if a checksum differs. The installer checks the extracted layout,
so verify the files separately before installing from the local copy.

```bash
TAPA_LOCAL_PACKAGE=./tapa.tar.gz sh install.sh
```

Run `tapa update` to install the latest release, or rerun the one-line
installer. A system installation may need `sudo tapa update`. Check the
version again after updating.

### Recover an interrupted upgrade

The installer extracts beside the previous installation and checks for
the executable and resource directory before replacing it. If the process
was killed during replacement, first confirm it has stopped. When the
installation path is missing, look in its parent directory for
`.tapa-install.*/old` (shell installer) or `.tapa-update-*/old`
(`tapa update`). Move the matching `old` directory back to the missing
path, then retry the upgrade.

## Install g++

The release has been tested on the following distributions.

### Ubuntu / Debian

Use Ubuntu 18.04+ or Debian 10+.

```bash
sudo apt-get update
sudo apt-get install g++ curl tar gzip
```

### RHEL / Amazon Linux

Use RHEL 9+, AlmaLinux 9+, Rocky Linux 9+ or Amazon Linux 2023.

```bash
sudo yum install gcc-c++ libxcrypt-compat curl tar gzip
```

### Fedora

Use the same `yum` command on Fedora 34+. Fedora 39 and later may have
C library compatibility issues with Vitis HLS.

## Add tools for hardware workflows

| To do this | Add these tools |
|---|---|
| [Analyze the C++ graph](../concepts/compile-pipeline.md) | TAPA alone for portable kernels |
| [Synthesize RTL and build a Vitis bitstream](full-compilation.md) | Vitis 2022.2+ with HLS and Vivado, plus a matching platform for linking |
| [Check the RTL](../howto/fast-cosim.md) | Vivado xsim (default) or Verilator 5.044+ |
| [Floorplan a supported device](../howto/floorplan.md) | CBC solver |
| [Run a Vitis `.xclbin`](../howto/build-and-run.md) | XRT for your platform, including hardware emulation |
| [Run a V80 `.vbin`](../howto/v80.md#prerequisites) | SLASH driver, `vrtd` and `libvrtd` for hardware, or `libzmq.so.5` for simulation |

<a id="ubuntu--debian-1"></a>
<a id="rhel--fedora"></a>

### Install CBC

On Ubuntu and Debian use `sudo apt-get install coinor-cbc`. On Fedora
and RHEL use `sudo yum install coin-or-Cbc`. RHEL may require EPEL.
Check `command -v cbc` or set `TAPA_CBC` to the binary's full path.

## Running in a container

For vendor tools in a minimal Ubuntu container, mount the tool and platform
directories when starting the container. Adjust paths to your host.

```bash
docker run -it \
  -v /opt/Xilinx:/opt/Xilinx:ro \
  -v /opt/xilinx/platforms:/opt/xilinx/platforms:ro \
  ubuntu:24.04
```

Inside the container, install TAPA and `g++` as above. Add the UTF-8 locale
for Vitis HLS and the runtime libraries for Vivado. Versal firmware builds
also need `libyaml-0-2` for `dtc`.

```bash
apt-get update
apt-get install -y locales libpixman-1-0 libtinfo6 libncurses6 \
  libx11-6 libxext6 libxrender1 libfontconfig1 libfreetype6 libyaml-0-2
locale-gen en_US.UTF-8
export LANG=en_US.UTF-8
```

Source the installed Vitis `settings64.sh`, for example
`source /opt/Xilinx/Vitis/2024.2/settings64.sh`. For `.xclbin` execution,
[install the matching XRT package](https://xilinx.github.io/XRT/master/html/install.html)
inside the container as well.

## Building from source

For an unreleased feature or a compiler change, follow the
[source build guide](../developer/build.md). For installation errors, check
[common errors](../troubleshoot/common-errors.md).
