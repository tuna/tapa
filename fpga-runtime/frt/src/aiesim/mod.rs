//! A design's AI Engine graph, run in `x86simulator` or `aiesimulator` from
//! the package `tapa compile --aie-sim` builds, beside the host program.
//!
//! The package holds the compiled graph (`Work/`) and `manifest.json`,
//! which `tapa-cli` writes using [`tapa_ir::aie::package`].
//! Each run gets a fresh directory beside the package's
//! `Work/`: `rtp.txt` holds the runtime parameters the graph's entry point
//! reads, and each PL <-> AI Engine stream (PLIO) has a file there.
//!
//! `x86simulator` runs live: the host runs every task off the graph's side
//! in software, and each stream is relayed between the host's
//! shared-memory queue and the simulator's file. A top with no PL task
//! moves its stream arguments over GMIO instead of PLIO; the graph's entry
//! point then moves their frames between the files and the graph. An input goes through a
//! named pipe the simulator reads as data arrives, padded to a whole
//! transfer once the host's producer has returned (the host then closes
//! the queue); an output is read as the simulator appends to it.
//!
//! `aiesimulator` reads each input once, to its end, when it starts, so it
//! replays: the host runs the whole design in software and binds a copy of
//! each stream, closed once the software run ends. The copies of the inputs
//! become the simulator's input files, and each output it writes must match
//! the copy of what software simulation pushed on that stream; each output
//! is printed with the simulated time of its beats. A GMIO output also
//! tells the entry point how many frames software simulation wrote.

mod plio;

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::BufWriter;
use std::num::NonZeroU32;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use frt_shm::config::{StreamDir, StreamRoles};
use frt_shm::SharedMemoryQueue;
use nix::fcntl::{fcntl, OFlag, F_GETFL, F_SETFL};
use nix::sys::signal::{SigSet, Signal};
use nix::sys::stat::Mode;
use nix::unistd::{mkfifo, setsid};
use tapa_ir::aie::package::{HostStream as Plio, Manifest, GMIO_FRAMES_FILE, MANIFEST};

use crate::device::{AieSimulation, Device, ExecutionState as State, HostBuffer, StreamVisitor};
use crate::error::{FrtError, Result};
use crate::host_frames::POLL;

/// Where a run's simulator writes its output PLIO files, under `data/`; its
/// input files are under `data/` of the run directory itself. Both are
/// passed explicitly: `aiesimulator` does not find them relative to its
/// working directory when `Work/` is a link.
const OUTPUT_DIR: &str = "out";

pub struct AieSimDevice {
    package: PathBuf,
    manifest: Manifest,
    scalars: BTreeMap<u32, u64>,
    streams: BTreeMap<u32, String>,
    state: State<Run>,
}

/// A live simulation starts its child before the relays. Replay starts
/// the child only once every copy has finished. The same run owns all
/// workers, including any started before a later spawn failed.
struct Run {
    child: Option<Simulator>,
    stop: Arc<AtomicBool>,
    // A replay copy returns its words. Live relays leave no recording.
    threads: VecDeque<JoinHandle<Result<Vec<u32>>>>,
    expected: Vec<Vec<u32>>, // software outputs in manifest order
    dir: tempfile::TempDir,
}

struct Simulator {
    process: Child,
    started: Instant,
    exited: Arc<AtomicBool>,
}

impl Run {
    fn workers_done(&self) -> bool {
        self.threads.iter().all(JoinHandle::is_finished)
    }

    fn join(&mut self, kind: &str, port: &Plio) -> Result<Vec<u32>> {
        self.threads
            .pop_front()
            .expect("one worker per stream")
            .join()
            .map_err(|_panic| FrtError::AieSim(format!("the {kind} of `{}` panicked", port.name)))?
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        // try_wait reaps an exited child. Its pid is no longer ours to signal.
        if let Some(child) = &mut self.child {
            if !child.exited.load(Ordering::Acquire) {
                let _ = crate::terminate_simulator(&mut child.process, libc::SIGTERM);
                child.exited.store(true, Ordering::Release);
            }
        }
        self.stop.store(true, Ordering::Release);
        for worker in self.threads.drain(..) {
            let _ = worker.join();
        }
    }
}

impl AieSimDevice {
    /// Whether `path` is a package.
    pub fn is_package(path: &Path) -> bool {
        path.join(MANIFEST).is_file()
    }

    pub fn open(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path.join(MANIFEST))?;
        let manifest: Manifest = serde_json::from_str(&text).map_err(|e| {
            FrtError::MetadataParse(format!("{}: {e}", path.join(MANIFEST).display()))
        })?;
        crate::device::validate_aie_streams(
            manifest.plios.iter().chain(&manifest.gmios),
            manifest.runtime_parameters.iter().map(|arg| arg.index),
        )?;
        Ok(Self {
            package: std::path::absolute(path)?,
            manifest,
            scalars: BTreeMap::new(),
            streams: BTreeMap::new(),
            state: State::Idle,
        })
    }

    fn queues(&self) -> Result<Vec<SharedMemoryQueue>> {
        let mut roles = StreamRoles::default();
        let mut queues = Vec::with_capacity(self.manifest.plios.len() + self.manifest.gmios.len());
        for (plio, _) in self.streams() {
            let path = self.streams.get(&plio.index).ok_or_else(|| {
                FrtError::AieSim(format!("the stream `{}` was never bound", plio.name))
            })?;
            // Replay reads both the inputs and the expected outputs.
            let dir = if plio.input || self.manifest.simulator == AieSimulation::Replay {
                StreamDir::In
            } else {
                StreamDir::Out
            };
            let (queue, _) = roles.open(&plio.name, dir, path)?;
            // A host slot carries the words followed by its end flag and padding.
            if queue.width() <= plio.element_words.get() as usize * 4 {
                return Err(FrtError::AieSim(format!(
                    "the host stream `{}` has {}-byte slots, too narrow for {}-word elements",
                    plio.name,
                    queue.width(),
                    plio.element_words
                )));
            }
            queues.push(queue);
        }
        Ok(queues)
    }

    /// A fresh run directory beside the package's graph, holding the
    /// runtime parameters.
    fn run_dir(&self) -> Result<tempfile::TempDir> {
        let dir = tempfile::Builder::new().prefix("tapa-aiesim-").tempdir()?;
        std::os::unix::fs::symlink(self.package.join("Work"), dir.path().join("Work"))?;
        std::fs::create_dir_all(dir.path().join("data"))?;
        let mut rtp = String::new();
        for arg in &self.manifest.runtime_parameters {
            let bits = self.scalars.get(&arg.index).ok_or_else(|| {
                FrtError::AieSim(format!("the scalar argument `{}` was never set", arg.name))
            })?;
            let _ = writeln!(rtp, "{bits}");
        }
        std::fs::write(dir.path().join("rtp.txt"), rtp)?;
        Ok(dir)
    }

    fn spawn(&self, run: &mut Run) -> Result<()> {
        let dir = run.dir.path();
        let simulator = self.manifest.simulator;
        let out = File::create(dir.join("simulator.log"))?;
        let program = match simulator {
            AieSimulation::Live => "x86simulator",
            AieSimulation::Replay => "aiesimulator",
        };
        let mut command = Command::new(program);
        // x86simulator stops a graph waiting on a GMIO no transfer is posted
        // to, as a deadlock; the graph's entry point posts each input frame
        // from a thread as it arrives, so such waits are not deadlocks.
        if simulator == AieSimulation::Live && !self.manifest.gmios.is_empty() {
            command.arg("--disable-stop-on-deadlock");
        }
        // The launcher reads its worker's session ID to forward signals.
        // If it reads before the worker calls setsid, the inherited session
        // must also belong to the simulator, never to the host.
        // SAFETY: setsid is async-signal-safe. The error only captures errno.
        unsafe { command.pre_exec(|| setsid().map(drop).map_err(Into::into)) };
        let child = command
            .arg("--pkg-dir=./Work")
            .arg(format!("--input-dir={}", dir.display()))
            .arg(format!(
                "--output-dir={}",
                dir.join(OUTPUT_DIR).display()
            ))
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out)
            .spawn()
            .map_err(|e| {
                FrtError::AieSim(format!(
                    "cannot run `{program}` ({e}); source the Vitis `settings64.sh` so it is on PATH"
                ))
            })?;
        run.child = Some(Simulator {
            process: child,
            started: Instant::now(),
            exited: Arc::default(),
        });
        Ok(())
    }

    /// Every stream the host relays or records.
    fn streams(&self) -> impl Iterator<Item = (&Plio, bool)> {
        self.manifest
            .plios
            .iter()
            .map(|p| (p, false))
            .chain(self.manifest.gmios.iter().map(|g| (g, true)))
    }

    fn start(&self) -> Result<Run> {
        // Validate the complete launch before a worker can consume any queue.
        let dir = self.run_dir()?;
        let queues = self.queues()?;
        let mut run = Run {
            dir,
            child: None,
            stop: Arc::default(),
            threads: VecDeque::with_capacity(queues.len()),
            expected: Vec::new(),
        };
        if self.manifest.simulator == AieSimulation::Live {
            for (plio, gmio) in self.streams().filter(|(plio, _)| plio.input) {
                let file = plio_file(run.dir.path(), plio, gmio);
                let path = std::ffi::CString::new(file.as_os_str().as_encoded_bytes())
                    .map_err(|e| FrtError::AieSim(e.to_string()))?;
                mkfifo(path.as_c_str(), Mode::S_IRUSR | Mode::S_IWUSR)
                    .map_err(std::io::Error::from)?;
            }
            self.spawn(&mut run)?;
        }
        for ((plio, gmio), queue) in self.streams().zip(queues) {
            let thread = std::thread::Builder::new().name(format!("aiesim-{}", plio.name));
            let stop = Arc::clone(&run.stop);
            let worker = if let Some(child) = &run.child {
                let file = plio_file(run.dir.path(), plio, gmio);
                let exited = Arc::clone(&child.exited);
                let port = plio.clone();
                thread.spawn(move || {
                    // A closed pipe reports EPIPE without killing the host.
                    let _ = SigSet::from(Signal::SIGPIPE).thread_block();
                    if port.input {
                        relay_input(&file, &queue, &port, &exited)
                    } else {
                        relay_output(&file, &queue, &port, &exited, &stop)
                    }
                    .inspect_err(|_| stop.store(true, Ordering::Release))?;
                    Ok(Vec::new())
                })?
            } else {
                let words = plio.element_words;
                thread.spawn(move || Ok(queue_words(&queue, words, &stop).collect()))?
            };
            run.threads.push_back(worker);
        }
        Ok(run)
    }

    fn start_replay(&self, run: &mut Run) -> Result<()> {
        let mut frames = String::new();
        // Copies and relays are launched in manifest order. Keep the
        // argument and file location on the manifest throughout the run.
        for (plio, gmio) in self.streams() {
            let words = run.join("copy", plio)?;
            if plio.input {
                let file = plio_file(run.dir.path(), plio, gmio);
                plio::write_beats(BufWriter::new(File::create(file)?), plio, words)?;
            } else {
                if gmio {
                    let frame = plio.transfer_words.get() as usize;
                    let _ = writeln!(frames, "{}", words.len().div_ceil(frame));
                }
                run.expected.push(words);
            }
        }
        std::fs::write(run.dir.path().join(GMIO_FRAMES_FILE), frames)?;
        self.spawn(run)
    }

    /// A replay starts once every copy has closed. A live run completes
    /// after the simulator exits and its last transfer reaches the host.
    fn advance(&mut self, wait: bool) -> Result<bool> {
        loop {
            if let (false, State::Running(run)) = (wait, &mut self.state) {
                if let Some(child) = &mut run.child {
                    let Some(status) = child.process.try_wait()? else {
                        // A failed relay can leave the simulator waiting for the host.
                        return Ok(run.stop.load(Ordering::Acquire));
                    };
                    child.exited.store(true, Ordering::Release);
                    // A consumer on the same coroutine worker must first drain the queue.
                    return Ok(!status.success() || run.workers_done());
                }
                if !run.workers_done() {
                    return Ok(false);
                }
            }
            let mut run = match std::mem::replace(&mut self.state, State::Finished(0)) {
                State::Running(run) => run,
                state @ (State::Idle | State::Finished(_)) => {
                    self.state = state;
                    return Ok(matches!(self.state, State::Finished(_)));
                }
            };
            let Some(child) = &mut run.child else {
                self.start_replay(&mut run)?;
                self.state = State::Running(run);
                continue;
            };
            let mut interrupted = false;
            while !run.threads.is_empty() && child.process.try_wait()?.is_none() {
                if run.stop.load(Ordering::Acquire) {
                    crate::terminate_simulator(&mut child.process, libc::SIGTERM)?;
                    interrupted = true;
                    break;
                }
                std::thread::sleep(POLL);
            }
            let status = child.process.wait()?;
            child.exited.store(true, Ordering::Release);
            self.state = State::Finished(crate::elapsed_ns(child.started));
            // Preserve the relay error when it caused the interruption.
            let failure = (!interrupted && !status.success()).then(|| {
                run.stop.store(true, Ordering::Release);
                FrtError::SimFailed(status)
            });
            return self.reap(run, failure).map(|()| true);
        }
    }

    fn reap(&self, mut run: Run, mut failure: Option<FrtError>) -> Result<()> {
        // Join every relay even when the simulator or an earlier relay failed.
        for (plio, _) in self.streams().take(run.threads.len()) {
            let error = run.join("relay", plio).err();
            failure = failure.or(error);
        }
        if failure.is_none() && !run.expected.is_empty() {
            failure = self.check_outputs(&run).err();
        }
        if let Some(error) = failure {
            if let Ok(text) = std::fs::read_to_string(run.dir.path().join("simulator.log")) {
                let mut tail: Vec<_> = text.lines().rev().take(30).collect();
                tail.reverse();
                eprintln!("{}", tail.join("\n"));
            }
            return Err(error);
        }
        Ok(())
    }

    /// Compares each output the simulator wrote with what software simulation
    /// pushed on it, printing one line per output with its timing.
    fn check_outputs(&self, run: &Run) -> Result<()> {
        let mut differing = Vec::new();
        let outputs = self.streams().filter(|(plio, _)| !plio.input);
        for ((plio, gmio), want) in outputs.zip(&run.expected) {
            let file = plio_file(run.dir.path(), plio, gmio);
            let (line, mismatch) = plio::compare_output(&file, want, plio.transfer_words)?;
            if mismatch.is_some() {
                differing.push(plio.name.as_str());
            }
            println!("{}: {line}", plio.name);
        }
        if differing.is_empty() {
            println!("AI Engine simulation matches software simulation");
            Ok(())
        } else {
            Err(FrtError::AieSim(format!(
                "AI Engine simulation differs from software simulation on {}",
                differing.join(", ")
            )))
        }
    }
}

/// Where a stream's file is in a run directory: the simulator writes a
/// PLIO output under `out/`, and everything else is under `data/`.
fn plio_file(dir: &Path, plio: &Plio, gmio: bool) -> PathBuf {
    if plio.input || gmio {
        dir.join("data")
    } else {
        dir.join(OUTPUT_DIR).join("data")
    }
    .join(format!("{}.txt", plio.name))
}

impl Device for AieSimDevice {
    fn visit_host_streams(&self, visit: &mut StreamVisitor<'_>) {
        for (port, _) in self.streams() {
            visit(port.index, &port.name, port.input, None);
        }
    }

    fn host_tasks(&self) -> &[tapa_ir::HostTask] {
        &self.manifest.host_tasks
    }

    fn aie_simulation(&self) -> Option<AieSimulation> {
        Some(self.manifest.simulator)
    }

    fn set_scalar_arg(&mut self, index: u32, value: &[u8]) -> Result<()> {
        let bits = frt_cosim::metadata::scalar_word(value);
        self.scalars.insert(index, u64::from_le_bytes(bits));
        Ok(())
    }

    // The AI Engine tasks take no memory; the PL tasks run in software on
    // the host's own buffers.
    fn set_buffer_arg(&mut self, _: u32, _: HostBuffer) -> Result<()> {
        Ok(())
    }

    fn set_stream_arg(&mut self, index: u32, shm_path: &str) -> Result<()> {
        if !shm_path.is_empty() {
            self.streams.insert(index, shm_path.to_owned());
        }
        Ok(())
    }

    fn write_to_device(&mut self) -> Result<()> {
        Ok(())
    }

    fn read_from_device(&mut self) -> Result<()> {
        Ok(())
    }

    fn exec(&mut self) -> Result<()> {
        if matches!(self.state, State::Running(_)) {
            return Err(FrtError::AieSim("a simulation is already active".into()));
        }
        self.state = State::Running(self.start()?);
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        self.advance(true).map(drop)
    }

    fn kill(&mut self) -> Result<()> {
        if !matches!(self.state, State::Finished(_)) {
            self.state = State::Finished(0);
        }
        Ok(())
    }

    fn is_finished(&mut self) -> Result<bool> {
        self.advance(false)
    }

    fn compute_ns(&self) -> u64 {
        self.state.compute_ns()
    }
}

/// The same little-endian word stream feeds the live pipe and replay.
fn queue_words<'a>(
    queue: &'a SharedMemoryQueue,
    words: NonZeroU32,
    stop: &'a AtomicBool,
) -> impl Iterator<Item = u32> + 'a {
    let mut slot = vec![[0; 4]; words.get() as usize];
    let mut pos = slot.len();
    std::iter::from_fn(move || {
        while pos == slot.len() {
            if stop.load(Ordering::Acquire) {
                return None;
            }
            match queue.pop_element(slot.as_flattened_mut()) {
                Some(true) => pos = 0,
                Some(false) => return None,
                None => std::thread::sleep(POLL),
            }
        }
        let word = slot[pos];
        pos += 1;
        Some(u32::from_le_bytes(word))
    })
}

/// Host queue -> named pipe, until the host closes the queue.
fn relay_input(
    file: &Path,
    queue: &SharedMemoryQueue,
    plio: &Plio,
    exited: &AtomicBool,
) -> Result<()> {
    // The open fails with ENXIO until the simulator opens the pipe to read,
    // which it may never do if the graph ends first.
    let pipe = loop {
        match OpenOptions::new()
            .write(true)
            .custom_flags(OFlag::O_NONBLOCK.bits())
            .open(file)
        {
            Ok(pipe) => break pipe,
            Err(e) if e.raw_os_error() == Some(libc::ENXIO) => {
                if exited.load(Ordering::Acquire) {
                    return Ok(());
                }
                std::thread::sleep(POLL);
            }
            Err(e) => return Err(e.into()),
        }
    };
    let flags = fcntl(&pipe, F_GETFL).map_err(std::io::Error::from)?;
    let flags = OFlag::from_bits_retain(flags) - OFlag::O_NONBLOCK;
    fcntl(&pipe, F_SETFL(flags)).map_err(std::io::Error::from)?;
    match plio::write_beats(pipe, plio, queue_words(queue, plio.element_words, exited)) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}

/// Simulator output file -> host queue, until the simulator has exited and
/// the file is read to its end, or the host killed the run. Only zero padding from
/// the final beat may end partway through an element.
fn relay_output(
    file: &Path,
    queue: &SharedMemoryQueue,
    plio: &Plio,
    exited: &AtomicBool,
    killed: &AtomicBool,
) -> Result<()> {
    let mut element = vec![[0; 4]; plio.element_words.get() as usize];
    let mut pos = 0;
    plio::read_output(
        file,
        || exited.load(Ordering::Acquire),
        |word| {
            element[pos] = word.to_le_bytes();
            pos += 1;
            if pos == element.len() {
                pos = 0;
                while queue.push_prefix(element.as_flattened()).is_err() {
                    if killed.load(Ordering::Acquire) {
                        return false;
                    }
                    std::thread::sleep(POLL);
                }
            }
            true
        },
    )?;
    if !killed.load(Ordering::Acquire) && element[..pos].iter().any(|&word| word != [0; 4]) {
        return Err(FrtError::AieSim(format!(
            "output `{}` ends with {pos} of {} words in a nonzero partial element",
            plio.name,
            element.len()
        )));
    }
    Ok(())
}
