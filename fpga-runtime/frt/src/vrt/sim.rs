//! RTL simulation of one SLASH VBIN through its `vpp_sim` process.

use super::ctrl::{Backend, Control};
use super::vbin::{MemoryTarget, Vbin};
use super::zmq::{FrameTransport, ZmqTransport};
use crate::device::HostBuffer;
use crate::error::{FrtError, Result};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::ops::Range;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const HBM_BASE: u64 = 0x40_0000_0000;
const DDR_BASE: u64 = 0x600_0000_0000;
const MEMORY_WINDOW_BYTES: u64 = 128 * 1024 * 1024;
const BUFFER_ALIGNMENT: u64 = 4096;
const PROCESS_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const PROCESS_EXIT_POLL: Duration = Duration::from_millis(10);

struct BufferBinding {
    host: HostBuffer,
    memory: Range<u64>,
}

/// Free byte ranges, keyed by their first address. All HBM banks use
/// the same simulated BRAM, separate from the DDR window.
struct MemoryWindows(BTreeMap<u64, u64>);

impl MemoryWindows {
    fn new() -> Self {
        Self(BTreeMap::from(
            [HBM_BASE, DDR_BASE].map(|base| (base, base + MEMORY_WINDOW_BYTES)),
        ))
    }

    fn allocate(
        &mut self,
        target: MemoryTarget,
        bytes: u64,
        previous: Option<&Range<u64>>,
    ) -> Result<Range<u64>> {
        let (base, label) = match target {
            MemoryTarget::Ddr => (DDR_BASE, "DDR"),
            MemoryTarget::Hbm(_) | MemoryTarget::HbmVnoc => (HBM_BASE, "HBM"),
        };
        let size = bytes
            .checked_next_multiple_of(BUFFER_ALIGNMENT)
            .filter(|&n| n > 0)
            .ok_or_else(|| {
                FrtError::Vrt(format!("{label} simulation buffer size overflow or zero"))
            })?;

        // Rebinding storage without changing the page count keeps its
        // address. Only resizing needs a tentative layout.
        if let Some(old) = previous.filter(|old| old.end - old.start == size) {
            return Ok(old.clone());
        }
        let mut resized = previous.map(|_| self.0.clone());
        let free = resized.as_mut().unwrap_or(&mut self.0);
        if let Some(old) = previous {
            let end = free.remove(&old.end).unwrap_or(old.end);
            match free.range_mut(..old.start).next_back() {
                Some((_, left)) if *left == old.start => *left = end,
                _ => {
                    free.insert(old.start, end);
                }
            }
        }
        let (&start, &end) = free
            .range(base..base + MEMORY_WINDOW_BYTES)
            .find(|&(&start, &end)| size <= end - start)
            .ok_or_else(|| {
                FrtError::Vrt(format!(
                    "{label} simulation allocation of {bytes} bytes does not fit the 128MiB window"
                ))
            })?;
        free.remove(&start);
        if start + size < end {
            free.insert(start + size, end);
        }
        if let Some(updated) = resized {
            self.0 = updated;
        }
        Ok(start..start + size)
    }
}

struct SimProcess {
    child: Option<Child>,
}

impl SimProcess {
    fn spawn(executable: &Path, directory: &Path, endpoint: &str) -> Result<Self> {
        let child = Command::new(executable)
            .current_dir(directory)
            .arg(endpoint)
            .stdin(Stdio::null())
            .spawn()
            .map_err(|error| {
                FrtError::Vrt(format!(
                    "cannot launch SLASH simulator `{}`: {error}",
                    executable.display()
                ))
            })?;
        Ok(Self { child: Some(child) })
    }

    fn shutdown(&mut self) {
        let Some(child) = &mut self.child else {
            return;
        };
        let started = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        tracing::warn!(%status, "SLASH simulator exited unsuccessfully");
                    }
                    self.child = None;
                    return;
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::warn!(%error, "cannot poll the SLASH simulator during cleanup");
                    break;
                }
            }
            if started.elapsed() >= PROCESS_EXIT_TIMEOUT {
                tracing::warn!("SLASH simulator did not exit after the exit command; killing it");
                break;
            }
            std::thread::sleep(PROCESS_EXIT_POLL);
        }

        let Some(mut child) = self.child.take() else {
            return;
        };
        if let Err(error) = child.kill() {
            if error.kind() != std::io::ErrorKind::InvalidInput {
                tracing::warn!(%error, "cannot kill the SLASH simulator");
            }
        }
        match child.wait() {
            Ok(status) if !status.success() => {
                tracing::debug!(%status, "SLASH simulator stopped during cleanup");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "cannot reap the SLASH simulator");
            }
        }
    }
}

impl Drop for SimProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

pub struct SimDevice {
    transport: Box<dyn FrameTransport>,
    process: Option<SimProcess>,
    // Own the extraction directory until after the process and transport
    // have stopped; xsim.dir and the IPC endpoint live under this directory.
    _extraction: tempfile::TempDir,
    windows: MemoryWindows,
    control: Control,
    buffers: BTreeMap<u32, BufferBinding>,
    session_active: bool,
}

fn reply_error(reply: &[u8], command: &str) -> Result<()> {
    if reply == b"ERR" || reply.starts_with(b"ERR:") || reply.starts_with(b"ERR ") {
        return Err(FrtError::Vrt(format!(
            "SLASH simulation `{command}` failed: {}",
            String::from_utf8_lossy(reply)
        )));
    }
    Ok(())
}

fn expect_ok(reply: &[u8], command: &str) -> Result<()> {
    reply_error(reply, command)?;
    if reply == b"OK" {
        Ok(())
    } else {
        Err(FrtError::Vrt(format!(
            "SLASH simulation `{command}` returned an unexpected reply: {}",
            String::from_utf8_lossy(reply)
        )))
    }
}

fn json_reply<T: DeserializeOwned>(reply: &[u8], what: &str) -> Result<T> {
    reply_error(reply, what)?;
    serde_json::from_slice(reply).map_err(|error| {
        FrtError::Vrt(format!(
            "invalid SLASH simulation {what} reply `{}`: {error}",
            String::from_utf8_lossy(reply)
        ))
    })
}

fn validated_vpp_sim(vbin: &Vbin) -> Result<PathBuf> {
    let executable = vbin
        .simulation_executable
        .as_ref()
        .ok_or_else(|| FrtError::Vrt("simulation VBIN contains no vpp_sim executable".into()))?;
    let root = fs::canonicalize(vbin.extraction_dir()).map_err(|error| {
        FrtError::Vrt(format!(
            "cannot validate the VBIN extraction directory: {error}"
        ))
    })?;
    let executable = fs::canonicalize(executable)
        .map_err(|error| FrtError::Vrt(format!("cannot validate extracted vpp_sim: {error}")))?;
    if !executable.starts_with(&root)
        || executable.file_name().and_then(|n| n.to_str()) != Some("vpp_sim")
    {
        return Err(FrtError::Vrt(
            "extracted vpp_sim is outside the VBIN extraction directory".into(),
        ));
    }
    let metadata = fs::symlink_metadata(&executable)
        .map_err(|error| FrtError::Vrt(format!("cannot inspect extracted vpp_sim: {error}")))?;
    if !metadata.is_file() {
        return Err(FrtError::Vrt(
            "extracted vpp_sim is not a regular file".into(),
        ));
    }
    // Do not rely on archived mode bits for execution. Restore only owner
    // execute on the validated simulator, never on xsim payload files.
    let mut permissions = metadata.permissions();
    permissions.set_mode(permissions.mode() | 0o100);
    fs::set_permissions(&executable, permissions).map_err(|error| {
        FrtError::Vrt(format!(
            "cannot make extracted vpp_sim executable `{}`: {error}",
            executable.display()
        ))
    })?;
    Ok(executable)
}

fn endpoint(vbin: &Vbin) -> Result<String> {
    let socket = vbin.extraction_dir().join("zmq.socket");
    let socket = socket
        .to_str()
        .ok_or_else(|| FrtError::Vrt("non-UTF-8 SLASH simulation IPC socket path".into()))?;
    Ok(format!("ipc://{socket}"))
}

// Device buffers remain borrowed while the transport sends or receives.
impl dyn FrameTransport + '_ {
    fn command(&mut self, command: &Value, binary: Option<&[u8]>) -> Result<Vec<u8>> {
        let json = serde_json::to_vec(command)
            .map_err(|error| FrtError::Vrt(format!("cannot encode ZMQ command: {error}")))?;
        match binary {
            Some(binary) => self.request(&[&json, binary]),
            None => self.request(&[&json]),
        }
    }

    fn populate(&mut self, address: u64, data: &[u8]) -> Result<()> {
        let reply = self.command(
            &json!({"command": "populate", "addr": address, "size": data.len()}),
            Some(data),
        )?;
        expect_ok(&reply, "populate")
    }

    fn fetch_buffer(&mut self, address: u64, size: usize) -> Result<Vec<u8>> {
        let reply = self.command(
            &json!({"command": "fetch", "type": "buffer", "addr": address, "size": size}),
            None,
        )?;
        let data: Vec<u8> = json_reply(&reply, "buffer fetch")?;
        if data.len() != size {
            return Err(FrtError::Vrt(format!(
                "SLASH simulation buffer fetch at {address:#x} returned {} bytes, expected {size}",
                data.len()
            )));
        }
        Ok(data)
    }
}

impl SimDevice {
    pub fn open(vbin: Vbin) -> Result<Self> {
        let executable = validated_vpp_sim(&vbin)?;
        let endpoint = endpoint(&vbin)?;
        // Load/connect libzmq before creating a child. If spawning then fails,
        // transport Drop closes the socket and context without libvrtd involvement.
        let transport = ZmqTransport::connect(&endpoint)?;
        let process = SimProcess::spawn(&executable, vbin.extraction_dir(), &endpoint)?;
        let mut this = Self::new(vbin, Box::new(transport), Some(process));
        this.start_session()?;
        Ok(this)
    }

    fn new(vbin: Vbin, transport: Box<dyn FrameTransport>, process: Option<SimProcess>) -> Self {
        Self {
            transport,
            process,
            _extraction: vbin.temp_dir,
            windows: MemoryWindows::new(),
            control: Control::new(vbin.kernel),
            buffers: BTreeMap::new(),
            session_active: false,
        }
    }

    fn start_session(&mut self) -> Result<()> {
        let reply = self.transport.command(&json!({"command": "start"}), None)?;
        expect_ok(&reply, "start")?;
        self.session_active = true;
        Ok(())
    }

    fn exit_session(&mut self) -> Result<()> {
        let result = self
            .transport
            .command(&json!({"command": "exit"}), None)
            .and_then(|reply| expect_ok(&reply, "exit"));
        self.session_active = false;
        result
    }

    fn shutdown(&mut self) {
        if self.session_active {
            if let Err(error) = self.exit_session() {
                tracing::warn!(%error, "cannot stop the SLASH simulation session cleanly");
            }
        }
        self.transport.close();
        if let Some(process) = &mut self.process {
            process.shutdown();
        }
    }
}

impl Backend for SimDevice {
    const LABEL: &'static str = "SLASH simulation";
    const CLOSE: &'static str = "closing the device exits vpp_sim";

    fn ctrl_write(&mut self, address: u64, value: u32) -> Result<()> {
        let reply = self.transport.command(
            &json!({"command": "reg", "addr": address, "val": value}),
            None,
        )?;
        expect_ok(&reply, "reg")
    }

    fn ctrl_read(&mut self, address: u64) -> Result<u32> {
        let reply = self.transport.command(
            &json!({"command": "fetch", "type": "scalar", "addr": address}),
            None,
        )?;
        json_reply(&reply, "scalar fetch")
    }

    fn control(&self) -> &Control {
        &self.control
    }

    fn control_mut(&mut self) -> &mut Control {
        &mut self.control
    }

    fn buffer_address(&self, index: u32) -> Option<u64> {
        self.buffers.get(&index).map(|binding| binding.memory.start)
    }

    fn bind_buffer(
        &mut self,
        index: u32,
        host: HostBuffer,
        target: MemoryTarget,
        size: u64,
    ) -> Result<()> {
        let old = self.buffers.get(&index).map(|binding| &binding.memory);
        let memory = self.windows.allocate(target, size, old)?;
        self.buffers.insert(index, BufferBinding { host, memory });
        Ok(())
    }

    fn upload(&mut self) -> Result<()> {
        for (index, binding) in &self.buffers {
            let Some(data) = binding.host.input() else {
                continue;
            };
            self.transport
                .populate(binding.memory.start, data)
                .map_err(|error| {
                    FrtError::Vrt(format!(
                        "cannot upload simulation buffer argument {index}: {error}"
                    ))
                })?;
        }
        Ok(())
    }

    fn download(&mut self) -> Result<()> {
        for (index, binding) in &mut self.buffers {
            let Some((_, bytes)) = binding.host.download() else {
                continue;
            };
            let data = self
                .transport
                .fetch_buffer(binding.memory.start, bytes)
                .map_err(|error| {
                    FrtError::Vrt(format!(
                        "cannot download simulation buffer argument {index}: {error}"
                    ))
                })?;
            binding.host.copy_back(&data);
        }
        Ok(())
    }
}

impl Drop for SimDevice {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        endpoint, validated_vpp_sim, Backend, FrameTransport, MemoryWindows, SimDevice, SimProcess,
        DDR_BASE, HBM_BASE, MEMORY_WINDOW_BYTES,
    };
    use crate::device::{BufferAccess, Device, HostBuffer};
    use crate::error::{FrtError, Result};
    use crate::vrt::vbin::{MemoryTarget, Vbin};
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tar::{Builder, Header};

    const BASE: u64 = 0x202_0000_0000;
    const MAP: &str = r#"<SystemMap>
  <Platform>Simulation</Platform>
  <ClockFrequency>300000000</ClockFrequency>
  <Kernel>
    <Name>VecAdd_0</Name>
    <BaseAddress>0x20200000000</BaseAddress>
    <Range>0x1000</Range>
    <functional_args>
      <arg idx="0" name="a" type="buffer" offset="0x10" range="64" r="1" w="1" port="m_axi_a" />
      <arg idx="1" name="n" type="scalar" offset="0x34" range="64" r="1" w="1" />
    </functional_args>
    <connection port="m_axi_a" target="HBM0" />
  </Kernel>
</SystemMap>"#;

    #[derive(Debug)]
    struct RecordedRequest {
        command: Value,
        frames: Vec<Vec<u8>>,
    }

    #[derive(Default)]
    struct FakeState {
        requests: Vec<RecordedRequest>,
        registers: BTreeMap<u64, u32>,
        lose_start_reply: bool,
        memory: BTreeMap<u64, Vec<u8>>,
        closed: bool,
    }

    struct FakeTransport {
        state: Arc<Mutex<FakeState>>,
        exit_marker: Option<PathBuf>,
    }

    impl FakeTransport {
        fn new(state: Arc<Mutex<FakeState>>) -> Self {
            Self {
                state,
                exit_marker: None,
            }
        }

        fn with_exit_marker(state: Arc<Mutex<FakeState>>, marker: PathBuf) -> Self {
            Self {
                state,
                exit_marker: Some(marker),
            }
        }
    }

    impl FrameTransport for FakeTransport {
        fn request(&mut self, frames: &[&[u8]]) -> Result<Vec<u8>> {
            let command: Value = serde_json::from_slice(frames[0])
                .map_err(|error| FrtError::Vrt(format!("bad fake request: {error}")))?;
            let name = command["command"].as_str().unwrap_or_default().to_owned();
            self.state
                .lock()
                .expect("fake state")
                .requests
                .push(RecordedRequest {
                    command: command.clone(),
                    frames: frames.iter().map(|frame| frame.to_vec()).collect(),
                });
            match name.as_str() {
                "start" => Ok(b"OK".to_vec()),
                "exit" => {
                    if let Some(marker) = &self.exit_marker {
                        fs::write(marker, []).map_err(FrtError::from)?;
                    }
                    Ok(b"OK".to_vec())
                }
                "reg" => {
                    let address = command["addr"].as_u64().expect("register address");
                    let value = command["val"]
                        .as_u64()
                        .and_then(|value| u32::try_from(value).ok())
                        .expect("register value");
                    let mut state = self.state.lock().expect("fake state");
                    state.registers.insert(address, value);
                    if address == BASE && state.lose_start_reply {
                        return Err(FrtError::Vrt("lost START reply".into()));
                    }
                    Ok(b"OK".to_vec())
                }
                "populate" => {
                    if frames.len() != 2 {
                        return Err(FrtError::Vrt("populate needs two frames".into()));
                    }
                    let address = command["addr"].as_u64().expect("buffer address");
                    let size = usize::try_from(command["size"].as_u64().expect("buffer size"))
                        .expect("fake buffer size");
                    if frames[1].len() != size {
                        return Err(FrtError::Vrt("populate size does not match frame 1".into()));
                    }
                    self.state
                        .lock()
                        .expect("fake state")
                        .memory
                        .insert(address, frames[1].to_vec());
                    Ok(b"OK".to_vec())
                }
                "fetch" if command["type"] == "scalar" => {
                    let address = command["addr"].as_u64().expect("scalar address");
                    let value = self
                        .state
                        .lock()
                        .expect("fake state")
                        .registers
                        .get(&address)
                        .copied()
                        .unwrap_or(0);
                    Ok(serde_json::to_vec(&value).expect("scalar reply"))
                }
                "fetch" if command["type"] == "buffer" => {
                    let address = command["addr"].as_u64().expect("buffer address");
                    let size = usize::try_from(command["size"].as_u64().expect("buffer size"))
                        .expect("fake buffer size");
                    let state = self.state.lock().expect("fake state");
                    let data = state.memory.get(&address).ok_or_else(|| {
                        FrtError::Vrt(format!("fake has no buffer at {address:#x}"))
                    })?;
                    if data.len() != size {
                        return Err(FrtError::Vrt("fake buffer has the wrong size".into()));
                    }
                    Ok(serde_json::to_vec(data).expect("buffer reply"))
                }
                _ => Err(FrtError::Vrt(format!("unknown fake command `{name}`"))),
            }
        }

        fn close(&mut self) {
            self.state.lock().expect("fake state").closed = true;
        }
    }

    fn append(archive: &mut Builder<&mut Vec<u8>>, path: &str, bytes: &[u8], mode: u32) {
        let mut header = Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(mode);
        header.set_cksum();
        archive
            .append_data(&mut header, path, bytes)
            .expect("append simulation fixture");
    }

    fn simulation_vbin(script: &[u8]) -> Vbin {
        let temp = tempfile::tempdir().expect("archive temp dir");
        let path = temp.path().join("design.vbin");
        let mut bytes = Vec::new();
        let mut archive = Builder::new(&mut bytes);
        append(&mut archive, "system_map.xml", MAP.as_bytes(), 0o644);
        append(&mut archive, "vpp_sim", script, 0o644);
        append(
            &mut archive,
            "xsim.dir/top_wrapper_behav/xsimk.so",
            b"model",
            0o644,
        );
        archive.finish().expect("finish simulation VBIN");
        drop(archive);
        fs::write(&path, bytes).expect("write simulation VBIN");
        Vbin::open(&path).expect("open simulation VBIN")
    }

    fn fake_device() -> (SimDevice, Arc<Mutex<FakeState>>) {
        let state = Arc::new(Mutex::new(FakeState::default()));
        let device = SimDevice::new(
            simulation_vbin(b"not launched"),
            Box::new(FakeTransport::new(Arc::clone(&state))),
            None,
        );
        (device, state)
    }

    #[test]
    fn protocol_uses_json_frame_zero_and_binary_populate_frame_one() {
        let (mut device, state) = fake_device();
        device.start_session().expect("start");
        device.ctrl_write(BASE + 0x34, 0x89ab_cdef).expect("reg");
        assert_eq!(
            device.ctrl_read(BASE + 0x34).expect("fetch scalar"),
            0x89ab_cdef
        );
        device
            .transport
            .populate(HBM_BASE, &[0, 1, 255])
            .expect("populate");
        assert_eq!(
            device
                .transport
                .fetch_buffer(HBM_BASE, 3)
                .expect("fetch buffer"),
            vec![0, 1, 255]
        );
        device.exit_session().expect("exit");

        let state = state.lock().expect("fake state");
        let requests = &state.requests;
        assert_eq!(requests.len(), 6);
        assert_eq!(
            requests
                .iter()
                .map(|request| request.command["command"].as_str().expect("command"))
                .collect::<Vec<_>>(),
            vec!["start", "reg", "fetch", "populate", "fetch", "exit"]
        );
        assert_eq!(
            requests
                .iter()
                .map(|request| request.frames.len())
                .collect::<Vec<_>>(),
            vec![1, 1, 1, 2, 1, 1]
        );
        assert_eq!(requests[1].command["addr"], BASE + 0x34);
        assert_eq!(requests[1].command["val"], 0x89ab_cdef_u32);
        assert_eq!(requests[2].command["type"], "scalar");
        assert_eq!(requests[3].command["addr"], HBM_BASE);
        assert_eq!(requests[3].command["size"], 3);
        assert_eq!(requests[3].frames[1], vec![0, 1, 255]);
        assert_eq!(requests[4].command["type"], "buffer");
        assert!(requests.iter().all(|request| {
            serde_json::from_slice::<Value>(&request.frames[0]).is_ok()
                && !request.frames[0].ends_with(&[0])
        }));
    }

    #[test]
    fn device_lowers_scalars_and_buffer_addresses_to_absolute_words() {
        let mut input = [0_u8; 4];
        let (mut device, state) = fake_device();
        // SAFETY: input outlives the device and is idle during transfers.
        let buffer = unsafe {
            HostBuffer::from_raw_parts(input.as_mut_ptr(), input.len(), BufferAccess::ReadOnly)
        }
        .expect("host buffer");
        device.set_buffer_arg(0, buffer).expect("bind buffer");
        // A missing scalar must leave both address registers untouched.
        assert!(device
            .exec()
            .expect_err("unbound n")
            .to_string()
            .contains("unbound scalar"));
        assert!(state.lock().expect("fake state").registers.is_empty());
        device
            .set_scalar_arg(1, &0x0123_4567_89ab_cdef_u64.to_le_bytes())
            .expect("bind scalar");
        device.exec().expect("exec");

        let state = state.lock().expect("fake state");
        let registers = state
            .requests
            .iter()
            .filter(|request| request.command["command"] == "reg")
            .map(|request| {
                (
                    request.command["addr"].as_u64().expect("address"),
                    request.command["val"].as_u64().expect("value"),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            registers,
            vec![
                (BASE + 0x10, u64::from(HBM_BASE as u32)),
                (BASE + 0x14, HBM_BASE >> 32),
                (BASE + 0x34, 0x89ab_cdef),
                (BASE + 0x38, 0x0123_4567),
                (BASE, 1),
            ]
        );
    }

    #[test]
    fn device_syncs_buffers_and_finishes_on_ctrl_done() {
        let mut host = [1_u8, 2, 3, 255];
        let (mut device, state) = fake_device();
        // SAFETY: host outlives the device and is idle during transfers.
        let buffer = unsafe {
            HostBuffer::from_raw_parts(host.as_mut_ptr(), host.len(), BufferAccess::ReadWrite)
        }
        .expect("host buffer");
        device.set_buffer_arg(0, buffer).expect("bind buffer");
        device
            .set_scalar_arg(1, &7_u32.to_le_bytes())
            .expect("bind scalar");
        device.write_to_device().expect("upload");
        assert_eq!(
            state.lock().expect("fake state").memory[&HBM_BASE],
            vec![1, 2, 3, 255]
        );
        device.exec().expect("exec");
        let mut fake = state.lock().expect("fake state");
        fake.registers.insert(BASE, 2);
        fake.memory.insert(HBM_BASE, vec![9, 8, 7, 6]);
        drop(fake);
        device.read_from_device().expect("finish and download");
        assert_eq!(host, [9, 8, 7, 6]);
        assert!(device.is_finished().expect("finished"));

        // A failed reply to a second START cannot reuse the old DONE.
        state.lock().expect("fake state").lose_start_reply = true;
        device.exec().expect_err("lost START reply");
        assert!(!device.is_finished().expect("still running"));
        assert!(device.set_scalar_arg(1, &8_u32.to_le_bytes()).is_err());
        state.lock().expect("fake state").registers.insert(BASE, 2);
        device.finish().expect("new DONE");
        device
            .set_scalar_arg(1, &8_u32.to_le_bytes())
            .expect("idle");
        assert!(device
            .kill()
            .expect_err("kill is unsupported")
            .to_string()
            .contains("no kernel cancellation"));
        assert!(device
            .set_stream_arg(9, "unused")
            .expect_err("streams are unsupported")
            .to_string()
            .contains("host streams are unsupported"));
    }

    /// An empty `std::vector` passed as an mmap: the kernel's argument
    /// gets a placeholder address, and nothing moves to or from it.
    #[test]
    fn a_zero_length_buffer_binds_a_placeholder_no_transfer_touches() {
        let (mut device, state) = fake_device();
        // Replacing even a placeholder must not consume another page.
        for _ in 0..2 {
            // SAFETY: empty storage is never dereferenced.
            let empty = unsafe {
                HostBuffer::from_raw_parts(std::ptr::null_mut(), 0, BufferAccess::ReadWrite)
            }
            .expect("empty buffer");
            device
                .set_buffer_arg(0, empty)
                .expect("bind an empty buffer");
        }
        device
            .set_scalar_arg(1, &0_u32.to_le_bytes())
            .expect("bind scalar");
        device.write_to_device().expect("upload");
        device.exec().expect("exec");
        state.lock().expect("fake state").registers.insert(BASE, 2);
        device.read_from_device().expect("finish and download");
        let state = state.lock().expect("fake state");
        let commands = state
            .requests
            .iter()
            .map(|request| request.command["command"].as_str().expect("command"))
            .collect::<Vec<_>>();
        assert!(!commands.contains(&"populate"), "{commands:?}");
        assert_eq!(
            state
                .requests
                .iter()
                .filter(|request| request.command["type"] == "buffer")
                .count(),
            0
        );
        assert_eq!(state.registers[&(BASE + 0x10)], HBM_BASE as u32);
    }

    #[test]
    fn allocation_is_aligned_checked_and_nonoverlapping() {
        use MemoryTarget::{Ddr, Hbm, HbmVnoc};
        let mut windows = MemoryWindows::new();
        let first = windows.allocate(Hbm(0), 1, None).unwrap();
        let second = windows.allocate(Hbm(1), 1, None).unwrap();
        assert_eq!(first, HBM_BASE..HBM_BASE + 4096);
        assert_eq!(second, first.end..first.end + 4096);
        let ddr = windows.allocate(Ddr, 4097, None).unwrap();
        assert_eq!(ddr, DDR_BASE..DDR_BASE + 8192);
        assert!(windows
            .allocate(Hbm(0), u64::MAX, None)
            .unwrap_err()
            .to_string()
            .contains("overflow"));

        // A failed replacement leaves both live ranges intact.
        assert!(windows
            .allocate(Hbm(0), MEMORY_WINDOW_BYTES, Some(&first))
            .unwrap_err()
            .to_string()
            .contains("128MiB"));
        let tail = windows
            .allocate(Hbm(1), MEMORY_WINDOW_BYTES - 4096, Some(&second))
            .unwrap();
        assert_eq!(tail, first.end..HBM_BASE + MEMORY_WINDOW_BYTES);
        for hbm in [Hbm(63), HbmVnoc] {
            windows.allocate(hbm, 1, None).expect_err("full HBM window");
        }
        assert_eq!(windows.allocate(Hbm(0), 1, Some(&first)).unwrap(), first);
        assert_eq!(
            windows
                .allocate(Ddr, MEMORY_WINDOW_BYTES, Some(&ddr))
                .unwrap()
                .start,
            DDR_BASE
        );
    }

    #[test]
    fn process_receives_ipc_argument_and_is_exited_and_reaped() {
        let script = br#"#!/bin/sh
printf '%s\n' "$#" > argc.txt
printf '%s\n' "$1" > endpoint.txt
pwd > cwd.txt
: > ready
while [ ! -f exit.requested ]; do sleep 0.02; done
exit 0
"#;
        let vbin = simulation_vbin(script);
        let root = vbin.extraction_dir().to_path_buf();
        let model = root.join("xsim.dir/top_wrapper_behav/xsimk.so");
        let executable = validated_vpp_sim(&vbin).expect("validate vpp_sim");
        assert_ne!(
            fs::metadata(&executable)
                .expect("sim mode")
                .permissions()
                .mode()
                & 0o100,
            0
        );
        assert_eq!(
            fs::metadata(&model)
                .expect("model mode")
                .permissions()
                .mode()
                & 0o111,
            0
        );

        let endpoint = endpoint(&vbin).expect("endpoint");
        let process = SimProcess::spawn(&executable, &root, &endpoint).expect("spawn fake vpp_sim");
        let pid = process.child.as_ref().expect("child").id();
        let state = Arc::new(Mutex::new(FakeState::default()));
        let transport =
            FakeTransport::with_exit_marker(Arc::clone(&state), root.join("exit.requested"));
        let mut device = SimDevice::new(vbin, Box::new(transport), Some(process));
        device.session_active = true;

        for _ in 0..200 {
            if root.join("ready").exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(root.join("ready").exists(), "fake vpp_sim did not start");
        assert_eq!(
            fs::read_to_string(root.join("argc.txt"))
                .expect("argc")
                .trim(),
            "1"
        );
        assert_eq!(
            fs::read_to_string(root.join("endpoint.txt"))
                .expect("argv1")
                .trim(),
            endpoint
        );
        assert_eq!(
            Path::new(
                fs::read_to_string(root.join("cwd.txt"))
                    .expect("cwd")
                    .trim()
            )
            .canonicalize()
            .expect("canonical cwd"),
            root.canonicalize().expect("canonical extraction dir")
        );

        drop(device);
        assert!(state.lock().expect("fake state").closed);
        assert!(state
            .lock()
            .expect("fake state")
            .requests
            .iter()
            .any(|request| { request.command["command"] == "exit" }));
        // Drop waited and reaped the direct child rather than leaving a running
        // simulator or a zombie behind.
        let pid = i32::try_from(pid).expect("pid fits C int");
        // SAFETY: signal zero only probes the already-reaped child PID.
        let rc = unsafe { libc::kill(pid, 0) };
        assert_eq!(rc, -1, "simulator process {pid} still exists");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
    }

    #[test]
    fn malformed_and_error_replies_are_rejected() {
        let error = super::expect_ok(b"ERR no model", "start").expect_err("ERR reply");
        assert!(error.to_string().contains("no model"));
        super::json_reply::<u32>(b"[]", "scalar fetch").expect_err("not a scalar");
        super::expect_ok(b"null", "reg").expect_err("not OK");
    }
}
