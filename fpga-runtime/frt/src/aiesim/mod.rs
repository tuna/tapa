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

use crate::device::{AieSimulation, Device, HostBuffer, StreamVisitor};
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
    state: State,
}

enum State {
    Idle,
    /// The software run feeds copies until it closes all its streams.
    Recording {
        dir: tempfile::TempDir,
        copies: Workers<Vec<u32>>,
    },
    /// Live simulation or replay of recorded inputs.
    Running(Run),
    Finished(u64),
}

/// A group owns even the threads started before a later spawn failed.
#[derive(Default)]
struct Workers<T> {
    stop: Arc<AtomicBool>,
    threads: VecDeque<JoinHandle<Result<T>>>,
}

impl<T: Send + 'static> Workers<T> {
    fn finished(&self) -> bool {
        self.threads.iter().all(JoinHandle::is_finished)
    }

    fn start(
        &mut self,
        name: &str,
        work: impl FnOnce(&AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<()> {
        let stop = Arc::clone(&self.stop);
        self.threads.push_back(
            std::thread::Builder::new()
                .name(format!("aiesim-{name}"))
                .spawn(move || work(&stop))?,
        );
        Ok(())
    }
}

fn join_worker<T>(worker: JoinHandle<Result<T>>, kind: &str, port: &Plio) -> Result<T> {
    worker
        .join()
        .map_err(|_panic| FrtError::AieSim(format!("the {kind} of `{}` panicked", port.name)))?
}

impl<T> Drop for Workers<T> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for worker in self.threads.drain(..) {
            let _ = worker.join();
        }
    }
}

struct Run {
    child: Child,
    started: Instant,
    exited: Arc<AtomicBool>,
    relays: Workers<()>,
    expected: Vec<Vec<u32>>, // software outputs in manifest order
    // Keep the simulator files alive through the last relay.
    dir: tempfile::TempDir,
}

impl Drop for Run {
    fn drop(&mut self) {
        // try_wait reaps an exited child. Its pid is no longer ours to signal.
        if !self.exited.load(Ordering::Acquire) {
            let _ = crate::terminate_simulator(&mut self.child, libc::SIGTERM);
            self.exited.store(true, Ordering::Release);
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
            let queue = roles.open(&plio.name, dir, path)?;
            if queue.width() <= eot_offset(plio) {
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

    fn spawn(&self, dir: tempfile::TempDir, expected: Vec<Vec<u32>>) -> Result<Run> {
        let simulator = self.manifest.simulator;
        let out = File::create(dir.path().join("simulator.log"))?;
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
            .arg(format!("--input-dir={}", dir.path().display()))
            .arg(format!(
                "--output-dir={}",
                dir.path().join(OUTPUT_DIR).display()
            ))
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .stdout(out.try_clone()?)
            .stderr(out)
            .spawn()
            .map_err(|e| {
                FrtError::AieSim(format!(
                    "cannot run `{program}` ({e}); source the Vitis `settings64.sh` so it is on PATH"
                ))
            })?;
        Ok(Run {
            dir,
            expected,
            child,
            started: Instant::now(),
            exited: Arc::new(AtomicBool::new(false)),
            relays: Workers::default(),
        })
    }

    /// Every stream the host relays or records.
    fn streams(&self) -> impl Iterator<Item = (&Plio, bool)> {
        self.manifest
            .plios
            .iter()
            .map(|p| (p, false))
            .chain(self.manifest.gmios.iter().map(|g| (g, true)))
    }

    fn start_live(&self, dir: tempfile::TempDir, queues: Vec<SharedMemoryQueue>) -> Result<Run> {
        for (plio, gmio) in self.streams().filter(|(plio, _)| plio.input) {
            let file = plio_file(dir.path(), plio, gmio);
            let path = std::ffi::CString::new(file.as_os_str().as_encoded_bytes())
                .map_err(|e| FrtError::AieSim(e.to_string()))?;
            mkfifo(path.as_c_str(), Mode::S_IRUSR | Mode::S_IWUSR).map_err(std::io::Error::from)?;
        }
        let mut run = self.spawn(dir, Vec::new())?;
        for ((plio, gmio), queue) in self.streams().zip(queues) {
            let file = plio_file(run.dir.path(), plio, gmio);
            let exited = Arc::clone(&run.exited);
            let port = plio.clone();
            run.relays.start(&plio.name, move |stop| {
                // A closed simulator pipe must report EPIPE and leave the host running.
                let _ = SigSet::from(Signal::SIGPIPE).thread_block();
                if port.input {
                    relay_input(&file, &queue, &port, &exited)
                } else {
                    relay_output(&file, &queue, &port, &exited, stop)
                }
                .inspect_err(|_| stop.store(true, Ordering::Release))
            })?;
        }
        Ok(run)
    }

    fn start_replay(&self, dir: tempfile::TempDir, mut copies: Workers<Vec<u32>>) -> Result<Run> {
        let mut expected = Vec::new();
        let mut frames = String::new();
        // Copies and relays are launched in manifest order. Keep the
        // argument and file location on the manifest throughout the run.
        for (plio, gmio) in self.streams() {
            let handle = copies.threads.pop_front().expect("one copy per stream");
            let words = join_worker(handle, "copy", plio)?;
            if plio.input {
                let file = plio_file(dir.path(), plio, gmio);
                plio::write_beats(BufWriter::new(File::create(file)?), plio, words)?;
            } else {
                if gmio {
                    let frame = plio.transfer_words.get() as usize;
                    let _ = writeln!(frames, "{}", words.len().div_ceil(frame));
                }
                expected.push(words);
            }
        }
        std::fs::write(dir.path().join(GMIO_FRAMES_FILE), frames)?;
        self.spawn(dir, expected)
    }

    /// A replay starts once every copy has closed. A live run completes
    /// after the simulator exits and its last transfer reaches the host.
    fn advance(&mut self, wait: bool) -> Result<bool> {
        loop {
            if let (false, State::Running(run)) = (wait, &mut self.state) {
                let Some(status) = run.child.try_wait()? else {
                    // A failed relay can leave the simulator waiting for the host.
                    return Ok(run.relays.stop.load(Ordering::Acquire));
                };
                run.exited.store(true, Ordering::Release);
                // A consumer can share this coroutine worker. Let it drain
                // the queue before Finish blocks the worker joining the relay.
                return Ok(!status.success() || run.relays.finished());
            }
            match std::mem::replace(&mut self.state, State::Finished(0)) {
                State::Recording { dir, copies } if wait || copies.finished() => {
                    self.state = State::Running(self.start_replay(dir, copies)?);
                }
                State::Running(run) => return self.reap(run).map(|()| true),
                state @ (State::Idle | State::Recording { .. } | State::Finished(_)) => {
                    self.state = state;
                    return Ok(matches!(self.state, State::Finished(_)));
                }
            }
        }
    }

    fn reap(&mut self, mut run: Run) -> Result<()> {
        let mut interrupted = false;
        while !run.relays.threads.is_empty() && run.child.try_wait()?.is_none() {
            if run.relays.stop.load(Ordering::Acquire) {
                crate::terminate_simulator(&mut run.child, libc::SIGTERM)?;
                interrupted = true;
                break;
            }
            std::thread::sleep(POLL);
        }
        let status = run.child.wait()?;
        run.exited.store(true, Ordering::Release);
        self.state = State::Finished(crate::elapsed_ns(run.started));
        // Preserve the relay error when it caused the interruption.
        let mut failure = (!interrupted && !status.success()).then(|| {
            run.relays.stop.store(true, Ordering::Release);
            FrtError::SimFailed(status)
        });
        // Join every relay even when the simulator or an earlier relay failed.
        for ((plio, _), handle) in self.streams().zip(run.relays.threads.drain(..)) {
            let error = join_worker(handle, "relay", plio).err();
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
        if matches!(self.state, State::Running(_) | State::Recording { .. }) {
            return Err(FrtError::AieSim("a simulation is already active".into()));
        }
        // Validate the complete launch before a worker can consume any queue.
        let dir = self.run_dir()?;
        let queues = self.queues()?;
        self.state = match self.manifest.simulator {
            AieSimulation::Live => State::Running(self.start_live(dir, queues)?),
            AieSimulation::Replay => {
                let mut copies = Workers::default();
                for ((port, _), queue) in self.streams().zip(queues) {
                    let end = eot_offset(port);
                    copies.start(&port.name, move |stop| {
                        Ok(queue_words(&queue, end, stop).collect())
                    })?;
                }
                State::Recording { dir, copies }
            }
        };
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
        match self.state {
            State::Finished(ns) => ns,
            State::Idle | State::Recording { .. } | State::Running(_) => 0,
        }
    }
}

/// A host queue slot holds one `elem_t<T>`: the element's data, then its
/// end-of-transmission flag byte, then any padding to the slot width. Both
/// of the host's encodings put the flag right after the data, which for an
/// AI Engine stream element is a whole number of 32-bit words.
const fn eot_offset(plio: &Plio) -> usize {
    plio.element_words.get() as usize * 4
}

/// The same little-endian word stream feeds the live pipe and replay.
/// A queue slot belongs to one element, followed by its end-of-transmission flag.
fn queue_words<'a>(
    queue: &'a SharedMemoryQueue,
    end: usize,
    stop: &'a AtomicBool,
) -> impl Iterator<Item = u32> + 'a {
    let mut pos = end;
    let mut slot = vec![0; queue.width()];
    std::iter::from_fn(move || {
        if pos == end {
            loop {
                if stop.load(Ordering::Acquire) {
                    return None;
                }
                if queue.pop_into(&mut slot) {
                    break;
                }
                std::thread::sleep(POLL);
            }
            if slot[end] != 0 {
                return None;
            }
            pos = 0;
        }
        let word = slot.as_chunks::<4>().0[pos / 4];
        pos += 4;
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
    match plio::write_beats(pipe, plio, queue_words(queue, eot_offset(plio), exited)) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}

/// Simulator output file -> host queue, until the simulator has exited and
/// the file is read to its end, or the host killed the run. Words short of
/// a whole element at the end are the zero padding of the final beat and
/// are dropped.
fn relay_output(
    file: &Path,
    queue: &SharedMemoryQueue,
    plio: &Plio,
    exited: &AtomicBool,
    killed: &AtomicBool,
) -> Result<()> {
    let mut element = vec![0; queue.width()];
    let mut pos = 0;
    plio::read_output(
        file,
        || exited.load(Ordering::Acquire),
        |word| {
            // The flag byte and padding stay zero for the entire run.
            element[pos..pos + 4].copy_from_slice(&word.to_le_bytes());
            pos += 4;
            if pos == eot_offset(plio) {
                pos = 0;
                while queue.try_push(&element).is_err() {
                    if killed.load(Ordering::Acquire) {
                        return false;
                    }
                    std::thread::sleep(POLL);
                }
            }
            true
        },
    )?;
    Ok(())
}
