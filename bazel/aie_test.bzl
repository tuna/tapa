"""AI Engine system tests and the VCK190 hardware emulation rule."""

load("@rules_shell//shell:sh_test.bzl", "sh_test")
load("//bazel:test_rules.bzl", "aie_functional_test", "aie_sim_test")

def _host_platform_transition_impl(settings, _attr):
    return {
        "//command_line_option:platforms": [settings["//command_line_option:host_platform"]],
    }

_host_platform_transition = transition(
    implementation = _host_platform_transition_impl,
    inputs = ["//command_line_option:host_platform"],
    outputs = ["//command_line_option:platforms"],
)

def _vck190_platform_transition_impl(_settings, _attr):
    return {"//command_line_option:platforms": [Label("//bazel:vck190-aarch64")]}

_vck190_platform_transition = transition(
    implementation = _vck190_platform_transition_impl,
    inputs = [],
    outputs = ["//command_line_option:platforms"],
)

def _aie_vck190_test_impl(ctx):
    tapa = ctx.executable._tapa
    host = ctx.executable.host
    runner = ctx.file._runner
    vpp_env = ctx.executable._vpp_env
    kernel = ctx.file.kernel
    script = ctx.actions.declare_file(ctx.label.name + ".sh")
    script_body = """#!/bin/bash
set -euo pipefail
ROOT="${{TEST_SRCDIR}}/${{TEST_WORKSPACE}}"
exec "${{ROOT}}/{vpp_env}" "${{ROOT}}/{runner}" \
  "${{ROOT}}/{tapa}" \
  "${{ROOT}}/{host}" \
  "${{ROOT}}/{kernel}" \
  {top} \
  {platform} \
  {package_format} "$@"
""".format(
        runner = runner.short_path,
        vpp_env = vpp_env.short_path,
        tapa = tapa.short_path,
        host = host.short_path,
        kernel = kernel.short_path,
        top = ctx.attr.top,
        platform = ctx.attr.platform,
        package_format = ctx.attr.package_format,
    )
    ctx.actions.write(script, script_body, is_executable = True)
    runfiles = ctx.runfiles(files = [tapa, host, runner, vpp_env, kernel] + ctx.files.headers)
    for target in [ctx.attr._tapa, ctx.attr.host[0]]:
        runfiles = runfiles.merge(target[DefaultInfo].default_runfiles)
    return DefaultInfo(executable = script, runfiles = runfiles)

aie_vck190_test = rule(
    implementation = _aie_vck190_test_impl,
    cfg = _host_platform_transition,
    test = True,
    attrs = {
        "_allowlist_function_transition": attr.label(
            default = "@bazel_tools//tools/allowlists/function_transition_allowlist",
        ),
        "headers": attr.label_list(allow_files = True),
        "kernel": attr.label(allow_single_file = True, mandatory = True),
        "package_format": attr.string(default = "zip", values = ["zip", "xo"]),
        "platform": attr.string(mandatory = True),
        "top": attr.string(mandatory = True),
        "host": attr.label(
            cfg = _vck190_platform_transition,
            executable = True,
            mandatory = True,
        ),
        "_runner": attr.label(
            allow_single_file = True,
            default = Label("//bazel:run_vck190.sh"),
        ),
        "_tapa": attr.label(
            cfg = "exec",
            executable = True,
            default = Label("//tapa-core:tapa"),
        ),
        "_vpp_env": attr.label(
            cfg = "exec",
            executable = True,
            default = Label("//bazel:v++_env.sh"),
        ),
    },
)

def aie_system_test(
        name,
        kernel,
        top_name,
        host_args = [],
        hybrid_host_arg = None,
        plio_flags = [],
        aie_top = False):
    """Exercise a graph on both simulators, in hybrid cosim and in Arm emulation.

    Args:
        name: Prefix for all targets and name of the software test.
        kernel: Basename of the kernel .cpp and .h files.
        top_name: Top function shared by every run.
        host_args: Arguments for software simulation only.
        hybrid_host_arg: Optional transfer length for the hybrid test.
        plio_flags: PLIO widths shared by the builds that synthesize a PL kernel.
        aie_top: Exercise GMIO on VCK190 and the PL ring adapter on VCK5000.
    """
    host = ":" + name + "-host"
    aie_functional_test(
        name = name,
        host_args = host_args,
        kernel = kernel,
        top_name = top_name,
    )
    aie_sim_test(
        name = name + "-aiesim",
        size = "enormous",
        host = host,
        kernel = kernel,
        simulator = "aiesim",
        top_name = top_name,
    )

    # A VCK190 AI Engine top has no PL kernel. Exercise its rings in
    # ordinary CI on VCK5000. The VCK190 platform tests are manual.
    vck190 = "xilinx_vck190_base_202520_1"
    if aie_top:
        hybrid_name = name + "-vck5000-hybrid"
        hybrid_platform = "xilinx_vck5000_gen4x8_qdma_2_202220_1"
        hybrid_tags = None
        package_format = None  # The VCK190 rule defaults to a graph ZIP.
        emulation_args = None
    else:
        hybrid_name = name + "-hybrid"
        hybrid_platform = vck190
        hybrid_tags = ["manual"]
        package_format = "xo"
        emulation_args = ["--aie-place"] + plio_flags

    hybrid = "//tests/functional/aie-vadd:run_hybrid.sh"
    sh_test(
        name = hybrid_name,
        size = "enormous",
        srcs = ["//bazel:v++_env.sh"],
        args = [
            "$(rootpath %s)" % hybrid,
            "$(rootpath //tapa-core:tapa)",
            "$(rootpath %s)" % host,
            "$(rootpath %s.cpp)" % kernel,
            hybrid_platform,
            top_name,
        ] + plio_flags,
        data = [
            kernel + ".cpp",
            kernel + ".h",
            host,
            "//fpga-runtime:cargo_release_artifacts",
            "//tapa-core:tapa",
            hybrid,
        ],
        env = {"HYBRID_HOST_ARG": hybrid_host_arg} if hybrid_host_arg != None else None,
        tags = hybrid_tags,
    )
    aie_vck190_test(
        name = name + "-hw-emu",
        size = "enormous",
        args = emulation_args,
        exec_compatible_with = ["@platforms//cpu:x86_64"],
        headers = [kernel + ".h"],
        host = host,
        kernel = kernel + ".cpp",
        package_format = package_format,
        platform = vck190,
        tags = ["manual"],
        top = top_name,
    )
