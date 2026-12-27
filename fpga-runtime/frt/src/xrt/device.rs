use super::api::{
    api, arg_index, check, Api, Kernel, NativeGraph, Owned, RUN_COMPLETED, SYNC_FROM_DEVICE,
    SYNC_TO_DEVICE,
};
use super::metadata::{
    extract_embedded_xml, extract_platform_vbnv, parse_aie_graph, AieGraph, AieRtp, Scalars,
};
use super::pl_control::PlControl;
use super::rings::{self, Check, XrtRing};
use crate::device::{mmap_name, scalar_width, Device, ExecutionState, HostBuffer};
use crate::error::{FrtError, Result};
use crate::host_frames::FrameQueue;
use frt_cosim::metadata::kernel_xml::{self, XclbinTarget};
use frt_cosim::metadata::{normalized_scalar_bytes, scalar_word, ArgKind, ArgSpec};
use frt_cosim::runner::environ::xilinx_environ;
use frt_shm::env_non_empty;
use std::collections::HashMap;
use std::ffi::{c_int, CStr, CString};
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

enum Control {
    Native(NativeGraph),
    Pl(PlControl),
}

struct Graph {
    control: Control,
    meta: AieGraph,
    /// PL restarts reuse the checked tile assignment. A native
    /// run-forever graph needs a reset after its first launch.
    has_run: bool,
}

/// XRT's user-pointer buffers must start on a 4 KiB boundary.
const USER_PTR_ALIGNMENT: usize = 4096;

pub struct XrtDevice {
    /// Kernel arguments in ID order, excluding registers owned by the rings.
    args: Vec<ArgSpec>,
    // Fields drop in declaration order. Close the run before its buffers,
    // then join the ring pumps before closing the kernel and device.
    graph: Option<Graph>,
    run: Owned,
    scalars: Scalars,
    buffers: HashMap<u32, BufferBinding>,
    /// The top's frame arguments in device memory (see `rings`).
    rings: Vec<XrtRing>,
    kernel: Arc<Kernel>,
    execution_state: ExecutionState,
    /// A failed or killed run can finish on the host while a hardware
    /// command or an output pump still owns its bindings.
    unconfirmed: bool,
}

/// Sets each runtime parameter of the graph to the low bytes of the scalar
/// argument it carries (`values`, by argument index).
pub(super) fn update_rtps(graph: &NativeGraph, rtps: &[AieRtp], values: &Scalars) -> Result<()> {
    for rtp in rtps {
        let value = rtp.scalar_value(values)?;
        let alias = CString::new(rtp.alias.as_str())
            .map_err(|e| FrtError::Xrt(format!("runtime parameter name: {e}")))?;
        let rc = graph.update(&alias, value);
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
    let bdf = env_non_empty(frt_shm::env::FRT_XOCL_BDF)
        .map(|value| {
            CString::new(value.as_str())
                .map_err(|e| FrtError::Xrt(format!("invalid device BDF `{value}`: {e}")))
        })
        .transpose()?;
    let path = CString::new(xclbin_path.to_string_lossy().into_owned())
        .map_err(|e| FrtError::Xrt(format!("xclbin path: {e}")))?;
    let mut last_rc = 0;
    for index in 0..64 {
        let device = if let Some(bdf) = &bdf {
            // SAFETY: a valid C string.
            unsafe { (api.device_open_by_bdf)(bdf.as_ptr()) }
        } else {
            // SAFETY: plain index argument.
            unsafe { (api.device_open)(index) }
        };
        // A missing first device is an open failure. After a refusal,
        // the end of the list and the scan limit report the last code.
        if index != 0 && device.is_null() {
            break;
        }
        // SAFETY: newly opened device. A rejected candidate closes before retry.
        let device = unsafe { Owned::new(device, api.device_close, "open a device") }?;
        // SAFETY: live device handle and a valid C string.
        last_rc = unsafe { (api.device_load_xclbin_file)(device.raw(), path.as_ptr()) };
        if last_rc == 0 {
            let mut uuid = [0u8; 16];
            // SAFETY: XRT writes the 16-byte xclbin UUID.
            let rc = unsafe { (api.device_get_xclbin_uuid)(device.raw(), uuid.as_mut_ptr()) };
            check(rc, "read the xclbin UUID")?;
            return Ok((Arc::new(device), uuid));
        }
        if bdf.is_some() {
            return Err(FrtError::Xrt(format!(
                "cannot load the xclbin on the requested device (XRT returned {last_rc})"
            )));
        }
    }
    Err(FrtError::Xrt(format!(
        "cannot load the xclbin on any available device (last XRT returned {last_rc})"
    )))
}

impl XrtDevice {
    pub fn open(xclbin_path: &Path, bytes: &[u8]) -> Result<Self> {
        let meta = kernel_xml::parse(extract_embedded_xml(bytes)?)
            .map_err(|e| FrtError::MetadataParse(e.to_string()))?;
        // Some xclbin versions truncate the XML name. Use the binary
        // header only when it supplies a longer platform identifier.
        let platform = extract_platform_vbnv(bytes)
            .filter(|vbnv| vbnv.len() > meta.platform.len())
            .unwrap_or(&meta.platform);
        bootstrap_emulation_env_once(meta.target, platform)?;
        let api = api()?;

        let (device, uuid) = load_xclbin(api, xclbin_path)?;
        let ring_args = frt_cosim::metadata::ring_args(&meta.args);
        let (kernel, run) =
            api.kernel_run(&device, &uuid, &meta.top_name, !ring_args.is_empty())?;
        let mut this = Self {
            args: Vec::new(),
            kernel: Arc::new(kernel),
            run,
            graph: None,
            scalars: Scalars::new(),
            buffers: HashMap::new(),
            rings: Vec::with_capacity(ring_args.len()),
            execution_state: ExecutionState::Idle,
            unconfirmed: false,
        };
        let mut user_args = meta.args.len();
        for arg in &meta.args {
            let Some(&registers) = ring_args.get(&arg.id) else {
                continue;
            };
            user_args -= registers.len();
            let ring = XrtRing::open(&this.kernel, &this.run, arg, registers)?;
            this.rings.push(ring);
        }
        this.args = meta.args;
        this.args.truncate(user_args);
        if let Some(graph) = parse_aie_graph(bytes)? {
            let control = if meta.aie_pl_control {
                Control::Pl(PlControl::open(api, &device, &uuid)?)
            } else {
                Control::Native(api.open_graph(device, &uuid, graph.name())?)
            };
            this.graph = Some(Graph {
                control,
                meta: graph,
                has_run: false,
            });
        }
        Ok(this)
    }

    fn ring(&self, index: u32) -> Option<&FrameQueue> {
        let at = self
            .rings
            .binary_search_by_key(&index, |ring| ring.pump.layout.index)
            .ok()?;
        Some(&self.rings[at].pump.frames)
    }

    /// Start the graph with the same scalar bindings the PL kernel sees.
    fn start_graph(&mut self) -> Result<()> {
        let Some(graph) = &mut self.graph else {
            return Ok(());
        };
        let meta = &graph.meta;
        match &graph.control {
            Control::Native(handle) => {
                if meta.run_forever && graph.has_run {
                    check(handle.reset(), "reset the AI Engine graph")?;
                }
                update_rtps(handle, &meta.rtps, &self.scalars)?;
                let iterations = if meta.run_forever { -1 } else { 1 };
                check(handle.run(iterations), "run the AI Engine graph")?;
            }
            Control::Pl(control) => {
                if !graph.has_run {
                    super::pl_control::validate(meta)?;
                }
                control.execute(meta, Some(&self.scalars))?;
            }
        }
        graph.has_run = true;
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
            Control::Pl(control) => control.execute(&graph.meta, None),
            Control::Native(handle) if completed => {
                let cycles = u64::from(graph.meta.run_forever);
                check(handle.wait(cycles), "wait for the AI Engine graph")
            }
            Control::Native(handle) => check(
                handle.reset(),
                "reset the AI Engine graph after a kernel failure",
            ),
        }
    }

    fn status(&mut self, check: Check) -> Result<Option<c_int>> {
        rings::run_status(self.kernel.api(), self.run.raw(), &mut self.rings, check)
    }

    fn check_reuse(&mut self, action: &'static str) -> Result<()> {
        self.execution_state.ensure_not_running(action, "XRT")?;
        if self.unconfirmed {
            if self.status(Check::Retire)?.is_none() {
                return Err(FrtError::Busy {
                    action,
                    kernel: "XRT",
                });
            }
            self.unconfirmed = false;
        }
        Ok(())
    }

    fn end_run(&mut self, elapsed: u64, completed: bool) -> Result<()> {
        if !completed && matches!(self.execution_state, ExecutionState::Running(_)) {
            self.unconfirmed = true;
            self.schedule_readback(false);
        }
        self.execution_state = ExecutionState::Finished(elapsed);
        self.stop_graph(completed)
    }

    /// Observe the PL and host transfers together. Retire the graph and
    /// latch the duration once, whether the host polls or waits.
    fn advance(&mut self, mode: Check) -> Result<bool> {
        let ExecutionState::Running(start) = self.execution_state else {
            return Ok(matches!(self.execution_state, ExecutionState::Finished(_)));
        };
        let Some(state) = self.status(mode)? else {
            return Ok(false);
        };
        let completed = state == RUN_COMPLETED;
        self.end_run(elapsed_ns(start), completed)?;
        if !completed {
            return Err(FrtError::Xrt(format!(
                "the kernel run failed in state {state}"
            )));
        }
        Ok(true)
    }

    fn schedule_readback(&mut self, pending: bool) {
        for binding in self.buffers.values_mut() {
            binding.host.readback = pending;
        }
    }

    fn copy_back(&self, deferred: bool) -> Result<()> {
        let api = self.kernel.api();
        for (index, binding) in &self.buffers {
            if deferred && !binding.host.readback {
                continue;
            }
            let Some((ptr, bytes)) = binding.host.download() else {
                continue;
            };
            // SAFETY: live buffer handle of `bytes` bytes.
            let rc = unsafe { (api.bo_sync)(binding.bo.raw(), SYNC_FROM_DEVICE, bytes, 0) };
            check(rc, format_args!("read argument {index} from the device"))?;
            if binding.staged {
                // SAFETY: `ptr` holds `bytes` writable bytes.
                let rc = unsafe { (api.bo_read)(binding.bo.raw(), ptr.cast(), bytes, 0) };
                check(rc, format_args!("unstage argument {index}"))?;
            }
        }
        Ok(())
    }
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
        .get_or_init(|| configure_emulation(target, platform).map_err(|e| e.to_string()))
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

fn configure_emulation(target: XclbinTarget, platform: &str) -> Result<()> {
    if std::env::var_os("XCL_EMULATION_MODE").is_none() {
        let Some(mode) = emulation_mode_env_value(target) else {
            return Ok(());
        };
        std::env::set_var("XCL_EMULATION_MODE", mode);
    }

    // Preserve parent environment and overlay Xilinx toolchain settings.
    for (k, v) in xilinx_environ() {
        std::env::set_var(k, v);
    }

    // SAFETY: geteuid() is always safe to call; it has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let user = current_username(uid).unwrap_or_else(|| uid.to_string());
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
    v["Platform"]["Boards"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|board| board["Devices"].as_array().into_iter().flatten())
        .any(|device| device["Name"].as_str() == Some(platform))
}

impl Device for XrtDevice {
    fn set_scalar_arg(&mut self, index: u32, value: &[u8]) -> Result<()> {
        let width = scalar_width(&self.args, index)?;
        // Check the full width at launch, in argument order.
        let bytes = normalized_scalar_bytes(width.min(u64::BITS), Some(value));
        self.scalars.insert(index, scalar_word(&bytes));
        Ok(())
    }

    fn set_buffer_arg(&mut self, index: u32, host: HostBuffer) -> Result<()> {
        self.check_reuse("change a buffer")?;
        mmap_name(&self.args, index, |arg| self.ring(arg.id).is_some())?;
        let (ptr, bytes) = host.raw_parts();
        let kernel = &self.kernel;
        let api = kernel.api();
        let device = kernel.device().raw();
        let arg = arg_index(index)?;
        let group = kernel.group(arg, format_args!("argument {index} has no memory bank"))?;
        // The embedded ZOCL driver needs one physically contiguous range.
        // An aligned host allocation only guarantees that for one page.
        let staged = !ptr.addr().is_multiple_of(USER_PTR_ALIGNMENT)
            || (cfg!(target_arch = "aarch64") && bytes > USER_PTR_ALIGNMENT);
        let bo = if bytes == 0 || staged {
            // SAFETY: live device handle.
            unsafe { (api.bo_alloc)(device, host.allocation_bytes(), 0, group) }
        } else {
            // SAFETY: live device; `ptr` holds `bytes` bytes that outlive the run.
            unsafe { (api.bo_alloc_user_ptr)(device, ptr.cast(), bytes, 0, group) }
        };
        let action = format_args!("allocate the buffer of argument {index}");
        // SAFETY: a fresh XRT buffer owned until replaced or the run closes.
        let bo = unsafe { Owned::new(bo, api.bo_free, action) }?;
        // Bind now rather than in `exec`: XRT derives the buffer's bank from
        // the argument it is bound to, and `write_to_device` runs first.
        let rc = kernel.bind_buffer(&self.run, arg, &bo);
        check(rc, format_args!("bind argument {index}"))?;
        self.buffers
            .insert(index, BufferBinding { host, bo, staged });
        Ok(())
    }

    fn set_stream_arg(&mut self, index: u32, shm_path: &str) -> Result<()> {
        // The pump can be partway through draining a frame to this queue.
        self.check_reuse("change a stream binding")?;
        let ring = self.ring(index).ok_or_else(|| {
            FrtError::MetadataParse(format!(
                "XRT requires a top-level frame ring for stream argument {index}"
            ))
        })?;
        ring.bind(shm_path);
        Ok(())
    }

    fn write_to_device(&mut self) -> Result<()> {
        self.check_reuse("upload buffers")?;
        let api = self.kernel.api();
        for (index, binding) in &self.buffers {
            let Some((ptr, bytes)) = binding.host.upload() else {
                continue;
            };
            if binding.staged {
                // SAFETY: `ptr` holds `bytes` bytes; live buffer handle.
                let rc = unsafe { (api.bo_write)(binding.bo.raw(), ptr.cast(), bytes, 0) };
                check(rc, format_args!("stage argument {index}"))?;
            }
            // SAFETY: live buffer handle of `bytes` bytes.
            let rc = unsafe { (api.bo_sync)(binding.bo.raw(), SYNC_TO_DEVICE, bytes, 0) };
            check(rc, format_args!("write argument {index} to the device"))?;
        }
        Ok(())
    }

    fn read_from_device(&mut self) -> Result<()> {
        if matches!(self.execution_state, ExecutionState::Running(_)) {
            // The host's stream tasks run alongside the kernel until it is
            // done; `finish` copies back then.
            self.schedule_readback(true);
            return Ok(());
        }
        self.check_reuse("download buffers")?;
        self.copy_back(false)
    }

    fn exec(&mut self) -> Result<()> {
        self.check_reuse("start the kernel again")?;
        for arg in &self.args {
            match arg.kind {
                ArgKind::Scalar { width } => {
                    let index = arg_index(arg.id)?;
                    let bytes = self.scalars.entry(arg.id).or_default();
                    let n = width.div_ceil(8);
                    if n as usize > bytes.len() {
                        return Err(FrtError::Xrt(format!(
                            "scalar argument {index} is {n} bytes wide; XRT passes scalars of at most 8 bytes"
                        )));
                    }
                    // XRT copies up to the register size from the graph's word.
                    let rc = self.kernel.bind_scalar(&self.run, index, bytes);
                    check(rc, format_args!("set scalar argument {index}"))?;
                }
                ArgKind::Mmap { .. } => {
                    // Already bound by `set_buffer_arg` or `set_stream_arg`;
                    // only its presence still needs checking here.
                    let bound = self.buffers.contains_key(&arg.id)
                        || self.ring(arg.id).is_some_and(FrameQueue::is_bound);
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
            .and_then(|()| rings::start_run(&self.kernel, &self.run, &self.rings));
        if let Err(error) = started {
            self.stop_graph(false)?;
            return Err(error);
        }
        // The new kernel run has no readback request of its own yet.
        self.schedule_readback(false);
        self.execution_state = ExecutionState::Running(Instant::now());
        for ring in &mut self.rings {
            ring.start()?;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.advance(Check::Wait)?;
        let result = self.copy_back(true);
        // A failed transfer also consumes the request for this run.
        self.schedule_readback(false);
        result
    }

    fn kill(&mut self) -> Result<()> {
        // XRT's C run interface has no PL cancellation. Stop host work
        // without waiting on a kernel that may depend on the graph.
        self.end_run(self.compute_ns(), false)
    }

    fn is_finished(&mut self) -> Result<bool> {
        self.advance(Check::Poll)
    }

    fn compute_ns(&self) -> u64 {
        self.execution_state.compute_ns()
    }
}

fn current_username(uid: libc::uid_t) -> Option<String> {
    let mut pwd = std::mem::MaybeUninit::zeroed();
    let mut result = std::ptr::null_mut();
    let mut buf = vec![0u8; 1024];
    loop {
        // SAFETY: both output pointers and the full scratch buffer stay
        // writable for this call. Retry with more space on ERANGE.
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &raw mut result,
            )
        };
        if rc == libc::ERANGE {
            buf.resize(buf.len().saturating_mul(2), 0);
            continue;
        }
        if rc != 0 || result.is_null() {
            break;
        }
        // SAFETY: a successful lookup points at the populated passwd.
        let name = unsafe { (*result).pw_name };
        if name.is_null() {
            break;
        }
        // SAFETY: pw_name is NUL-terminated and borrowed from buf.
        let name = unsafe { CStr::from_ptr(name) };
        return name.to_str().ok().map(str::to_owned);
    }
    env_non_empty("USER")
}

#[cfg(test)]
mod tests {
    use super::{emulation_mode_env_value, ArgSpec, Scalars, XrtDevice};
    use crate::device::{BufferAccess, Device, ExecutionState, HostBuffer};
    use crate::fixtures::{mmap, scalar};
    use crate::xrt::fake::{Fake, API};
    use frt_cosim::metadata::kernel_xml::XclbinTarget;

    fn fake_device(fake: &'static Fake, args: Vec<ArgSpec>) -> XrtDevice {
        let (kernel, run) = API
            .kernel_run(&fake.device(), &[0; 16], "test", false)
            .expect("kernel");
        XrtDevice {
            args,
            kernel: std::sync::Arc::new(kernel),
            run,
            graph: None,
            scalars: Scalars::new(),
            buffers: std::collections::HashMap::new(),
            rings: Vec::new(),
            execution_state: ExecutionState::Idle,
            unconfirmed: false,
        }
    }

    fn check_ring_release(failed: bool) {
        let fake = Fake::leak();
        let mut device = fake_device(fake, vec![mmap(0, "out", 8)]);
        let ring = fake.output_ring(&API).expect("open");
        fake.set_register(ring.pump.layout.kernel_frames, 1);
        device.rings.push(ring);
        // The kernel is done, but the host queue holds only half its frame.
        let queue = frt_shm::SharedMemoryQueue::create("xrt_bound", 1, 2).expect("queue");
        device
            .set_stream_arg(0, &queue.path().to_string_lossy())
            .expect("bind");
        device.exec().expect("launch");
        if failed {
            fake.set_run_state(crate::xrt::api::RUN_ERROR);
            device
                .is_finished()
                .expect_err("report the failure immediately");
        } else {
            assert!(!device.is_finished().expect("pending output"));
        }
        device.set_stream_arg(0, "next").expect_err("live stream");
        let start = std::time::Instant::now();
        while !device.rings[0]
            .pump
            .delivered()
            .expect("original queue still bound")
        {
            queue.pop_into(&mut [0; 2]);
            assert!(start.elapsed().as_secs() < 10);
            std::thread::sleep(crate::host_frames::POLL);
        }
        assert!(device.is_finished().expect("finished"));
        device.set_stream_arg(0, "next").expect("rebind after poll");
    }

    #[test]
    fn a_live_ring_keeps_its_queue_until_the_last_frame_is_delivered() {
        check_ring_release(false);
        check_ring_release(true);
    }

    #[test]
    fn host_cancellation_does_not_release_an_active_xrt_command() {
        let mut byte = 1;
        let fake = Fake::leak();
        let mut device = fake_device(fake, vec![mmap(0, "a", 8)]);
        let ptr = &raw mut byte;
        // SAFETY: the byte outlives the device and is idle during transfers.
        let output =
            || unsafe { HostBuffer::from_raw_parts(ptr, 1, BufferAccess::ReadWrite) }.unwrap();
        device.set_buffer_arg(0, output()).expect("bind");
        device.exec().expect("launch");
        device.read_from_device().expect("schedule read");
        fake.set_run_state(7); // SUBMITTED
        device.kill().expect("cancel");
        assert!(device.is_finished().expect("host stopped"));
        device.finish().expect("no cancelled readback");
        device.read_from_device().expect_err("live download");
        device.write_to_device().expect_err("live upload");
        device.set_buffer_arg(0, output()).expect_err("live buffer");
        device.exec().expect_err("live command");
        assert_eq!(fake.count("bo_free"), 0);
        assert_eq!(fake.count("bo_sync"), 0);
        fake.set_run_state(super::RUN_COMPLETED);
        device.exec().expect("reuse after retirement");
        device.finish().expect("no old readback");
        assert_eq!(fake.count("bo_sync"), 0);
    }

    /// An empty `std::vector` passed as an mmap: the kernel's argument
    /// gets a placeholder buffer, and nothing moves to or from it.
    #[test]
    fn a_zero_length_buffer_binds_a_placeholder_no_transfer_touches() {
        let mut output = 0u8;
        let fake = Fake::leak();
        let mut device = fake_device(fake, vec![mmap(0, "a", 32)]);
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

        // The pending request belongs to the empty binding.
        device.exec().expect("launch empty buffer");
        device.read_from_device().expect("schedule empty read");
        assert!(device.is_finished().expect("poll"));
        // SAFETY: the byte outlives the device and is idle during transfers.
        let buffer =
            unsafe { HostBuffer::from_raw_parts(&raw mut output, 1, BufferAccess::WriteOnly) }
                .expect("output buffer");
        device.set_buffer_arg(0, buffer).expect("replace buffer");
        device.finish().expect("skip the replacement");

        // A new run also supersedes an earlier request on the same buffer.
        device.exec().expect("launch replacement");
        device
            .read_from_device()
            .expect("schedule replacement read");
        assert!(device.is_finished().expect("poll replacement"));
        device.exec().expect("relaunch without readback");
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

    #[test]
    fn the_kernel_receives_scalar_bits_in_argument_order() {
        let fake = Fake::leak();
        let mut sample = scalar(1, "sample", 32);
        sample.host_type = "float".into();
        let args = vec![
            sample,
            scalar(2, "signed", 12),
            scalar(3, "zero", 64),
            scalar(4, "wide", 128),
        ];
        let mut device = fake_device(fake, args);
        // Promoting a float and narrowing it again can quiet a signaling NaN.
        device
            .set_scalar_arg(1, &0x7f80_0001u32.to_le_bytes())
            .unwrap();
        device.set_scalar_arg(2, &(-5i16).to_le_bytes()).unwrap();
        assert!(device
            .exec()
            .unwrap_err()
            .to_string()
            .contains("argument 4 is 16 bytes"));
        assert_eq!(
            fake.calls(),
            [
                "run_set_scalar 1 [1, 0, 128, 127, 0, 0, 0, 0]",
                "run_set_scalar 2 [251, 15, 0, 0, 0, 0, 0, 0]",
                "run_set_scalar 3 [0, 0, 0, 0, 0, 0, 0, 0]",
            ]
        );
    }
}
