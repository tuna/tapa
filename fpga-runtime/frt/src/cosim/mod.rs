use crate::device::{Bindings, Device, HostBuffer, HostRing, Port, StreamVisitor};
use crate::error::{FrtError, Result};
use crate::instance::Simulator;
use frt_cosim::context::CosimContext;
use frt_cosim::metadata::{ring_args, ArgKind, ArgSpec, KernelSpec};
use frt_cosim::runner::verilator::VerilatorRunner;
use frt_cosim::runner::xsim::XsimRunner;
use frt_cosim::runner::{SimRunner, Simulation};
use std::collections::HashMap;
use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::env_bool;
use frt_shm::{env, env_non_empty};

mod rings;

use rings::{CosimRing, RunningRing};

struct RunningSimulation {
    simulation: Simulation,
    started_at: Instant,
    /// This run's testbench was told to end the simulation.
    finish_sent: bool,
    rings: Vec<RunningRing>,
}

enum SimulationState {
    Idle,
    /// The host can exit now that the manual simulator inputs are on disk.
    SetupOnly,
    Running(RunningSimulation),
    /// Completed simulation data awaiting the normal poll/finish boundary.
    Resuming,
    Finished {
        elapsed: u64,
        error: Option<FrtError>,
    },
}

impl SimulationState {
    fn active(&self) -> bool {
        matches!(self, Self::Running(_) | Self::Resuming)
    }

    fn ensure_idle(&self, action: &'static str) -> Result<()> {
        if self.active() {
            return Err(FrtError::Busy {
                action,
                kernel: "cosim",
            });
        }
        Ok(())
    }
}

pub struct CosimDevice {
    spec: KernelSpec,
    ctx: CosimContext,
    /// A resumed run only reads the recorded segments. It has no simulator.
    runner: Option<Box<dyn SimRunner + Send>>,
    tb_dir: PathBuf,
    temporary_dirs: [Option<tempfile::TempDir>; 2],
    setup_only: bool,
    timeout_seconds: Option<u64>,
    bindings: Bindings<usize>,
    simulation_state: SimulationState,
    /// The top's frame arguments in device memory (see `rings`).
    rings: Vec<CosimRing>,
}

impl CosimDevice {
    pub fn open(path: &Path, sim: &Simulator) -> Result<Self> {
        let (spec, extract_dir) = frt_cosim::metadata::load_spec(path)?;
        let timeout_seconds =
            parse_timeout_seconds(env_non_empty(env::FRT_COSIM_TIMEOUT_SECONDS).as_deref())?;
        let setup_only = env_bool(env::FRT_COSIM_SETUP_ONLY);
        let work_dir = frt_shm::env_non_empty_os(env::FRT_COSIM_WORK_DIR).map(PathBuf::from);
        let parallel = env_bool(env::FRT_COSIM_WORK_DIR_PARALLEL);
        let (tb_dir, temp_tb) = make_tb_dir(work_dir.as_deref(), parallel)?;
        let (bindings, registers) = Self::bindings(&spec)?;
        let (ctx, rings, runner) = if env_bool(env::FRT_COSIM_RESUME_FROM_POST_SIM) {
            (resume_context(&spec, &tb_dir)?, Vec::new(), None)
        } else {
            let (ctx, rings) = CosimRing::prepare(&spec, registers)?;
            let runner: Box<dyn SimRunner + Send> = match sim {
                Simulator::Verilator => Box::new(VerilatorRunner {
                    dpi_lib: dpi_lib_path("verilator")?,
                }),
                Simulator::Xsim { legacy } => Box::new(XsimRunner {
                    dpi_lib: xsim_library(extract_dir.path())?,
                    options: frt_cosim::tb::xsim::XsimOptions {
                        save_waveform: env_bool(env::FRT_XSIM_SAVE_WAVEFORM),
                        legacy: *legacy,
                        start_gui: env_bool(env::FRT_XSIM_START_GUI),
                    },
                    part_num_override: env_non_empty(env::FRT_XSIM_PART_NUM),
                }),
            };
            (ctx, rings, Some(runner))
        };
        Ok(Self {
            bindings,
            spec,
            ctx,
            runner,
            tb_dir,
            temporary_dirs: [temp_tb, Some(extract_dir)],
            setup_only,
            timeout_seconds,
            simulation_state: SimulationState::Idle,
            rings,
        })
    }

    fn bindings(spec: &KernelSpec) -> Result<(Bindings<usize>, &[[ArgSpec; 3]])> {
        let (users, registers) = ring_args(&spec.args)?;
        // Several XML IDs may name the same physical segment, even on
        // different buses. Protect every alias of a ring from replacement.
        let mut names = HashMap::new();
        for (at, (arg, _)) in spec.ring_ports().enumerate() {
            names.insert(arg.name.as_str(), Port::Ring(at as u32));
        }
        let bindings = Bindings::new(users, |arg, slots| {
            Ok(*names
                .entry(&arg.name)
                .or_insert_with(|| slots.reserve_buffer()))
        })?;
        Ok((bindings, registers))
    }

    /// A new launch supersedes any read scheduled on a finished run,
    /// including a run whose error prevented the copy at finish.
    fn record_launch(&mut self, state: SimulationState) {
        self.bindings.schedule_readback(false);
        self.simulation_state = state;
    }

    fn copy_back_to_host(&mut self) {
        for (host, pos) in self.bindings.buffers.iter_mut().flatten() {
            if !std::mem::take(&mut host.readback) {
                continue;
            }
            if let Some(output) = host.output() {
                let data = self.ctx.buffers[&self.spec.args[*pos].name]
                    .segment
                    .as_slice();
                output.write_copy_of_slice(&data[..output.len()]);
            }
        }
    }

    /// A run with rings needs the host to exchange register requests.
    /// Only an untimed run without rings can wait inside the OS.
    fn advance(&mut self, wait: bool) -> Result<bool> {
        let run = match &mut self.simulation_state {
            SimulationState::Idle if !wait => return Ok(false),
            SimulationState::Idle | SimulationState::Resuming => {
                self.complete_simulation(None);
                return Ok(true);
            }
            SimulationState::SetupOnly | SimulationState::Finished { .. } => return Ok(true),
            SimulationState::Running(run) => run,
        };
        let error = loop {
            if let Some(error) = run.rings.iter_mut().find_map(RunningRing::failure) {
                crate::terminate_simulator(&mut run.simulation.child, libc::SIGINT)?;
                break Some(error);
            }
            let status = if wait && self.timeout_seconds.is_none() && run.rings.is_empty() {
                Some(run.simulation.child.wait()?)
            } else {
                run.simulation.child.try_wait()?
            };
            if let Some(status) = status {
                break (!status.success()).then_some(FrtError::SimFailed(status));
            }
            if let Some(timeout_secs) = self
                .timeout_seconds
                .filter(|s| run.started_at.elapsed() >= Duration::from_secs(*s))
            {
                crate::terminate_simulator(&mut run.simulation.child, libc::SIGINT)?;
                break Some(FrtError::CosimTimeout { timeout_secs });
            }
            run.end_ring_run(&self.ctx);
            if !wait {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        if error.is_some() {
            self.bindings.schedule_readback(false);
        }
        self.complete_simulation(error);
        Ok(true)
    }

    fn complete_simulation(&mut self, error: Option<FrtError>) {
        let elapsed = if let SimulationState::Running(run) = &self.simulation_state {
            crate::elapsed_ns(run.started_at)
        } else {
            0
        };
        if let Some(control) = &self.ctx.control {
            control.close();
        }
        // Drop the pumps only after closing control unblocks register waits.
        self.simulation_state = SimulationState::Finished { elapsed, error };
    }
}

impl RunningSimulation {
    /// Ends a run with rings, which the testbench leaves to the host: once
    /// the kernel is done and the host has every output frame.
    fn end_ring_run(&mut self, ctx: &CosimContext) {
        let Some(control) = &ctx.control else {
            return;
        };
        if !self.finish_sent && control.done() && self.rings.iter().all(RunningRing::delivered) {
            self.finish_sent = control.try_finish();
        }
    }
}

impl Drop for CosimDevice {
    fn drop(&mut self) {
        if matches!(self.simulation_state, SimulationState::Running(_)) {
            // Rust callers can drop a device without going through FFI close.
            // Stop and join the pumps before their mappings go away.
            let _ = self.kill();
        }
    }
}

fn resume_context(spec: &KernelSpec, tb_dir: &Path) -> Result<CosimContext> {
    let config_path = tb_dir.join("dpi_config.json");
    let invalid = |action: &str, error: &dyn std::fmt::Display| {
        FrtError::MetadataParse(format!(
            "cannot {action} the resumed cosim config `{}`: {error}",
            config_path.display()
        ))
    };
    let json = std::fs::read_to_string(&config_path).map_err(|e| invalid("read", &e))?;
    let config = serde_json::from_str(&json).map_err(|e| invalid("parse", &e))?;
    validate_resume_stream_bindings(&spec.args, &config)?;
    Ok(CosimContext::open_from_config(spec, &config)?)
}

fn is_stream(arg: &ArgSpec) -> bool {
    matches!(arg.kind, ArgKind::Stream { .. })
}

fn stream_listing(args: &[ArgSpec], include: impl Fn(&str) -> bool) -> String {
    args.iter()
        .filter(|arg| is_stream(arg) && include(&arg.name))
        .map(|arg| format!("'{}' (arg index {})", arg.name, arg.id))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A resumed run has no live queues. Validate every stream against the
/// original setup and report missing bindings together, in argument order.
fn validate_resume_stream_bindings(args: &[ArgSpec], config: &serde_json::Value) -> Result<()> {
    let streams = config["streams"].as_object();
    let listed = stream_listing(args, |name| streams.is_none_or(|s| !s.contains_key(name)));
    if listed.is_empty() {
        return Ok(());
    }
    Err(FrtError::ResumeStreamBinding(format!(
        "kernel stream args with no entry in the resumed dpi_config.json: {listed}; the \
         resumed work directory is stale or was built for a different kernel — regenerate \
         it with --cosim_setup_only before using --cosim_resume_from_post_sim"
    )))
}

/// XRT allocates device memory in whole pages, so a kernel's last beat may
/// run past a buffer's end: HLS gives an mmap of elements that are not a
/// power of two bytes a wider bus. Cosimulation buffers are rounded up the
/// same way; the host still sees only its own bytes.
const BUFFER_GRANULE: usize = 4096;

fn padded_buffer_bytes(bytes: usize) -> Result<usize> {
    bytes
        .checked_next_multiple_of(BUFFER_GRANULE)
        .filter(|size| isize::try_from(*size).is_ok())
        .ok_or_else(|| {
            FrtError::MetadataParse(format!(
                "cosimulation buffer size {bytes} is too large to page-align"
            ))
        })
}

fn parse_timeout_seconds(value: Option<&str>) -> Result<Option<u64>> {
    let Some(value) = value else { return Ok(None) };
    let seconds = value.parse::<u64>().map_err(|_err| {
        FrtError::CosimOption(format!(
            "FRT_COSIM_TIMEOUT_SECONDS={value:?}; expected a nonnegative integer number of seconds"
        ))
    })?;
    Ok((seconds != 0).then_some(seconds))
}

fn make_tb_dir(
    work_dir: Option<&Path>,
    parallel: bool,
) -> Result<(PathBuf, Option<tempfile::TempDir>)> {
    let Some(base) = work_dir else {
        let dir = tempfile::tempdir()?;
        return Ok((dir.path().to_owned(), Some(dir)));
    };
    std::fs::create_dir_all(base)?;
    // The simulator uses this path both as its CWD and in its input paths.
    let base = std::fs::canonicalize(base)?;
    let dir = if parallel {
        // Reserve the name atomically and keep the run for inspection.
        tempfile::Builder::new()
            .prefix("cosim-")
            .tempdir_in(base)?
            .keep()
    } else {
        base
    };
    Ok((dir, None))
}

// Tcl can only name UTF-8 paths. Keep a native target behind an alias
// with the same lifetime as the extracted RTL, including manual runs.
fn xsim_library(extracted: &Path) -> Result<PathBuf> {
    let path = dpi_lib_path("xsim")?;
    if path.to_str().is_some() {
        return Ok(path);
    }
    let alias = tempfile::tempdir_in(extracted)?
        .keep()
        .join(dpi_library_name("xsim"));
    std::os::unix::fs::symlink(path, &alias)?;
    Ok(alias)
}

fn dpi_lib_path(variant: &str) -> Result<PathBuf> {
    // FRT is linked into libtapa or the host executable. Search relative to
    // that image first, including when the host lives outside the install.
    static IMAGE: u8 = 0;
    // SAFETY: zeroes initialize plain C data.
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: IMAGE has a stable address within the runtime.
    let found = unsafe { libc::dladdr((&raw const IMAGE).cast(), &raw mut info) };
    let path = if found != 0 {
        // SAFETY: this image remains loaded through the copy.
        unsafe { image_path(info.dli_fname) }
    } else {
        None
    };
    let path = path.unwrap_or_else(|| std::env::current_exe().unwrap_or_default());
    dpi_lib_path_from_exe(&path, variant, |name| std::env::var_os(name))
}

/// Copy a null or loader-owned C string while the image is open.
unsafe fn image_path(name: *const libc::c_char) -> Option<PathBuf> {
    if name.is_null() {
        return None;
    }
    // SAFETY: the caller keeps the NUL-terminated loader string live.
    let path = unsafe { std::ffi::CStr::from_ptr(name) }.to_bytes();
    (!path.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(path)))
}

fn dpi_lib_path_from_exe(
    exe: &Path,
    variant: &str,
    env: impl Fn(&str) -> Option<OsString>,
) -> Result<PathBuf> {
    let name = dpi_library_name(variant);
    // Keep one path buffer until we find the first existing candidate.
    let mut candidate = PathBuf::new();
    let mut search = |root: &Path, directories: &[&str]| {
        directories.iter().find_map(|dir| {
            root.clone_into(&mut candidate);
            candidate.push(dir);
            candidate.push(&name);
            candidate.exists().then(|| std::mem::take(&mut candidate))
        })
    };
    // Check the image and its sibling lib/ before Bazel and Cargo outputs.
    let local = exe.parent().and_then(|dir| {
        search(dir, &[""])
            .or_else(|| search(dir.parent()?, &["lib"]))
            .or_else(|| {
                dir.ancestors()
                    .find_map(|root| search(root, &["", "fpga-runtime/cargo", "cargo"]))
            })
    });
    let path = local
        .or_else(|| {
            let home = env("TAPA_HOME")?;
            search(Path::new(&home), &["usr/lib", "lib"])
        })
        .or_else(|| {
            env("LD_LIBRARY_PATH")?
                .as_bytes()
                .split(|&b| b == b':')
                .filter(|dir| !dir.is_empty())
                .find_map(|dir| search(Path::new(OsStr::from_bytes(dir)), &[""]))
        })
        // A statically linked host can still carry tapa g++'s DT_RUNPATH.
        .or_else(|| dpi_lib_path_from_loader(&name))
        .ok_or(FrtError::DpiLibraryNotFound { name })?;
    // Verilator links from obj_dir and XSim resolves -sv_root from its
    // project. Even the loader can report a path relative to our CWD.
    Ok(std::fs::canonicalize(&path).unwrap_or(path))
}

/// Ask the dynamic loader for a bare library name on glibc.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn dpi_lib_path_from_loader(name: &str) -> Option<PathBuf> {
    // libc exposes RTLD_DI_LINKMAP but omits glibc's struct link_map.
    // Only its first two fields are needed before closing the handle.
    #[repr(C)]
    struct LinkMap {
        l_addr: usize,
        l_name: *mut libc::c_char,
    }

    let c_name = std::ffi::CString::new(name).ok()?;
    // SAFETY: c_name is a live NUL-terminated library name.
    let handle = unsafe { libc::dlopen(c_name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
    if handle.is_null() {
        return None;
    }
    let mut map: *mut LinkMap = std::ptr::null_mut();
    // SAFETY: `handle` is a live handle from `dlopen`, and RTLD_DI_LINKMAP
    // writes a `*mut link_map` through the out-pointer.
    let rc = unsafe { libc::dlinfo(handle, libc::RTLD_DI_LINKMAP, (&raw mut map).cast()) };
    let resolved = if rc == 0 && !map.is_null() {
        // SAFETY: the handle keeps the link map live until dlclose.
        let name = unsafe { (*map).l_name };
        // SAFETY: the loader owns this string until dlclose.
        unsafe { image_path(name) }
    } else {
        None
    };
    // SAFETY: `handle` is a live handle from `dlopen` and is not used again.
    unsafe { libc::dlclose(handle) };
    resolved
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn dpi_lib_path_from_loader(_name: &str) -> Option<PathBuf> {
    None
}

fn dpi_library_name(variant: &str) -> String {
    format!("{DLL_PREFIX}frt_dpi_{variant}{DLL_SUFFIX}")
}

impl Device for CosimDevice {
    fn set_scalar_arg(&mut self, index: u32, value: &[u8]) -> Result<()> {
        self.bindings.scalar_width(index)?;
        self.ctx.scalars.insert(index, value.to_vec());
        Ok(())
    }

    fn set_buffer_arg(&mut self, index: u32, host: HostBuffer) -> Result<()> {
        // A live simulator keeps the mapping it opened at launch. Resuming
        // leaves the bytes under host control throughout.
        if self.runner.is_some() {
            self.simulation_state.ensure_idle("change a buffer")?;
        }
        let (pos, slot) = self.bindings.buffer(index)?;
        let name = &self.spec.args[pos].name;
        let segment = &self.ctx.buffers[name].segment;
        let bytes = segment.byte_len();
        if self.runner.is_some() {
            let size = padded_buffer_bytes(host.bytes())?.max(1);
            // A manual setup can still refer to the file. Kill releases its name.
            if self.setup_only || size != bytes || !segment.owns_name() {
                self.ctx.resize_buffer(name, size)?;
            }
        } else if host.bytes() > bytes {
            // Resume can read any prefix of the recorded segment, never resize it.
            return Err(FrtError::MetadataParse(format!(
                "resumed buffer `{name}` has {bytes} mapped bytes but the host requests {}",
                host.bytes()
            )));
        }
        *slot = Some((host, pos));
        Ok(())
    }

    fn host_tasks(&self) -> &[tapa_ir::HostTask] {
        &self.spec.host_tasks
    }

    fn visit_host_streams(&self, visit: &mut StreamVisitor<'_>) {
        // A PL top can use the same names for unrelated crossings.
        let mut plios = HashMap::new();
        if self.spec.ring_shell {
            plios.reserve(self.spec.rings.len());
            for (arg, ring) in self.spec.ring_ports() {
                let binding = |count| HostRing {
                    arg: arg.id,
                    count,
                    frame: ring.frame,
                };
                plios.insert(tapa_ir::ring_plio(&ring.port), binding(false));
                if !ring.input {
                    plios.insert(tapa_ir::ring_count_plio(&ring.port), binding(true));
                }
            }
        }
        for arg in &self.spec.args {
            if let ArgKind::Stream { dir, .. } = &arg.kind {
                visit(
                    arg.id,
                    &arg.name,
                    *dir == frt_cosim::metadata::StreamDir::In,
                    plios.get(&arg.name),
                );
            }
        }
    }

    fn set_stream_arg(&mut self, index: u32, shm_path: &str) -> Result<()> {
        if shm_path.is_empty() {
            return Ok(());
        }
        match self.bindings.port(index) {
            Some((pos, Port::Ring(slot)))
                if self.runner.is_some() && self.spec.args[pos].is_ring() =>
            {
                self.rings[slot as usize].path = Some(shm_path.to_owned());
                return Ok(());
            }
            Some((pos, Port::Stream)) => {
                // Resume checked the recorded streams when opening the device.
                if self.runner.is_some() {
                    self.ctx
                        .bind_stream_path(&self.spec.args[pos].name, shm_path)?;
                }
                return Ok(());
            }
            _ => {}
        }
        if self.runner.is_none() {
            return Err(FrtError::ResumeStreamBinding(format!(
                "arg index {index} is not a stream arg declared by the kernel \
                 spec (declared stream args: {}); check the host and kernel archive match",
                stream_listing(&self.spec.args, |_| true)
            )));
        }
        Err(FrtError::MetadataParse(format!(
            "the kernel metadata declares no stream argument at index {index}"
        )))
    }

    fn write_to_device(&mut self) -> Result<()> {
        // A resumed run's segments hold what the simulation left, which is
        // what the host reads back: its inputs went in before that run.
        if self.runner.is_none() {
            return Ok(());
        }
        self.simulation_state.ensure_idle("upload buffers")?;
        for (host, pos) in self.bindings.buffers.iter().flatten() {
            if let Some(data) = host.input() {
                let name = &self.spec.args[*pos].name;
                let buffer = self.ctx.buffers.get_mut(name).expect("bound buffer");
                buffer.segment.as_mut_slice()[..data.len()].copy_from_slice(data);
            }
        }
        Ok(())
    }

    fn read_from_device(&mut self) -> Result<()> {
        self.bindings.schedule_readback(true);
        if !self.simulation_state.active() {
            self.copy_back_to_host();
        }
        Ok(())
    }

    fn exec(&mut self) -> Result<()> {
        self.simulation_state
            .ensure_idle("start a second simulation")?;
        let Some(runner) = &self.runner else {
            self.record_launch(SimulationState::Resuming);
            return Ok(());
        };
        self.ctx.prepare_buffers(&self.spec)?;
        if self.setup_only {
            runner.prepare(&self.spec, &self.ctx, &self.tb_dir)?;
            self.ctx.write_dpi_config(&self.tb_dir)?;
            self.record_launch(SimulationState::SetupOnly);
            return Ok(());
        }
        let mut rings = Vec::with_capacity(self.rings.len());
        if let Some(control) = &self.ctx.control {
            for ring in &self.rings {
                rings.push(ring.open(&self.ctx, control)?);
            }
            RunningRing::activate(&rings, self.ctx.stream_roles()?)?;
            control.reopen();
        }
        let simulation = runner.spawn(&self.spec, &self.ctx, &self.tb_dir)?;
        let started_at = Instant::now();
        let started = rings.iter_mut().try_for_each(RunningRing::start);
        self.record_launch(SimulationState::Running(RunningSimulation {
            simulation,
            started_at,
            finish_sent: false,
            rings,
        }));
        if let Err(error) = started {
            self.kill()?;
            return Err(error);
        }
        Ok(())
    }

    fn cosim_setup_only(&self) -> bool {
        matches!(self.simulation_state, SimulationState::SetupOnly)
    }

    fn finish(&mut self) -> Result<()> {
        self.advance(true)?;
        if let SimulationState::Finished { error, .. } = &mut self.simulation_state {
            if let Some(err) = error.take() {
                return Err(err);
            }
        }
        self.copy_back_to_host();
        Ok(())
    }

    fn kill(&mut self) -> Result<()> {
        if self.simulation_state.active() {
            self.bindings.schedule_readback(false);
        }
        match &mut self.simulation_state {
            SimulationState::Running(run) => {
                let result = crate::terminate_simulator(&mut run.simulation.child, libc::SIGINT);
                self.complete_simulation(None);
                result?;
            }
            SimulationState::Idle | SimulationState::Resuming => {
                self.complete_simulation(None);
            }
            SimulationState::SetupOnly | SimulationState::Finished { .. } => {}
        }
        // A host may exit right after a kill without dropping the device,
        // as its SIGINT handler does: remove the files it would leave in
        // /dev/shm and the temporary directories. A work directory the user
        // chose stays.
        self.ctx.unlink();
        for slot in &mut self.temporary_dirs {
            let Some(dir) = slot else { continue };
            if std::fs::remove_dir_all(dir.path())
                .is_err_and(|err| err.kind() != std::io::ErrorKind::NotFound)
            {
                continue;
            }
            // Once removed, the directory name can belong to another run.
            dir.disable_cleanup(true);
            *slot = None;
        }
        Ok(())
    }

    fn is_finished(&mut self) -> Result<bool> {
        self.advance(false)
    }

    fn compute_ns(&self) -> u64 {
        if let SimulationState::Finished { elapsed, .. } = self.simulation_state {
            elapsed
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::BufferAccess;
    use crate::fixtures::{mmap, scalar, stream32};
    use frt_cosim::metadata::{ArgSpec, Mode, StreamDir};
    use std::collections::HashMap;
    use std::process::Command;
    use std::time::Duration;

    struct SleepRunner {
        sleep_seconds: f32,
    }

    impl SimRunner for SleepRunner {
        fn prepare(
            &self,
            _spec: &KernelSpec,
            _ctx: &CosimContext,
            _tb_dir: &Path,
        ) -> frt_cosim::error::Result<()> {
            Ok(())
        }

        fn spawn(
            &self,
            _spec: &KernelSpec,
            ctx: &CosimContext,
            dir: &Path,
        ) -> frt_cosim::error::Result<Simulation> {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", &format!("sleep {}", self.sleep_seconds)]);
            Simulation::spawn(cmd, ctx, tempfile::tempdir_in(dir)?)
        }
    }

    fn kernel(args: Vec<ArgSpec>) -> KernelSpec {
        KernelSpec::new("top".into(), Mode::Hls, args)
    }

    fn device(spec: KernelSpec, sleep_seconds: f32) -> CosimDevice {
        let (tb_dir, temp_tb) = make_tb_dir(None, false).expect("create temp dir");
        let (bindings, registers) = CosimDevice::bindings(&spec).expect("bindings");
        let (ctx, rings) = CosimRing::prepare(&spec, registers).expect("cosim context");
        CosimDevice {
            bindings,
            rings,
            ctx,
            spec,
            runner: Some(Box::new(SleepRunner { sleep_seconds })),
            tb_dir,
            temporary_dirs: [
                temp_tb,
                Some(tempfile::tempdir().expect("create extract dir")),
            ],
            setup_only: false,
            timeout_seconds: None,
            simulation_state: SimulationState::Idle,
        }
    }

    fn make_test_device(sleep_seconds: f32) -> CosimDevice {
        device(kernel(vec![]), sleep_seconds)
    }

    impl CosimDevice {
        pub(crate) fn finished_for_test(elapsed: u64) -> Self {
            let mut device = make_test_device(0.0);
            device.simulation_state = SimulationState::Finished {
                elapsed,
                error: None,
            };
            device
        }
    }

    unsafe fn word_buffer(word: *mut u32) -> HostBuffer {
        // SAFETY: the test keeps the word live for all device transfers.
        unsafe {
            HostBuffer::from_raw_parts(word.cast(), size_of::<u32>(), BufferAccess::ReadWrite)
        }
        .expect("host word")
    }

    fn buf0() -> ArgSpec {
        mmap(0, "buf0", 32)
    }

    fn write_buf0(dev: &mut CosimDevice, value: u32) {
        dev.ctx
            .buffers
            .get_mut("buf0")
            .expect("mmap buffer")
            .segment
            .as_mut_slice()[..4]
            .copy_from_slice(&value.to_le_bytes());
    }

    #[test]
    fn timeout_option_is_strict_and_zero_disables_it() {
        assert_eq!(parse_timeout_seconds(None).expect("unset timeout"), None);
        assert_eq!(
            parse_timeout_seconds(Some("0")).expect("zero timeout"),
            None
        );
        assert_eq!(
            parse_timeout_seconds(Some("3600")).expect("positive timeout"),
            Some(3600)
        );
        let err = parse_timeout_seconds(Some("1h")).expect_err("invalid timeout");
        assert!(err.to_string().contains("FRT_COSIM_TIMEOUT_SECONDS"));
    }

    #[test]
    fn wall_clock_timeout_stops_the_simulator_and_surfaces_an_error() {
        use std::io::Read as _;
        use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
        use std::process::Stdio;

        let mut host_word = 10;
        let mut dev = device(kernel(vec![buf0()]), 30.0);
        // SAFETY: the word outlives the device and is idle during transfers.
        let buffer = unsafe { word_buffer(&raw mut host_word) };
        dev.set_buffer_arg(0, buffer).expect("set buffer");
        write_buf0(&mut dev, 42);
        dev.timeout_seconds = Some(1);
        dev.exec().expect("spawn simulation");
        dev.read_from_device().expect("schedule readback");
        let SimulationState::Running(run) = &mut dev.simulation_state else {
            panic!("simulation must be running");
        };
        // Join the simulator's group as a separate child so the test can
        // observe the worker's exit status after its launcher is reaped.
        let mut worker = Command::new("/bin/sh")
            .args([
                "-c",
                "trap '' INT; printf r; sleep 1; printf w; exec sleep 15",
            ])
            .process_group(run.simulation.child.id() as i32)
            .stdout(Stdio::piped())
            .spawn()
            .expect("start simulator worker");
        worker
            .stdout
            .as_mut()
            .expect("worker pipe")
            .read_exact(&mut [0])
            .expect("worker installed its signal handler");
        run.started_at = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .expect("earlier instant");

        assert!(dev.is_finished().expect("timeout poll completes"));
        let err = dev.finish().expect_err("timeout must fail finish");
        assert!(matches!(err, FrtError::CosimTimeout { timeout_secs: 1 }));
        dev.finish().expect("the timeout was already reported");
        assert_eq!(host_word, 10, "no readback from the failed run");
        let output = worker.wait_with_output().expect("wait for worker");
        assert_eq!(output.stdout, b"w", "the worker had time to flush");
        assert_eq!(output.status.signal(), Some(libc::SIGKILL));

        dev.runner = Some(Box::new(SleepRunner { sleep_seconds: 0.0 }));
        dev.timeout_seconds = None;
        dev.exec().expect("relaunch without requesting readback");
        dev.finish().expect("finish retry");
        assert_eq!(host_word, 10, "only the failed run requested a copy");
    }

    #[test]
    fn is_finished_is_false_before_exec() {
        let mut dev = make_test_device(0.02);
        assert!(!dev.is_finished().expect("poll simulation state"));
    }

    #[test]
    fn is_finished_transitions_after_exec() {
        let mut dev = make_test_device(0.05);
        dev.exec().expect("spawn simulation");
        assert!(!dev.is_finished().expect("simulation should be running"));

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut done = false;
        while std::time::Instant::now() < deadline {
            if dev.is_finished().expect("poll simulation") {
                done = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(done, "simulation did not finish before timeout");
        dev.finish().expect("finish simulation");
        assert!(dev.compute_ns() > 0);
        dev.exec().expect("next simulation");
        assert_eq!(dev.compute_ns(), 0);
        dev.finish().expect("finish again");
    }

    #[test]
    fn kill_transitions_to_finished() {
        let mut dev = make_test_device(5.0);
        dev.exec().expect("spawn simulation");
        assert!(!dev.is_finished().expect("simulation should be running"));
        dev.exec().expect_err("overlapping launch");
        dev.kill().expect("kill simulation");
        assert!(dev
            .is_finished()
            .expect("killed simulation should be finished"));
    }

    #[test]
    fn dropping_a_rust_device_reaps_its_live_simulator() {
        let mut dev = make_test_device(30.0);
        dev.exec().expect("spawn simulation");
        let SimulationState::Running(run) = &dev.simulation_state else {
            panic!("missing simulation");
        };
        let pid = run.simulation.child.id() as libc::pid_t;
        drop(dev);
        // SAFETY: query a specific child, with no status output.
        let result = unsafe { libc::waitpid(pid, std::ptr::null_mut(), libc::WNOHANG) };
        assert_eq!(result, -1);
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );
    }

    /// The host's SIGINT handler kills the run and exits without dropping
    /// the device: the kill itself removes what the run would leave in
    /// /dev/shm and the temporary directories, and what the run left in
    /// its buffers can still be read back.
    #[test]
    fn kill_removes_the_runs_files_but_keeps_its_buffers_readable() {
        let mut host_word = 10u32;
        // This config exceeds the Linux limit for one environment variable.
        let name = "s".repeat(131_072);
        let mut dev = device(
            kernel(vec![buf0(), stream32(1, &name, StreamDir::In, 2)]),
            5.0,
        );
        let word = &raw mut host_word;
        // SAFETY: the word outlives the device and is idle during transfers.
        let binding = || unsafe { word_buffer(word) };
        dev.set_buffer_arg(0, binding()).expect("set buffer");
        dev.exec().expect("spawn simulation");
        dev.read_from_device().expect("schedule readback");
        let SimulationState::Running(run) = &dev.simulation_state else {
            panic!("missing simulation");
        };
        let files = [
            run.simulation.files.path().join("dpi_config.json"),
            dev.ctx.buffers["buf0"].segment.path().to_owned(),
            dev.ctx.streams[&name].queue.path().to_owned(),
        ];
        let dirs = dev
            .temporary_dirs
            .each_ref()
            .map(|d| d.as_ref().expect("temporary directory").path().to_owned());
        assert!(files.iter().chain(&dirs).all(|p| p.exists()));

        dev.kill().expect("kill simulation");
        for file in files.iter().chain(&dirs) {
            assert!(!file.exists(), "{} outlived the kill", file.display());
        }
        write_buf0(&mut dev, 42);
        dev.finish().unwrap();
        assert_eq!(host_word, 10, "no pending read from a cancelled run");
        dev.read_from_device().expect("read back");
        assert_eq!(host_word, 42);

        // Even an equal-size rebind needs a fresh name after kill.
        dev.set_buffer_arg(0, binding()).expect("rebind");
        let live = dev.ctx.buffers["buf0"].segment.path().to_owned();
        assert_ne!(live, files[1]);
        assert!(live.exists());

        // The old directory names are free for another run.
        for path in &dirs {
            std::fs::create_dir_all(path).expect("reuse the directory name");
        }
        dev.kill().expect("kill again");
        assert!(!live.exists());
        drop(dev);
        for path in &dirs {
            std::fs::remove_dir(path).expect("the replacement directory survives");
        }
    }

    /// Setup-only mode leaves its segments for the resumed run: it never
    /// kills, and it reports the run finished, so closing it does not.
    #[test]
    fn setup_and_resume_keep_the_simulated_segments() {
        let mut host_word = 10u32;
        let mut dev = device(kernel(vec![buf0()]), 0.01);
        dev.setup_only = true;
        let word = &raw mut host_word;
        // SAFETY: the word outlives the device and is idle during transfers.
        let binding = || unsafe { word_buffer(word) };
        dev.set_buffer_arg(0, binding()).expect("set buffer");
        dev.write_to_device().expect("upload");
        dev.exec().expect("set up");
        assert!(dev.is_finished().expect("set up is complete"));
        dev.finish().expect("finish");
        assert!(dev.ctx.buffers["buf0"].segment.path().exists());
        assert!(dev.tb_dir.join("dpi_config.json").exists());

        // The simulator updates the original segment. An empty binding must
        // not truncate it, nor may a larger one invent results beyond it.
        write_buf0(&mut dev, 0x1234_5678);
        let mut output = [0; BUFFER_GRANULE + 1];
        let ptr = output.as_mut_ptr();
        let buffer = |size| {
            // SAFETY: output covers each requested size and outlives the resumed device.
            unsafe { HostBuffer::from_raw_parts(ptr, size, BufferAccess::ReadWrite) }.unwrap()
        };
        let mut resumed = device(kernel(vec![buf0()]), 0.01);
        resumed.ctx = resume_context(&dev.spec, &dev.tb_dir).unwrap();
        resumed.runner = None;
        resumed.set_buffer_arg(0, buffer(0)).unwrap();
        resumed.set_buffer_arg(0, buffer(4)).unwrap();
        resumed.write_to_device().unwrap();
        resumed.exec().unwrap();
        resumed.read_from_device().unwrap();
        let error = resumed
            .set_buffer_arg(0, buffer(BUFFER_GRANULE + 1))
            .expect_err("outside saved segment");
        assert!(error.to_string().contains("buf0"));
        resumed.finish().unwrap();
        assert_eq!(output[..4], 0x1234_5678u32.to_le_bytes());

        // A new binding invalidates the previous manual configuration.
        dev.set_buffer_arg(0, binding())
            .expect("rebind before setup");
        assert!(resume_context(&dev.spec, &dev.tb_dir).is_err());
    }

    #[test]
    fn kill_before_exec_marks_finished() {
        let mut dev = make_test_device(0.01);
        assert!(!dev
            .is_finished()
            .expect("idle simulation should not be finished"));
        dev.kill().expect("kill idle simulation");
        assert!(dev.is_finished().expect("idle kill should mark finished"));
    }

    #[test]
    fn finish_before_exec_marks_finished() {
        let mut dev = make_test_device(0.01);
        assert!(!dev
            .is_finished()
            .expect("idle simulation should not be finished"));
        dev.finish().expect("finish idle simulation");
        assert!(dev.is_finished().expect("idle finish should mark finished"));
    }

    fn output_ring() -> KernelSpec {
        let mut spec = KernelSpec::new("top".into(), Mode::Vitis, vec![buf0()]);
        let ArgKind::Mmap { ring, .. } = &mut spec.args[0].kind else {
            unreachable!()
        };
        *ring = true;
        spec.rings.push(tapa_ir::Ring {
            port: "buf0".into(),
            input: false,
            frame: 4,
            slots: 2,
        });
        append_controls(&mut spec, "");
        spec
    }

    fn append_controls(spec: &mut KernelSpec, suffix: &str) {
        for (reg, offset) in tapa_ir::ring_registers("buf0")
            .into_iter()
            .zip([16, 20, 24])
        {
            let name = format!("{}{suffix}", reg.name);
            let id = u32::try_from(spec.args.len()).unwrap();
            let mut arg = scalar(id, name, reg.bits);
            arg.register = frt_cosim::metadata::Register::Decoded(offset);
            spec.args.push(arg);
        }
    }

    #[test]
    fn only_the_ring_shell_owns_frame_and_count_plios() {
        let mut spec = output_ring();
        spec.args.truncate(1);
        spec.args.push(stream32(1, "buf0_plio", StreamDir::In, 2));
        spec.args.push(stream32(2, "buf0_count", StreamDir::In, 2));
        append_controls(&mut spec, "");
        let bindings = |spec| {
            let mut ports = Vec::new();
            device(spec, 0.0).visit_host_streams(&mut |_, _, _, ring| {
                ports.push(ring.map(|r| (r.arg, r.count, r.frame)));
            });
            ports
        };
        assert_eq!(bindings(spec.clone()), [None, None]);
        spec.ring_shell = true;
        assert_eq!(bindings(spec), [Some((0, false, 4)), Some((0, true, 4))]);
    }

    /// A complete triple of user scalars can precede the generated controls.
    /// Only the appended controls belong to the XRT and cosim pumps.
    #[test]
    fn ring_controls_skip_scalar_collisions() {
        let spec = &mut output_ring();
        // Ordinary scalars can have all three names in a different order.
        spec.args[1].name = "buf0_kernel_frames".into();
        spec.args[2].name = "buf0_host_frames".into();
        ring_args(&spec.args).expect_err("reversed counters");
        assert!(CosimDevice::bindings(spec).is_err());

        for arg in &mut spec.args {
            arg.register = frt_cosim::metadata::Register::Missing;
        }
        append_controls(spec, "_tapa");
        let (_, registers) = ring_args(&spec.args).unwrap();
        assert_eq!(registers[0].each_ref().map(|arg| arg.id), [4, 5, 6]);
        let mut dev = device(spec.clone(), 0.0);
        for id in 1..=3 {
            dev.set_scalar_arg(id, &[1]).expect("user scalar");
            dev.set_scalar_arg(id + 3, &[1]).expect_err("pump control");
        }

        // A stream can also claim the natural shape name.
        spec.args[3] = stream32(3, "buf0_ring_shape", StreamDir::In, 2);
        device(spec.clone(), 0.0);
        // Without the collisions a suffixed triple cannot identify a ring.
        spec.args.drain(1..4);
        ring_args(&spec.args).expect_err("unexpected suffix");
    }

    #[test]
    fn a_frame_ring_cannot_be_replaced_with_a_host_buffer() {
        let mut word = 0;
        let mut spec = output_ring();
        // Give the same segment a second XML id before the appended controls.
        for arg in &mut spec.args {
            arg.id += 7;
        }
        spec.args.insert(0, mmap(0, "buf0", 32));
        spec.args[0].port = Some("m_axi_alias".into());
        let mut dev = device(spec, 0.01);
        dev.set_stream_arg(0, "q")
            .expect_err("alias is not the ring");
        dev.set_stream_arg(7, "q").expect("ring");
        let path = dev.ctx.buffers["buf0"].segment.path().to_owned();
        for index in [0, 7] {
            // SAFETY: the word outlives the device and is idle during transfers.
            let buffer = unsafe { word_buffer(&raw mut word) };
            dev.set_buffer_arg(index, buffer)
                .expect_err("ring storage belongs to the pump");
        }
        assert_eq!(dev.ctx.buffers["buf0"].segment.path(), path);
        assert!(dev.bindings.buffers.is_empty());

        // The ring keeps its two four-word slots, even across launches.
        dev.setup_only = true;
        for _ in 0..2 {
            dev.exec().expect("set up ring");
            let segment = &dev.ctx.buffers["buf0"].segment;
            assert_eq!(segment.byte_len(), 2 * 4 * 4);
            assert_eq!(segment.path(), path);
        }
    }

    #[test]
    fn a_ring_and_a_direct_output_require_distinct_host_queues() {
        let mut spec = output_ring();
        spec.args.truncate(1);
        spec.args.push(stream32(1, "direct", StreamDir::Out, 2));
        append_controls(&mut spec, "");
        let mut dev = device(spec, 0.0);
        let path = dev.ctx.streams["direct"].path.clone();
        dev.set_stream_arg(0, &path).unwrap();
        let err = dev.exec().expect_err("two writers").to_string();
        assert!(err.contains("both writers"), "{err}");
    }

    #[test]
    fn a_stalled_register_reply_after_done_cannot_block_host_polling() {
        use frt_shm::SharedMemoryQueue;

        let mut dev = device(output_ring(), 30.0);
        let control = dev.ctx.control.clone().expect("control");
        let entry = control.entry();
        let requests = SharedMemoryQueue::open(&entry.requests).expect("requests");
        let replies = SharedMemoryQueue::open(&entry.replies).expect("replies");
        let stream = SharedMemoryQueue::create(4, 5).expect("stream");
        dev.set_stream_arg(0, &stream.path().to_string_lossy())
            .expect("bind");
        dev.exec().expect("run");

        // The testbench reports DONE but never answers the pump's read.
        let start = Instant::now();
        while !requests.pop_into(&mut [0; frt_shm::control::REQUEST_BYTES]) {
            assert!(start.elapsed().as_secs() < 5, "no ring request");
            std::thread::yield_now();
        }
        replies.try_push(&[1, 0, 0, 0, 0, 0, 0, 0]).expect("DONE");
        while !control.done() {
            assert!(start.elapsed().as_secs() < 5, "missed DONE");
            std::thread::yield_now();
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let poll = std::thread::spawn(move || {
            let _ = tx.send(dev.is_finished());
            dev
        });
        let status = rx.recv_timeout(Duration::from_secs(2));
        control.close();
        poll.join().expect("host").kill().expect("kill");
        assert!(!status.expect("poll blocked").expect("poll"));
    }

    #[test]
    fn live_simulator_keeps_its_mapping_until_readback() {
        let (mut original, mut replacement) = (10, 87);
        let mut dev = device(kernel(vec![buf0()]), 0.01);
        let bind = |dev: &mut CosimDevice, word| {
            // SAFETY: both words outlive the device and are idle during transfers.
            dev.set_buffer_arg(0, unsafe { word_buffer(word) })
        };
        bind(&mut dev, &raw mut original).expect("bind output");
        dev.write_to_device().expect("upload");
        dev.exec().expect("run");
        dev.read_from_device().expect("schedule readback");

        // The simulator opens the launch-time path once, like the DPI driver.
        let path = dev.ctx.buffers["buf0"].segment.path().to_string_lossy();
        let mut sim = frt_shm::MmapSegment::open(&path).expect("simulator mapping");
        sim.as_mut_slice()[..4].copy_from_slice(&42u32.to_ne_bytes());
        assert!(matches!(dev.write_to_device(), Err(FrtError::Busy { .. })));
        assert_eq!(sim.as_slice()[..4], 42u32.to_ne_bytes());
        assert!(matches!(
            bind(&mut dev, &raw mut replacement),
            Err(FrtError::Busy { .. })
        ));
        sim.as_mut_slice()[..4].copy_from_slice(&73u32.to_ne_bytes());
        dev.finish().expect("finish");
        assert_eq!((original, replacement), (73, 87));

        bind(&mut dev, &raw mut replacement).expect("rebind after finish");
        assert_eq!(dev.ctx.buffers["buf0"].segment.path(), sim.path());
        dev.read_from_device().expect("read retained device bytes");
        assert_eq!(replacement, 73);
    }

    #[test]
    fn resume_from_post_sim_defers_copyback_until_finish() {
        let (mut host_word, mut previous, mut replacement) = (10u32, 77u32, 87u32);
        let mut dev = device(
            kernel(vec![buf0(), mmap(1, "other", 32), mmap(7, "other", 32)]),
            0.01,
        );
        dev.runner = None;
        for name in ["buf0", "other"] {
            dev.ctx.resize_buffer(name, 4).unwrap();
        }
        let bind = |dev: &mut CosimDevice, index, word| {
            // SAFETY: all three words outlive the device and are idle during transfers.
            let buffer = unsafe { word_buffer(word) };
            dev.set_buffer_arg(index, buffer).expect("bind output");
        };
        bind(&mut dev, 0, &raw mut host_word);
        bind(&mut dev, 1, &raw mut previous);
        write_buf0(&mut dev, 42);
        dev.exec().expect("resume-from-post-sim exec");
        assert_eq!(dev.compute_ns(), 0);
        dev.read_from_device().expect("schedule readback");
        assert_eq!(host_word, 10);
        assert!(dev.is_finished().expect("resumed simulation is complete"));
        assert_eq!(host_word, 10, "polling must not copy back a scheduled read");
        assert_eq!(dev.compute_ns(), 0, "resume does not execute a simulator");
        bind(&mut dev, 7, &raw mut replacement);
        dev.finish().expect("finish resume-from-post-sim");
        assert_eq!((host_word, previous, replacement), (42, 77, 87));
    }

    #[test]
    fn idle_readback_copies_overlapping_outputs_in_first_argument_order() {
        let (mut host_word, mut old) = (10u32, 23u32);
        let mut dev = device(
            kernel(vec![
                mmap(2, "z", 32),
                mmap(7, "buf0", 32),
                mmap(17, "z", 32),
            ]),
            0.01,
        );
        // ID 17 replaces the binding for z. Its copy still precedes ID 7.
        let out = &raw mut host_word;
        for (id, word) in [(2, &raw mut old), (7, out), (17, out)] {
            // SAFETY: both words remain live and idle during sequential transfers.
            dev.set_buffer_arg(id, unsafe { word_buffer(word) })
                .expect("bind");
        }
        write_buf0(&mut dev, 42);
        dev.read_from_device().expect("schedule readback");
        assert_eq!((host_word, old), (42, 23));
        dev.finish().expect("finish idle readback");
        assert_eq!(host_word, 42);
    }

    #[test]
    fn large_buffer_is_not_truncated_before_write_to_device() {
        let bytes = 5 * 1024 * 1024 + 7;
        let mut host = vec![0u8; bytes];
        host[0] = 0x11;
        host[bytes - 1] = 0x22;
        let mut dev = device(kernel(vec![buf0()]), 0.01);
        // SAFETY: the vector stays allocated and idle throughout each transfer.
        let buffer = unsafe {
            HostBuffer::from_raw_parts(host.as_mut_ptr(), host.len(), BufferAccess::ReadWrite)
        }
        .expect("host allocation");
        dev.set_buffer_arg(0, buffer).expect("set buffer");
        // Whole pages, as XRT allocates: the last beat of an mmap whose
        // elements are not a power of two bytes runs past the host's end.
        let padded = bytes.next_multiple_of(BUFFER_GRANULE);
        assert_eq!(dev.ctx.buffers["buf0"].segment.byte_len(), padded);
        dev.write_to_device().expect("write to device");
        let buf = &dev.ctx.buffers["buf0"].segment;
        assert_eq!(buf.byte_len(), padded);
        assert_eq!(buf.as_slice()[0], 0x11);
        assert_eq!(buf.as_slice()[bytes - 1], 0x22);
    }

    #[test]
    fn oversized_buffer_is_rejected_instead_of_wrapping_its_allocation() {
        let err = padded_buffer_bytes(isize::MAX as usize)
            .expect_err("a rounded slice cannot exceed isize::MAX");
        assert!(err.to_string().contains("too large to page-align"), "{err}");
    }

    fn check_dpi_library(
        variant: &str,
        exe: &Path,
        dir: &Path,
        env: impl Fn(&str) -> Option<OsString>,
    ) {
        std::fs::create_dir_all(dir).expect("create library directory");
        let library = dir.join(dpi_library_name(variant));
        std::fs::write(&library, []).expect("write DPI library");
        let found = dpi_lib_path_from_exe(exe, variant, env).expect("find DPI library");
        // The simulators load it from deep working directories.
        assert_eq!(
            found,
            library.canonicalize().expect("canonical library path")
        );
    }

    #[test]
    fn dpi_lib_path_finds_package_cargo_output_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let bin = tmp.path().join("bazel-bin");
        check_dpi_library(
            "verilator",
            &bin.join("tests/apps/bandwidth/bandwidth-host"),
            &bin.join("fpga-runtime/cargo"),
            |name| panic!("local library must precede {name}"),
        );
    }

    #[test]
    fn dpi_lib_path_finds_installed_layout_via_tapa_home() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let home = tmp.path().join(OsStr::from_bytes(b"tapa-home-\xff"));
        check_dpi_library(
            "xsim",
            &tmp.path().join("somewhere/else/vadd-host"),
            &home.join("usr/lib"),
            |name| {
                assert_eq!(name, "TAPA_HOME");
                Some(home.as_os_str().to_owned())
            },
        );
    }

    #[test]
    fn relative_work_dirs_resolve_to_separate_persistent_runs() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Reach the scratch directory from a potentially read-only cwd.
        // Changing cwd here also changes it for parallel simulator launches.
        let cwd = std::env::current_dir().expect("cwd");
        let root: PathBuf = cwd.ancestors().skip(1).map(|_| "..").collect();
        let relative = root
            .join(tmp.path().strip_prefix("/").unwrap())
            .join("cosim_work");
        let (plain, _) = make_tb_dir(Some(&relative), false).expect("plain work dir");
        assert_eq!(plain, relative.canonicalize().unwrap());
        let reserve = || make_tb_dir(Some(&relative), true).unwrap().0;
        let runs = std::thread::scope(|s| {
            let first = s.spawn(reserve);
            [reserve(), first.join().unwrap()]
        });
        assert_ne!(runs[0], runs[1]);
        for run in runs {
            assert_eq!(run.parent(), Some(plain.as_path()));
            let name = run.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with("cosim-") && run.is_dir());
        }
    }

    fn make_resume_stream_test_device() -> CosimDevice {
        // Like CosimContext::open_from_config, leave the queues unallocated.
        let mut dev = make_test_device(0.01);
        dev.spec.args = vec![
            stream32(1, "s_in", StreamDir::In, 16),
            stream32(2, "s_out", StreamDir::Out, 16),
            scalar(7, "n", 32),
        ];
        dev.bindings = CosimDevice::bindings(&dev.spec).unwrap().0;
        dev.runner = None;
        dev
    }

    #[test]
    fn resume_checks_all_streams_against_the_recorded_setup() {
        let dev = make_resume_stream_test_device();
        let args = &dev.spec.args;
        let config = serde_json::json!({"streams": {"s_in": {}, "s_out": {}}});
        validate_resume_stream_bindings(args, &config).expect("recorded streams");
        for malformed in [
            serde_json::json!({"buffers": {}}),
            serde_json::json!({"streams": []}),
        ] {
            validate_resume_stream_bindings(&[], &malformed).expect("no stream arguments");
            let error = validate_resume_stream_bindings(args, &malformed).expect_err("all missing");
            assert!(
                error
                    .to_string()
                    .contains("'s_in' (arg index 1), 's_out' (arg index 2)"),
                "{error}"
            );
        }
        let partial = serde_json::json!({"streams": {"s_in": {}}});
        let error = validate_resume_stream_bindings(args, &partial).expect_err("missing output");
        let msg = error.to_string();
        assert!(
            msg.contains("resume-from-post-sim stream binding error"),
            "{msg}"
        );
        assert!(!msg.contains("'s_in'"), "{msg}");
        assert!(msg.contains("'s_out' (arg index 2)"), "{msg}");
        assert!(msg.contains("--cosim_setup_only"), "{msg}");
    }

    #[test]
    fn resume_set_stream_arg_accepts_declared_and_recorded_streams() {
        let mut dev = make_resume_stream_test_device();
        dev.set_scalar_arg(1, &[9]).expect_err("stream as scalar");
        dev.set_scalar_arg(7, &[7]).expect("sparse scalar ID");
        assert_eq!(dev.ctx.scalars, HashMap::from([(7, vec![7])]));
        dev.set_stream_arg(1, "/dev/shm/host_s_in")
            .expect("declared and recorded stream binds as a resume no-op");
        dev.set_stream_arg(2, "/dev/shm/host_s_out")
            .expect("declared and recorded stream binds as a resume no-op");
    }

    #[test]
    fn resume_set_stream_arg_rejects_undeclared_arg_index() {
        let mut dev = make_resume_stream_test_device();
        let err = dev
            .set_stream_arg(0, "/dev/shm/nope")
            .expect_err("arg index 0 is not a declared stream arg");
        let msg = err.to_string();
        assert!(
            msg.contains("resume-from-post-sim stream binding error"),
            "{msg}"
        );
        assert!(msg.contains("arg index 0"), "{msg}");
        assert!(msg.contains("'s_in' (arg index 1)"), "{msg}");
        assert!(msg.contains("'s_out' (arg index 2)"), "{msg}");
    }

    #[test]
    fn resume_set_stream_arg_empty_path_is_a_no_op() {
        let mut dev = make_resume_stream_test_device();
        // Empty paths short-circuit before any stream validation.
        dev.set_stream_arg(0, "")
            .expect("empty shm path is a no-op");
        dev.set_stream_arg(1, "")
            .expect("empty shm path is a no-op");
    }

    #[test]
    fn non_resume_set_stream_arg_binds_shm_path_override() {
        // Queue names live in system-wide shm; keep them process-unique.
        let stream_name = format!("frt_resume_strict_{}_s", std::process::id());
        let mut dev = device(
            kernel(vec![stream32(1, &stream_name, StreamDir::In, 16)]),
            0.01,
        );

        dev.set_stream_arg(1, "/dev/shm/host_s")
            .expect("declared stream binds outside resume mode");
        assert_eq!(dev.ctx.streams[&stream_name].path, "/dev/shm/host_s",);

        // Unknown stream indices were already an error outside resume mode.
        let err = dev
            .set_stream_arg(9, "/dev/shm/nope")
            .expect_err("unknown stream arg index");
        assert!(
            err.to_string()
                .contains("declares no stream argument at index 9"),
            "{err}"
        );
    }
}
