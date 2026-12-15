use crate::device::{argument, mmap_name, scalar_width, Device, HostBuffer, HostRing, HostStream};
use crate::error::{FrtError, Result};
use crate::instance::Simulator;
use frt_cosim::context::CosimContext;
use frt_cosim::metadata::{ArgKind, ArgSpec, KernelSpec};
use frt_cosim::runner::verilator::VerilatorRunner;
use frt_cosim::runner::xsim::XsimRunner;
use frt_cosim::runner::SimRunner;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

use crate::env_bool;
use frt_shm::env_non_empty;

mod rings;

use rings::{CosimRing, RunningRing};

enum TbDir {
    Temp(tempfile::TempDir),
    Fixed(PathBuf),
}

impl TbDir {
    fn path(&self) -> &Path {
        match self {
            Self::Temp(d) => d.path(),
            Self::Fixed(p) => p.as_path(),
        }
    }
}

struct RuntimeOptions {
    start_gui: bool,
    timeout_seconds: Option<u64>,
    save_waveform: bool,
    setup_only: bool,
    resume_from_post_sim: bool,
    work_dir: Option<PathBuf>,
    work_dir_parallel: bool,
    part_num_override: Option<String>,
}

struct RunningSimulation {
    child: Child,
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
}

pub struct CosimDevice {
    spec: KernelSpec,
    ctx: CosimContext,
    runner: Box<dyn SimRunner + Send>,
    tb_dir: TbDir,
    extract_dir: tempfile::TempDir,
    setup_only: bool,
    resume_from_post_sim: bool,
    timeout_seconds: Option<u64>,
    pending_buffers: HashMap<String, HostBuffer>,
    simulation_state: SimulationState,
    readback_scheduled: bool,
    /// The top's frame arguments in device memory (see `rings`).
    rings: Vec<CosimRing>,
}

impl CosimDevice {
    pub fn open(path: &Path, sim: &Simulator) -> Result<Self> {
        let (spec, extract_dir) = frt_cosim::metadata::load_spec(path)?;
        let opts = runtime_options()?;
        let tb_dir = make_tb_dir(opts.work_dir.as_deref(), opts.work_dir_parallel)?;
        let (ctx, rings) = if opts.resume_from_post_sim {
            let config_path = tb_dir.path().join("dpi_config.json");
            let json = std::fs::read_to_string(&config_path).map_err(|e| {
                FrtError::MetadataParse(format!(
                    "cannot read the resumed cosim config `{}`: {e}",
                    config_path.display()
                ))
            })?;
            let config: serde_json::Value = serde_json::from_str(&json).map_err(|e| {
                FrtError::MetadataParse(format!(
                    "cannot parse the resumed cosim config `{}`: {e}",
                    config_path.display()
                ))
            })?;
            validate_resume_stream_bindings(&spec.args, &config)?;
            (CosimContext::open_from_config(&spec, &config)?, Vec::new())
        } else {
            let rings = CosimRing::of(&spec)?;
            (CosimContext::new(&spec)?, rings)
        };

        let runner: Box<dyn SimRunner + Send> = match sim {
            Simulator::Verilator => {
                let dpi = dpi_lib_path("verilator")?;
                Box::new(VerilatorRunner { dpi_lib: dpi })
            }
            Simulator::Xsim { legacy } => {
                let dpi = dpi_lib_path("xsim")?;
                Box::new(XsimRunner {
                    dpi_lib: dpi,
                    options: frt_cosim::tb::xsim::XsimOptions {
                        save_waveform: opts.save_waveform,
                        legacy: *legacy,
                        start_gui: opts.start_gui,
                    },
                    // The remaining `opts` reads are Copy, so move this one.
                    part_num_override: opts.part_num_override,
                })
            }
        };

        Ok(Self {
            spec,
            ctx,
            runner,
            tb_dir,
            extract_dir,
            setup_only: opts.setup_only,
            resume_from_post_sim: opts.resume_from_post_sim,
            timeout_seconds: opts.timeout_seconds,
            pending_buffers: HashMap::new(),
            simulation_state: SimulationState::Idle,
            readback_scheduled: false,
            rings,
        })
    }

    fn copy_back_to_host(&mut self) {
        for (name, host) in &mut self.pending_buffers {
            if let Some(segment) = self.ctx.buffers.get(name) {
                host.copy_back(segment.as_slice());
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
                crate::terminate_simulator(&mut run.child, libc::SIGINT)?;
                break Some(error);
            }
            let status = if wait && self.timeout_seconds.is_none() && run.rings.is_empty() {
                Some(run.child.wait()?)
            } else {
                run.child.try_wait()?
            };
            if let Some(status) = status {
                break (!status.success()).then_some(FrtError::SimFailed(status));
            }
            if let Some(timeout_secs) = self
                .timeout_seconds
                .filter(|s| run.started_at.elapsed() >= Duration::from_secs(*s))
            {
                crate::terminate_simulator(&mut run.child, libc::SIGINT)?;
                break Some(FrtError::CosimTimeout { timeout_secs });
            }
            run.end_ring_run(&self.ctx);
            if !wait {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        };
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

fn runtime_options() -> Result<RuntimeOptions> {
    use frt_shm::env;
    let timeout = env_non_empty(env::FRT_COSIM_TIMEOUT_SECONDS);
    Ok(RuntimeOptions {
        start_gui: env_bool(env::FRT_XSIM_START_GUI),
        timeout_seconds: parse_timeout_seconds(timeout.as_deref())?,
        save_waveform: env_bool(env::FRT_XSIM_SAVE_WAVEFORM),
        setup_only: env_bool(env::FRT_COSIM_SETUP_ONLY),
        resume_from_post_sim: env_bool(env::FRT_COSIM_RESUME_FROM_POST_SIM),
        work_dir: env_non_empty(env::FRT_COSIM_WORK_DIR).map(PathBuf::from),
        work_dir_parallel: env_bool(env::FRT_COSIM_WORK_DIR_PARALLEL),
        part_num_override: env_non_empty(env::FRT_XSIM_PART_NUM),
    })
}

fn make_tb_dir(work_dir: Option<&Path>, parallel: bool) -> Result<TbDir> {
    if let Some(base) = work_dir {
        std::fs::create_dir_all(base)?;
        // Absolute from here on. The simulators run with this directory as
        // their CWD but are handed paths built from it (the testbench in
        // `run_cosim.tcl`, `-sv_root` for xelab), so a relative
        // `-cosim_work_dir ./cosim_work` would resolve as
        // `cosim_work/cosim_work/...` and the run would fail before it
        // started.
        let base = std::fs::canonicalize(base)?;
        if parallel {
            let suffix = format!(
                "{}_{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            );
            let dir = base.join(suffix);
            std::fs::create_dir_all(&dir)?;
            return Ok(TbDir::Fixed(dir));
        }
        return Ok(TbDir::Fixed(base));
    }
    Ok(TbDir::Temp(tempfile::tempdir()?))
}

fn dpi_lib_path(variant: &str) -> Result<PathBuf> {
    // Prefer searching relative to libfrt.so itself (covers staging tests
    // where the host binary is compiled into /tmp but libfrt.so lives in
    // the install prefix). With FRT linked statically, dladdr resolves to
    // the host executable instead, so the install prefix is located via
    // TAPA_HOME (see `dpi_lib_path_from_exe`).
    let self_path = self_lib_path().unwrap_or_else(|| std::env::current_exe().unwrap_or_default());
    dpi_lib_path_from_exe(&self_path, variant)
}

fn self_lib_path() -> Option<PathBuf> {
    // Use dladdr to find the path of the shared library containing this function.
    #[allow(
        clippy::fn_to_numeric_cast_any,
        reason = "dladdr requires a function address as *const c_void"
    )]
    let ptr = self_lib_path as *const ();
    // SAFETY: zeroed is valid for Dl_info (it is a plain-old-data C struct).
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    // SAFETY: dladdr resolves the shared-object path for a given address.
    // `ptr` is a valid function pointer in the current image.
    if unsafe { libc::dladdr(ptr.cast(), &raw mut info) } != 0 && !info.dli_fname.is_null() {
        // SAFETY: dli_fname is non-null (checked above) and points to a
        // NUL-terminated string managed by the dynamic linker.
        let path = unsafe { std::ffi::CStr::from_ptr(info.dli_fname) };
        path.to_str().ok().map(PathBuf::from)
    } else {
        None
    }
}

fn dpi_lib_path_from_exe(exe: &Path, variant: &str) -> Result<PathBuf> {
    let name = dpi_library_name(variant);
    // Downstream cosim tools run from deep temp/obj subdirectories:
    // Verilator's `c++` link from `obj_dir` and XSIM's `-sv_root`
    // (derived from this path's parent) both resolve relative to
    // their own CWD, not ours. A path resolved relative to the test
    // CWD is unusable there, so return an absolute path.
    if let Some(p) = dpi_search_dirs(exe)
        .map(|dir| dir.join(&name))
        .find(|p| p.exists())
    {
        return Ok(std::fs::canonicalize(&p).unwrap_or(p));
    }
    // Last resort: ask the dynamic loader. FRT links statically into the host
    // binary, so `dladdr` above lands on the executable rather than on the
    // installed `lib/` directory — but the host binary carries a DT_RUNPATH
    // pointing there, because `tapa g++` links with `-Wl,-rpath,<libdir>`.
    // Loading by bare name lets the loader apply that RUNPATH (and ldconfig,
    // and LD_LIBRARY_PATH), after which the resolved path can be read back.
    if let Some(p) = dpi_lib_path_from_loader(&name) {
        return Ok(p);
    }
    Err(FrtError::DpiLibraryNotFound { name })
}

/// Where `dpi_lib_path_from_exe` looks for the DPI library, most trusted
/// source first: around the running image, then the TAPA package root, then
/// `LD_LIBRARY_PATH`.
fn dpi_search_dirs(exe: &Path) -> impl Iterator<Item = PathBuf> + '_ {
    let around_exe = exe.parent().into_iter().flat_map(|dir| {
        // Installed layout: bin/ is sibling of lib/
        let sibling_lib = dir.parent().map(|parent| parent.join("lib"));
        std::iter::once(dir.to_path_buf())
            .chain(sibling_lib)
            // Bazel and cargo place build outputs under ancestors of the
            // running binary.
            .chain(dir.ancestors().flat_map(|ancestor| {
                [
                    ancestor.to_path_buf(),
                    ancestor.join("fpga-runtime/cargo"),
                    ancestor.join("cargo"),
                ]
            }))
    });
    // Installed layout with statically linked FRT: the libraries live under
    // the TAPA package root advertised via TAPA_HOME (this is the layout the
    // staging tests exercise after `install.sh`).
    let tapa_home = std::env::var("TAPA_HOME").into_iter().flat_map(|home| {
        let home = PathBuf::from(home);
        [home.join("usr/lib"), home.join("lib")]
    });
    // Also search LD_LIBRARY_PATH (covers staging tests that copy binaries)
    let loader_path: Vec<PathBuf> = std::env::var("LD_LIBRARY_PATH")
        .map(|path| {
            path.split(':')
                .filter(|dir| !dir.is_empty())
                .map(PathBuf::from)
                .collect()
        })
        .unwrap_or_default();
    around_exe.chain(tapa_home).chain(loader_path)
}

/// Resolve a shared library by bare name through the dynamic loader and
/// report the absolute path it was loaded from.
///
/// Returns `None` when the loader cannot find the library, or on platforms
/// without glibc's `dlinfo` (macOS, musl), where the explicit search above
/// plus `TAPA_HOME` remain the only mechanisms.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn dpi_lib_path_from_loader(name: &str) -> Option<PathBuf> {
    use std::ffi::{CStr, CString, OsStr};
    use std::os::unix::ffi::OsStrExt as _;

    /// The prefix of glibc's `struct link_map` that `RTLD_DI_LINKMAP`
    /// exposes. `libc` does not declare it; only the leading fields are
    /// read, and their layout is part of the glibc ABI.
    #[repr(C)]
    #[allow(
        clippy::struct_field_names,
        reason = "field names are glibc's, kept verbatim so the layout is checkable against its header"
    )]
    struct LinkMap {
        l_addr: usize,
        l_name: *mut libc::c_char,
        l_ld: *mut libc::c_void,
        l_next: *mut Self,
        l_prev: *mut Self,
    }

    let c_name = CString::new(name).ok()?;
    // SAFETY: `c_name` is a valid NUL-terminated string. RTLD_LAZY|RTLD_LOCAL
    // resolves nothing eagerly and does not expose the library's symbols to
    // later lookups, so this cannot disturb the host process.
    let handle = unsafe { libc::dlopen(c_name.as_ptr(), libc::RTLD_LAZY | libc::RTLD_LOCAL) };
    if handle.is_null() {
        return None;
    }
    let mut map: *mut LinkMap = std::ptr::null_mut();
    // SAFETY: `handle` is a live handle from `dlopen`, and RTLD_DI_LINKMAP
    // writes a `*mut link_map` through the out-pointer.
    let rc = unsafe {
        libc::dlinfo(
            handle,
            libc::RTLD_DI_LINKMAP,
            (&raw mut map).cast::<libc::c_void>(),
        )
    };
    let resolved = if rc == 0 && !map.is_null() {
        // SAFETY: `map` points at a loader-owned link_map whose `l_name` is a
        // NUL-terminated path string valid until `dlclose`.
        let name_ptr = unsafe { (*map).l_name };
        if name_ptr.is_null() {
            None
        } else {
            // SAFETY: `name_ptr` is a NUL-terminated string owned by the loader.
            let bytes = unsafe { CStr::from_ptr(name_ptr) }.to_bytes();
            (!bytes.is_empty()).then(|| PathBuf::from(OsStr::from_bytes(bytes)))
        }
    } else {
        None
    };
    // SAFETY: `handle` is a live handle from `dlopen` and is not used again.
    unsafe { libc::dlclose(handle) };
    // The loader may report a relative path if that is how it found the
    // library; make it absolute for the deep-CWD consumers described above.
    resolved.map(|p| std::fs::canonicalize(&p).unwrap_or(p))
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn dpi_lib_path_from_loader(_name: &str) -> Option<PathBuf> {
    None
}

fn dpi_library_name(variant: &str) -> String {
    format!(
        "{}frt_dpi_{variant}{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX,
    )
}

impl Device for CosimDevice {
    fn set_scalar_arg(&mut self, index: u32, value: &[u8]) -> Result<()> {
        scalar_width(&self.spec.args, index)?;
        self.ctx.scalars.insert(index, value.to_vec());
        Ok(())
    }

    fn set_buffer_arg(&mut self, index: u32, host: HostBuffer) -> Result<()> {
        let is_ring = self
            .spec
            .rings
            .binary_search_by_key(&index, |&(id, _)| id)
            .is_ok();
        let name = mmap_name(&self.spec.args, index, is_ring)?;
        self.ctx
            .resize_buffer(name, padded_buffer_bytes(host.bytes())?)?;
        self.pending_buffers.insert(name.to_owned(), host);
        Ok(())
    }

    fn host_tasks(&self) -> &[tapa_ir::HostTask] {
        &self.spec.host_tasks
    }

    fn host_streams(&self) -> Vec<HostStream> {
        // Index each frame or count PLIO once, including for a resumed
        // simulation where there are no live ring pumps.
        let mut plios = HashMap::new();
        for (arg, ring) in &self.spec.rings {
            let frames = HostRing {
                arg: *arg,
                count: false,
                frame: ring.frame,
            };
            plios.insert(tapa_ir::ring_plio(&ring.port), frames);
            if !ring.input {
                plios.insert(
                    tapa_ir::ring_count_plio(&ring.port),
                    HostRing {
                        count: true,
                        ..frames
                    },
                );
            }
        }
        self.spec
            .args
            .iter()
            .filter_map(|arg| {
                let ArgKind::Stream { dir, .. } = &arg.kind else {
                    return None;
                };
                Some(HostStream {
                    index: arg.id,
                    name: arg.name.clone(),
                    kernel_reads: *dir == frt_cosim::metadata::StreamDir::In,
                    ring: plios.get(&arg.name).copied(),
                })
            })
            .collect()
    }

    fn set_stream_arg(&mut self, index: u32, shm_path: &str) -> Result<()> {
        if shm_path.is_empty() {
            return Ok(());
        }
        if let Ok(at) = self.rings.binary_search_by_key(&index, CosimRing::index) {
            self.rings[at].bind(shm_path);
            return Ok(());
        }
        if let Some(arg) = argument(&self.spec.args, index).filter(|arg| is_stream(arg)) {
            // Resume reopens buffers only. The recorded stream paths were
            // checked against the kernel when the device was opened.
            if !self.resume_from_post_sim {
                self.ctx.bind_stream_path(&arg.name, shm_path)?;
            }
            return Ok(());
        }
        if self.resume_from_post_sim {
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
        if self.resume_from_post_sim {
            return Ok(());
        }
        for (name, host) in &self.pending_buffers {
            if let (Some(data), Some(segment)) = (host.input(), self.ctx.buffers.get_mut(name)) {
                let len = data.len().min(segment.byte_len());
                segment.as_mut_slice()[..len].copy_from_slice(&data[..len]);
            }
        }
        Ok(())
    }

    fn read_from_device(&mut self) -> Result<()> {
        self.readback_scheduled = self.simulation_state.active();
        if !self.readback_scheduled {
            self.copy_back_to_host();
        }
        Ok(())
    }

    fn exec(&mut self) -> Result<()> {
        if self.simulation_state.active() {
            return Err(FrtError::Busy {
                action: "start a second simulation",
                kernel: "cosim",
            });
        }
        if self.resume_from_post_sim {
            self.simulation_state = SimulationState::Resuming;
            return Ok(());
        }
        for ring in &self.rings {
            ring.size(&mut self.ctx)?;
        }
        self.ctx.prepare_buffers(&self.spec)?;
        self.runner
            .prepare(&self.spec, &self.ctx, self.tb_dir.path())?;
        if self.setup_only {
            let config_path = self.tb_dir.path().join("dpi_config.json");
            std::fs::write(&config_path, self.ctx.dpi_config_json())?;
            self.simulation_state = SimulationState::SetupOnly;
            return Ok(());
        }
        let mut rings = self
            .rings
            .iter()
            .map(|ring| ring.open(&self.ctx))
            .collect::<Result<Vec<_>>>()?;
        if let Some(control) = &self.ctx.control {
            control.reopen();
        }
        let child = self
            .runner
            .spawn(&self.spec, &self.ctx, self.tb_dir.path())?;
        let started_at = Instant::now();
        let started = rings.iter_mut().try_for_each(RunningRing::start);
        self.simulation_state = SimulationState::Running(RunningSimulation {
            child,
            started_at,
            finish_sent: false,
            rings,
        });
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
        if std::mem::take(&mut self.readback_scheduled) {
            self.copy_back_to_host();
        }
        Ok(())
    }

    fn kill(&mut self) -> Result<()> {
        match &mut self.simulation_state {
            SimulationState::Running(run) => {
                let result = crate::terminate_simulator(&mut run.child, libc::SIGINT);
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
        if let TbDir::Temp(dir) = &self.tb_dir {
            let _ = std::fs::remove_dir_all(dir.path());
        }
        let _ = std::fs::remove_dir_all(self.extract_dir.path());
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
    use frt_cosim::metadata::{ArgKind, ArgSpec, Mode, StreamDir, StreamProtocol};
    use std::collections::HashMap;
    use std::process::{Child, Command};
    use std::time::Duration;

    /// Serializes tests that mutate process environment variables.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
            _ctx: &CosimContext,
            _tb_dir: &Path,
        ) -> frt_cosim::error::Result<Child> {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", &format!("sleep {}", self.sleep_seconds)]);
            frt_cosim::runner::configure_sim_command(&mut cmd);
            let child = cmd.spawn()?;
            Ok(child)
        }
    }

    fn make_test_device(sleep_seconds: f32) -> CosimDevice {
        let spec = KernelSpec {
            top_name: "top".to_owned(),
            mode: Mode::Hls,
            args: vec![],
            part_num: None,
            verilog_files: vec![],
            tcl_files: vec![],
            xci_files: vec![],
            scalar_register_map: HashMap::new(),
            host_tasks: Vec::new(),
            rings: Vec::new(),
        };
        let ctx = CosimContext::new(&spec).expect("create cosim context");
        CosimDevice {
            spec,
            ctx,
            runner: Box::new(SleepRunner { sleep_seconds }),
            tb_dir: TbDir::Temp(tempfile::tempdir().expect("create temp dir")),
            extract_dir: tempfile::tempdir().expect("create extract dir"),
            setup_only: false,
            resume_from_post_sim: false,
            timeout_seconds: None,
            pending_buffers: HashMap::new(),
            simulation_state: SimulationState::Idle,
            readback_scheduled: false,
            rings: Vec::new(),
        }
    }

    unsafe fn word_buffer(word: *mut u32) -> HostBuffer {
        // SAFETY: the test keeps the word live for all device transfers.
        unsafe {
            HostBuffer::from_raw_parts(word.cast(), size_of::<u32>(), BufferAccess::ReadWrite)
        }
        .expect("host word")
    }

    fn make_test_device_with_mmap(resume_from_post_sim: bool) -> CosimDevice {
        let mut dev = make_test_device(0.01);
        dev.spec.args = vec![ArgSpec::new(
            0,
            "buf0".to_owned(),
            ArgKind::Mmap {
                data_width: 32,
                addr_width: 64,
            },
        )];
        dev.ctx = CosimContext::new(&dev.spec).expect("create cosim context");
        dev.resume_from_post_sim = resume_from_post_sim;
        dev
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

        let mut dev = make_test_device(30.0);
        dev.timeout_seconds = Some(1);
        dev.exec().expect("spawn simulation");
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
            .process_group(run.child.id() as i32)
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
        let output = worker.wait_with_output().expect("wait for worker");
        assert_eq!(output.stdout, b"w", "the worker had time to flush");
        assert_eq!(output.status.signal(), Some(libc::SIGKILL));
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
        let pid = run.child.id() as libc::pid_t;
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
        let mut dev = make_test_device(5.0);
        dev.spec.args = vec![
            ArgSpec::new(
                0,
                "buf0".to_owned(),
                ArgKind::Mmap {
                    data_width: 32,
                    addr_width: 64,
                },
            ),
            ArgSpec::new(
                1,
                "s".to_owned(),
                ArgKind::Stream {
                    width: 32,
                    depth: 2,
                    dir: StreamDir::In,
                    protocol: StreamProtocol::ApFifo,
                },
            ),
        ];
        dev.ctx = CosimContext::new(&dev.spec).expect("create cosim context");
        // SAFETY: the word outlives the device and is idle during transfers.
        let buffer = unsafe { word_buffer(&raw mut host_word) };
        dev.set_buffer_arg(0, buffer).expect("set buffer");
        dev.exec().expect("spawn simulation");
        let files = [
            dev.ctx.buffers["buf0"].path().to_owned(),
            dev.ctx.streams["s"].path().to_owned(),
            dev.tb_dir.path().to_owned(),
            dev.extract_dir.path().to_owned(),
        ];
        assert!(files.iter().all(|file| file.exists()), "{files:?}");

        dev.kill().expect("kill simulation");
        for file in &files {
            assert!(!file.exists(), "{} outlived the kill", file.display());
        }
        dev.ctx
            .buffers
            .get_mut("buf0")
            .expect("mmap buffer")
            .as_mut_slice()[..4]
            .copy_from_slice(&42u32.to_le_bytes());
        dev.read_from_device().expect("read back");
        assert_eq!(host_word, 42);
    }

    /// Setup-only mode leaves its segments for the resumed run: it never
    /// kills, and it reports the run finished, so closing it does not.
    #[test]
    fn setup_only_keeps_its_segments() {
        let mut host_word = 10u32;
        let mut dev = make_test_device_with_mmap(false);
        dev.setup_only = true;
        // SAFETY: the word outlives the device and is idle during transfers.
        let buffer = unsafe { word_buffer(&raw mut host_word) };
        dev.set_buffer_arg(0, buffer).expect("set buffer");
        dev.write_to_device().expect("upload");
        dev.exec().expect("set up");
        assert!(dev.is_finished().expect("set up is complete"));
        dev.finish().expect("finish");
        assert!(dev.ctx.buffers["buf0"].path().exists());
        assert!(dev.tb_dir.path().join("dpi_config.json").exists());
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

    fn device_with_output_ring() -> CosimDevice {
        let mut dev = make_test_device_with_mmap(false);
        dev.spec.rings.push((
            0,
            tapa_ir::Ring {
                port: "buf0".into(),
                input: false,
                frame: 4,
                slots: 2,
            },
        ));
        for (reg, offset) in tapa_ir::ring_registers("buf0")
            .into_iter()
            .zip([16, 20, 24])
        {
            dev.spec
                .scalar_register_map
                .insert(reg.name.to_lowercase(), offset);
        }
        dev.ctx = CosimContext::new(&dev.spec).expect("ring context");
        dev.rings = CosimRing::of(&dev.spec).expect("ring");
        dev
    }

    /// A complete triple of user scalars can precede the generated controls.
    /// Only the appended controls belong to the XRT and cosim pumps.
    #[test]
    fn ring_controls_skip_scalar_collisions() {
        let mut dev = device_with_output_ring();
        let spec = &mut dev.spec;
        let mut append = |suffix: &str| {
            for reg in tapa_ir::ring_registers("buf0") {
                let id = u32::try_from(spec.args.len()).unwrap();
                let name = format!("{}{suffix}", reg.name);
                spec.args
                    .push(ArgSpec::new(id, name, ArgKind::Scalar { width: reg.bits }));
            }
        };
        append("");
        append("_tapa");
        let registers = frt_cosim::metadata::ring_args(&spec.args);
        assert_eq!(registers[&0].map(|arg| arg.id), [4, 5, 6]);
        spec.scalar_register_map = HashMap::from([
            ("buf0_host_frames_tapa".into(), 0x48),
            ("buf0_kernel_frames_tapa".into(), 0x50),
        ]);
        CosimRing::of(spec).expect("use the generated counters");

        // An ordinary mmap can be followed by precisely these scalars.
        spec.args[0].host_type = "tapa::mmap<unsigned>".into();
        assert!(frt_cosim::metadata::ring_args(&spec.args).is_empty());
        spec.args[0].host_type = "unsigned*".into();
        // Without the collisions a suffixed triple cannot identify a ring.
        spec.args.drain(1..4);
        assert!(frt_cosim::metadata::ring_args(&spec.args).is_empty());
    }

    #[test]
    fn a_frame_ring_cannot_be_replaced_with_a_host_buffer() {
        let mut word = 0;
        let mut dev = device_with_output_ring();
        // SAFETY: the word outlives the device and is idle during transfers.
        let buffer = unsafe { word_buffer(&raw mut word) };
        dev.set_buffer_arg(0, buffer)
            .expect_err("ring storage belongs to the pump");
        assert!(dev.pending_buffers.is_empty());
    }

    #[test]
    fn a_stalled_register_reply_after_done_cannot_block_host_polling() {
        use frt_shm::SharedMemoryQueue;

        let mut dev = device_with_output_ring();
        dev.runner = Box::new(SleepRunner {
            sleep_seconds: 30.0,
        });
        let control = dev.ctx.control.clone().expect("control");
        let entry = control.entry();
        let requests = SharedMemoryQueue::open(&entry.requests).expect("requests");
        let replies = SharedMemoryQueue::open(&entry.replies).expect("replies");
        let stream = SharedMemoryQueue::create("ring_out", 4, 5).expect("stream");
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
    fn resume_from_post_sim_defers_copyback_until_finish() {
        let mut host_word = 10u32;
        let mut dev = make_test_device_with_mmap(true);
        // SAFETY: the word outlives the device and is idle during transfers.
        let buffer = unsafe { word_buffer(&raw mut host_word) };
        dev.set_buffer_arg(0, buffer).expect("set buffer");
        dev.ctx
            .buffers
            .get_mut("buf0")
            .expect("mmap buffer")
            .as_mut_slice()[..4]
            .copy_from_slice(&42u32.to_le_bytes());
        dev.exec().expect("resume-from-post-sim exec");
        assert_eq!(dev.compute_ns(), 0);
        dev.read_from_device().expect("schedule readback");
        assert_eq!(host_word, 10);
        assert!(dev.is_finished().expect("resumed simulation is complete"));
        assert_eq!(host_word, 10, "polling must not copy back a scheduled read");
        assert_eq!(dev.compute_ns(), 0, "resume does not execute a simulator");
        dev.finish().expect("finish resume-from-post-sim");
        assert_eq!(host_word, 42);
    }

    /// A resumed run's device memory is what the simulation left: the
    /// host's upload, which comes first as in any run, must not replace
    /// what the kernel wrote to a buffer it also reads.
    #[test]
    fn resume_from_post_sim_keeps_the_simulated_buffers() {
        let mut host_word = 10u32;
        let mut dev = make_test_device_with_mmap(true);
        // SAFETY: the word outlives the device and is idle during transfers.
        let buffer = unsafe { word_buffer(&raw mut host_word) };
        dev.set_buffer_arg(0, buffer).expect("set buffer");
        dev.ctx
            .buffers
            .get_mut("buf0")
            .expect("mmap buffer")
            .as_mut_slice()[..4]
            .copy_from_slice(&42u32.to_le_bytes());
        dev.write_to_device().expect("upload");
        dev.exec().expect("resume-from-post-sim exec");
        dev.read_from_device().expect("schedule readback");
        dev.finish().expect("finish resume-from-post-sim");
        assert_eq!(host_word, 42, "the simulated value, not the host's input");
    }

    #[test]
    fn read_from_device_copies_back_immediately_when_idle() {
        let mut host_word = 10u32;
        let mut dev = make_test_device_with_mmap(false);
        // SAFETY: the word outlives the device and is idle during transfers.
        let buffer = unsafe { word_buffer(&raw mut host_word) };
        dev.set_buffer_arg(0, buffer).expect("set buffer");
        dev.ctx
            .buffers
            .get_mut("buf0")
            .expect("mmap buffer")
            .as_mut_slice()[..4]
            .copy_from_slice(&42u32.to_le_bytes());
        dev.read_from_device().expect("schedule readback");
        assert_eq!(host_word, 42);
        dev.finish().expect("finish idle readback");
        assert_eq!(host_word, 42);
    }

    #[test]
    fn large_buffer_is_not_truncated_before_write_to_device() {
        let bytes = 5 * 1024 * 1024 + 7;
        let mut host = vec![0u8; bytes];
        host[0] = 0x11;
        host[bytes - 1] = 0x22;
        let mut dev = make_test_device_with_mmap(false);
        // SAFETY: the vector stays allocated and idle throughout each transfer.
        let buffer = unsafe {
            HostBuffer::from_raw_parts(host.as_mut_ptr(), host.len(), BufferAccess::ReadWrite)
        }
        .expect("host allocation");
        dev.set_buffer_arg(0, buffer).expect("set buffer");
        // Whole pages, as XRT allocates: the last beat of an mmap whose
        // elements are not a power of two bytes runs past the host's end.
        let padded = bytes.next_multiple_of(BUFFER_GRANULE);
        assert_eq!(dev.ctx.buffers["buf0"].byte_len(), padded);
        dev.write_to_device().expect("write to device");
        let buf = dev.ctx.buffers.get("buf0").expect("buffer");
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

    #[test]
    fn dpi_lib_path_finds_package_cargo_output_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let fake_exe = tmp
            .path()
            .join("bazel-bin/tests/apps/bandwidth/bandwidth-host");
        let cargo_dir = tmp.path().join("bazel-bin/fpga-runtime/cargo");
        std::fs::create_dir_all(&cargo_dir).expect("create cargo dir");
        let library = cargo_dir.join(dpi_library_name("verilator"));
        std::fs::write(&library, []).expect("write DPI library");

        let found = dpi_lib_path_from_exe(&fake_exe, "verilator").expect("find dpi lib");
        // The resolved path must be absolute so it loads from the deep CWDs
        // Verilator/XSIM run their link steps in (see `dpi_lib_path_from_exe`).
        assert!(
            found.is_absolute(),
            "resolved DPI path must be absolute: {found:?}"
        );
        assert_eq!(
            std::fs::canonicalize(&found).expect("canonicalize found"),
            std::fs::canonicalize(&library).expect("canonicalize library"),
        );
    }

    #[test]
    fn dpi_lib_path_finds_installed_layout_via_tapa_home() {
        let tmp = tempfile::tempdir().expect("tempdir");
        // Installed layout: the DPI library lives at $TAPA_HOME/usr/lib while
        // the statically linked host binary can sit anywhere.
        let home = tmp.path().join("tapa-home");
        let lib_dir = home.join("usr/lib");
        std::fs::create_dir_all(&lib_dir).expect("create usr/lib");
        let library = lib_dir.join(dpi_library_name("xsim"));
        std::fs::write(&library, []).expect("write DPI library");
        let fake_exe = tmp.path().join("somewhere/else/vadd-host");

        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = std::env::var_os("TAPA_HOME");
        std::env::set_var("TAPA_HOME", &home);
        let found = dpi_lib_path_from_exe(&fake_exe, "xsim");
        match prev {
            Some(v) => std::env::set_var("TAPA_HOME", v),
            None => std::env::remove_var("TAPA_HOME"),
        }

        let found = found.expect("find dpi lib via TAPA_HOME");
        assert_eq!(
            std::fs::canonicalize(&found).expect("canonicalize found"),
            std::fs::canonicalize(&library).expect("canonicalize library"),
        );
    }

    #[test]
    fn make_tb_dir_resolves_a_relative_work_dir_to_an_absolute_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let _guard = ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev_cwd = std::env::current_dir().expect("cwd");
        std::env::set_current_dir(tmp.path()).expect("chdir to tempdir");

        let relative = Path::new("./cosim_work");
        let plain = make_tb_dir(Some(relative), false);
        let parallel = make_tb_dir(Some(relative), true);

        std::env::set_current_dir(&prev_cwd).expect("restore cwd");

        // Absolute paths keep the generated Tcl and the simulator's CWD
        // from each prepending the relative work directory.
        let plain = plain.expect("plain work dir");
        assert!(
            plain.path().is_absolute(),
            "work dir must be absolute: {:?}",
            plain.path()
        );
        let parallel = parallel.expect("parallel work dir");
        assert!(
            parallel.path().is_absolute(),
            "parallel work dir must be absolute: {:?}",
            parallel.path()
        );
        assert!(
            parallel.path().starts_with(plain.path()),
            "parallel work dir {:?} must live under {:?}",
            parallel.path(),
            plain.path()
        );
    }

    fn make_resume_stream_test_device() -> CosimDevice {
        let mut dev = make_test_device(0.01);
        dev.spec.args = vec![
            ArgSpec::new(
                1,
                "s_in".to_owned(),
                ArgKind::Stream {
                    width: 32,
                    depth: 16,
                    dir: StreamDir::In,
                    protocol: StreamProtocol::ApFifo,
                },
            ),
            ArgSpec::new(
                2,
                "s_out".to_owned(),
                ArgKind::Stream {
                    width: 32,
                    depth: 16,
                    dir: StreamDir::Out,
                    protocol: StreamProtocol::ApFifo,
                },
            ),
            ArgSpec::new(7, "n".into(), ArgKind::Scalar { width: 32 }),
        ];
        // `CosimContext::open_from_config` builds no streams in resume mode;
        // mirror that without allocating real shm queues.
        dev.ctx = CosimContext::default();
        dev.resume_from_post_sim = true;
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
        let mut dev = make_test_device(0.01);
        dev.spec.args = vec![ArgSpec::new(
            1,
            stream_name.clone(),
            ArgKind::Stream {
                width: 32,
                depth: 16,
                dir: StreamDir::In,
                protocol: StreamProtocol::ApFifo,
            },
        )];
        dev.ctx = CosimContext::new(&dev.spec).expect("create cosim context");

        dev.set_stream_arg(1, "/dev/shm/host_s")
            .expect("declared stream binds outside resume mode");
        assert_eq!(
            dev.ctx
                .stream_bindings
                .get(&stream_name)
                .map(|binding| binding.path.as_str()),
            Some("/dev/shm/host_s"),
        );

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
