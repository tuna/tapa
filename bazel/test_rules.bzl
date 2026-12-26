"""Macros generating the standard TAPA kernel test target sets.

The macros in this file stamp out the sh_test/cc_binary/tapa_xo/vpp_xclbin
targets shared by the app, functional and regression suites. Only the
attributes that vary across those packages are parameterized. Everything else
stays literal so the generated targets keep their historical names and
attributes.
"""

load("@rules_cc//cc:defs.bzl", "cc_binary")
load("@rules_shell//shell:sh_test.bzl", "sh_test")
load("@vars//:vars.bzl", "HAS_XRT", "XILINX_HW_EMU_PLATFORM")
load("//bazel:tapa_rules.bzl", "DEFAULT_CLOCK_PERIOD", "tapa_slash_link", "tapa_xo")
load("//bazel:v++_rules.bzl", "vpp_xclbin")

_PACKAGE_TARGETS = {"xo": "xilinx-vitis", "zip": "xilinx-hls"}
_CARGO_RELEASE_ARTIFACTS = "//fpga-runtime:cargo_release_artifacts"

# No vendor include path: host CPU simulation must be self-contained, which
# is what proves the vendor-agnostic migration actually landed.
_HOST_DEPS = [
    "//tapa-lib:tapa-host",
    "@gflags",
]

def _software_test(name, sim_args, macos_sim_args, size = "medium", data = []):
    sim_test_args = ["$(rootpath %s-host)" % name] + sim_args
    if macos_sim_args:
        sim_test_args = sim_test_args + select({
            "//bazel:is_macos": macos_sim_args,
            "//conditions:default": [],
        })

    sh_test(
        name = name,
        size = size,
        srcs = select({
            "//bazel:is_macos": ["//bazel:sim_env.sh"],
            "//conditions:default": ["//bazel:v++_env.sh"],
        }),
        args = sim_test_args,
        data = data + [":%s-host" % name],
        env = {"TAPA_CONCURRENCY": "2"},
        tags = ["cpu:2"],
    )

def _host_args(host, bitstream):
    return ["$(rootpath %s)" % host, "--bitstream=$(rootpath %s)" % bitstream]

def tapa_bitstream_test(
        name,
        host,
        package,
        args = [],
        data = [],
        timeout = "moderate",
        size = "enormous",
        tags = ["cpu:2"],
        launcher = "//bazel:v++_env.sh",
        verilator = False):
    """Run a host with a packaged kernel and the FRT runtime.

    Args:
        name: Test target.
        host: Host executable label.
        package: XO, ZIP or VBIN label passed to `--bitstream`.
        args: Extra host arguments.
        data: Extra runfiles.
        timeout: Test timeout, or None for the size default.
        size: Test size.
        tags: Scheduling tags.
        launcher: Environment wrapper for XSim or a VBIN.
        verilator: Use the simulator wrapper and the pinned Verilator binary.
    """
    files = data + [host, package, _CARGO_RELEASE_ARTIFACTS]
    env = None
    if verilator:
        binary = "@verilator//:verilator_executable"
        launcher = "//bazel:sim_env.sh"
        files = files + [binary]
        env = {"VERILATOR_BIN": "$(rootpath %s)" % binary}
        args = ["--cosim_simulator=verilator"] + args
    sh_test(
        name = name,
        size = size,
        timeout = timeout,
        srcs = [launcher],
        args = _host_args(host, package) + args,
        data = files,
        env = env,
        tags = tags,
    )

def tapa_hw_emu_test(name, host, xo, top_name, args, data = [], timeout = None, tags = []):
    """Link and run an XO with the platform shell under XRT hardware emulation.

    Args:
        name: Test name and prefix for the linked XCLBIN.
        host: Host executable label.
        xo: Kernel package label.
        top_name: Name of the kernel to link.
        args: Host arguments after `--bitstream`.
        data: Extra runfiles.
        timeout: Test timeout, or None for the size default.
        tags: Scheduling tags shared by the link and test.
    """
    xclbin = name + "-xclbin"
    compatible = [] if HAS_XRT else ["@platforms//:incompatible"]
    vpp_xclbin(
        name = xclbin,
        # Match the synthesis part in VARS.bzl.
        platform_name = XILINX_HW_EMU_PLATFORM,
        target = "hw_emu",
        tags = tags or None,
        target_compatible_with = compatible,
        top_name = top_name,
        xo = xo,
    )
    sh_test(
        name = name,
        size = "enormous",
        timeout = timeout,
        srcs = ["//bazel:xrt_env.sh"],
        args = _host_args(host, xclbin) + args,
        data = data + [host, xclbin],
        tags = ["cpu:2"] + tags,
        target_compatible_with = compatible,
    )

def tapa_app_test(
        name,
        host_srcs,
        top_name,
        kernel_hdrs = None,
        sim_args = [],
        macos_sim_args = [],
        hw_test_args = [],
        extra_test_data = [],
        hw_test_timeout = "moderate",
        xo_visibility = None):
    """Declares the standard tests/apps target set for a single app.

    Generates sh_test targets `<name>` (software simulation), `<name>-xosim`
    (the `.xo` under TAPA's own testbench), `<name>-hw-emu` (the `.xclbin`
    under XRT hardware emulation), and `<name>-verilator-zipsim`; a
    `<name>-host` cc_binary; `<name>-xo` and `<name>-zip` tapa_xo targets;
    and a `<name>-hw-emu-xclbin` vpp_xclbin target.

    Each simulation target is named for what it simulates.

    Args:
        name: App name; also the basename of the `<name>.cpp` kernel source.
        host_srcs: `srcs` of the `<name>-host` cc_binary, typically
            `glob(["*.cpp", "*.h"])`.
        top_name: Kernel top function name.
        kernel_hdrs: `hdrs` of both tapa_xo targets; defaults to
            `["<name>.h"]`.
        sim_args: Extra args of the `<name>` sh_test on all platforms.
        macos_sim_args: Extra args of the `<name>` sh_test on macOS only.
        hw_test_args: Extra trailing args of the `-xosim`, `-hw-emu`, and
            `-verilator-zipsim` sh_tests.
        extra_test_data: Extra data prepended to the sh_tests' `data`.
        hw_test_timeout: Timeout of the hardware simulation sh_tests.
        xo_visibility: Optional visibility applied to both tapa_xo targets.
    """
    host = name + "-host"
    xo = name + "-xo"
    if kernel_hdrs == None:
        kernel_hdrs = ["%s.h" % name]

    _software_test(name, sim_args, macos_sim_args, data = extra_test_data)
    for suffix, package, verilator in [
        ("-xosim", xo, False),
        ("-verilator-zipsim", name + "-zip", True),
    ]:
        tapa_bitstream_test(
            name = name + suffix,
            host = host,
            package = package,
            args = hw_test_args,
            data = extra_test_data,
            timeout = hw_test_timeout,
            verilator = verilator,
        )

    cc_binary(
        name = host,
        srcs = host_srcs,
        visibility = ["//tests/functional:__subpackages__"],
        deps = _HOST_DEPS,
    )

    for package, target in _PACKAGE_TARGETS.items():
        tapa_xo(
            name = name + "-" + package,
            srcs = [name + ".cpp"],
            hdrs = kernel_hdrs,
            include = ["."],
            target = target,
            top_name = top_name,
            visibility = xo_visibility,
        )

    tapa_hw_emu_test(
        name = name + "-hw-emu",
        host = host,
        xo = xo,
        top_name = top_name,
        args = hw_test_args,
        data = extra_test_data,
        timeout = hw_test_timeout,
    )

def tapa_functional_test(
        name,
        host_srcs,
        top_name = "VecAdd",
        kernel_srcs = None,
        kernel_hdrs = None,
        kernel_includes = [],
        host_deps = [],
        sim_args = [],
        macos_sim_args = ["1000"],
        sim_size = "medium",
        xosim_size = "enormous",
        xosim_timeout = "moderate",
        xosim_tags = ["cpu:2"],
        xosim_args = ["1000"],
        package = "xo",
        host_includes = None,
        launcher = "//bazel:v++_env.sh"):
    """Declares the standard tests/functional target set for a single test.

    The host runs in software and with XSim. The `xosim_*` options configure
    either `<name>-xosim` for Vitis or `<name>-zipsim` for HLS.

    Args:
        name: Test name.
        host_srcs: `srcs` of the `<name>-host` cc_binary, typically
            `glob(["*.cpp"])`.
        host_deps: Extra `deps` of the `<name>-host` cc_binary, e.g. a
            cc_library providing an include dir outside the test package.
        top_name: Kernel top function name.
        kernel_srcs: `srcs` of the tapa_xo target; defaults to the package's
            `vadd.cpp` sample.
        kernel_hdrs: `hdrs` of the tapa_xo target; omitted when None.
        kernel_includes: `include` dirs of the tapa_xo target, flowing to
            `tapa analyze` as `--cflags -I<path>`; empty by default because
            same-dir quote includes resolve without it.
        sim_args: Extra args of the `<name>` sh_test on all platforms.
        macos_sim_args: Extra args of the `<name>` sh_test on macOS only.
        sim_size: Size of the `<name>` sh_test.
        xosim_size: Size of the XSim test.
        xosim_timeout: Timeout of the XSim test. Omit with None.
        xosim_tags: Tags of the XSim test. Omit with None.
        xosim_args: Host arguments following the bitstream flag.
        package: "xo" for Vitis or "zip" for HLS.
        host_includes: Additional include directories for the host build.
        launcher: Shell script that sets up the XSim test environment.
    """
    host = name + "-host"
    kernel = name + "-" + package
    _software_test(name, sim_args, macos_sim_args, size = sim_size)
    tapa_bitstream_test(
        name = kernel + "sim",
        host = host,
        package = kernel,
        args = xosim_args,
        timeout = xosim_timeout,
        size = xosim_size,
        tags = xosim_tags,
        launcher = launcher,
    )

    cc_binary(
        name = host,
        srcs = host_srcs,
        includes = host_includes,
        deps = _HOST_DEPS + host_deps,
    )

    if kernel_srcs == None:
        kernel_srcs = ["vadd.cpp"]

    tapa_xo(
        name = kernel,
        srcs = kernel_srcs,
        hdrs = kernel_hdrs,
        include = kernel_includes,
        target = _PACKAGE_TARGETS[package],
        top_name = top_name,
    )

def tapa_width_test(name, kernel, top_name):
    """Check the same port widths in software and both Verilator packages.

    Args:
        name: Test name and prefix of the host and simulator targets.
        kernel: Basename of the kernel .cpp, .h and -host.cpp files.
        top_name: Top function to synthesize for both interfaces.
    """
    host = name + "-host"
    cc_binary(
        name = host,
        srcs = [kernel + ".cpp", kernel + ".h", kernel + "-host.cpp"],
        deps = _HOST_DEPS,
    )
    sh_test(
        name = name,
        srcs = ["//bazel:sim_env.sh"],
        args = ["$(rootpath %s)" % host],
        data = [":" + host],
        env = {"TAPA_CONCURRENCY": "2"},
    )
    for suffix, target in _PACKAGE_TARGETS.items():
        package = name + "-" + suffix
        tapa_xo(
            name = package,
            srcs = [kernel + ".cpp"],
            hdrs = [kernel + ".h"],
            target = target,
            top_name = top_name,
        )
        tapa_bitstream_test(name = package + "sim", host = host, package = package, verilator = True)

def aie_sim_test(
        name,
        host,
        kernel,
        top_name,
        simulator = "x86sim",
        size = "medium",
        compile_flags = []):
    """Declares a manual run_aie_sim.sh sh_test for an AIE functional test.

    The test builds the AI Engine graph as a simulator package and runs the
    host program against it, the PL tasks in software. Developer-run (needs
    Vitis with aiecompiler, and the AIE licence for `aiesim`): `manual`, so
    not part of `bazel test //...`.

    Args:
        name: Test target name.
        host: Label of the host cc_binary.
        kernel: Basename of the kernel translation unit; `<kernel>.cpp` and
            `<kernel>.h` must exist in the package.
        top_name: Kernel top function name.
        simulator: `x86sim`, or `aiesim` for the cycle-approximate one.
        size: sh_test size.
        compile_flags: Extra `tapa compile` flags.
    """
    sh_test(
        name = name,
        size = size,
        srcs = ["//bazel:v++_env.sh"],
        args = [
            "$(rootpath //bazel:run_aie_sim.sh)",
            "$(rootpath //tapa-core:tapa)",
            "$(rootpath %s)" % host,
            "$(rootpath %s.cpp)" % kernel,
            top_name,
            simulator,
        ] + compile_flags,
        data = [
            "%s.cpp" % kernel,
            "%s.h" % kernel,
            host,
            "//bazel:run_aie_sim.sh",
            "//tapa-core:tapa",
        ],
        tags = ["manual"],
    )

def aie_functional_test(name, kernel, top_name, host_args = []):
    """Run one AI Engine design in software and on x86sim.

    Args:
        name: Software test name and prefix of the host and simulator targets.
        kernel: Basename of the kernel .cpp and .h files.
        top_name: Top function shared by the simulator runs.
        host_args: Arguments for software simulation only.
    """
    host = ":" + name + "-host"
    cc_binary(
        name = name + "-host",
        srcs = native.glob(["*.cpp", "*.h"]),
        deps = _HOST_DEPS,
    )
    sh_test(
        name = name,
        size = "small",
        srcs = ["//bazel:sim_env.sh"],
        args = ["$(rootpath %s)" % host] + host_args,
        data = [host],
    )
    aie_sim_test(
        name = name + "-x86sim",
        host = host,
        kernel = kernel,
        top_name = top_name,
    )

def regression_kernel(
        name,
        srcs,
        top_name,
        hdrs = None,
        part_num = "xcu55c-fsvh2892-2L-e",
        clock_period = "3.33",
        defines = []):
    """Pin each regression target independently of local board defaults.

    The host and kernel consume the same preprocessor definitions.
    """
    return struct(
        name = name,
        srcs = srcs,
        hdrs = hdrs,
        top_name = top_name,
        part_num = part_num,
        clock_period = clock_period,
        defines = defines,
        cflags = " ".join(["-D" + define for define in defines]) or None,
    )

def regression_xosim(name, xo, host_srcs, host_defines = [], hw_test_args = [], extra_test_data = []):
    """Declares a host binary plus a manual fast-cosim test for a regression design.

    `<name>-host` builds the design's TAPA host program; `<name>-xosim` runs it
    against the `.xo` under TAPA's own testbench through frt-cosim, the same
    mechanism tests/apps uses. Both are `manual`: they need Vivado and real
    wall time, so nothing runs them unless asked.

    Args:
        name: Base target name.
        xo: Label of the `.xo` to simulate.
        host_srcs: `srcs` of the `<name>-host` cc_binary.
        host_defines: Preprocessor definitions for the host sources.
        hw_test_args: Extra trailing args passed to the host after `--bitstream`.
        extra_test_data: Extra data files needed at run time (e.g. input graphs).
    """
    host_label = ":%s-host" % name

    cc_binary(
        name = "%s-host" % name,
        srcs = host_srcs,
        includes = ["include"],
        local_defines = host_defines,
        tags = ["manual"],
        deps = _HOST_DEPS,
    )

    tapa_bitstream_test(
        name = "%s-xosim" % name,
        host = host_label,
        package = xo,
        args = hw_test_args,
        data = extra_test_data,
        timeout = None,
        tags = ["cpu:2", "manual"],
    )

def tapa_v80_recipes(
        name,
        top_name,
        kernel_srcs,
        kernel_hdrs,
        host,
        connectivity,
        host_args,
        board_tests,
        kernel_includes = [],
        extra_test_data = [],
        jobs = 1,
        other_hls_configs = ""):
    """Declare the manual V80 package, simulation, link, and board recipes.

    `<name>-zip` compiles for SLASH at 3.33 ns; `<name>-zipsim` runs TAPA fast
    cosim on that package. `<name>-sim-vbin` and `<name>-sim` link and run the
    SLASH simulation model. `<name>-vbin` performs the hardware link and emits
    both the VBIN and link-metrics.json. `<name>-board` is a manual suite of
    `<name>-board-<suffix>` runtime tests using the hardware VBIN.

    Args:
        name: Prefix for every generated target.
        top_name: Kernel top function name.
        kernel_srcs: Existing kernel translation units.
        kernel_hdrs: Existing kernel headers.
        host: Existing TAPA host binary label.
        connectivity: SLASH connectivity configuration.
        host_args: Arguments for package and SLASH simulation runs.
        board_tests: Dict from target-name suffix to one board run's arguments.
        kernel_includes: Include directories forwarded to `tapa analyze`.
        extra_test_data: Runtime data shared by every simulation/board test.
        jobs: Parallel HLS and SLASH linker jobs.
        other_hls_configs: Extra Tcl appended to every HLS script.
    """
    package = ":%s-zip" % name
    sim_vbin = ":%s-sim-vbin" % name
    hardware_vbin = ":%s-vbin" % name
    tapa_xo(
        name = "%s-zip" % name,
        srcs = kernel_srcs,
        hdrs = kernel_hdrs,
        include = kernel_includes,
        target = "xilinx-slash",
        platform_name = "slash_v80_service",
        clock_period = DEFAULT_CLOCK_PERIOD,
        jobs = jobs,
        other_hls_configs = other_hls_configs,
        tags = ["manual"],
        top_name = top_name,
    )

    for suffix, output, sim in [
        ("-sim-vbin", ".sim.vbin", True),
        ("-vbin", ".vbin", None),
    ]:
        tapa_slash_link(
            name = name + suffix,
            package = package,
            connectivity = connectivity,
            output_name = name + output,
            jobs = jobs,
            sim = sim,
            tags = ["manual"],
        )

    for suffix, artifact, launcher in [
        ("-zipsim", package, "//bazel:v++_env.sh"),
        ("-sim", sim_vbin, "//bazel:sim_env.sh"),
    ]:
        tapa_bitstream_test(
            name = name + suffix,
            host = host,
            package = artifact,
            args = host_args,
            data = extra_test_data,
            launcher = launcher,
            tags = ["cpu:2", "manual"],
        )

    board_targets = []
    for suffix, args in board_tests.items():
        target = "%s-board-%s" % (name, suffix)
        board_targets.append(":" + target)
        tapa_bitstream_test(
            name = target,
            host = host,
            package = hardware_vbin,
            args = args,
            data = extra_test_data,
            timeout = None,
            launcher = "//bazel:sim_env.sh",
            tags = ["cpu:2", "exclusive", "manual"],
        )

    native.test_suite(
        name = "%s-board" % name,
        tests = board_targets,
        tags = ["manual"],
    )
