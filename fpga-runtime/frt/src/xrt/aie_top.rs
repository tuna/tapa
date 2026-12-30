//! An xclbin whose top runs on the AI Engine (`tapa link` of its `.zip`):
//! there is no PL kernel, so XRT's graph API drives the graph, each scalar
//! argument is a runtime parameter, and each stream argument moves frames
//! between the host's queue and the graph over GMIO, one transfer per
//! frame. Only XRT's embedded runtime implements GMIO.
//!
//! A pump per GMIO moves its frames with one transfer in flight, since XRT
//! waits only for all of a GMIO's posted transfers, and lives as long as
//! the device. A run ends once the graph has and each output has delivered
//! the frames its writer reports in `<graph>.frames_<GMIO>`. Each output
//! then still has a transfer posted for a frame that may come next, which
//! XRT cannot cancel: the device runs the graph once more with every
//! kernel's drain flag set, which fills it with a frame the pump discards,
//! so no transfer outlives the invoke, or the process. An input frame no run
//! consumed carries to the next run, as on a stream.

use std::ffi::{c_char, CString};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use super::api::{
    api, check, gmio_api, Api, GmioApi, NativeGraph, Owned, SYNC_AIE_TO_GMIO, SYNC_FROM_DEVICE,
    SYNC_GMIO_TO_AIE, SYNC_TO_DEVICE,
};
use super::device::{bootstrap_emulation_env_once, load_xclbin, update_rtps};
use super::metadata::{
    extract_platform_vbnv, parse_aie_graph, xclbin_target, AieGraph, AieRtp, Scalars,
};
use crate::device::{Device, ExecutionState, HostBuffer};
use crate::error::{FrtError, Result};
use crate::host_frames::{FrameQueue, POLL};
use frt_cosim::metadata::scalar_word;
use frt_shm::config::StreamRoles;
use tapa_ir::aie::package::{HostStream, TopArguments};

/// The run thread owns the graph until its final XRT call. A GMIO
/// transfer can outlive even that thread and keeps only the device open.
struct Graph {
    native: NativeGraph,
    /// Set before attempting a run until XRT confirms that every tile stopped.
    unconfirmed: AtomicBool,
    /// Each output pump with its frame-count parameter, in GMIO order.
    outputs: Vec<(Arc<Pump>, CString)>,
    drains: Vec<CString>,
}

/// One GMIO frame per transfer. The host queue owns the stream name.
struct Pump {
    index: u32,
    frame_bytes: usize,
    input: bool,
    port: CString,
    frames: FrameQueue,
    /// Output frames delivered during this invocation.
    delivered: AtomicU64,
    /// An output waits for a run, delivers ordinary frames until the
    /// count is confirmed, or discards a single drain frame.
    phase: AtomicU8,
}

const IDLE: u8 = 0;
const DELIVER: u8 = 1;
const DRAIN: u8 = 2;

pub struct XrtAieTopDevice {
    gmio: &'static GmioApi,
    graph: Arc<Graph>,
    rtps: Vec<AieRtp>,
    scalars: Scalars,
    pumps: Vec<Arc<Pump>>,
    threads: Vec<JoinHandle<Result<()>>>,
    state: ExecutionState<JoinHandle<Result<u64>>>,
}

impl XrtAieTopDevice {
    pub fn open(xclbin_path: &Path, bytes: &[u8], arguments: TopArguments) -> Result<Self> {
        let meta = parse_aie_graph(bytes)?.ok_or_else(|| {
            FrtError::MetadataParse(format!(
                "the xclbin of `{}` runs on the AI Engine but carries no TAPA graph",
                arguments.top
            ))
        })?;
        crate::device::validate_aie_streams(
            arguments.gmios.iter(),
            meta.rtps.iter().map(|rtp| rtp.arg),
        )?;
        if meta.drains.is_empty() && arguments.gmios.iter().any(|gmio| !gmio.input) {
            return Err(FrtError::MetadataParse(format!(
                "the graph of `{}` writes a GMIO but its kernels take no drain flag; rebuild \
                 it with this version of TAPA",
                arguments.top
            )));
        }
        let platform = extract_platform_vbnv(bytes).unwrap_or_default();
        bootstrap_emulation_env_once(xclbin_target(bytes), platform)?;
        let api = api()?;
        let gmio = gmio_api()?;
        let (device, uuid) = load_xclbin(api, xclbin_path)?;
        let handle = api.open_graph(device, &uuid, meta.name())?;
        Self::from_graph(gmio, handle, meta, arguments.gmios)
    }

    fn from_graph(
        gmio: &'static GmioApi,
        native: NativeGraph,
        meta: AieGraph,
        gmios: Vec<HostStream>,
    ) -> Result<Self> {
        let graph_name = meta.name();
        let mut graph = Graph {
            native,
            unconfirmed: AtomicBool::new(false),
            outputs: Vec::new(),
            drains: meta.drains,
        };
        let mut pumps = Vec::with_capacity(gmios.len());
        for gmio in gmios {
            let port = CString::new(gmio.name.as_str())
                .map_err(|e| FrtError::Xrt(format!("GMIO name: {e}")))?;
            let frames = FrameQueue::new(gmio.name, gmio.element_words.get() as usize * 4);
            let pump = Arc::new(Pump {
                index: gmio.index,
                frame_bytes: gmio.transfer_words.get() as usize * 4,
                input: gmio.input,
                port,
                frames,
                delivered: AtomicU64::new(0),
                phase: AtomicU8::new(IDLE),
            });
            if !pump.input {
                let alias = format!("{graph_name}.frames_{}", pump.frames.name);
                let alias = CString::new(alias)
                    .map_err(|e| FrtError::Xrt(format!("frame count name: {e}")))?;
                graph.outputs.push((Arc::clone(&pump), alias));
            }
            pumps.push(pump);
        }
        Ok(Self {
            gmio,
            graph: Arc::new(graph),
            rtps: meta.rtps,
            scalars: Scalars::new(),
            pumps,
            threads: Vec::new(),
            state: ExecutionState::Idle,
        })
    }

    /// A stopped pump cannot restart. An unconfirmed run may still use
    /// its original queues, even after a launch or wait returned an error.
    fn check_reuse(&self, action: &'static str) -> Result<()> {
        self.state.ensure_not_running(action, "AI Engine")?;
        let Some(pump) = self.pumps.first() else {
            return Ok(());
        };
        // stop_pumps stops all of this device's queues together.
        if pump.frames.stopped() {
            return Err(FrtError::Xrt("the GMIO pumps have stopped".into()));
        }
        // Only a failed attempt with live workers can need recovery.
        if self.threads.is_empty() || matches!(self.state, ExecutionState::Finished(_)) {
            return Ok(());
        }
        if self.graph.unconfirmed.load(Ordering::Acquire) {
            return Err(FrtError::Xrt(
                "the previous AI Engine run may still own its GMIO transfers".into(),
            ));
        }
        self.graph.confirm_outputs(self.gmio, false)
    }

    /// Starts every pump, once each GMIO has a host queue.
    fn start_pumps(&mut self) -> Result<()> {
        // A failed spawn leaves earlier pumps running. Retry only the
        // remaining GMIOs so each host queue has exactly one worker.
        let pending = &self.pumps[self.threads.len()..];
        // Input workers can consume a frame immediately. Once started
        // their scalar bindings can be replaced but never removed.
        if !pending.is_empty() {
            for rtp in &self.rtps {
                rtp.scalar_value(&self.scalars)?;
            }
        }
        FrameQueue::activate(
            FrtError::Xrt,
            StreamRoles::default(),
            self.pumps.iter().map(|p| (&p.frames, p.index, p.input)),
        )?;
        self.state = ExecutionState::Idle;
        for pump in pending {
            let native = &self.graph.native;
            let (api, gmio, device) = (native.api(), self.gmio, Arc::clone(native.device()));
            let pump = Arc::clone(pump);
            let thread = std::thread::Builder::new()
                .name(format!("gmio-{}", pump.frames.name))
                .spawn(move || run_pump(api, gmio, &device, &pump))?;
            self.threads.push(thread);
        }
        Ok(())
    }

    fn stop_pumps(&mut self) {
        for pump in &self.pumps {
            pump.frames.stop();
        }
        // After a successful run the graph has consumed its input and
        // drained every output. Retire the buffers before closing the
        // graph or letting the host tear down XRT's global handle tables.
        // On cancellation XRT may still be waiting for a frame that will
        // never arrive. Those workers keep their own device references.
        for thread in self.threads.drain(..) {
            if matches!(self.state, ExecutionState::Finished(_)) {
                let _ = thread.join();
            }
        }
    }

    /// The first pump that stopped, with why.
    fn pump_failure(&mut self) -> Option<FrtError> {
        let index = self.threads.iter().position(JoinHandle::is_finished)?;
        let thread = self.threads.remove(index);
        Some(match thread.join() {
            Ok(Err(error)) => error,
            Ok(Ok(())) => FrtError::Xrt("a GMIO pump stopped".into()),
            Err(_panic) => FrtError::Xrt("a GMIO pump panicked".into()),
        })
    }
}

impl Device for XrtAieTopDevice {
    fn set_scalar_arg(&mut self, index: u32, value: &[u8]) -> Result<()> {
        self.scalars.insert(index, scalar_word(value));
        Ok(())
    }

    fn set_buffer_arg(&mut self, index: u32, _: HostBuffer) -> Result<()> {
        Err(FrtError::Xrt(format!(
            "argument {index} is memory, which a top on the AI Engine cannot take"
        )))
    }

    fn set_stream_arg(&mut self, index: u32, shm_path: &str) -> Result<()> {
        let Some(pump) = self.pumps.iter().find(|pump| pump.index == index) else {
            return Err(FrtError::Xrt(format!(
                "argument {index} of a top on the AI Engine is not a stream"
            )));
        };
        self.check_reuse("change a stream binding")?;
        pump.frames.bind(shm_path);
        Ok(())
    }

    fn write_to_device(&mut self) -> Result<()> {
        Ok(())
    }

    fn read_from_device(&mut self) -> Result<()> {
        Ok(())
    }

    fn exec(&mut self) -> Result<()> {
        self.check_reuse("start the graph again")?;
        // A drain can outlive a failed graph launch or wait. Only the
        // output pump knows when its posted transfer has actually retired.
        for (pump, _) in &self.graph.outputs {
            if pump.phase.load(Ordering::Acquire) == DRAIN {
                return Err(FrtError::Xrt(format!(
                    "cannot restart the graph while GMIO `{}` awaits its drain frame",
                    pump.frames.name
                )));
            }
        }
        self.start_pumps()?;
        let graph = Arc::clone(&self.graph);
        graph.set_drains(false)?;
        update_rtps(&graph.native, &self.rtps, &self.scalars)?;
        // Reset every count before waking any output for this invocation.
        for (pump, _) in &graph.outputs {
            pump.delivered.swap(0, Ordering::AcqRel);
        }
        for (pump, _) in &graph.outputs {
            pump.phase.store(DELIVER, Ordering::Release);
        }
        let started = Instant::now();
        graph.unconfirmed.store(true, Ordering::Release);
        check(graph.native.run(1), "run the AI Engine graph")?;
        let gmio = self.gmio;
        let wait = move || {
            let native = &graph.native;
            check(native.wait(0), "wait for the AI Engine graph")?;
            graph.unconfirmed.store(false, Ordering::Release);
            graph.confirm_outputs(gmio, true)?;
            let outputs = &graph.outputs;
            let elapsed = crate::elapsed_ns(started);
            // The drain run fills the transfer each output left
            // posted. With no output there is none, and no kernel
            // takes a drain flag: a run would be a whole one more,
            // taking the next invoke's input.
            if outputs.is_empty() {
                return Ok(elapsed);
            }
            graph.set_drains(true)?;
            for (pump, _) in outputs {
                pump.phase.store(DRAIN, Ordering::Release);
            }
            check(native.run(1), "run the drain run")?;
            check(native.wait(0), "wait for the drain run")?;
            for (pump, _) in outputs {
                pump.frames
                    .wait_for(|| Ok(pump.phase.load(Ordering::Acquire) == IDLE))?;
            }
            Ok(elapsed)
        };
        match std::thread::Builder::new()
            .name("aie-run".into())
            .spawn(wait)
        {
            Ok(run) => self.state = ExecutionState::Running(run),
            Err(error) => {
                self.kill()?;
                return Err(error.into());
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        while matches!(self.state, ExecutionState::Running(_)) && !self.is_finished()? {
            std::thread::sleep(POLL);
        }
        Ok(())
    }

    fn kill(&mut self) -> Result<()> {
        // Before startup there is no worker or posted transfer to stop.
        if !self.threads.is_empty() || matches!(self.state, ExecutionState::Running(_)) {
            self.stop_pumps();
        }
        self.state = ExecutionState::Finished(self.compute_ns());
        check(self.graph.native.reset(), "reset the AI Engine graph")
    }

    fn is_finished(&mut self) -> Result<bool> {
        // The graph thread can be waiting on the very pump that failed.
        // Polling hosts must observe that error before they call finish.
        if matches!(self.state, ExecutionState::Running(_)) {
            if let Some(error) = self.pump_failure() {
                self.kill()?;
                return Err(error);
            }
        }
        self.state = match std::mem::replace(&mut self.state, ExecutionState::Idle) {
            ExecutionState::Running(run) if run.is_finished() => {
                let elapsed = run
                    .join()
                    .map_err(|_panic| FrtError::Xrt("the AI Engine run panicked".into()))??;
                ExecutionState::Finished(elapsed)
            }
            state @ (ExecutionState::Idle
            | ExecutionState::Running(_)
            | ExecutionState::Finished(_)) => state,
        };
        Ok(matches!(self.state, ExecutionState::Finished(_)))
    }

    fn compute_ns(&self) -> u64 {
        self.state.compute_ns()
    }
}

impl Drop for XrtAieTopDevice {
    fn drop(&mut self) {
        self.stop_pumps();
    }
}

impl Graph {
    /// An async count can be read again once the graph has stopped.
    /// A retry must never wait for a queue its own caller may have to drain.
    fn confirm_outputs(&self, gmio: &GmioApi, wait: bool) -> Result<()> {
        for (pump, alias) in &self.outputs {
            if pump.phase.load(Ordering::Acquire) != DELIVER {
                continue;
            }
            let mut frames = [0u8; 4];
            // SAFETY: live graph handle; the buffer holds 4 bytes.
            let rc = unsafe {
                (gmio.graph_read_rtp)(
                    self.native.raw(),
                    alias.as_ptr(),
                    frames.as_mut_ptr().cast::<c_char>(),
                    frames.len(),
                )
            };
            let name = &pump.frames.name;
            check(rc, format_args!("read the frame count of `{name}`"))?;
            let frames = u64::from(u32::from_le_bytes(frames));
            let delivered = || pump.delivered.load(Ordering::Acquire);
            if wait {
                pump.frames.wait_for(|| Ok(delivered() >= frames))?;
            } else {
                let done = delivered();
                if done != frames {
                    return Err(FrtError::Xrt(format!(
                        "GMIO `{name}` delivered {done} frames from the previous run, expected {frames}"
                    )));
                }
            }
            pump.phase.store(IDLE, Ordering::Release);
        }
        Ok(())
    }

    /// Sets every kernel's drain flag.
    fn set_drains(&self, on: bool) -> Result<()> {
        let value = i32::from(on).to_le_bytes();
        for alias in &self.drains {
            let rc = self.native.update(alias, &value);
            check(rc, "set a kernel's drain flag")?;
        }
        Ok(())
    }
}

/// Moves one GMIO's frames until the device stops it.
fn run_pump(api: &Api, gmio: &GmioApi, device: &Owned, pump: &Pump) -> Result<()> {
    let name = &pump.frames.name;
    let bytes = pump.frame_bytes;
    let buffer = format_args!("the buffer of GMIO `{name}`");
    let (bo, map) = api.mapped_buffer(device, bytes, 0, buffer)?;
    let port = pump.port.as_ptr();
    let transfer = |direction| -> Result<()> {
        // SAFETY: live device, mapped buffer and GMIO name.
        let rc = unsafe { (gmio.sync_bo_nb)(device.raw(), bo.raw(), port, direction, bytes, 0) };
        check(rc, format_args!("post a transfer on GMIO `{name}`"))?;
        // SAFETY: the device and GMIO name remain live.
        let rc = unsafe { (gmio.wait)(device.raw(), port) };
        check(rc, format_args!("wait for GMIO `{name}`"))
    };
    let sync = |direction| {
        // SAFETY: live buffer handle; the range is the whole buffer.
        let rc = unsafe { (api.bo_sync)(bo.raw(), direction, bytes, 0) };
        check(rc, format_args!("sync {buffer}"))
    };
    // The host owns the mapping only between completed transfers.
    if pump.input {
        // SAFETY: XRT mapped this entire buffer for the pump. Initialize
        // it before the first mutable slice, even if the host stops early.
        unsafe { map.write_bytes(0, bytes) };
        loop {
            // SAFETY: no DMA is pending and fill releases the slice before sync.
            let frame = unsafe { std::slice::from_raw_parts_mut(map, bytes) };
            if !pump.frames.fill(frame)? {
                break;
            }
            sync(SYNC_TO_DEVICE)?;
            transfer(SYNC_GMIO_TO_AIE)?;
        }
    } else {
        while pump
            .frames
            .until(|| Ok(pump.phase.load(Ordering::Acquire) != IDLE))?
        {
            transfer(SYNC_AIE_TO_GMIO)?;
            if pump.phase.load(Ordering::Acquire) == DRAIN {
                pump.phase.store(IDLE, Ordering::Release);
                continue;
            }
            sync(SYNC_FROM_DEVICE)?;
            // SAFETY: sync initialized this frame. Drain finishes before
            // the next transfer can write the mapping.
            let frame = unsafe { std::slice::from_raw_parts(map, bytes) };
            if !pump.frames.drain(frame)? {
                break;
            }
            pump.delivered.fetch_add(1, Ordering::AcqRel);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xrt::api::Handle;
    use crate::xrt::fake::{Fake, API, GMIO, SYNC_FAILURE};
    use frt_shm::SharedMemoryQueue;

    /// A top on the AI Engine with the given GMIOs, over `fake`.
    fn device(api: &'static Api, fake: &'static Fake, gmios: Vec<HostStream>) -> XrtAieTopDevice {
        let drains = gmios
            .iter()
            .any(|gmio| !gmio.input)
            .then(|| c"tapa_aie.drain_k".to_owned())
            .into_iter()
            .collect();
        let device = fake.device();
        let meta = AieGraph {
            run_forever: false,
            cores: Vec::new(),
            iterations: Vec::new(),
            rtps: Vec::new(),
            drains,
        };
        let handle = api.open_graph(device, &[0; 16], meta.name()).expect("open");
        XrtAieTopDevice::from_graph(&GMIO, handle, meta, gmios).expect("device")
    }

    #[test]
    fn dropping_the_device_keeps_an_active_graph_alive() {
        static WAIT: std::sync::Barrier = std::sync::Barrier::new(2);
        unsafe extern "C" fn wait(_: Handle, _: u64) -> std::ffi::c_int {
            WAIT.wait();
            WAIT.wait();
            0
        }
        static BLOCKED: Api = Api {
            graph_wait: wait,
            ..API
        };
        let fake = Fake::leak();
        let mut top = device(&BLOCKED, fake, vec![]);
        top.exec().expect("exec");
        WAIT.wait();
        top.exec().expect_err("already running");
        assert_eq!(fake.count("graph_run"), 1);
        let ExecutionState::Running(run) = std::mem::replace(&mut top.state, ExecutionState::Idle)
        else {
            panic!("lost active graph thread");
        };
        drop(top);
        let before = fake.calls();
        WAIT.wait();
        run.join().expect("join").expect("completed");
        assert!(
            !before.iter().any(|call| call.ends_with("_close")),
            "{before:?}"
        );
        assert!(fake
            .calls()
            .ends_with(&["graph_close".into(), "device_close".into()]));
    }

    fn port(input: bool) -> HostStream {
        HostStream {
            index: 0,
            name: "frames".into(),
            input,
            element_words: std::num::NonZeroU32::MIN,
            beat_words: 4.try_into().unwrap(),
            transfer_words: 4.try_into().unwrap(),
        }
    }

    #[test]
    fn retry_starts_the_remaining_gmio_pumps() {
        let fake = Fake::leak();
        let second = HostStream {
            index: 1,
            name: "second".into(),
            ..port(true)
        };
        let mut top = device(&API, fake, vec![port(true), second]);
        let inputs = [0, 1].map(|index| {
            let queue = SharedMemoryQueue::create(4, 5).expect("queue");
            top.set_stream_arg(index, &queue.path().to_string_lossy())
                .expect("bind");
            queue
        });

        top.rtps.push(AieRtp {
            alias: c"tapa_aie.rtp_2_0_1".to_owned(),
            arg: 2,
            bytes: 1,
            tile: crate::xrt::metadata::AieTile { column: 24, row: 0 },
            ping_address: 0,
            pong_address: 0,
        });
        top.exec().expect_err("unbound scalar");
        assert!(top.threads.is_empty(), "input pumps could steal a frame");
        top.set_scalar_arg(2, &[1]).unwrap();

        // A slot needs room for the end flag as well as a whole element.
        let narrow = SharedMemoryQueue::create(4, 4).unwrap();
        top.set_stream_arg(1, &narrow.path().to_string_lossy())
            .unwrap();
        let err = top.exec().expect_err("no end flag").to_string();
        assert!(err.contains("too narrow"), "{err}");
        assert!(top.threads.is_empty(), "input pumps could steal a frame");

        // Reproduce the state left if spawning the second thread failed.
        let pending = top.pumps.pop().unwrap();
        top.start_pumps().expect("start first");
        let first = top.threads[0].thread().id();
        top.pumps.push(pending);

        // A retry must check the new file against the already running
        // pump, including when the two paths differ.
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("same");
        std::os::unix::fs::symlink(inputs[0].path(), &link).unwrap();
        top.set_stream_arg(1, &link.to_string_lossy()).unwrap();
        let err = top.exec().expect_err("second reader").to_string();
        assert!(err.contains("both readers"), "{err}");
        assert_eq!(top.threads.len(), 1);
        assert_eq!(fake.count("graph_run"), 0);

        top.set_stream_arg(1, &inputs[1].path().to_string_lossy())
            .unwrap();
        top.exec().expect("retry");
        assert_eq!(top.threads.len(), inputs.len());
        assert_eq!(top.threads[0].thread().id(), first);
        top.finish().expect("finish");
        drop(top);
        assert_eq!(fake.count("bo_free"), inputs.len());
    }

    #[test]
    fn a_stopped_output_posts_no_more_transfers() {
        let fake = Fake::leak();
        let top = device(&API, fake, vec![port(false)]);
        let pump = &top.pumps[0];
        pump.phase.store(DELIVER, Ordering::Release);
        pump.frames.stop();
        run_pump(&API, &GMIO, top.graph.native.device(), pump).expect("stopped");
        assert_eq!(fake.count("sync_bo_nb"), 0);
    }

    #[test]
    fn poll_reports_a_failed_gmio_while_the_graph_waits_for_its_frame() {
        unsafe extern "C" fn one_frame(
            _: Handle,
            _: *const c_char,
            value: *mut c_char,
            _: usize,
        ) -> std::ffi::c_int {
            // SAFETY: the graph thread passes a zeroed four-byte count.
            unsafe { *value = 1 };
            0
        }
        static ONE_FRAME: GmioApi = GmioApi {
            graph_read_rtp: one_frame,
            ..GMIO
        };
        let fake = Fake::leak();
        let mut top = device(&SYNC_FAILURE, fake, vec![port(false)]);
        top.gmio = &ONE_FRAME;
        let queue = SharedMemoryQueue::create(4, 5).expect("queue");
        top.set_stream_arg(0, &queue.path().to_string_lossy())
            .expect("bind");
        top.exec().expect("exec");
        let start = Instant::now();
        while !top.threads[0].is_finished() {
            assert!(
                start.elapsed().as_secs() < 10,
                "GMIO did not read the binding"
            );
            std::thread::sleep(POLL);
        }
        let error = top.is_finished().expect_err("failed transfer").to_string();
        assert!(error.contains("sync the buffer"), "{error}");
        assert_eq!(fake.count("graph_reset"), 1);
        assert!(top.is_finished().expect("stopped"));
        top.exec().expect_err("the pump was cancelled");
        assert_eq!(fake.count("graph_run"), 1);
    }

    #[test]
    fn a_failed_graph_wait_keeps_the_original_streams() {
        unsafe extern "C" fn fail(_: Handle, _: u64) -> i32 {
            1
        }
        static FAILED: Api = Api {
            graph_wait: fail,
            ..API
        };
        let fake = Fake::leak();
        let mut top = device(&FAILED, fake, vec![port(true)]);
        let queue = SharedMemoryQueue::create(4, 5).unwrap();
        let path = queue.path().to_string_lossy();
        top.set_stream_arg(0, &path).unwrap();
        top.exec().unwrap();
        top.finish().expect_err("graph wait failed");
        top.set_stream_arg(0, &path).expect_err("unconfirmed run");
        top.exec().expect_err("unconfirmed run");
        assert_eq!(fake.count("graph_run"), 1);
    }

    #[test]
    fn retry_needs_the_previous_frames_and_any_launched_drain() {
        use std::sync::Barrier;

        static DMA: Barrier = Barrier::new(2);
        static DRAINING: AtomicBool = AtomicBool::new(false);
        static FAIL_UPDATE: AtomicBool = AtomicBool::new(true);
        static FAIL_WAIT: AtomicBool = AtomicBool::new(true);
        static FAIL_COUNT: AtomicBool = AtomicBool::new(true);
        static RUNS: AtomicU8 = AtomicU8::new(0);
        unsafe extern "C" fn update(
            _: Handle,
            _: *const c_char,
            value: *const c_char,
            _: usize,
        ) -> i32 {
            // SAFETY: this graph's only RTP is its four-byte drain flag.
            let drain = unsafe { *value } != 0;
            if !drain {
                RUNS.fetch_add(1, Ordering::Release);
            }
            DRAINING.store(drain, Ordering::Release);
            i32::from(drain && FAIL_UPDATE.swap(false, Ordering::AcqRel))
        }
        unsafe extern "C" fn graph_wait(_: Handle, _: u64) -> i32 {
            if DRAINING.load(Ordering::Acquire) {
                if FAIL_WAIT.swap(false, Ordering::AcqRel) {
                    return 1;
                }
                DMA.wait();
            }
            0
        }
        unsafe extern "C" fn wait(_: Handle, _: *const c_char) -> i32 {
            DMA.wait();
            0
        }
        static GRAPH: Api = Api {
            graph_update_rtp: update,
            graph_wait,
            ..API
        };
        unsafe extern "C" fn count(
            _: Handle,
            _: *const c_char,
            value: *mut c_char,
            _: usize,
        ) -> i32 {
            // SAFETY: the caller supplies a zeroed four-byte frame count.
            unsafe { *value = (RUNS.load(Ordering::Acquire) == 1) as c_char };
            i32::from(FAIL_COUNT.swap(false, Ordering::AcqRel))
        }
        static PORT: GmioApi = GmioApi {
            wait,
            graph_read_rtp: count,
            ..GMIO
        };
        let fake = Fake::leak();
        let mut top = device(&GRAPH, fake, vec![port(false)]);
        top.gmio = &PORT;
        let queue = SharedMemoryQueue::create(4, 5).unwrap();
        top.set_stream_arg(0, &queue.path().to_string_lossy())
            .unwrap();

        let release_and_retry = |top: &mut XrtAieTopDevice| {
            DMA.wait();
            let start = Instant::now();
            while let Err(error) = top.exec() {
                assert!(start.elapsed().as_secs() < 10, "{error}");
                std::thread::sleep(POLL);
            }
        };
        top.exec().unwrap();
        top.finish().expect_err("frame count unavailable");
        top.exec().expect_err("one old frame still in transit");
        release_and_retry(&mut top);
        for _ in 0..4 {
            assert!(queue.pop_into(&mut [0; 5]));
        }
        top.finish().expect_err("drain flag rejected");
        top.exec().expect("no drain was launched");
        top.finish().expect_err("drain wait failed");
        let err = top.exec().expect_err("drain still in flight");
        assert!(err.to_string().contains("frames"), "{err}");

        release_and_retry(&mut top);
        top.finish().expect("drained the retry");
        assert!(queue.is_empty());
        drop(top);
        assert_eq!(fake.count("bo_free"), 1);
    }

    /// The drain run retires the transfer an output leaves posted; a graph
    /// that writes no GMIO has none and takes no drain flag, so a second
    /// run would be a whole one, taking the next invoke's input.
    #[test]
    fn a_graph_writing_no_gmio_runs_once_per_invoke() {
        let fake = Fake::leak();
        let queue = SharedMemoryQueue::create(4, 5).expect("queue");
        let mut top = device(&API, fake, vec![port(true)]);
        top.kill().expect("no transfers to cancel");
        assert!(top.is_finished().unwrap());
        top.set_stream_arg(0, &queue.path().to_string_lossy())
            .expect("bind");
        top.exec().expect("exec");
        top.finish().expect("finish");
        assert_eq!(fake.count("graph_run"), 1, "{:?}", fake.calls());
        drop(top);
        assert_eq!(fake.count("bo_free"), 1);
        assert_eq!(fake.count("device_close"), 1);
        assert!(fake.calls().ends_with(&[
            "bo_free".into(),
            "graph_close".into(),
            "device_close".into()
        ]));
    }
}
