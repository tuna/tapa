use crate::device::{BufferAccess, Device};
use crate::error::{FrtError, Result};
use crate::instance::Simulator;
use frt_cosim::context::CosimContext;
use frt_cosim::metadata::KernelSpec;
use frt_cosim::runner::verilator::VerilatorRunner;
use frt_cosim::runner::xsim::XsimRunner;
use frt_cosim::runner::SimRunner;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::{Duration, Instant};

use crate::env_bool;
use frt_shm::env_non_empty;
use frt_shm::MmapSegment;

mod rings;

use rings::CosimRing;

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

struct BufferBinding {
    ptr: *mut u8,
    bytes: usize,
    access: BufferAccess,
}

struct RunningSimulation {
    child: Child,
    started_at: Instant,
}

enum SimulationState {
    Idle,
    /// The host can exit now that the manual simulator inputs are on disk.
    SetupOnly,
    Running(RunningSimulation),
    /// Completed simulation data awaiting the normal poll/finish boundary.
    Resuming,
    Finished(Option<FrtError>),
}

pub struct CosimDevice {
    spec: KernelSpec,
    arg_names: HashMap<u32, String>,
    stream_arg_names: HashMap<u32, String>,
    ctx: CosimContext,
    runner: Box<dyn SimRunner>,
    tb_dir: TbDir,
    extract_dir: tempfile::TempDir,
    setup_only: bool,
    resume_from_post_sim: bool,
    timeout_seconds: Option<u64>,
    scalars: HashMap<u32, Vec<u8>>,
    pending_buffers: HashMap<u32, BufferBinding>,
    simulation_state: SimulationState,
    readback_scheduled: bool,
    compute_ns: u64,
    /// The top's frame arguments in device memory (see `rings`).
    rings: Vec<CosimRing>,
    /// This run's testbench was told to end the simulation.
    finish_sent: bool,
}

// SAFETY: CosimDevice is only accessed from a single owner thread.
// The raw `*mut u8` pointers in BufferBinding point to host memory whose
// lifetime is managed by the caller (the C++ compatibility layer) and
// outlives the device.
unsafe impl Send for CosimDevice {}

impl CosimDevice {
    pub fn open(path: &Path, sim: &Simulator) -> Result<Self> {
        let (spec, extract_dir) = frt_cosim::metadata::load_spec(path)?;
        let arg_names = spec
            .args
            .iter()
            .map(|arg| (arg.id, arg.name.clone()))
            .collect();
        let stream_arg_names = spec
            .args
            .iter()
            .filter_map(|arg| match arg.kind {
                frt_cosim::metadata::ArgKind::Stream { .. } => Some((arg.id, arg.name.clone())),
                frt_cosim::metadata::ArgKind::Scalar { .. }
                | frt_cosim::metadata::ArgKind::Mmap { .. } => None,
            })
            .collect();
        let opts = runtime_options()?;
        let tb_dir = make_tb_dir(opts.work_dir.as_deref(), opts.work_dir_parallel)?;
        let rings = if opts.resume_from_post_sim {
            Vec::new()
        } else {
            CosimRing::of(&spec)?
        };
        let ctx = if opts.resume_from_post_sim {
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
            let ctx = CosimContext::open_from_config(&spec, &config)?;
            // Strict frontier: every declared stream arg must be recorded
            // in the resumed config (the only reference resume mode has).
            let resumed_streams = resumed_config_stream_names(&config);
            validate_resume_stream_bindings(&stream_arg_names, &resumed_streams)?;
            ctx
        } else {
            CosimContext::new(&spec)?
        };

        let runner: Box<dyn SimRunner> = match sim {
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
            arg_names,
            stream_arg_names,
            ctx,
            runner,
            tb_dir,
            extract_dir,
            setup_only: opts.setup_only,
            resume_from_post_sim: opts.resume_from_post_sim,
            timeout_seconds: opts.timeout_seconds,
            scalars: HashMap::new(),
            pending_buffers: HashMap::new(),
            simulation_state: SimulationState::Idle,
            readback_scheduled: false,
            compute_ns: 0,
            rings,
            finish_sent: false,
        })
    }

    /// Run `transfer` for each pending buffer whose access `flows` in that
    /// direction, yielding the validated `(host pointer, host bytes,
    /// segment)`: a null pointer for a nonzero buffer is rejected and the
    /// declared argument name is resolved against the context's segments.
    fn for_each_transfer(
        &mut self,
        flows: fn(BufferAccess) -> bool,
        mut transfer: impl FnMut(*mut u8, usize, &mut MmapSegment),
    ) -> Result<()> {
        for (index, binding) in &self.pending_buffers {
            if !flows(binding.access) {
                continue;
            }
            if binding.ptr.is_null() && binding.bytes != 0 {
                return Err(FrtError::MetadataParse(format!(
                    "null pointer for buffer arg {index}"
                )));
            }
            let name = declared_arg_name(&self.arg_names, *index, "argument")?;
            if let Some(seg) = self.ctx.buffers.get_mut(name) {
                transfer(binding.ptr, binding.bytes, seg);
            }
        }
        Ok(())
    }

    fn copy_back_to_host(&mut self) -> Result<()> {
        self.for_each_transfer(BufferAccess::stores_to_host, |ptr, bytes, seg| {
            let len = bytes.min(seg.as_slice().len());
            if len > 0 {
                // SAFETY: ptr is non-null (validated above) and
                // len <= bytes, so the slice is within the
                // caller-provided host buffer.
                let dst = unsafe { std::slice::from_raw_parts_mut(ptr, len) };
                dst.copy_from_slice(&seg.as_slice()[..len]);
            }
        })?;
        Ok(())
    }

    /// Sorted `'name' (arg index N)` listing of the stream args the kernel
    /// spec declares, for strict resume-mode error messages.
    fn declared_stream_args_listing(&self) -> String {
        sorted_stream_arg_listing(
            self.stream_arg_names
                .iter()
                .map(|(i, n)| (*i, n.as_str()))
                .collect(),
        )
    }

    fn poll_simulation(&mut self) -> Result<bool> {
        if matches!(self.simulation_state, SimulationState::Running(_)) {
            if let Some(error) = self.rings.iter_mut().find_map(CosimRing::failure) {
                if let SimulationState::Running(run) = &mut self.simulation_state {
                    terminate_running_simulation(run)?;
                }
                self.complete_simulation(Some(error));
                return Ok(true);
            }
            self.end_ring_run()?;
        }
        match &mut self.simulation_state {
            SimulationState::Idle => Ok(false),
            SimulationState::SetupOnly | SimulationState::Finished(_) => Ok(true),
            SimulationState::Resuming => {
                self.complete_simulation(None);
                Ok(true)
            }
            SimulationState::Running(run) => {
                let maybe_status = run.child.try_wait()?;
                if let Some(status) = maybe_status {
                    self.complete_simulation(
                        (!status.success()).then_some(FrtError::SimFailed(status)),
                    );
                    return Ok(true);
                }
                if let Some(timeout_secs) = self.timeout_seconds.filter(|timeout_secs| {
                    run.started_at.elapsed() >= Duration::from_secs(*timeout_secs)
                }) {
                    terminate_running_simulation(run)?;
                    self.complete_simulation(Some(FrtError::CosimTimeout { timeout_secs }));
                    return Ok(true);
                }
                Ok(false)
            }
        }
    }

    fn complete_simulation(&mut self, error: Option<FrtError>) {
        if let SimulationState::Running(run) = &self.simulation_state {
            self.compute_ns = crate::elapsed_ns(run.started_at);
        }
        if let Some(control) = &self.ctx.control {
            control.close();
        }
        for ring in &mut self.rings {
            ring.stop();
        }
        self.simulation_state = SimulationState::Finished(error);
    }

    /// Ends a run with rings, which the testbench leaves to the host: once
    /// the kernel is done and the host has every output frame.
    fn end_ring_run(&mut self) -> Result<()> {
        let Some(control) = &self.ctx.control else {
            return Ok(());
        };
        if self.finish_sent || !control.done() {
            return Ok(());
        }
        for ring in &self.rings {
            if !ring.delivered()? {
                return Ok(());
            }
        }
        control.finish()?;
        self.finish_sent = true;
        Ok(())
    }

    fn wait_simulation(&mut self) -> Result<()> {
        // A run with rings ends only as the host drives it (see
        // `end_ring_run`).
        if (self.timeout_seconds.is_some() || !self.rings.is_empty())
            && matches!(self.simulation_state, SimulationState::Running(_))
        {
            while !self.poll_simulation()? {
                std::thread::sleep(Duration::from_millis(10));
            }
            return Ok(());
        }
        if let SimulationState::Running(run) = &mut self.simulation_state {
            let status = run.child.wait()?;
            self.complete_simulation((!status.success()).then_some(FrtError::SimFailed(status)));
        }
        Ok(())
    }
}

/// Look up the name the kernel metadata gives argument `index`; `kind`
/// names the declaration ("argument", "stream argument") in the error.
fn declared_arg_name<'n>(
    names: &'n HashMap<u32, String>,
    index: u32,
    kind: &str,
) -> Result<&'n str> {
    names.get(&index).map(String::as_str).ok_or_else(|| {
        FrtError::MetadataParse(format!(
            "the kernel metadata declares no {kind} at index {index}"
        ))
    })
}

/// Stream names recorded under `"streams"` in a resumed `dpi_config.json`.
///
/// A missing or malformed `"streams"` section yields an empty set so that
/// every declared stream arg is reported by [`validate_resume_stream_bindings`].
fn resumed_config_stream_names(config: &serde_json::Value) -> HashSet<String> {
    config["streams"]
        .as_object()
        .map(|streams| streams.keys().cloned().collect())
        .unwrap_or_default()
}

/// Sorted `'name' (arg index N)` rendering shared by the resume-mode
/// strict-binding error messages.
fn sorted_stream_arg_listing(mut args: Vec<(u32, &str)>) -> String {
    args.sort_unstable();
    args.iter()
        .map(|(i, n)| format!("'{n}' (arg index {i})"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Strict resume-from-post-sim stream validation: every stream arg the
/// kernel spec declares must resolve against the resumed reference — the
/// `"streams"` section of the work directory's `dpi_config.json` that the
/// earlier setup-only run recorded. All unresolved args are collected into
/// one named error rather than failing fast on the first.
fn validate_resume_stream_bindings(
    declared: &HashMap<u32, String>,
    resumed: &HashSet<String>,
) -> Result<()> {
    let unbound: Vec<(u32, &str)> = declared
        .iter()
        .filter(|(_, name)| !resumed.contains(name.as_str()))
        .map(|(index, name)| (*index, name.as_str()))
        .collect();
    if unbound.is_empty() {
        return Ok(());
    }
    let listed = sorted_stream_arg_listing(unbound);
    Err(FrtError::ResumeStreamBinding(format!(
        "kernel stream args with no entry in the resumed dpi_config.json: {listed}; the \
         resumed work directory is stale or was built for a different kernel — regenerate \
         it with --cosim_setup_only before using --cosim_resume_from_post_sim"
    )))
}

/// How long the simulator is given to act on SIGINT before SIGKILL.
///
/// The point of the SIGINT is to let xsim or Verilator close its waveform
/// database; killing in the same breath means the handler never runs, and a
/// timed-out run produces no waveform — exactly the artifact needed to
/// diagnose the hang that caused the timeout.
const TERMINATE_GRACE: Duration = Duration::from_secs(5);

/// XRT allocates device memory in whole pages, so a kernel's last beat may
/// run past a buffer's end: HLS gives an mmap of elements that are not a
/// power of two bytes a wider bus. Cosimulation buffers are rounded up the
/// same way; the host still sees only its own bytes.
const BUFFER_GRANULE: usize = 4096;

fn padded_buffer_bytes(bytes: usize) -> Result<usize> {
    bytes
        .checked_add(BUFFER_GRANULE - 1)
        .map(|size| size & !(BUFFER_GRANULE - 1))
        .ok_or_else(|| {
            FrtError::MetadataParse(format!(
                "cosimulation buffer size {bytes} is too large to page-align"
            ))
        })
}

fn terminate_running_simulation(run: &mut RunningSimulation) -> Result<()> {
    if let Err(err) = signal_child_group(&run.child, libc::SIGINT) {
        tracing::warn!("failed to send SIGINT to simulator process group: {err}");
    }

    // A launcher can exit while its waveform writer is still flushing.
    // Give every worker the grace period, keeping the leader unreaped so its
    // process group ID cannot be reused before the final signal.
    std::thread::sleep(TERMINATE_GRACE);
    if let Err(err) = signal_child_group(&run.child, libc::SIGKILL) {
        tracing::warn!("failed to send SIGKILL to simulator process group: {err}");
    }
    run.child.wait()?;
    Ok(())
}

fn signal_child_group(child: &Child, signal: libc::c_int) -> Result<()> {
    let pgid = child.id() as i32;
    // SAFETY: killpg sends a signal to a process group; pgid is a valid
    // process group id obtained from the child we spawned.
    if unsafe { libc::killpg(pgid, signal) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            return Err(err.into());
        }
    }
    Ok(())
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
        self.scalars.insert(index, value.to_vec());
        Ok(())
    }

    fn set_buffer_arg(
        &mut self,
        index: u32,
        ptr: *mut u8,
        bytes: usize,
        access: BufferAccess,
    ) -> Result<()> {
        // Borrows only `self.arg_names`, so `self.ctx` stays usable below.
        let name = declared_arg_name(&self.arg_names, index, "argument")?;
        if !self.ctx.buffers.contains_key(name) {
            return Err(FrtError::MetadataParse(format!(
                "arg '{name}' is not an mmap buffer"
            )));
        }
        self.ctx.resize_buffer(name, padded_buffer_bytes(bytes)?)?;
        self.pending_buffers
            .insert(index, BufferBinding { ptr, bytes, access });
        Ok(())
    }

    fn inlined_instances(&self) -> Vec<tapa_ir::InlinedInstance> {
        self.spec.inlined.clone()
    }
    fn memory_crossings(&self) -> Vec<tapa_ir::MemoryCrossing> {
        self.spec.memories.clone()
    }

    fn host_streams(&self) -> Vec<crate::device::HostStream> {
        // An AI Engine top's PL kernel names each ring's PLIOs after the
        // argument the ring carries.
        let ring_of = |name: &str| {
            self.spec.rings.iter().find_map(|ring| {
                let count = if name == tapa_ir::ring_plio(&ring.port) {
                    false
                } else if name == tapa_ir::ring_count_plio(&ring.port) {
                    true
                } else {
                    return None;
                };
                let arg = self.spec.args.iter().find(|arg| arg.name == ring.port)?;
                Some(crate::device::HostRing {
                    arg: arg.id,
                    count,
                    frame: ring.frame,
                })
            })
        };
        self.spec
            .args
            .iter()
            .filter_map(|arg| match &arg.kind {
                frt_cosim::metadata::ArgKind::Stream { dir, .. } => {
                    Some(crate::device::HostStream {
                        index: arg.id,
                        name: arg.name.clone(),
                        kernel_reads: *dir == frt_cosim::metadata::StreamDir::In,
                        ring: ring_of(&arg.name),
                    })
                }
                frt_cosim::metadata::ArgKind::Scalar { .. }
                | frt_cosim::metadata::ArgKind::Mmap { .. } => None,
            })
            .collect()
    }

    fn set_stream_arg(&mut self, index: u32, shm_path: &str) -> Result<()> {
        if shm_path.is_empty() {
            return Ok(());
        }
        if self.resume_from_post_sim {
            // In resume mode the context has no live streams (the previous
            // run already produced/consumed them; see
            // `CosimContext::open_from_config`), so there is nothing left to
            // *bind* — skipping the binding itself is required, not a bug.
            // What must not be skipped is a host/archive mismatch: the
            // bound index must be a declared stream arg. Alignment with the
            // resumed dpi_config.json itself was validated wholesale by
            // `CosimDevice::open`, the only production constructor.
            if declared_arg_name(&self.stream_arg_names, index, "stream argument").is_err() {
                return Err(FrtError::ResumeStreamBinding(format!(
                    "arg index {index} is not a stream arg declared by the kernel \
                     spec (declared stream args: {}); the host binary and the kernel \
                     archive disagree — check that the host was built against this \
                     archive",
                    self.declared_stream_args_listing()
                )));
            }
            return Ok(());
        }
        if let Some(ring) = self.rings.iter_mut().find(|ring| ring.index() == index) {
            ring.bind(shm_path);
            return Ok(());
        }
        let name = declared_arg_name(&self.stream_arg_names, index, "stream argument")?;
        if self.ctx.streams.contains_key(name) {
            self.ctx.bind_stream_path(name, shm_path)?;
        }
        Ok(())
    }

    fn write_to_device(&mut self) -> Result<()> {
        // A resumed run's segments hold what the simulation left, which is
        // what the host reads back: its inputs went in before that run.
        if self.resume_from_post_sim {
            return Ok(());
        }
        self.for_each_transfer(BufferAccess::loads_from_host, |ptr, bytes, seg| {
            let len = bytes.min(seg.as_slice().len());
            if len > 0 {
                // SAFETY: ptr is non-null (validated above) and
                // len <= bytes, so the slice is within the
                // caller-provided host buffer.
                let src = unsafe { std::slice::from_raw_parts(ptr, len) };
                seg.as_mut_slice()[..len].copy_from_slice(src);
            }
        })?;
        Ok(())
    }

    fn read_from_device(&mut self) -> Result<()> {
        if matches!(
            self.simulation_state,
            SimulationState::Running(_) | SimulationState::Resuming
        ) {
            self.readback_scheduled = true;
            return Ok(());
        }
        self.copy_back_to_host()?;
        self.readback_scheduled = false;
        Ok(())
    }

    fn exec(&mut self) -> Result<()> {
        if self.resume_from_post_sim {
            self.simulation_state = SimulationState::Resuming;
            self.compute_ns = 0;
            return Ok(());
        }
        for ring in &self.rings {
            ring.size(&mut self.ctx)?;
        }
        self.runner
            .prepare(&self.spec, &self.ctx, &self.scalars, self.tb_dir.path())?;
        if self.setup_only {
            let config_path = self.tb_dir.path().join("dpi_config.json");
            std::fs::write(&config_path, self.ctx.dpi_config_json())?;
            self.compute_ns = 0;
            self.simulation_state = SimulationState::SetupOnly;
            return Ok(());
        }
        if let Some(control) = &self.ctx.control {
            control.reopen();
        }
        let child = self
            .runner
            .spawn(&self.spec, &self.ctx, self.tb_dir.path())?;
        self.simulation_state = SimulationState::Running(RunningSimulation {
            child,
            started_at: Instant::now(),
        });
        self.finish_sent = false;
        for ring in &mut self.rings {
            if let Err(error) = ring.start(&self.ctx) {
                self.kill()?;
                return Err(error);
            }
        }
        Ok(())
    }

    fn cosim_setup_only(&self) -> bool {
        matches!(self.simulation_state, SimulationState::SetupOnly)
    }

    fn finish(&mut self) -> Result<()> {
        self.wait_simulation()?;
        if matches!(
            self.simulation_state,
            SimulationState::Idle | SimulationState::Resuming
        ) {
            self.complete_simulation(None);
        }
        if let SimulationState::Finished(error) = &mut self.simulation_state {
            if let Some(err) = error.take() {
                return Err(err);
            }
        }
        if self.readback_scheduled {
            self.copy_back_to_host()?;
            self.readback_scheduled = false;
        }
        Ok(())
    }

    fn kill(&mut self) -> Result<()> {
        match &mut self.simulation_state {
            SimulationState::Running(run) => {
                terminate_running_simulation(run)?;
                self.complete_simulation(None);
            }
            SimulationState::Idle | SimulationState::Resuming => {
                self.complete_simulation(None);
            }
            SimulationState::SetupOnly | SimulationState::Finished(_) => {}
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
        self.poll_simulation()
    }

    fn compute_ns(&self) -> u64 {
        self.compute_ns
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use frt_cosim::metadata::{ArgKind, ArgSpec, Mode, StreamDir, StreamProtocol};
    use std::collections::{HashMap, HashSet};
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
            _scalar_values: &HashMap<u32, Vec<u8>>,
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
            inlined: Vec::new(),
            memories: Vec::new(),
            rings: Vec::new(),
        };
        let arg_names = HashMap::new();
        let stream_arg_names = HashMap::new();
        let ctx = CosimContext::new(&spec).expect("create cosim context");
        CosimDevice {
            spec,
            arg_names,
            stream_arg_names,
            ctx,
            runner: Box::new(SleepRunner { sleep_seconds }),
            tb_dir: TbDir::Temp(tempfile::tempdir().expect("create temp dir")),
            extract_dir: tempfile::tempdir().expect("create extract dir"),
            setup_only: false,
            resume_from_post_sim: false,
            timeout_seconds: None,
            scalars: HashMap::new(),
            pending_buffers: HashMap::new(),
            simulation_state: SimulationState::Idle,
            readback_scheduled: false,
            compute_ns: 0,
            rings: Vec::new(),
            finish_sent: false,
        }
    }

    fn make_test_device_with_mmap(resume_from_post_sim: bool) -> CosimDevice {
        let mut dev = make_test_device(0.01);
        dev.spec.args = vec![ArgSpec {
            name: "buf0".to_owned(),
            id: 0,
            kind: ArgKind::Mmap {
                data_width: 32,
                addr_width: 64,
            },
        }];
        dev.arg_names = dev
            .spec
            .args
            .iter()
            .map(|arg| (arg.id, arg.name.clone()))
            .collect();
        dev.stream_arg_names = HashMap::new();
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
    }

    #[test]
    fn kill_transitions_to_finished() {
        let mut dev = make_test_device(5.0);
        dev.exec().expect("spawn simulation");
        assert!(!dev.is_finished().expect("simulation should be running"));
        dev.kill().expect("kill simulation");
        assert!(dev
            .is_finished()
            .expect("killed simulation should be finished"));
    }

    /// The host's SIGINT handler kills the run and exits without dropping
    /// the device: the kill itself removes what the run would leave in
    /// /dev/shm and the temporary directories, and what the run left in
    /// its buffers can still be read back.
    #[test]
    fn kill_removes_the_runs_files_but_keeps_its_buffers_readable() {
        let mut dev = make_test_device(5.0);
        dev.spec.args = vec![
            ArgSpec {
                name: "buf0".to_owned(),
                id: 0,
                kind: ArgKind::Mmap {
                    data_width: 32,
                    addr_width: 64,
                },
            },
            ArgSpec {
                name: "s".to_owned(),
                id: 1,
                kind: ArgKind::Stream {
                    width: 32,
                    depth: 2,
                    dir: StreamDir::In,
                    protocol: StreamProtocol::ApFifo,
                },
            },
        ];
        dev.arg_names = HashMap::from([(0, "buf0".to_owned()), (1, "s".to_owned())]);
        dev.ctx = CosimContext::new(&dev.spec).expect("create cosim context");
        let mut host_word = 10u32;
        dev.set_buffer_arg(
            0,
            (&raw mut host_word).cast::<u8>(),
            std::mem::size_of_val(&host_word),
            BufferAccess::ReadWrite,
        )
        .expect("set buffer");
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
        let mut dev = make_test_device_with_mmap(false);
        dev.setup_only = true;
        let mut host_word = 10u32;
        dev.set_buffer_arg(
            0,
            (&raw mut host_word).cast::<u8>(),
            std::mem::size_of_val(&host_word),
            BufferAccess::ReadWrite,
        )
        .expect("set buffer");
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

    #[test]
    fn resume_from_post_sim_defers_copyback_until_finish() {
        let mut dev = make_test_device_with_mmap(true);
        let mut host_word = 10u32;
        dev.set_buffer_arg(
            0,
            (&raw mut host_word).cast::<u8>(),
            std::mem::size_of_val(&host_word),
            BufferAccess::ReadWrite,
        )
        .expect("set buffer");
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
        let mut dev = make_test_device_with_mmap(true);
        let mut host_word = 10u32;
        dev.set_buffer_arg(
            0,
            (&raw mut host_word).cast::<u8>(),
            std::mem::size_of_val(&host_word),
            BufferAccess::ReadWrite,
        )
        .expect("set buffer");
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
        let mut dev = make_test_device_with_mmap(false);
        let mut host_word = 10u32;
        dev.set_buffer_arg(
            0,
            (&raw mut host_word).cast::<u8>(),
            std::mem::size_of_val(&host_word),
            BufferAccess::ReadWrite,
        )
        .expect("set buffer");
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
        let mut dev = make_test_device_with_mmap(false);
        let bytes = 5 * 1024 * 1024 + 7;
        let mut host = vec![0u8; bytes];
        host[0] = 0x11;
        host[bytes - 1] = 0x22;
        dev.set_buffer_arg(0, host.as_mut_ptr(), host.len(), BufferAccess::ReadWrite)
            .expect("set buffer");
        // Whole pages, as XRT allocates: the last beat of an mmap whose
        // elements are not a power of two bytes runs past the host's end.
        let padded = bytes.next_multiple_of(BUFFER_GRANULE);
        assert_eq!(dev.ctx.buffers["buf0"].as_slice().len(), padded);
        dev.write_to_device().expect("write to device");
        let buf = dev.ctx.buffers.get("buf0").expect("buffer");
        assert_eq!(buf.as_slice().len(), padded);
        assert_eq!(buf.as_slice()[0], 0x11);
        assert_eq!(buf.as_slice()[bytes - 1], 0x22);
    }

    #[test]
    fn oversized_buffer_is_rejected_instead_of_wrapping_its_allocation() {
        let mut dev = make_test_device_with_mmap(false);
        let ptr = std::ptr::NonNull::<u8>::dangling().as_ptr();
        let err = dev
            .set_buffer_arg(0, ptr, usize::MAX, BufferAccess::ReadWrite)
            .expect_err("page alignment overflows");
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

    fn declared_stream_args_for_test() -> HashMap<u32, String> {
        HashMap::from([(1u32, "s_in".to_owned()), (2u32, "s_out".to_owned())])
    }

    fn make_resume_stream_test_device() -> CosimDevice {
        let mut dev = make_test_device(0.01);
        dev.spec.args = vec![
            ArgSpec {
                name: "s_in".to_owned(),
                id: 1,
                kind: ArgKind::Stream {
                    width: 32,
                    depth: 16,
                    dir: StreamDir::In,
                    protocol: StreamProtocol::ApFifo,
                },
            },
            ArgSpec {
                name: "s_out".to_owned(),
                id: 2,
                kind: ArgKind::Stream {
                    width: 32,
                    depth: 16,
                    dir: StreamDir::Out,
                    protocol: StreamProtocol::ApFifo,
                },
            },
        ];
        dev.stream_arg_names = declared_stream_args_for_test();
        dev.arg_names = dev.stream_arg_names.clone();
        // `CosimContext::open_from_config` builds no streams in resume mode;
        // mirror that without allocating real shm queues.
        dev.ctx = CosimContext {
            buffers: HashMap::new(),
            streams: HashMap::new(),
            stream_path_overrides: HashMap::new(),
            base_addresses: HashMap::new(),
            control: None,
        };
        dev.resume_from_post_sim = true;
        dev
    }

    #[test]
    fn resumed_config_stream_names_reads_streams_section() {
        let config = serde_json::json!({
            "buffers": {},
            "streams": {
                "s_in": {"path": "/dev/shm/s_in", "dpi_width_bytes": 5},
                "s_out": {"path": "/dev/shm/s_out", "dpi_width_bytes": 5}
            }
        });
        let names = resumed_config_stream_names(&config);
        assert_eq!(names.len(), 2);
        assert!(names.contains("s_in"));
        assert!(names.contains("s_out"));

        // A missing or malformed "streams" section yields an empty set so
        // that validation reports every declared stream arg as unbound.
        assert!(resumed_config_stream_names(&serde_json::json!({"buffers": {}})).is_empty());
        assert!(resumed_config_stream_names(&serde_json::json!({"streams": []})).is_empty());
    }

    #[test]
    fn resume_validation_passes_when_all_declared_streams_are_recorded() {
        let declared = declared_stream_args_for_test();
        let resumed = HashSet::from(["s_in".to_owned(), "s_out".to_owned()]);
        validate_resume_stream_bindings(&declared, &resumed)
            .expect("all declared streams are recorded in the resumed config");
    }

    #[test]
    fn resume_validation_passes_when_kernel_declares_no_streams() {
        // Even a config without any recorded streams cannot make this fail:
        // there is nothing to bind. This is the resume-xosim fixture shape.
        validate_resume_stream_bindings(&HashMap::new(), &HashSet::new())
            .expect("nothing declared means nothing to reject");
    }

    #[test]
    fn resume_validation_lists_all_unbound_streams_in_one_error() {
        let mut declared = declared_stream_args_for_test();
        declared.insert(3, "s_extra".to_owned());
        let resumed = HashSet::from(["s_in".to_owned()]);
        let err = validate_resume_stream_bindings(&declared, &resumed)
            .expect_err("s_out and s_extra are not recorded in the resumed config");
        let msg = err.to_string();
        assert!(
            msg.contains("resume-from-post-sim stream binding error"),
            "{msg}"
        );
        // One collected error naming every unbound arg, not fail-fast...
        assert!(msg.contains("'s_out' (arg index 2)"), "{msg}");
        assert!(msg.contains("'s_extra' (arg index 3)"), "{msg}");
        // ...and never naming a bound arg, with the remediation attached.
        assert!(!msg.contains("'s_in'"), "{msg}");
        assert!(msg.contains("--cosim_setup_only"), "{msg}");
    }

    #[test]
    fn resume_set_stream_arg_accepts_declared_and_recorded_streams() {
        let mut dev = make_resume_stream_test_device();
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
        dev.spec.args = vec![ArgSpec {
            name: stream_name.clone(),
            id: 1,
            kind: ArgKind::Stream {
                width: 32,
                depth: 16,
                dir: StreamDir::In,
                protocol: StreamProtocol::ApFifo,
            },
        }];
        dev.arg_names = HashMap::from([(1u32, stream_name.clone())]);
        dev.stream_arg_names = dev.arg_names.clone();
        dev.ctx = CosimContext::new(&dev.spec).expect("create cosim context");

        dev.set_stream_arg(1, "/dev/shm/host_s")
            .expect("declared stream binds outside resume mode");
        assert_eq!(
            dev.ctx
                .stream_path_overrides
                .get(&stream_name)
                .map(String::as_str),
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
