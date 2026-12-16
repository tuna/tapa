use super::api::{api, check, Api, Handle, Owned, RUN_COMPLETED, SYNC_FROM_DEVICE, SYNC_TO_DEVICE};
use super::metadata::{
    extract_embedded_xml, extract_platform_vbnv, parse_aie_graph, AieGraph, AieRtp, Scalars,
};
use super::pl_control::{self, PlControl};
use super::rings::{self, XrtRing};
use crate::device::{mmap_name, scalar_width, Device, ExecutionState, HostBuffer};
use crate::error::{FrtError, Result};
use frt_cosim::metadata::kernel_xml::{self, XclbinTarget};
use frt_cosim::metadata::{normalized_scalar_bytes, scalar_word, ArgKind, ArgSpec};
use frt_cosim::runner::environ::xilinx_environ;
use frt_shm::env_non_empty;
use std::collections::{HashMap, HashSet};
use std::ffi::{c_int, c_void, CStr, CString};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Instant;

use crate::elapsed_ns;

/// A host buffer and the XRT buffer object the kernel sees. Staged
/// bindings copy between host storage and XRT-owned memory on transfer.
struct BufferBinding {
    host: HostBuffer,
    bo: Owned,
    staged: bool,
}

/// The PL controller restarts its kernels on every start. A native
/// run-forever graph needs a reset after its first invocation.
enum Control {
    Native { handle: Owned<()>, has_run: bool },
    Pl(PlControl),
}

struct Graph {
    control: Control,
    meta: AieGraph,
}

/// XRT's user-pointer buffers must start on a 4 KiB boundary.
const USER_PTR_ALIGNMENT: usize = 4096;

/// What a zero-length buffer argument gets: the kernel's argument still
/// needs an address, and XRT allocates whole pages.
const PLACEHOLDER_BYTES: usize = 4096;

pub struct XrtDevice {
    /// Kernel arguments in ID order, excluding registers owned by the rings.
    args: Vec<ArgSpec>,
    api: &'static Api,
    // Fields drop in declaration order. Close the run before its buffers,
    // then join the ring pumps before closing the kernel and device.
    graph: Option<Graph>,
    run: Owned,
    scalars: Scalars,
    buffers: HashMap<u32, BufferBinding>,
    /// The top's frame arguments in device memory (see `rings`).
    rings: Vec<XrtRing>,
    kernel: Arc<Owned>,
    device: Arc<Owned>,
    /// `read_from_device` came during a run: `finish` copies back.
    readback_scheduled: bool,
    execution_state: ExecutionState,
}

/// Sets each runtime parameter of the graph to the low bytes of the scalar
/// argument it carries (`values`, by argument index).
pub(super) fn update_rtps(
    api: &Api,
    graph: Handle,
    rtps: &[AieRtp],
    values: &Scalars,
) -> Result<()> {
    for rtp in rtps {
        let value = rtp.scalar_value(values)?;
        let alias = CString::new(rtp.alias.as_str())
            .map_err(|e| FrtError::Xrt(format!("runtime parameter name: {e}")))?;
        // SAFETY: live graph handle; `value` holds `value.len()` bytes.
        let rc = unsafe {
            (api.graph_update_rtp)(graph, alias.as_ptr(), value.as_ptr().cast(), value.len())
        };
        check(rc, format_args!("update runtime parameter `{}`", rtp.alias))?;
    }
    Ok(())
}

/// Opens the device that accepts the xclbin and loads it, returning the
/// device and the xclbin's UUID: the one `FRT_XOCL_BDF` names, or else the
/// first by index. XRT has no C device-name enumeration API, so xclbin
/// acceptance is the platform check; a refused candidate is closed before
/// the next index.
pub(super) fn load_xclbin(api: &Api, xclbin_path: &Path) -> Result<(Arc<Owned>, [u8; 16])> {
    let requested_bdf = env_non_empty(frt_shm::env::FRT_XOCL_BDF);
    let bdf = requested_bdf
        .as_deref()
        .map(|value| {
            CString::new(value)
                .map_err(|e| FrtError::Xrt(format!("invalid device BDF `{value}`: {e}")))
        })
        .transpose()?;
    let path = CString::new(xclbin_path.to_string_lossy().into_owned())
        .map_err(|e| FrtError::Xrt(format!("xclbin path: {e}")))?;
    let refused_by_all = |rc: c_int| {
        FrtError::Xrt(format!(
            "cannot load the xclbin on any available device (last XRT returned {rc})"
        ))
    };
    let mut index = 0;
    // What the last device that refused the xclbin returned.
    let mut refused = None;
    let device = loop {
        let device = if let Some(bdf) = &bdf {
            // SAFETY: a valid C string.
            unsafe { (api.device_open_by_bdf)(bdf.as_ptr()) }
        } else {
            // SAFETY: plain index argument.
            unsafe { (api.device_open)(index) }
        };
        // Past the last device: every device there refused the xclbin.
        if let (true, Some(rc)) = (device.is_null(), refused) {
            return Err(refused_by_all(rc));
        }
        // SAFETY: newly opened device. A rejected candidate closes before retry.
        let device = unsafe { Owned::new(device, api.device_close, "open a device") }?;
        // SAFETY: live device handle and a valid C string.
        let rc = unsafe { (api.device_load_xclbin_file)(device.raw(), path.as_ptr()) };
        if rc == 0 {
            break device;
        }
        if bdf.is_some() {
            return Err(FrtError::Xrt(format!(
                "cannot load the xclbin on the requested device (XRT returned {rc})"
            )));
        }
        refused = Some(rc);
        index += 1;
        if index >= 64 {
            return Err(refused_by_all(rc));
        }
    };
    let mut uuid = [0u8; 16];
    // SAFETY: XRT writes the 16-byte xclbin UUID.
    let rc = unsafe { (api.device_get_xclbin_uuid)(device.raw(), uuid.as_mut_ptr()) };
    check(rc, "read the xclbin UUID")?;
    Ok((Arc::new(device), uuid))
}

impl XrtDevice {
    pub fn open(xclbin_path: &Path, bytes: &[u8]) -> Result<Self> {
        let xml = extract_embedded_xml(bytes)?;
        let mut meta =
            kernel_xml::parse(&xml).map_err(|e| FrtError::MetadataParse(e.to_string()))?;
        // The XML <platform name="..."> attribute may be truncated in some
        // xclbin versions. The binary header has a 64-byte m_platformVBNV
        // field at offset 352 that always contains the full identifier.
        // Only override if the header VBNV is longer (more complete) than
        // what we got from XML.
        if let Some(vbnv) = extract_platform_vbnv(bytes) {
            if vbnv.len() > meta.platform.len() {
                meta.platform = vbnv;
            }
        }
        bootstrap_emulation_env_once(meta.target, &meta.platform)?;
        let api = api()?;

        let (device, uuid) = load_xclbin(api, xclbin_path)?;
        let ring_args = frt_cosim::metadata::ring_args(&meta.args);
        let (kernel, run) =
            api.kernel_run(&device, &uuid, &meta.top_name, !ring_args.is_empty())?;
        let mut this = Self {
            args: Vec::new(),
            api,
            device,
            kernel: Arc::new(kernel),
            run,
            graph: None,
            scalars: Scalars::new(),
            buffers: HashMap::new(),
            rings: Vec::with_capacity(ring_args.len()),
            readback_scheduled: false,
            execution_state: ExecutionState::Idle,
        };
        let mut hidden = HashSet::new();
        for arg in &meta.args {
            let Some(&registers) = ring_args.get(&arg.id) else {
                continue;
            };
            hidden.extend(registers.map(|reg| reg.id));
            let ring = XrtRing::open(api, &this.device, &this.kernel, &this.run, arg, registers)?;
            this.rings.push(ring);
        }
        this.args = meta.args;
        this.args.retain(|arg| !hidden.contains(&arg.id));
        if let Some(graph) = parse_aie_graph(bytes)? {
            let control = if meta.aie_pl_control {
                Control::Pl(PlControl::open(api, &this.device, &uuid)?)
            } else {
                Control::Native {
                    handle: api.open_graph(&this.device, &uuid, &graph.name)?,
                    has_run: false,
                }
            };
            this.graph = Some(Graph {
                control,
                meta: graph,
            });
        }
        Ok(this)
    }

    fn ring(&self, index: u32) -> Option<&XrtRing> {
        let at = self
            .rings
            .binary_search_by_key(&index, XrtRing::index)
            .ok()?;
        self.rings.get(at)
    }

    /// Start the graph with the same scalar bindings the PL kernel sees.
    fn start_graph(&mut self) -> Result<()> {
        let Some(graph) = &mut self.graph else {
            return Ok(());
        };
        let (handle, has_run) = match &mut graph.control {
            Control::Pl(control) => {
                return control.execute(
                    &pl_control::start(&graph.meta, &self.scalars)?,
                    graph.meta.run_forever,
                )
            }
            Control::Native { handle, has_run } => (handle.raw(), has_run),
        };
        if graph.meta.run_forever && *has_run {
            // SAFETY: live graph handle.
            let rc = unsafe { (self.api.graph_reset)(handle) };
            check(rc, "reset the AI Engine graph")?;
        }
        update_rtps(self.api, handle, &graph.meta.rtps, &self.scalars)?;
        let iterations = if graph.meta.run_forever { -1 } else { 1 };
        // SAFETY: live graph handle.
        let rc = unsafe { (self.api.graph_run)(handle, iterations) };
        check(rc, "run the AI Engine graph")?;
        *has_run = true;
        Ok(())
    }

    /// A failed or cancelled PL run may leave a native graph blocked on
    /// input. Reset immediately in that case. Otherwise wait for completion
    /// (one cycle stops a run-forever graph). PL control always disables
    /// the cores and handles any reset on the next launch.
    fn stop_graph(&self, completed: bool) -> Result<()> {
        let Some(graph) = &self.graph else {
            return Ok(());
        };
        match &graph.control {
            Control::Pl(control) => control.execute(&pl_control::stop(&graph.meta)?, false),
            Control::Native { handle, .. } if completed => {
                let cycles = u64::from(graph.meta.run_forever);
                // SAFETY: live graph handle.
                let rc = unsafe { (self.api.graph_wait)(handle.raw(), cycles) };
                check(rc, "wait for the AI Engine graph")
            }
            Control::Native { handle, .. } => {
                // SAFETY: live graph handle.
                let rc = unsafe { (self.api.graph_reset)(handle.raw()) };
                check(rc, "reset the AI Engine graph after a kernel failure")
            }
        }
    }

    /// Observe the PL and host transfers together. Retire the graph and
    /// latch the duration once, whether the host polls or waits.
    fn advance(&mut self, wait: bool) -> Result<bool> {
        let ExecutionState::Running(start) = self.execution_state else {
            return Ok(matches!(self.execution_state, ExecutionState::Finished(_)));
        };
        let Some(state) = rings::run_status(self.api, self.run.raw(), &mut self.rings, wait)?
        else {
            return Ok(false);
        };
        self.execution_state = ExecutionState::Finished(elapsed_ns(start));
        let completed = state == RUN_COMPLETED;
        self.stop_graph(completed)?;
        if !completed {
            return Err(FrtError::Xrt(format!(
                "the kernel run failed in state {state}"
            )));
        }
        Ok(true)
    }

    /// Copies every buffer the kernel writes back to the host.
    fn copy_back(&self) -> Result<()> {
        for (index, binding) in &self.buffers {
            let Some((ptr, bytes)) = binding.host.download() else {
                continue;
            };
            // SAFETY: live buffer handle of `bytes` bytes.
            let rc = unsafe { (self.api.bo_sync)(binding.bo.raw(), SYNC_FROM_DEVICE, bytes, 0) };
            check(rc, format_args!("read argument {index} from the device"))?;
            if binding.staged {
                // SAFETY: `ptr` holds `bytes` writable bytes.
                let rc = unsafe { (self.api.bo_read)(binding.bo.raw(), ptr.cast(), bytes, 0) };
                check(rc, format_args!("unstage argument {index}"))?;
            }
        }
        Ok(())
    }
}

/// A scalar as XRT's variadic `xrtRunSetArg` reads it: by the argument's
/// type in the xclbin (`int` and `uint` as a 32-bit word, `float` and
/// `double` as a `double`), else by its size (4 bytes as a 32-bit word,
/// anything up to 8 bytes as a `size_t`). `int` and `unsigned int` share
/// one variadic slot, so a 32-bit word passes either.
#[derive(Debug, Clone, Copy, PartialEq)]
enum VaScalar {
    U32(u32),
    U64(u64),
    Double(f64),
}

fn va_scalar(id: u32, host_type: &str, width: u32, bytes: [u8; 8]) -> Result<VaScalar> {
    let word = u64::from_le_bytes(bytes);
    let low = word as u32;
    Ok(match host_type {
        "int" | "uint" => VaScalar::U32(low),
        "float" => VaScalar::Double(f64::from(f32::from_bits(low))),
        "double" => VaScalar::Double(f64::from_bits(word)),
        _ => match width.div_ceil(8) {
            4 => VaScalar::U32(low),
            n if n <= 8 => VaScalar::U64(word),
            n => {
                return Err(FrtError::Xrt(format!(
                    "scalar argument {id} is {n} bytes wide; XRT passes scalars of at \
                     most 8 bytes"
                )))
            }
        },
    })
}

/// One-shot process-env bootstrap for XRT emulation.
///
/// XRT configures itself from the process environment
/// (`XCL_EMULATION_MODE`, `EMCONFIG_PATH`, …) — there is no API
/// alternative, so the `setenv` calls themselves cannot go away. What
/// can be bounded is *when* they happen: everything is written exactly
/// once per process, before the first XRT device is opened, and never
/// again — so once XRT's own worker threads (or the caller's) are
/// running, no thread mutates the environment under them. Concurrent
/// first-time opens on several threads serialize on the `OnceLock`;
/// later opens (whatever their xclbin's mode) reuse the first
/// bootstrap's outcome.
pub(super) fn bootstrap_emulation_env_once(target: XclbinTarget, platform: &str) -> Result<()> {
    static BOOTSTRAP: std::sync::OnceLock<std::result::Result<(), String>> =
        std::sync::OnceLock::new();
    BOOTSTRAP
        .get_or_init(|| {
            apply_emulation_mode_env(target);
            ensure_xrt_emulation_bootstrap(platform).map_err(|e| e.to_string())
        })
        .clone()
        .map_err(FrtError::MetadataParse)
}

/// The `XCL_EMULATION_MODE` value an xclbin of this mode asks for, or `None`
/// when it runs on real hardware and wants the variable left alone.
fn emulation_mode_env_value(target: XclbinTarget) -> Option<&'static str> {
    match target {
        XclbinTarget::HwEmu => Some("hw_emu"),
        XclbinTarget::SwEmu => Some("sw_emu"),
        XclbinTarget::Flat => None,
    }
}

fn apply_emulation_mode_env(target: XclbinTarget) {
    if std::env::var_os("XCL_EMULATION_MODE").is_some() {
        return;
    }
    if let Some(value) = emulation_mode_env_value(target) {
        std::env::set_var("XCL_EMULATION_MODE", value);
    }
}

fn ensure_xrt_emulation_bootstrap(platform: &str) -> Result<()> {
    if std::env::var_os("XCL_EMULATION_MODE").is_none() {
        return Ok(());
    }

    // Preserve parent environment and overlay Xilinx toolchain settings.
    for (k, v) in xilinx_environ() {
        std::env::set_var(k, v);
    }

    // SAFETY: geteuid() is always safe to call; it has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let user = current_username().unwrap_or_else(|| uid.to_string());
    std::env::set_var("USER", user);

    let tmp_root = std::env::var("TMPDIR").unwrap_or_else(|_| "/tmp".to_owned());
    let frt_tmp = PathBuf::from(tmp_root).join(format!(".frt.{uid}"));
    std::fs::create_dir_all(&frt_tmp)?;
    if std::env::var_os("SDACCEL_EM_RUN_DIR").is_none() {
        std::env::set_var("SDACCEL_EM_RUN_DIR", &frt_tmp);
    }

    // Versal guests use the platform's QEMU configuration, not an Alveo
    // host-side emconfig.json or the emconfigutil installed on that host.
    if cfg!(target_arch = "aarch64") {
        return Ok(());
    }

    let emconfig_dir = if let Some(path) = env_non_empty("EMCONFIG_PATH") {
        PathBuf::from(path)
    } else {
        let p = frt_tmp.join(format!("emconfig.{platform}"));
        std::env::set_var("EMCONFIG_PATH", &p);
        p
    };

    if platform.is_empty() || emconfig_ready(&emconfig_dir, platform) {
        return Ok(());
    }

    std::fs::create_dir_all(&emconfig_dir)?;
    let status = Command::new("emconfigutil")
        .arg("--platform")
        .arg(platform)
        .arg("--od")
        .arg(&emconfig_dir)
        .status()?;
    if !status.success() {
        return Err(FrtError::MetadataParse(format!(
            "emconfigutil failed for platform '{platform}' with status {status}"
        )));
    }
    if !emconfig_ready(&emconfig_dir, platform) {
        return Err(FrtError::MetadataParse(format!(
            "emconfigutil did not produce a valid emconfig.json for '{platform}'"
        )));
    }
    Ok(())
}

fn emconfig_ready(dir: &Path, platform: &str) -> bool {
    let path = dir.join("emconfig.json");
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    let Some(boards) = v
        .get("Platform")
        .and_then(|x| x.get("Boards"))
        .and_then(|x| x.as_array())
    else {
        return false;
    };
    for board in boards {
        let Some(devices) = board.get("Devices").and_then(|x| x.as_array()) else {
            continue;
        };
        for dev in devices {
            if dev
                .get("Name")
                .and_then(|x| x.as_str())
                .is_some_and(|name| name == platform)
            {
                return true;
            }
        }
    }
    false
}

impl Device for XrtDevice {
    fn set_scalar_arg(&mut self, index: u32, value: &[u8]) -> Result<()> {
        let width = scalar_width(&self.args, index)?;
        // Keep only the low word. va_scalar still checks the full declared
        // size at launch, in argument order.
        let bytes = normalized_scalar_bytes(width.min(u64::BITS), Some(value));
        self.scalars.insert(index, scalar_word(&bytes));
        Ok(())
    }

    fn set_buffer_arg(&mut self, index: u32, host: HostBuffer) -> Result<()> {
        self.execution_state
            .ensure_not_running("change a buffer", "XRT")?;
        mmap_name(&self.args, index, self.ring(index).is_some())?;
        let (ptr, bytes) = host.raw_parts();
        let arg = c_int::try_from(index)
            .map_err(|e| FrtError::Xrt(format!("argument index {index}: {e}")))?;
        // SAFETY: live kernel handle.
        let group = unsafe { (self.api.kernel_arg_group_id)(self.kernel.raw(), arg) };
        let group = u32::try_from(group)
            .map_err(|e| FrtError::Xrt(format!("argument {index} has no memory bank: {e}")))?;
        // The embedded ZOCL driver needs one physically contiguous range.
        // An aligned host allocation only guarantees that for one page.
        let staged = !ptr.addr().is_multiple_of(USER_PTR_ALIGNMENT)
            || (cfg!(target_arch = "aarch64") && bytes > USER_PTR_ALIGNMENT);
        let bo = if bytes == 0 {
            // No transfer touches it (see `write_to_device`).
            // SAFETY: live device handle.
            unsafe { (self.api.bo_alloc)(self.device.raw(), PLACEHOLDER_BYTES, 0, group) }
        } else if staged {
            // SAFETY: live device handle.
            unsafe { (self.api.bo_alloc)(self.device.raw(), bytes, 0, group) }
        } else {
            // SAFETY: live device; `ptr` holds `bytes` bytes that outlive the
            // run.
            unsafe {
                (self.api.bo_alloc_user_ptr)(
                    self.device.raw(),
                    ptr.cast::<c_void>(),
                    bytes,
                    0,
                    group,
                )
            }
        };
        // SAFETY: a fresh XRT buffer owned until replaced or the run closes.
        let bo = unsafe {
            Owned::new(
                bo,
                self.api.bo_free,
                format_args!("allocate the buffer of argument {index}"),
            )
        }?;
        // Bind now rather than in `exec`: XRT derives the buffer's bank from
        // the argument it is bound to, and `write_to_device` runs first.
        // SAFETY: live run and buffer handles; a buffer argument reads a
        // buffer handle.
        let rc = unsafe { (self.api.run_set_arg)(self.run.raw(), arg, bo.raw()) };
        check(rc, format_args!("bind argument {index}"))?;
        self.buffers
            .insert(index, BufferBinding { host, bo, staged });
        Ok(())
    }

    fn set_stream_arg(&mut self, index: u32, shm_path: &str) -> Result<()> {
        let ring = self.ring(index).ok_or_else(|| {
            FrtError::MetadataParse(format!(
                "XRT requires a top-level frame ring for stream argument {index}"
            ))
        })?;
        ring.bind(shm_path);
        Ok(())
    }

    fn write_to_device(&mut self) -> Result<()> {
        self.execution_state
            .ensure_not_running("upload buffers", "XRT")?;
        for (index, binding) in &self.buffers {
            let Some((ptr, bytes)) = binding.host.upload() else {
                continue;
            };
            if binding.staged {
                // SAFETY: `ptr` holds `bytes` bytes; live buffer handle.
                let rc = unsafe { (self.api.bo_write)(binding.bo.raw(), ptr.cast(), bytes, 0) };
                check(rc, format_args!("stage argument {index}"))?;
            }
            // SAFETY: live buffer handle of `bytes` bytes.
            let rc = unsafe { (self.api.bo_sync)(binding.bo.raw(), SYNC_TO_DEVICE, bytes, 0) };
            check(rc, format_args!("write argument {index} to the device"))?;
        }
        Ok(())
    }

    fn read_from_device(&mut self) -> Result<()> {
        if matches!(self.execution_state, ExecutionState::Running(_)) {
            // The host's stream tasks run alongside the kernel until it is
            // done; `finish` copies back then.
            self.readback_scheduled = true;
            return Ok(());
        }
        self.copy_back()
    }

    fn exec(&mut self) -> Result<()> {
        self.execution_state
            .ensure_not_running("start the kernel again", "XRT")?;
        for arg in &self.args {
            match arg.kind {
                ArgKind::Scalar { width } => {
                    // Missing scalars default to zero, including on the graph.
                    let bytes = *self.scalars.entry(arg.id).or_default();
                    let index = c_int::try_from(arg.id)
                        .map_err(|e| FrtError::Xrt(format!("argument index {}: {e}", arg.id)))?;
                    // Each value has the type XRT reads for this argument
                    // (see `va_scalar`).
                    let rc = match va_scalar(arg.id, &arg.host_type, width, bytes)? {
                        // SAFETY: live run handle; XRT reads a 32-bit word.
                        VaScalar::U32(v) => unsafe {
                            (self.api.run_set_arg)(self.run.raw(), index, v)
                        },
                        // SAFETY: live run handle; XRT reads a `size_t`.
                        VaScalar::U64(v) => unsafe {
                            (self.api.run_set_arg)(self.run.raw(), index, v)
                        },
                        // SAFETY: live run handle; XRT reads a `double`.
                        VaScalar::Double(v) => unsafe {
                            (self.api.run_set_arg)(self.run.raw(), index, v)
                        },
                    };
                    check(rc, format_args!("set scalar argument {}", arg.id))?;
                }
                ArgKind::Mmap { .. } => {
                    // Already bound by `set_buffer_arg` or `set_stream_arg`;
                    // only its presence still needs checking here.
                    let bound = self.buffers.contains_key(&arg.id)
                        || self.ring(arg.id).is_some_and(XrtRing::is_bound);
                    if !bound {
                        return Err(FrtError::MetadataParse(format!(
                            "missing mmap arg binding for id {}",
                            arg.id
                        )));
                    }
                }
                // Wired inside the device (an AI Engine PLIO, say).
                ArgKind::Stream { .. } => {}
            }
        }
        // The graph runs first: it consumes the PL kernel's streams.
        let started = self
            .start_graph()
            .and_then(|()| rings::start_run(self.api, self.run.raw(), &self.rings));
        if let Err(error) = started {
            self.stop_graph(false)?;
            return Err(error);
        }
        // The new kernel run has no readback request of its own yet.
        self.readback_scheduled = false;
        self.execution_state = ExecutionState::Running(Instant::now());
        for ring in &mut self.rings {
            ring.start()?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.advance(true)?;
        if std::mem::take(&mut self.readback_scheduled) {
            self.copy_back()?;
        }
        Ok(())
    }

    fn kill(&mut self) -> Result<()> {
        self.execution_state = ExecutionState::Finished(self.compute_ns());
        self.stop_graph(false)
    }

    fn is_finished(&mut self) -> Result<bool> {
        self.advance(false)
    }

    fn compute_ns(&self) -> u64 {
        self.execution_state.compute_ns()
    }
}

fn current_username() -> Option<String> {
    #[cfg(unix)]
    {
        // SAFETY: geteuid() has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let mut pwd = std::mem::MaybeUninit::<libc::passwd>::zeroed();
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let mut buf = vec![0u8; 1024];

        loop {
            // SAFETY: getpwuid_r is called with a properly-sized buffer,
            // a zeroed MaybeUninit<passwd>, and a valid result pointer.
            // The buffer is resized on ERANGE and retried.
            let rc = unsafe {
                libc::getpwuid_r(
                    uid,
                    pwd.as_mut_ptr(),
                    buf.as_mut_ptr().cast::<libc::c_char>(),
                    buf.len(),
                    &raw mut result,
                )
            };
            if rc == 0 {
                if result.is_null() {
                    break;
                }
                // SAFETY: getpwuid_r returned 0 with a non-null result,
                // so pwd is fully initialized and pw_name (if non-null)
                // points to a NUL-terminated string inside buf.
                let pwd = unsafe { pwd.assume_init() };
                if pwd.pw_name.is_null() {
                    break;
                }
                // SAFETY: pw_name is non-null (checked above) and points
                // to a NUL-terminated string within buf.
                let name = unsafe { CStr::from_ptr(pwd.pw_name) };
                return name.to_str().ok().map(std::borrow::ToOwned::to_owned);
            }
            if rc == libc::ERANGE {
                buf.resize(buf.len().saturating_mul(2).max(1024), 0);
                continue;
            }
            break;
        }
    }

    env_non_empty("USER")
}

#[cfg(test)]
mod tests {
    use super::{emulation_mode_env_value, va_scalar, VaScalar};
    use frt_cosim::metadata::kernel_xml::XclbinTarget;

    /// An empty `std::vector` passed as an mmap: the kernel's argument
    /// gets a placeholder buffer, and nothing moves to or from it.
    #[test]
    fn a_zero_length_buffer_binds_a_placeholder_no_transfer_touches() {
        use crate::device::{BufferAccess, Device, ExecutionState, HostBuffer};
        use crate::xrt::fake::{Fake, API};
        use frt_cosim::metadata::{ArgKind, ArgSpec};

        let mut output = 0u8;
        let fake = Fake::leak();
        let parent = fake.device();
        let (kernel, run) = API
            .kernel_run(&parent, &[0; 16], "test", false)
            .expect("kernel");
        let mut device = super::XrtDevice {
            args: vec![ArgSpec::new(
                0,
                "a".into(),
                ArgKind::Mmap {
                    data_width: 32,
                    addr_width: 64,
                },
            )],
            api: &API,
            device: parent,
            kernel: std::sync::Arc::new(kernel),
            run,
            graph: None,
            scalars: super::Scalars::new(),
            buffers: std::collections::HashMap::new(),
            rings: Vec::new(),
            readback_scheduled: false,
            execution_state: ExecutionState::Idle,
        };
        // Invalid slots must fail before the first driver call.
        device
            .set_scalar_arg(0, &[1])
            .expect_err("buffer as scalar");
        assert!(device.scalars.is_empty());
        let empty = || {
            // SAFETY: empty storage is never dereferenced.
            unsafe { HostBuffer::from_raw_parts(std::ptr::null_mut(), 0, BufferAccess::ReadWrite) }
                .expect("empty buffer")
        };
        device
            .set_buffer_arg(1, empty())
            .expect_err("unknown argument");
        assert!(fake.calls().is_empty());
        device
            .set_buffer_arg(0, empty())
            .expect("bind an empty buffer");
        device.write_to_device().expect("upload");
        device.exec().expect("exec");
        // A second launch must not overwrite the run or release its buffer.
        let launched = fake.calls();
        device.exec().expect_err("overlapping launch");
        device.set_buffer_arg(0, empty()).expect_err("live buffer");
        device.write_to_device().expect_err("live upload");
        assert_eq!(fake.calls(), launched);
        device.read_from_device().expect("schedule readback");
        device.finish().expect("finish");
        device.exec().expect("next launch");
        assert_eq!(device.compute_ns(), 0);
        assert!(device.is_finished().expect("poll"));
        device.finish().expect("finish after poll");
        let calls = fake.calls();
        assert!(calls.contains(&"bo_alloc 4096".to_owned()), "{calls:?}");
        for transfer in ["bo_alloc_user_ptr", "bo_write", "bo_read", "bo_sync"] {
            assert_eq!(fake.count(transfer), 0, "{calls:?}");
        }

        // A deferred read of the empty argument cannot copy its replacement
        // when the host relaunches after polling instead of calling finish.
        device.exec().expect("launch empty buffer");
        device.read_from_device().expect("schedule empty read");
        assert!(device.is_finished().expect("poll"));
        // SAFETY: the byte outlives the device and is idle during transfers.
        let buffer =
            unsafe { HostBuffer::from_raw_parts(&raw mut output, 1, BufferAccess::WriteOnly) }
                .expect("output buffer");
        device.set_buffer_arg(0, buffer).expect("replace buffer");
        device.exec().expect("launch replacement");
        device.finish().expect("finish without readback");
        assert_eq!(fake.count("bo_sync"), 0, "{:?}", fake.calls());
    }

    #[test]
    fn only_emulation_xclbins_ask_for_an_emulation_mode() {
        assert_eq!(
            emulation_mode_env_value(XclbinTarget::HwEmu),
            Some("hw_emu")
        );
        assert_eq!(
            emulation_mode_env_value(XclbinTarget::SwEmu),
            Some("sw_emu")
        );
        assert_eq!(emulation_mode_env_value(XclbinTarget::Flat), None);
    }

    /// `xrtRunSetArg` is variadic and reads each scalar by the type the
    /// xclbin gives it; a value passed as anything else is garbage.
    #[test]
    fn scalars_take_the_variadic_type_xrt_reads() {
        let convert = |ty: &str, bytes: &[u8]| {
            va_scalar(0, ty, bytes.len() as u32 * 8, super::scalar_word(bytes)).unwrap()
        };
        assert_eq!(
            convert("float", &1.5f32.to_le_bytes()),
            VaScalar::Double(1.5)
        );
        assert_eq!(
            convert("int", &(-3i32).to_le_bytes()),
            VaScalar::U32((-3i32).cast_unsigned())
        );
        assert_eq!(convert("uint", &[7, 0, 0, 0]), VaScalar::U32(7));
        assert_eq!(convert("uint64_t", &5u64.to_le_bytes()), VaScalar::U64(5));
        assert_eq!(convert("unsigned int", &[9, 0, 0, 0]), VaScalar::U32(9));
        assert_eq!(convert("uint16_t", &[1, 2]), VaScalar::U64(0x201));
        assert!(va_scalar(4, "ap_uint<128>", 128, [0; 8])
            .unwrap_err()
            .to_string()
            .contains("argument 4 is 16 bytes"));
    }
}
