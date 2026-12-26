"""Custom rule to add TAPA target to the target list."""

# Copyright (c) 2025 RapidStream Design Automation, Inc. and contributors.
# All rights reserved. The contributor(s) of this file has/have agreed to the
# RapidStream Contributor License Agreement.

load(
    "@vars//:vars.bzl",
    "REMOTE_HOST",
    "REMOTE_KEY_FILE",
    "REMOTE_PORT",
    "REMOTE_SSH_CONTROL_DIR",
    "REMOTE_SSH_CONTROL_PERSIST",
    "REMOTE_USER",
    "REMOTE_XILINX_SETTINGS",
    "REMOTE_XILINX_TOOL_PATH",
    "XILINX_PART_NUM",
    "XILINX_TOOL_VERSION",
)
load("@vitis_hls//:defs.bzl", "VITIS_HLS_RUNNER_AVAILABLE", "VIVADO_AVAILABLE")
load("//bazel:sh_utils.bzl", "sh_quote")
load("//bazel:tool_constraints.bzl", "incompatible_unless_available")
load("//bazel:xilinx_versions.bzl", "remote_xilinx_settings")

def _tapa_args(ctx, work_dir):
    args = [ctx.executable.tapa_cli.path, "--work-dir", work_dir.path]
    if not REMOTE_HOST:
        return args

    # Always include the port so VARS.local.bzl overrides ~/.taparc.
    host = REMOTE_USER + "@" + REMOTE_HOST if REMOTE_USER else REMOTE_HOST
    args.extend(["--remote-host", host + ":" + REMOTE_PORT])
    settings = remote_xilinx_settings(REMOTE_XILINX_SETTINGS, REMOTE_XILINX_TOOL_PATH, XILINX_TOOL_VERSION)
    for flag, value in [
        ("--remote-key-file", ctx.file.ssh_key.path if ctx.file.ssh_key else None),
        ("--remote-xilinx-settings", settings),
        ("--remote-ssh-control-dir", REMOTE_SSH_CONTROL_DIR),
        ("--remote-ssh-control-persist", REMOTE_SSH_CONTROL_PERSIST),
    ]:
        if value:
            args.extend([flag, value])
    return args

def _file_flags(flag, files, prefix = ""):
    return [arg for f in files for arg in (flag, prefix + f.path)]

def _tapa_inputs(ctx, inputs):
    return dict(
        inputs = inputs + ctx.files.ssh_key,
        tools = [ctx.executable.tapa_cli, ctx.executable.vitis_hls_env],
    )

# Peak RSS of one Vitis HLS process, in MB. Measured across the regression
# designs; wide 512-bit sparse tasks sit at the top of that range.
_HLS_JOB_MB = 2048

# Peak RSS of the single Vivado that `tapa pack` spawns for IP packaging, in
# MB. This is the floor rather than an addend: packing starts after every HLS
# job has exited, so an action's high-water mark is one phase or the other,
# never their sum. Designs with thousands of tasks exceed it (lu_decompose,
# 1505 tasks / 9104 Verilog files, peaked near 17 GB), but sizing every action
# for that outlier would serialize the whole build.
_PACK_MB = 6144

# Default HLS clock period in ns, applied when a target overrides neither
# platform, clock period, nor part number. Exported (no underscore) so that
# test_rules.bzl can pass the same default explicitly where a rule call
# requires the attribute.
DEFAULT_CLOCK_PERIOD = "3.33"

def _exec_requirements(cpus = None, memory_mb = None):
    # Remote actions only run the SSH client locally. Local analysis uses
    # Bazel's defaults. Vendor tools need explicit reservations to avoid OOM.
    if REMOTE_HOST:
        return {"requires-network": "1"}
    if cpus == None:
        return {}

    # resource_set must be a top-level function and cannot see jobs. A cpu:N
    # tag would override the whole reservation, including memory.
    return {
        "resources:cpu:{}".format(cpus): "",
        "resources:memory:{}".format(memory_mb): "",
    }

def _hls_requirements(jobs):
    # The reuse action runs HLS and pack in sequence.
    return _exec_requirements(jobs, max(jobs * _HLS_JOB_MB, _PACK_MB))

def _with_tool_constraints(target, kwargs):
    # HLS fixtures impersonate the HLS step's output, so synth invokes no
    # vendor tool; for the HLS target, pack (a pure zip writer) needs none
    # either. The .xo packager remains the only fixture-path vendor gate.
    fixtures = bool(kwargs.get("hls_fixtures"))
    needs_hls_runner = not fixtures and not VITIS_HLS_RUNNER_AVAILABLE
    needs_vivado = target in ["xilinx-vitis", "xilinx-slash"] and not VIVADO_AVAILABLE
    return incompatible_unless_available(not needs_hls_runner and not needs_vivado, kwargs)

def _staged_tapa_command(source, destination, arguments, pre_exec = []):
    """Copy one content-addressed stage, then execute TAPA in the next."""
    lines = [
        "set -euo pipefail",
        "mkdir -p {}".format(sh_quote(destination)),
        "cp -aL {} {}".format(sh_quote(source + "/."), sh_quote(destination)),
        "chmod -R u+w {}".format(sh_quote(destination)),
    ]
    lines += pre_exec
    lines.append(" ".join([sh_quote(arg) for arg in arguments]))
    return "\n".join(lines)

def _stage_hls_fixtures(fixture_files, destination):
    """Stage HLS-output fixtures as an mtime-fresh `<work_dir>/hls` tree.

    Each fixture must live under a directory named `hls-fixtures` laid out
    as `<task>/{verilog,report}/<file>`, mirroring the harvested HLS tree.
    Freshness is deterministic: the analyzed `rewritten/` tree (the
    mtime-skip freshness deps) is stamped to a fixed past time and the
    fixtures to now, so fixture freshness is independent of clock granularity
    and cache-materialization timestamps. Missing or incompatible
    fixtures fail instead of invoking HLS.
    """
    lines = [
        "find {} -type f -exec touch -t 200109090146.40 {{}} +".format(
            sh_quote(destination + "/rewritten"),
        ),
    ]
    for f in fixture_files:
        marker = "/hls-fixtures/"
        idx = f.path.find(marker)
        if idx < 0:
            fail("hls_fixtures entry {} must live under a directory named 'hls-fixtures'".format(f.path))
        rel = f.path[idx + len(marker):]
        parts = rel.split("/")
        if len(parts) != 3 or parts[1] not in ["verilog", "report"]:
            fail("hls_fixtures entry {} must be laid out as hls-fixtures/<task>/verilog|report/<file>".format(f.path))
        dest_dir = destination + "/hls/" + parts[0] + "/" + parts[1]
        lines.append("mkdir -p {}".format(sh_quote(dest_dir)))
        lines.append("cp {} {}".format(sh_quote(f.path), sh_quote(dest_dir + "/" + parts[2])))
    lines.append("find {} -type f -exec touch {{}} +".format(sh_quote(destination + "/hls")))
    return lines

def _stage_pack_inputs(source, destination):
    """Keep only artifacts pack reads out of the synth work directory."""
    lines = [
        "mkdir -p {}".format(sh_quote(destination)),
        "cp -aL {} {}".format(sh_quote(source + "/rtl"), sh_quote(destination)),
        "cp -aL {} {}".format(sh_quote(source + "/hls"), sh_quote(destination)),
        # Cache settings contain local source/include paths. Pack never reads
        # them, and sandbox-specific paths must not invalidate its action.
        "find {} -mindepth 2 -maxdepth 2 -type f -name settings -delete".format(
            sh_quote(destination + "/hls"),
        ),
    ]
    for name in ["tapa.json", "report.json", "report.yaml", "templates_info.json", "template"]:
        path = sh_quote(source + "/" + name)
        lines.append("if [ -e {path} ]; then cp -aL {path} {dest}; fi".format(
            path = path,
            dest = sh_quote(destination),
        ))
    aie = sh_quote(source + "/aie")
    lines.append("if [ -d {aie} ]; then cp -aL {aie} {dest}; fi".format(
        aie = aie,
        dest = sh_quote(destination),
    ))
    return "\n".join(lines)

def _stage_aie_sidecars(output_file, destination):
    """Expose any sidecars pack wrote beside the XO as a declared directory."""
    stem = output_file.basename[:-3]
    lines = ["mkdir -p {}".format(sh_quote(destination.path))]
    for extension in ["libadf.a", "aie.cfg", "aie_control.xo"]:
        source = output_file.dirname + "/" + stem + "." + extension
        lines.append("if [ -f {src} ]; then cp -aL {src} {dest}/; fi".format(
            src = sh_quote(source),
            dest = sh_quote(destination.path),
        ))
    return "\n".join(lines)

def _tapa_xo_impl(ctx):
    if ctx.attr.jobs < 1:
        fail("jobs must be >= 1, got {}".format(ctx.attr.jobs))
    if ctx.files.hls_fixtures and ctx.attr.enable_synth_util:
        fail("hls_fixtures is incompatible with enable_synth_util: post-synth utilization runs Vivado, which the fixture path exists to avoid")
    analysis_dir = ctx.actions.declare_directory(ctx.attr.name + ".analysis.tapa")
    synth_dir = ctx.actions.declare_directory(ctx.attr.name + ".synth.tapa")
    pack_input_dir = ctx.actions.declare_directory(ctx.attr.name + ".pack.tapa")
    work_dir = ctx.actions.declare_directory(ctx.attr.name + ".tapa")

    extension = {"xilinx-vitis": ".xo", "xilinx-hls": ".zip", "xilinx-slash": ".zip"}.get(ctx.attr.target)
    if not extension:
        fail("Unsupported target: {}".format(ctx.attr.target))
    output_file = ctx.outputs.output_file or ctx.actions.declare_file(ctx.attr.name + extension)
    aie_output_dir = None
    if ctx.attr.target == "xilinx-vitis":
        aie_output_dir = ctx.actions.declare_directory(ctx.attr.name + ".aie-sidecars")

    analyze_cmd = _tapa_args(ctx, analysis_dir) + ["analyze"]
    analyze_cmd.extend(_file_flags("--input", ctx.files.srcs))
    analyze_cmd.extend(["--top", ctx.attr.top_name])
    if ctx.attr.cflags:
        analyze_cmd.extend(["--cflags", ctx.attr.cflags])
    analyze_cmd.extend(_file_flags("--cflags", ctx.files.include, "-I"))
    analyze_cmd.extend(["--target", ctx.attr.target])

    ctx.actions.run(
        outputs = [analysis_dir],
        executable = ctx.executable.vitis_hls_env,
        arguments = analyze_cmd,
        mnemonic = "TapaAnalyze",
        use_default_shell_env = True,
        execution_requirements = _exec_requirements(),
        **_tapa_inputs(ctx, ctx.files.srcs + ctx.files.hdrs)
    )

    synth_cmd = _tapa_args(ctx, synth_dir) + [
        "synth",
        "--override-report-schema-version",
        "redacted",
        "--jobs",
        str(ctx.attr.jobs),
    ]
    if ctx.attr.platform_name:
        synth_cmd.extend(["--platform", ctx.attr.platform_name])
    if ctx.attr.clock_period:
        synth_cmd.extend(["--clock-period", ctx.attr.clock_period])
    if ctx.attr.part_num:
        synth_cmd.extend(["--part-num", ctx.attr.part_num])
    if not ctx.attr.platform_name and not ctx.attr.clock_period and not ctx.attr.part_num:
        synth_cmd.extend(["--part-num", XILINX_PART_NUM, "--clock-period", DEFAULT_CLOCK_PERIOD])
    if ctx.attr.other_hls_configs:
        synth_cmd.extend(["--other-hls-configs", ctx.attr.other_hls_configs])
    if ctx.attr.enable_synth_util:
        synth_cmd.extend(["--enable-synth-util"])
    if ctx.files.hls_fixtures:
        synth_cmd.append("--hls-fixtures")

    ctx.actions.run_shell(
        outputs = [synth_dir, pack_input_dir],
        command = _staged_tapa_command(
            analysis_dir.path,
            synth_dir.path,
            [ctx.executable.vitis_hls_env.path] + synth_cmd,
            pre_exec = _stage_hls_fixtures(ctx.files.hls_fixtures, synth_dir.path) if ctx.files.hls_fixtures else [],
        ) + "\n" + _stage_pack_inputs(synth_dir.path, pack_input_dir.path),
        mnemonic = "TapaSynth",
        use_default_shell_env = True,
        # Fixtures spawn no vendor processes, so no vendor reservation.
        execution_requirements = {} if ctx.files.hls_fixtures else _hls_requirements(ctx.attr.jobs),
        **_tapa_inputs(ctx, [analysis_dir] + ctx.files.hls_fixtures)
    )

    pack_cmd = _tapa_args(ctx, work_dir) + [
        "pack",
        "--output",
        output_file.path,
    ]
    pack_cmd.extend(_file_flags("--custom-rtl", ctx.files.custom_rtl_files))

    sidecar_outputs = [aie_output_dir] if aie_output_dir else []
    ctx.actions.run_shell(
        outputs = [output_file, work_dir] + sidecar_outputs,
        command = _staged_tapa_command(
            pack_input_dir.path,
            work_dir.path,
            [ctx.executable.vitis_hls_env.path] + pack_cmd,
        ) + ("\n" + _stage_aie_sidecars(output_file, aie_output_dir) if aie_output_dir else ""),
        mnemonic = "TapaPack",
        use_default_shell_env = True,
        execution_requirements = _exec_requirements(2, _PACK_MB),
        **_tapa_inputs(ctx, [pack_input_dir] + ctx.files.custom_rtl_files)
    )

    return [
        DefaultInfo(files = depset([output_file])),
        OutputGroupInfo(aie_sidecars = depset(sidecar_outputs)),
    ]

def _tapa_reuse_work_dir_xo_impl(ctx):
    output_file = ctx.actions.declare_file(ctx.attr.name + ".xo")
    work_dir = ctx.actions.declare_directory(ctx.attr.name + ".tapa")

    # `tapa synth` defaults `--jobs` to the host's available parallelism, which
    # would fork that many Vitis HLS processes out of a single Bazel action.
    # Pin it so the fan-out matches what `_hls_requirements` reserves.
    script = """
set -ex
{prefix} analyze {includes} {input_flags} --top {top} --target xilinx-vitis
{prefix} synth --jobs {jobs} --part-num {part} --clock-period {clock} --override-report-schema-version=redacted
{prefix} synth --jobs {jobs} --part-num {part} --clock-period {clock} --skip-hls-based-on-mtime --override-report-schema-version=redacted
{prefix} pack --output {output}
""".format(
        prefix = " ".join([ctx.executable.vitis_hls_env.path] + _tapa_args(ctx, work_dir)),
        includes = " ".join(_file_flags("--cflags", ctx.files.include, "-I")),
        input_flags = " ".join(_file_flags("--input", ctx.files.srcs)),
        top = ctx.attr.top_name,
        jobs = ctx.attr.jobs,
        part = ctx.attr.part_num,
        clock = ctx.attr.clock_period,
        output = output_file.path,
    )

    ctx.actions.run_shell(
        outputs = [output_file, work_dir],
        command = script,
        execution_requirements = _hls_requirements(ctx.attr.jobs),
        **_tapa_inputs(ctx, ctx.files.srcs + ctx.files.hdrs)
    )

    return [DefaultInfo(files = depset([output_file]))]

# Attrs every tapa-CLI-driving rule shares: the CLI itself, the remote
# key, the vendored HLS wrapper, and the parallel-jobs knob.
_TAPA_EXEC_ATTRS = {
    "jobs": attr.int(
        default = 1,
        doc = "Parallel HLS jobs (must be >= 1). The action reserves " +
              "CPU and memory to match; do not add a cpu:N tag, which " +
              "would override that.",
    ),
    "tapa_cli": attr.label(
        cfg = "exec",
        default = Label("//tapa-core:tapa"),
        executable = True,
    ),
    "ssh_key": attr.label(
        allow_single_file = True,
        default = Label("@ssh_key//:key") if REMOTE_KEY_FILE else None,
    ),
    "vitis_hls_env": attr.label(
        cfg = "exec",
        default = Label("//bazel:vitis_hls_env"),
        executable = True,
    ),
}

_TAPA_KERNEL_ATTRS = dict(_TAPA_EXEC_ATTRS, **{
    "srcs": attr.label_list(allow_files = [".cpp"], mandatory = True),
    "hdrs": attr.label_list(allow_files = True),
    "include": attr.label_list(allow_files = True),
    "top_name": attr.string(mandatory = True),
})

_tapa_reuse_work_dir_xo = rule(
    implementation = _tapa_reuse_work_dir_xo_impl,
    attrs = dict(_TAPA_KERNEL_ATTRS, **{
        "part_num": attr.string(default = XILINX_PART_NUM),
        "clock_period": attr.string(default = DEFAULT_CLOCK_PERIOD),
    }),
)

_tapa_xo = rule(
    implementation = _tapa_xo_impl,
    attrs = dict(_TAPA_KERNEL_ATTRS, **{
        "custom_rtl_files": attr.label_list(allow_files = True),
        "platform_name": attr.string(),
        "output_file": attr.output(),
        "cflags": attr.string(),
        "target": attr.string(
            default = "xilinx-vitis",
            doc = "The target platform for the synthesis. Default is 'xilinx-vitis'.",
        ),
        "clock_period": attr.string(),
        "part_num": attr.string(),
        "other_hls_configs": attr.string(
            doc = "Extra Tcl appended verbatim to every generated HLS script.",
        ),
        "enable_synth_util": attr.bool(),
        "hls_fixtures": attr.label_list(
            allow_files = True,
            doc = "HLS-output fixtures staged as the <work_dir>/hls tree " +
                  "before `tapa synth --hls-fixtures`, replacing " +
                  "every Vitis HLS run. Files must live under a directory " +
                  "named 'hls-fixtures' laid out as <task>/verilog/<file> " +
                  "and <task>/report/<task>_csynth.xml, mirroring the " +
                  "harvested HLS tree. With the 'xilinx-hls' target the " +
                  "whole analyze-synth-pack chain then runs without Xilinx " +
                  "tools; 'xilinx-vitis' still needs Vivado for packaging.",
        ),
    }),
)

def _tapa_slash_link_impl(ctx):
    if ctx.attr.jobs < 1:
        fail("jobs must be >= 1, got {}".format(ctx.attr.jobs))
    if not ctx.attr.output_name.endswith(".vbin"):
        fail("output_name must end in .vbin")

    package = ctx.file.package
    connectivity = ctx.file.connectivity
    work_dir = ctx.actions.declare_directory(ctx.attr.name + ".tapa")
    vbin = ctx.actions.declare_file(ctx.attr.output_name)
    metrics = ctx.actions.declare_file(ctx.attr.name + "/link-metrics.json")
    command = _tapa_args(ctx, work_dir) + [
        "link",
        "--package",
        package.path,
        "--connectivity",
        connectivity.path,
        "--output",
        vbin.path,
        "--jobs",
        str(ctx.attr.jobs),
    ]
    if ctx.attr.sim:
        command.append("--sim")

    ctx.actions.run_shell(
        outputs = [work_dir, vbin, metrics],
        command = "set -euo pipefail\n{}\nmkdir -p {}\ncp {} {}".format(
            " ".join([sh_quote(arg) for arg in [ctx.executable.vitis_hls_env.path] + command]),
            sh_quote(metrics.dirname),
            sh_quote(work_dir.path + "/link/link-metrics.json"),
            sh_quote(metrics.path),
        ),
        mnemonic = "TapaSlashLink",
        use_default_shell_env = True,
        execution_requirements = _exec_requirements(ctx.attr.jobs, 8192 if ctx.attr.sim else 24576),
        **_tapa_inputs(ctx, [package, connectivity])
    )
    return [
        DefaultInfo(files = depset([vbin])),
        OutputGroupInfo(link_metrics = depset([metrics])),
    ]

_tapa_slash_link = rule(
    implementation = _tapa_slash_link_impl,
    attrs = dict(_TAPA_EXEC_ATTRS, **{
        "package": attr.label(allow_single_file = True, mandatory = True),
        "connectivity": attr.label(allow_single_file = True, mandatory = True),
        "output_name": attr.string(mandatory = True),
        "sim": attr.bool(),
    }),
)

def tapa_slash_link(name, **kwargs):
    """Run `tapa link` and expose its VBIN and link-metrics.json outputs."""
    _tapa_slash_link(name = name, **incompatible_unless_available(VIVADO_AVAILABLE, kwargs))

def tapa_reuse_work_dir_xo(name, **kwargs):
    """Build the work-dir reuse fixture when XO tools are available."""
    _tapa_reuse_work_dir_xo(
        name = name,
        **_with_tool_constraints("xilinx-vitis", kwargs)
    )

def tapa_xo(name, **kwargs):
    """Analyze, synthesize, and package a kernel with staged cache inputs."""
    _tapa_xo(
        name = name,
        **_with_tool_constraints(kwargs.get("target", "xilinx-vitis"), kwargs)
    )
