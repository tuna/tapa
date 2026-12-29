//! Shared AI Engine build inputs for `tapa synth` and `tapa compile
//! --aie-sim`: where each kernel's task is defined in the rewritten tree,
//! the kernel include paths and definitions, the device `aiecompiler`
//! targets, and the streams the host moves to and from the graph.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::num::NonZeroU32;
use std::path::Path;

use camino::{Utf8Path, Utf8PathBuf};
use tapa_ir::aie::package::{HostStream, ScalarArg, TopArguments};
use tapa_ir::{AiePartition, AieStreamKind, ClockPeriod, Graph, Port, TopFrames};
use tapa_xilinx::tools::aie::graph::{render_graph, GraphOptions, KernelSource};
use tapa_xilinx::tools::aie::{AieCompileJob, AieDevice, AieTarget};

use crate::error::{CliError, Result};
use crate::tapacc::discover::{find_resource, Resource};

/// Only a marked AI Engine simulation directory may be rebuilt in place.
pub const BUILD_MARKER: &str = ".tapa-aie-sim-build";

/// How a PL-less top's frames reach the host on `platform` (see
/// [`TopFrames`]): through rings where only TAPA's PL controller drives the
/// graph, else by GMIO.
#[must_use]
pub fn top_frames(platform: Option<&str>) -> TopFrames {
    if platform.is_some_and(tapa_xilinx::tools::aie::pl_control::required) {
        TopFrames::Rings
    } else {
        TopFrames::Gmio
    }
}

/// Reconstruct the partition using the platform selected at synthesis.
pub fn partition(state: &tapa_ir::WorkState) -> Result<Option<AiePartition>> {
    Ok(AiePartition::derive(
        &state.graph,
        top_frames(state.flow.platform.as_deref()),
    )?)
}

/// The device an AI Engine graph compiles for. A platform installed here
/// wins. Its `.xpfm` selects the hardware archive, and every `aiecompiler` takes
/// `--platform`, while older ones have no `--part` (2022.2, the only Vitis
/// that targets the VCK5000, rejects it). A part alone, or beside a
/// platform that is not installed here, compiles with `--part`.
pub fn device(platform: Option<&str>, part: Option<&str>) -> Result<AieDevice> {
    if let Some(platform) = platform {
        if let Some(dir) = tapa_xilinx::platform::device::resolve_platform_dir(platform) {
            let xpfm = tapa_xilinx::platform::device::platform_xpfm(&dir)?.ok_or_else(|| {
                CliError::InvalidArg(format!("platform `{platform}` has no `.xpfm` in {dir}"))
            })?;
            return Ok(AieDevice::Platform(xpfm));
        }
        if part.is_none() {
            return Err(CliError::InvalidArg(format!(
                "cannot find the platform `{platform}`"
            )));
        }
    }
    if let Some(part) = part {
        return Ok(AieDevice::Part(part.to_string()));
    }
    Err(CliError::InvalidArg(
        "the AI Engine compiler needs a device; pass `--platform` or `--part-num`, \
         or run `tapa synth` first"
            .to_string(),
    ))
}

/// Each kernel wrapper includes the translation unit selected by tapacc.
fn kernel_sources(
    tree: &Utf8Path,
    graph: &Graph,
    partition: &AiePartition,
) -> Result<BTreeMap<String, KernelSource>> {
    let mut sources = BTreeMap::new();
    let mut path = std::path::PathBuf::new();
    for name in partition.kernels.iter().map(|kernel| &kernel.task) {
        if sources.contains_key(name) {
            continue;
        }
        let task = &graph.tasks[name];
        let [tu] = task.srcs.as_slice() else {
            return Err(CliError::Codegen(format!(
                "AI Engine kernel `{name}` needs one source in `srcs`, rerun `tapa analyze`"
            )));
        };
        if !crate::util::is_tree_relative(tu) {
            return Err(CliError::Codegen(format!(
                "source `{tu}` for AI Engine kernel `{name}` must be relative to the rewritten tree"
            )));
        }
        if !crate::util::source_path(tree.as_std_path(), tu, &mut path).is_file() {
            return Err(CliError::Codegen(format!(
                "missing rewritten source `{tu}` for AI Engine kernel `{name}`"
            )));
        }
        sources.insert(
            name.clone(),
            KernelSource {
                tu: tu.clone(),
                defines: task.defines.clone(),
            },
        );
    }
    Ok(sources)
}

/// Vitis searches its graph directory before user include paths. Name the
/// rewritten tree directly from each wrapper in `kernels/`. The remote runner
/// mirrors both absolute paths, so their relative path is the same there.
fn kernel_include_root(tree: &Utf8Path, dir: &mut Utf8PathBuf) -> Result<Utf8PathBuf> {
    // The build replaces the output itself. Resolve only its parent, including
    // symlinks, so local directory traversal agrees with the uploaded layout.
    let absolute = crate::util::utf8(std::path::absolute(dir.as_std_path())?);
    let (Some(parent), Some(name)) = (absolute.parent(), absolute.file_name()) else {
        return Err(CliError::InvalidArg(format!(
            "expected a named AI Engine build directory, got `{dir}`"
        )));
    };
    fs::create_dir_all(parent)?;
    *dir = parent.canonicalize_utf8()?.join(name);

    let mut relative = Utf8PathBuf::from("..");
    for ancestor in dir.ancestors() {
        if let Ok(suffix) = tree.strip_prefix(ancestor) {
            return Ok(relative.join(suffix));
        }
        relative.push("..");
    }
    Err(CliError::Codegen(format!(
        "cannot reference `{tree}` from `{dir}`"
    )))
}

/// Recreate the physical kernel and the partition that defines its ports.
pub fn split(state: &tapa_ir::WorkState) -> Result<(Option<AiePartition>, Option<Graph>)> {
    Ok(AiePartition::split(
        &state.graph,
        top_frames(state.flow.platform.as_deref()),
    )?)
}

/// Each port of the kernel's top with the index of its first argument,
/// as `kernel.xml` numbers them: the PL kernel's, where a PLIO's AXIS port
/// comes after the top's own arguments, or a PL-less top's own.
pub fn kernel_args(kernel: &Graph) -> Result<impl Iterator<Item = (u32, &Port)> + Clone> {
    indexed_ports(&kernel.tasks[&kernel.top].ports)
}

fn indexed_ports(ports: &[Port]) -> Result<impl Iterator<Item = (u32, &Port)> + Clone> {
    let target = tapa_ir::Target::XilinxVitis;
    tapa_ir::port::checked_kernel_arg_count(ports, target).map_err(CliError::Codegen)?;
    let mut next = 0_u64;
    Ok(tapa_ir::port::kernel_ports(ports).map(move |port| {
        let start = u32::try_from(next).expect("checked argument span");
        next += u64::from(port.kernel_arg_count());
        (start, port)
    }))
}

fn write_graph_files(
    dir: &Utf8Path,
    files: &BTreeMap<String, String>,
    simulator: bool,
) -> Result<()> {
    if dir.exists() {
        fs::remove_dir_all(dir)?;
    }
    // Any failed source write already leaves a partial simulator package.
    // Mark it first so the next build can replace it.
    if simulator {
        fs::create_dir_all(dir)?;
        fs::File::create_new(dir.join(BUILD_MARKER)).inspect_err(|_| {
            // Avoid stranding an empty, unmarked directory.
            let _ = fs::remove_dir(dir);
        })?;
    }
    crate::util::write_sources(dir.as_std_path(), files)?;
    fs::create_dir_all(dir.join("data"))?;
    Ok(())
}

/// Hardware and simulation graphs run their PLIOs at the PL clock.
pub fn compile_job(
    graph_dir: Utf8PathBuf,
    target: AieTarget,
    device: AieDevice,
    clock: Option<ClockPeriod>,
) -> AieCompileJob {
    AieCompileJob::builder()
        .graph_dir(graph_dir)
        .target(target)
        .device(device)
        .pl_freq_mhz(clock.map(|period| 1000.0 / period.nanoseconds()))
        .build()
}

/// Render the graph with the same settings the compiler will use and
/// populate its include paths and definitions. Return the parameter
/// bindings for a simulator entry point.
pub fn prepare<'p>(
    work_dir: &Path,
    graph: &Graph,
    partition: &AiePartition,
    args: impl Iterator<Item = (u32, &'p Port)>,
    job: &mut AieCompileJob,
    sim_cycles: Option<u64>,
) -> Result<Vec<ScalarArg>> {
    let tree = crate::util::utf8(work_dir.join(crate::tapacc::REWRITTEN_DIR));
    let mut sources = kernel_sources(&tree, graph, partition)?;
    let tree = tree.canonicalize_utf8()?;
    let root = kernel_include_root(&tree, &mut job.graph_dir)?;
    for source in sources.values_mut() {
        let path = tree.join(&source.tu);
        // The rebuild can remove either the include path or a symlink's target.
        if path.starts_with(&job.graph_dir) || path.canonicalize_utf8()?.starts_with(&job.graph_dir)
        {
            return Err(CliError::InvalidArg(format!(
                "replacing `{}` would delete rewritten source `{path}`",
                job.graph_dir
            )));
        }
        source.tu = root.join(&source.tu).into_string();
    }
    let options = GraphOptions {
        sources,
        rtp_args: args
            .filter(|(_, port)| port.cat.is_scalar())
            .map(|(index, port)| (port.name.as_str(), index))
            .collect(),
        plio_mhz: job.pl_freq_mhz,
        pl_control: job.pl_control,
        sim_cycles,
    };
    let sources = render_graph(partition, &options)?;
    write_graph_files(&job.graph_dir, &sources.files, sim_cycles.is_some())?;
    drop(sources.files);

    // Kernels compile the rewritten tree with the AI Engine target of
    // `tapa.h`; the user's include paths and definitions carry over.
    job.include_dirs.push(tree.clone());
    let mut seen = BTreeSet::new();
    for include in graph.tasks.values().flat_map(|task| &task.include_dirs) {
        if !include.is_empty() && seen.insert(include) {
            job.include_dirs.push(tree.join(include));
        }
    }
    let mut flags = graph.cflags.iter().map(String::as_str);
    while let Some(flag) = flags.next() {
        let mut value = |prefix: &str| match flag.strip_prefix(prefix)? {
            "" => Some(flags.next().unwrap_or_default()),
            tail => Some(tail),
        };
        if let Some(dir) = value("-I").or_else(|| value("-isystem")) {
            job.include_dirs
                .push(crate::util::utf8(std::path::absolute(dir)?));
        } else if let Some(name) = value("-D") {
            job.defines.push(name.to_owned());
        } else if let Some(name) = value("-U") {
            job.defines.push(format!("-U{name}"));
        }
    }
    // As in tapacc and HLS, supply the target macros after the user flags.
    job.defines
        .extend(["TAPA_TARGET_DEVICE_", "TAPA_TARGET_AIE_"].map(str::to_owned));
    if let Some(lib) = find_resource(Resource::TAPA_INCLUDE) {
        job.include_dirs.push(crate::util::utf8(lib));
    }
    Ok(sources.runtime_parameters)
}

/// `<work_dir>/aie/<name>`.
pub fn dir(work_dir: &Path, name: &str) -> Utf8PathBuf {
    crate::util::utf8(work_dir.join("aie").join(name))
}

/// Warn about a crossing that cannot use a full 128-bit PL beat.
pub fn warn_narrow_boundaries(partition: &AiePartition) {
    // A write acknowledgement is one word, which no element type widens.
    let mut responses = BTreeSet::new();
    for port in partition.kernels.iter().flat_map(|kernel| &kernel.ports) {
        if let tapa_ir::AiePortKind::Memory(memory) = &port.kind {
            responses.extend(memory.writes.as_ref().and_then(|writes| writes.responses));
        }
    }
    for (index, stream) in partition.streams.iter().enumerate() {
        // So is a ring's frame count.
        if responses.contains(&index) || stream.ring == Some(tapa_ir::RingPlio::Count) {
            continue;
        }
        if let Some(bits) = stream.plio_axis_width().filter(|&bits| bits < 128) {
            log::warn!(
                "AI Engine boundary stream `{}` moves {bits} bits per PL cycle, {}% of a \
                 128-bit PLIO. For full width, use a 128-bit PLIO and elements whose \
                 width is a multiple of 128 bits",
                stream.fifo,
                bits * 100 / 128
            );
        }
    }
}

/// Logs every stream that crosses between the PL and the AI Engine: each
/// one costs a PLIO channel of the array's interface.
pub fn report_crossings(partition: &AiePartition) -> Result<()> {
    let owners = partition.stream_bindings(|names: &mut Vec<_>, owner, _, stream| {
        if matches!(stream.kind, AieStreamKind::Plio { .. }) {
            names.push(partition.kernels[owner].name.as_str());
        }
    })?;
    for (stream, mut kernels) in partition.streams.iter().zip(owners) {
        let AieStreamKind::Plio { input, width } = stream.kind else {
            continue;
        };
        // Every reference from one kernel is adjacent in the owner list.
        kernels.dedup();
        let (direction, verb) = if input {
            ("PL -> AI Engine", "feeds")
        } else {
            ("AI Engine -> PL", "drains")
        };
        let bits = stream.element_bits();
        let beat = stream.plio_axis_width().expect("PLIO");
        log::info!(
            "{direction}: stream `{}` {verb} kernel {} through a {width}-bit PLIO \
             ({bits}-bit elements, {} AXIS beat(s) per element)",
            stream.fifo,
            kernels.join(", "),
            bits / u64::from(beat)
        );
    }
    Ok(())
}

/// The `v++ --link` connectivity of the PLIOs: each PL kernel AXIS port is
/// wired to the PLIO of the same name. The compute unit is named after the
/// top task, matching the `--connectivity.nk` naming `tapa link` uses.
/// Under PL control, TAPA's controller drives `tapa_ctrl` and reads the
/// graph's answers on `tapa_ctrl_ret`.
pub fn link_config(top: &str, partition: &AiePartition, pl_control: bool) -> String {
    let mut out = String::from("[connectivity]\n");
    if pl_control {
        use tapa_xilinx::tools::aie::pl_control::{INPUT_PLIO, KERNEL_NAME, OUTPUT_PLIO};
        let _ = writeln!(
            out,
            "nk={KERNEL_NAME}:1:controller_1\n\
             stream_connect=controller_1.output:ai_engine_0.{INPUT_PLIO}\n\
             stream_connect=ai_engine_0.{OUTPUT_PLIO}:controller_1.response"
        );
    }
    let aie = "ai_engine_0";
    for stream in &partition.streams {
        if let AieStreamKind::Plio { input, .. } = stream.kind {
            let (src, dst) = if input { (top, aie) } else { (aie, top) };
            let _ = writeln!(out, "stream_connect={src}.{0}:{dst}.{0}", stream.name);
        }
    }
    out
}

/// The PLIOs and the GMIOs of `partition`, by the kernel argument indices
/// in `args` (see [`kernel_args`]).
pub fn host_streams<'p>(
    partition: &AiePartition,
    args: impl Iterator<Item = (u32, &'p Port)>,
) -> Result<(Vec<HostStream>, Vec<HostStream>)> {
    let index = std::cell::LazyCell::new(|| tapa_ir::task::kernel_arg_index(args));
    let (mut plios, mut gmios) = (Vec::new(), Vec::new());
    for stream in &partition.streams {
        let frame_words = stream.frame_words()?.unwrap_or(1);
        let (list, input, beat_words, pin) = match stream.kind {
            AieStreamKind::Plio { input, width } => {
                let pin = stream.ring.is_none().then_some(stream.name.as_str());
                (&mut plios, input, width / 32, pin)
            }
            AieStreamKind::Gmio { input } => (&mut gmios, input, frame_words, None),
            AieStreamKind::Net { .. } => continue,
        };
        let words = |count| {
            NonZeroU32::new(count).ok_or_else(|| {
                CliError::Codegen(format!(
                    "AI Engine stream `{}` needs nonzero element, beat and transfer sizes",
                    stream.name
                ))
            })
        };
        let transfer_words = lcm(beat_words, frame_words).ok_or_else(|| {
            CliError::Codegen(format!(
                "a whole transfer on `{}` with {beat_words}-word beats and \
                     {frame_words}-word frames exceeds {} words",
                stream.name,
                u32::MAX
            ))
        })?;
        list.push(HostStream {
            index: index(&stream.fifo)
                .or_else(|| pin.and_then(&*index))
                .ok_or_else(|| {
                    CliError::InvalidArg(format!("the kernel has no argument `{}`", stream.fifo))
                })?,
            name: stream.name.clone(),
            input,
            element_words: words(stream.words)?,
            beat_words: words(beat_words)?,
            transfer_words: words(transfer_words)?,
        });
    }
    Ok((plios, gmios))
}

/// The least common multiple, or 0 when either is 0.
fn lcm(first: u32, second: u32) -> Option<u32> {
    let (mut gcd, mut rest) = (first, second);
    while rest != 0 {
        (gcd, rest) = (rest, gcd % rest);
    }
    first.checked_div(gcd).unwrap_or(0).checked_mul(second)
}

/// The package of a top on the AI Engine (`tapa pack` writes a `.zip`, as
/// it has no PL kernel to make an `.xo` of) holds the work state, the graph
/// under this name, and the argument list under [`PACKAGE_ARGUMENTS`].
pub const PACKAGE_LIBADF: &str = "libadf.a";
pub const PACKAGE_ARGUMENTS: &str = "arguments.json";

/// [`TopArguments`] of a top on the AI Engine, as JSON.
pub fn arguments_json(graph: &Graph, partition: &AiePartition) -> Result<String> {
    let (_, gmios) = host_streams(partition, kernel_args(graph)?)?;
    let arguments = TopArguments {
        top: graph.top.clone(),
        gmios,
    };
    serde_json::to_string_pretty(&arguments)
        .map_err(|e| CliError::Report(format!("cannot serialize the argument list: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_graph_writes_mark_only_simulator_builds() {
        let root = tempfile::tempdir().unwrap();
        let dir = crate::util::utf8(root.path().join("graph"));
        for simulator in [true, false] {
            let files = BTreeMap::from([
                ("graph.cpp".into(), String::new()),
                ("graph.cpp/conflict".into(), String::new()),
            ]);
            write_graph_files(&dir, &files, simulator).expect_err("file blocks directory");
            assert!(dir.join("graph.cpp").is_file());
            assert_eq!(dir.join(BUILD_MARKER).is_file(), simulator);
        }
    }

    #[test]
    fn channel_counts_reach_the_last_index_without_expanding_names_or_wrapping() {
        use crate::testutil::port;
        use tapa_ir::ArgCategory;
        let mut memory = port("memory", ArgCategory::Mmap, "int*", 32);
        memory.chan_count = Some(u32::MAX);
        memory.chan_size = Some(1024);
        let scalar = port("n", ArgCategory::Scalar, "int", 32);
        let mut ports = [memory, scalar, port("m", ArgCategory::Scalar, "int", 32)];
        let args = indexed_ports(&ports[..2]).expect("last index");
        assert_eq!(args.last().map(|(id, _)| id), Some(u32::MAX));
        let err = indexed_ports(&ports).err().expect("unrepresentable index");
        assert!(err.to_string().contains("4294967296 for `m`"));

        // The final port starts at a legal index but its second lane does not.
        ports[1] = port("tail", ArgCategory::Istreams, "int", 32);
        ports[1].chan_count = Some(2);
        let err = indexed_ports(&ports[..2])
            .err()
            .expect("last channel exceeds u32");
        assert!(err.to_string().contains("4294967296 for `tail`"));

        // A GMIO binds the addressed stream lane, including after a wide port.
        ports[0].chan_count = Some(u32::MAX - 1);
        ports[2] = port("empty", ArgCategory::Ostreams, "int", 32);
        ports[2].chan_count = Some(0);
        let args = indexed_ports(&ports).expect("last two channels");
        assert_eq!(args.clone().count(), 2);
        let index = tapa_ir::task::kernel_arg_index(args);
        assert_eq!(index("tail[1]"), Some(u32::MAX));
        assert_eq!(index("tail[2]"), None);
        assert_eq!(index("memory[1]"), None);
    }

    #[test]
    fn transfers_must_fit_whole_frames_and_beats_without_wrapping() {
        assert_eq!(lcm(4, 6), Some(12));
        assert_eq!(lcm(4, u32::MAX - 3), Some(u32::MAX - 3));
        assert_eq!(lcm(4, u32::MAX), None);
    }

    /// An installed platform wins over a part, since `aiecompiler` 2022.2 (the
    /// VCK5000's) has no `--part`; a part still serves when the platform is
    /// not installed here, as for a remote tool host.
    #[test]
    fn an_installed_platform_wins_over_a_part_for_aie() {
        let remote = device(Some("/platform/does/not/exist"), Some("xcvc1902-test"))
            .expect("a part serves where the platform is not installed");
        assert!(matches!(remote, AieDevice::Part(part) if part == "xcvc1902-test"));

        let dir = tempfile::tempdir().expect("tempdir");
        let platform_dir = dir.path().join("vck5000");
        fs::create_dir(&platform_dir).expect("platform dir");
        let xpfm = platform_dir.join("pfm.xpfm");
        fs::write(&xpfm, "<platform/>").expect("xpfm");
        let platform = platform_dir.to_str().expect("UTF-8");
        let installed = device(Some(platform), Some("xcvc1902-test")).expect("platform");
        assert!(matches!(installed, AieDevice::Platform(path) if path == xpfm.to_str().unwrap()));
    }
}
