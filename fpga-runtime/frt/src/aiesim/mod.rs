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
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;

use frt_shm::SharedMemoryQueue;
use tapa_ir::aie::package::{HostStream as Plio, Manifest, GMIO_FRAMES_FILE, MANIFEST};

use crate::device::{AieSimulation, Device, HostBuffer, HostStream};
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

/// An output file and the words recorded on its host stream.
type Expected = (PathBuf, Plio, Vec<u32>);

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
    fn start(
        &mut self,
        plio: &Plio,
        work: impl FnOnce(&Plio, &AtomicBool) -> Result<T> + Send + 'static,
    ) -> Result<()> {
        let (port, stop) = (plio.clone(), Arc::clone(&self.stop));
        self.threads.push_back(
            std::thread::Builder::new()
                .name(format!("aiesim-{}", plio.name))
                .spawn(move || work(&port, &stop))?,
        );
        Ok(())
    }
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
    expected: Vec<Expected>,
    // Keep the simulator files alive through the last relay.
    dir: tempfile::TempDir,
}

impl Drop for Run {
    fn drop(&mut self) {
        // try_wait reaps an exited child. Its pid is no longer ours to signal.
        if !self.exited.load(Ordering::Acquire) {
            kill_group(&self.child);
            let _ = self.child.wait();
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

    fn queue(&self, plio: &Plio) -> Result<SharedMemoryQueue> {
        let path = self.streams.get(&plio.index).ok_or_else(|| {
            FrtError::AieSim(format!("the stream `{}` was never bound", plio.name))
        })?;
        let queue = SharedMemoryQueue::open(path)?;
        check_width(&queue, plio)?;
        Ok(queue)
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

    fn spawn(&self, dir: tempfile::TempDir, expected: Vec<Expected>) -> Result<Run> {
        let simulator = self.manifest.simulator;
        let out = File::create(dir.path().join("simulator.log"))?;
        // The simulator signals its whole process group when it exits, so it
        // gets one of its own instead of the host program's.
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
            .process_group(0)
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
            make_fifo(&plio_file(dir.path(), plio, gmio))?;
        }
        let mut run = self.spawn(dir, Vec::new())?;
        for ((plio, gmio), queue) in self.streams().zip(queues) {
            let file = plio_file(run.dir.path(), plio, gmio);
            let exited = Arc::clone(&run.exited);
            run.relays.start(plio, move |port, stop| {
                block_sigpipe();
                if port.input {
                    relay_input(&file, &queue, port, &exited)
                } else {
                    relay_output(&file, &queue, port, &exited, stop)
                }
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
            let words = handle.join().map_err(|_panic| {
                FrtError::AieSim(format!("the copy of `{}` panicked", plio.name))
            })??;
            let file = plio_file(dir.path(), plio, gmio);
            if plio.input {
                let mut beats = plio::BeatWriter::new(plio.beat_words, plio.transfer_words);
                let mut text = beats.push(&words);
                text.push_str(&beats.finish());
                std::fs::write(file, text)?;
            } else {
                if gmio {
                    let frame = plio.transfer_words.get() as usize;
                    let _ = writeln!(frames, "{}", words.len().div_ceil(frame));
                }
                expected.push((file, plio.clone(), words));
            }
        }
        std::fs::write(dir.path().join(GMIO_FRAMES_FILE), frames)?;
        self.spawn(dir, expected)
    }

    /// A replay starts once every copy has closed. A poll observes child
    /// completion, but leaves the relays for finish or cancellation.
    fn advance(&mut self, wait: bool) -> Result<bool> {
        let mut run = match std::mem::replace(&mut self.state, State::Finished(0)) {
            State::Running(run) => run,
            State::Recording { dir, copies }
                if wait || copies.threads.iter().all(JoinHandle::is_finished) =>
            {
                self.start_replay(dir, copies)?
            }
            state @ (State::Idle | State::Recording { .. } | State::Finished(_)) => {
                self.state = state;
                return Ok(matches!(self.state, State::Finished(_)));
            }
        };
        if wait {
            self.reap(run)?;
            return Ok(true);
        }
        let status = run.child.try_wait();
        if matches!(status, Ok(Some(_))) {
            run.exited.store(true, Ordering::Release);
        }
        self.state = State::Running(run);
        Ok(status?.is_some())
    }

    fn reap(&mut self, mut run: Run) -> Result<()> {
        let status = run.child.wait()?;
        run.exited.store(true, Ordering::Release);
        self.state = State::Finished(crate::elapsed_ns(run.started));
        let mut failure = (!status.success()).then_some(FrtError::SimFailed(status));
        for ((plio, _), handle) in self.streams().zip(run.relays.threads.drain(..)) {
            let error = match handle.join() {
                Ok(result) => result.err(),
                Err(_) => Some(FrtError::AieSim(format!(
                    "the relay of `{}` panicked",
                    plio.name
                ))),
            };
            failure = failure.or(error);
        }
        if failure.is_none() {
            failure = check_outputs(&run.expected).err();
        }
        if let Some(error) = failure {
            if let Ok(text) = std::fs::read_to_string(run.dir.path().join("simulator.log")) {
                let lines: Vec<&str> = text.lines().collect();
                eprintln!("{}", lines[lines.len().saturating_sub(30)..].join("\n"));
            }
            return Err(error);
        }
        Ok(())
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

/// Compares each output the simulator wrote with what software simulation
/// pushed on it, printing one line per output with its timing.
fn check_outputs(expected: &[Expected]) -> Result<()> {
    let mut differing = Vec::new();
    for (file, plio, want) in expected {
        let mut parser = plio::LineParser::default();
        let mut got = Vec::new();
        // An output the graph never wrote to has no file.
        if let Ok(text) = std::fs::read(file) {
            parser.feed(&text, &mut got);
            parser.feed(b"\n", &mut got);
        }
        let mut line = format!("{}: {} of {} words", plio.name, got.len(), want.len());
        line.push_str(&plio::timing(&parser.beat_times_ns));
        if let Some(index) = plio::first_mismatch(&got, want, plio.transfer_words.get() as usize) {
            differing.push(plio.name.clone());
            let _ = match (got.get(index), want.get(index)) {
                (Some(got), Some(want)) => write!(
                    line,
                    ", first mismatch at word {index}: got {got}, expected {want}"
                ),
                _ => write!(line, ", unexpected data at word {index}"),
            };
        }
        println!("{line}");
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

impl Device for AieSimDevice {
    fn host_streams(&self) -> Vec<HostStream> {
        self.streams()
            .map(|(plio, _)| HostStream {
                index: plio.index,
                name: plio.name.clone(),
                kernel_reads: plio.input,
                ring: None,
            })
            .collect()
    }

    fn host_tasks(&self) -> &[tapa_ir::HostTask] {
        &self.manifest.host_tasks
    }

    fn aie_simulation(&self) -> Option<AieSimulation> {
        Some(self.manifest.simulator)
    }

    fn set_scalar_arg(&mut self, index: u32, value: &[u8]) -> Result<()> {
        let mut bits = [0u8; 8];
        let len = value.len().min(8);
        bits[..len].copy_from_slice(&value[..len]);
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
        let queues = self
            .streams()
            .map(|(port, _)| self.queue(port))
            .collect::<Result<Vec<_>>>()?;
        self.state = match self.manifest.simulator {
            AieSimulation::Live => State::Running(self.start_live(dir, queues)?),
            AieSimulation::Replay => {
                let mut copies = Workers::default();
                for ((port, _), queue) in self.streams().zip(queues) {
                    copies.start(port, move |plio, stop| Ok(record(&queue, plio, stop)))?;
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

fn kill_group(child: &Child) {
    if let Ok(pid) = libc::pid_t::try_from(child.id()) {
        // SAFETY: signals the simulator's own process group.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
}

fn make_fifo(path: &Path) -> Result<()> {
    let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())
        .map_err(|e| FrtError::AieSim(e.to_string()))?;
    // SAFETY: `c_path` is a valid NUL-terminated path.
    if unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

/// A write to a pipe the simulator has closed must fail with `EPIPE`, not
/// end the host program.
fn block_sigpipe() {
    let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    // SAFETY: `sigemptyset` initializes the set it is given.
    unsafe { libc::sigemptyset(set.as_mut_ptr()) };
    // SAFETY: `set` was initialized just above.
    let mut set = unsafe { set.assume_init() };
    // SAFETY: `set` is an initialized signal set.
    unsafe { libc::sigaddset(&raw mut set, libc::SIGPIPE) };
    // SAFETY: changes only the calling thread's signal mask.
    unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut()) };
}

/// A host queue slot holds one `elem_t<T>`: the element's data, then its
/// end-of-transmission flag byte, then any padding to the slot width. Both
/// of the host's encodings put the flag right after the data, which for an
/// AI Engine stream element is a whole number of 32-bit words.
const fn eot_offset(plio: &Plio) -> usize {
    plio.element_words.get() as usize * 4
}

/// The element's data as little-endian 32-bit words.
fn element_words(slot: &[u8], plio: &Plio) -> Vec<u32> {
    slot[..eot_offset(plio)]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|w| u32::from_le_bytes(*w))
        .collect()
}

/// Whether the queue's slots can hold the PLIO's elements and their flag.
fn check_width(queue: &SharedMemoryQueue, plio: &Plio) -> Result<()> {
    if queue.width() <= eot_offset(plio) {
        return Err(FrtError::AieSim(format!(
            "the host stream `{}` has {}-byte slots, too narrow for {}-word elements",
            plio.name,
            queue.width(),
            plio.element_words
        )));
    }
    Ok(())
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
    let mut pipe = loop {
        match OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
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
    set_blocking(&pipe)?;
    let mut beats = plio::BeatWriter::new(plio.beat_words, plio.transfer_words);
    let mut element = vec![0u8; queue.width()];
    loop {
        if !queue.pop_into(&mut element) {
            if exited.load(Ordering::Acquire) {
                return Ok(());
            }
            std::thread::sleep(POLL);
            continue;
        }
        if element[eot_offset(plio)] != 0 {
            break;
        }
        let lines = beats.push(&element_words(&element, plio));
        if write_lines(&mut pipe, &lines)?.is_none() {
            return Ok(());
        }
    }
    let rest = beats.finish();
    write_lines(&mut pipe, &rest)?;
    Ok(())
}

/// `Some(())` once written, `None` when the simulator closed the pipe.
fn write_lines(pipe: &mut File, lines: &str) -> Result<Option<()>> {
    match pipe.write_all(lines.as_bytes()) {
        Ok(()) => Ok(Some(())),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn set_blocking(file: &File) -> Result<()> {
    use std::os::fd::AsRawFd;
    let fd = file.as_raw_fd();
    // SAFETY: `fd` is an open descriptor owned by `file`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // SAFETY: as above; only the status flags change.
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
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
    let width = queue.width();
    let per_element = plio.element_words.get() as usize;
    let mut parser = plio::LineParser::default();
    let mut words = Vec::new();
    let mut input: Option<File> = None;
    let mut chunk = vec![0u8; 1 << 16];
    loop {
        let done = exited.load(Ordering::Acquire);
        if input.is_none() {
            input = File::open(file).ok();
        }
        let read = match &mut input {
            Some(f) => f.read(&mut chunk)?,
            None => 0,
        };
        if read == 0 {
            if done {
                break;
            }
            std::thread::sleep(POLL);
            continue;
        }
        parser.feed(&chunk[..read], &mut words);
        let whole = words.len() / per_element * per_element;
        for value in words[..whole].chunks(per_element) {
            // The flag and the padding stay clear.
            let mut element: Vec<u8> = value.iter().flat_map(|w| w.to_le_bytes()).collect();
            element.resize(width, 0);
            while queue.try_push(&element).is_err() {
                if killed.load(Ordering::Acquire) {
                    return Ok(());
                }
                std::thread::sleep(POLL);
            }
        }
        words.drain(..whole);
    }
    Ok(())
}

/// The host's copy of a stream -> words, until the host closes the copy.
fn record(queue: &SharedMemoryQueue, plio: &Plio, stop: &AtomicBool) -> Vec<u32> {
    let mut element = vec![0u8; queue.width()];
    let mut words = Vec::new();
    while !stop.load(Ordering::Acquire) {
        if !queue.pop_into(&mut element) {
            std::thread::sleep(POLL);
            continue;
        }
        if element[eot_offset(plio)] != 0 {
            break;
        }
        words.extend(element_words(&element, plio));
    }
    words
}
