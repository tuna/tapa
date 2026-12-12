use crate::device::{range_fits, BufferAccess, Device, HostBuffer, HostRing};
use crate::env_bool;
use crate::instance::{open, ExecutionMode, Simulator};
use std::cell::RefCell;
use std::ffi::{c_void, CStr, CString};
use std::os::raw::{c_char, c_int};
use std::path::Path;

struct FrtInstanceHandle {
    device: Box<dyn Device>,
}

// A device borrow may last only for the enclosing FRT call. Keep that
// lifetime inside the callback for both queries and mutations.
fn query<T>(handle: *const c_void, read: impl FnOnce(&dyn Device) -> T) -> Option<T> {
    clear_last_error();
    // SAFETY: the caller passes null or a live handle from frt_instance_open
    // and allows shared access throughout this call.
    let handle = unsafe { handle.cast::<FrtInstanceHandle>().as_ref() };
    let handle = report(handle.ok_or("handle is null"))?;
    Some(read(&*handle.device))
}

fn update<T>(
    handle: *mut c_void,
    method: impl FnOnce(&mut dyn Device) -> crate::error::Result<T>,
) -> Option<T> {
    clear_last_error();
    // SAFETY: the caller passes null or a live handle from frt_instance_open
    // and allows exclusive access throughout this call.
    let handle = unsafe { handle.cast::<FrtInstanceHandle>().as_mut() };
    let handle = report(handle.ok_or("handle is null"))?;
    report(method(&mut *handle.device))
}

fn report<T>(result: Result<T, impl std::fmt::Display>) -> Option<T> {
    result
        .map_err(|error| set_last_error(error.to_string()))
        .ok()
}

fn instance_method_call(
    handle: *mut c_void,
    method: impl FnOnce(&mut dyn Device) -> crate::error::Result<()>,
) -> c_int {
    update(handle, method).map_or(-1, |()| 0)
}

thread_local! {
    /// Per-thread slot for the most recent FFI error message.
    ///
    /// A thread-local slot (rather than a global mutex) lets concurrent
    /// instances on different threads record errors without racing, and it
    /// keeps the `CString` alive in the slot so `frt_last_error_message`
    /// can hand out a pointer that stays valid until the slot is
    /// overwritten on the same thread.
    static LAST_ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
}

/// Record an error message on this thread's slot, replacing any previous
/// one. Embedded NUL bytes are blanked so the message survives `CString`.
pub fn set_last_error(msg: impl Into<String>) {
    let mut text = msg.into();
    if text.contains('\0') {
        text = text.replace('\0', " ");
    }
    LAST_ERROR.with(|cell| *cell.borrow_mut() = CString::new(text).ok());
}

/// Drop any previously recorded error on this thread's slot. Exported
/// functions call this on entry so a stale message from an earlier call is
/// not misattributed to a later, successful one.
pub fn clear_last_error() {
    LAST_ERROR.with(|cell| *cell.borrow_mut() = None);
}

fn read_string(ptr: *const c_char, field: &str) -> Result<Option<String>, String> {
    if ptr.is_null() {
        return Ok(None);
    }
    // SAFETY: ptr is non-null (checked above) and the caller guarantees it
    // points to a valid NUL-terminated C string.
    let c = unsafe { CStr::from_ptr(ptr) };
    c.to_str()
        .map(|value| Some(value.to_owned()))
        .map_err(|e| format!("invalid UTF-8 in {field}: {e}"))
}

/// Copy `text` into the caller's buffer as a NUL-terminated C string,
/// truncating to `buf_len - 1` bytes when the buffer is too small; a null
/// buffer or a zero length writes nothing. Callers that cannot accept a
/// truncated value must check the length before calling.
pub fn write_c_string(buf: *mut c_char, buf_len: usize, text: &str) {
    if buf.is_null() || buf_len == 0 {
        return;
    }
    let bytes = text.as_bytes();
    let len = bytes.len().min(buf_len - 1);
    // SAFETY: `buf` is non-null with `buf_len` writable bytes and
    // `len < buf_len`; `bytes` is a valid slice and the two ranges do not
    // overlap.
    unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), buf.cast::<u8>(), len) };
    // SAFETY: `len < buf_len`, so `buf.add(len)` is in bounds.
    let nul = unsafe { buf.add(len) };
    // SAFETY: `nul` is a valid, writable byte inside the caller's buffer.
    unsafe { nul.write(0) };
}

fn parse_simulator(sim: Option<&str>) -> Result<Simulator, String> {
    match sim.unwrap_or("xsim") {
        "verilator" => Ok(Simulator::Verilator),
        "xsim-legacy" | "xsim_legacy" | "legacy-xsim" => Ok(Simulator::Xsim { legacy: true }),
        "xsim" => Ok(Simulator::Xsim {
            legacy: env_bool(frt_shm::env::FRT_XSIM_LEGACY),
        }),
        other => Err(format!(
            "unknown simulator `{other}`; expected `xsim` or `verilator`"
        )),
    }
}

fn open_instance(path: &str, sim: Option<&str>) -> Result<Box<dyn Device>, String> {
    let path = Path::new(path);
    // Hardware ignores the simulator name, so only a cosim package may
    // reject an unknown one; a stray -cosim_simulator flag must not break
    // a bitstream run.
    let simulator = match ExecutionMode::of(path).map_err(|e| e.to_string())? {
        ExecutionMode::Hardware | ExecutionMode::Vrt | ExecutionMode::AieSim => {
            Simulator::Xsim { legacy: false }
        }
        ExecutionMode::Cosim => parse_simulator(sim)?,
    };
    open(path, &simulator).map_err(|e| e.to_string())
}

/// Return the error message recorded by the most recent failed `frt_*`
/// call on this thread, or null if the last call succeeded (or none ran).
///
/// The returned pointer borrows from a per-thread slot; it is valid until
/// the next `frt_*` call on this thread (or thread exit, whichever
/// comes first). Each thread has an independent error slot. Copy the
/// string if it must outlive that point.
#[no_mangle]
pub extern "C" fn frt_last_error_message() -> *const c_char {
    LAST_ERROR.with(|cell| {
        cell.borrow()
            .as_ref()
            .map_or(std::ptr::null(), |s: &CString| s.as_ptr())
    })
}

#[no_mangle]
pub extern "C" fn frt_instance_open(path: *const c_char, simulator: *const c_char) -> *mut c_void {
    clear_last_error();
    let open = || {
        let path = read_string(path, "path")?.ok_or("path is null")?;
        let sim = read_string(simulator, "simulator")?;
        open_instance(&path, sim.as_deref())
    };
    let Some(device) = report(open()) else {
        return std::ptr::null_mut();
    };
    let handle = FrtInstanceHandle { device };
    Box::into_raw(Box::new(handle)).cast::<c_void>()
}

#[no_mangle]
pub extern "C" fn frt_instance_close(handle: *mut c_void) {
    clear_last_error();
    if handle.is_null() {
        return;
    }
    // SAFETY: handle was created by frt_instance_open via Box::into_raw, and
    // this is the only place that reclaims ownership.  After this call the
    // handle must not be used again.
    let mut h = unsafe { Box::from_raw(handle.cast::<FrtInstanceHandle>()) };
    if !matches!(h.device.is_finished(), Ok(true)) {
        let _ = h.device.kill();
    }
}

#[no_mangle]
pub extern "C" fn frt_instance_set_scalar_bytes(
    handle: *mut c_void,
    index: u32,
    value: *const u8,
    size: usize,
) -> c_int {
    if value.is_null() && size != 0 {
        set_last_error("value is null");
        return -1;
    }
    if !range_fits(value, size) {
        set_last_error("scalar byte range is too large");
        return -1;
    }
    instance_method_call(handle, |device| {
        let bytes = if size == 0 {
            &[][..]
        } else {
            // SAFETY: the range fits a slice and does not wrap. The caller
            // guarantees that it is readable until this call returns.
            unsafe { std::slice::from_raw_parts(value, size) }
        };
        device.set_scalar_arg(index, bytes)
    })
}

/// Keep nonempty storage live and at a stable address until replaced or
/// the instance closes. The device needs readable inputs and writable
/// outputs, without concurrent host access during transfers.
#[no_mangle]
pub extern "C" fn frt_instance_set_buffer_arg_typed(
    handle: *mut c_void,
    index: u32,
    ptr: *mut u8,
    bytes: usize,
    tag: c_int,
) -> c_int {
    let Some(access) = BufferAccess::from_wire(tag) else {
        set_last_error(format!("unknown buffer access tag {tag}"));
        return -1;
    };
    // SAFETY: the host supplies the lifetime and access guarantees above.
    let buffer = unsafe { HostBuffer::from_raw_parts(ptr, bytes, access) };
    let Some(buffer) = report(buffer) else {
        return -1;
    };
    instance_method_call(handle, |device| device.set_buffer_arg(index, buffer))
}

#[no_mangle]
pub extern "C" fn frt_instance_set_stream_arg(
    handle: *mut c_void,
    index: u32,
    shm_path: *const c_char,
) -> c_int {
    let Some(path) = report(read_string(shm_path, "shm_path")) else {
        return -1;
    };
    instance_method_call(handle, |device| {
        device.set_stream_arg(index, path.as_deref().unwrap_or_default())
    })
}

/// A UTF-8 name borrowed for the duration of one binding callback.
#[repr(C)]
pub struct FrtName {
    data: *const c_char,
    len: usize,
}

impl From<&str> for FrtName {
    fn from(name: &str) -> Self {
        Self {
            data: name.as_ptr().cast(),
            len: name.len(),
        }
    }
}

/// How to handle a call in the hybrid plan.
#[repr(u8)]
pub enum FrtTaskKind {
    Pl,
    Aie,
    Inline,
}

/// Visit the immutable hybrid bindings once when the host opens the device.
/// Callbacks copy borrowed names and the optional ring before returning.
/// Each task precedes its stream slots, memory channels and nested calls.
/// A stream slot without a crossing has an empty name.
/// The memory channels are read requests, read data, write requests and
/// write responses. An unused channel has an empty name.
#[no_mangle]
pub extern "C" fn frt_instance_bindings(
    handle: *const c_void,
    context: *mut c_void,
    stream: extern "C" fn(*mut c_void, u32, FrtName, bool, *const HostRing),
    task: extern "C" fn(*mut c_void, FrtTaskKind, FrtName, u32),
    slot: extern "C" fn(*mut c_void, FrtName),
    memory: extern "C" fn(*mut c_void, u32, FrtName, FrtName, FrtName, FrtName),
) -> c_int {
    query(handle, |device| {
        for port in device.host_streams() {
            stream(
                context,
                port.index,
                port.name.as_str().into(),
                port.kernel_reads,
                port.ring
                    .as_ref()
                    .map_or(std::ptr::null(), std::ptr::from_ref),
            );
        }
        for call in device.host_tasks() {
            let (kind, streams, memories): (_, _, &[_]) = match call {
                tapa_ir::HostTask::Inline { name, invokes } => {
                    task(context, FrtTaskKind::Inline, name.as_str().into(), *invokes);
                    continue;
                }
                tapa_ir::HostTask::Pl { streams } => (FrtTaskKind::Pl, streams, &[]),
                tapa_ir::HostTask::Aie { streams, memories } => {
                    (FrtTaskKind::Aie, streams, memories)
                }
            };
            task(context, kind, "".into(), 0);
            let channel =
                |name: &Option<String>| FrtName::from(name.as_deref().unwrap_or_default());
            for name in streams {
                slot(context, channel(name));
            }
            for port in memories {
                memory(
                    context,
                    port.param,
                    channel(&port.read_requests),
                    channel(&port.read_data),
                    channel(&port.write_requests),
                    channel(&port.write_responses),
                );
            }
        }
        0
    })
    .unwrap_or(-1)
}

/// How the instance meets the host's software tasks when it runs only the
/// design's AI Engine graph: 1 relays every stream live, so the host runs
/// only the tasks off the graph's side and closes each stream the instance
/// reads once its software producer returns; 2 replays, so the host runs
/// the whole design and binds a copy of each stream, closed once the
/// software run ends. 0 for any other instance; -1 on an invalid handle.
#[no_mangle]
pub extern "C" fn frt_instance_aie_simulation(handle: *const c_void) -> c_int {
    query(handle, |device| match device.aie_simulation() {
        None => 0,
        Some(crate::device::AieSimulation::Live) => 1,
        Some(crate::device::AieSimulation::Replay) => 2,
    })
    .unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn frt_instance_write_to_device(handle: *mut c_void) -> c_int {
    instance_method_call(handle, |device| device.write_to_device())
}

#[no_mangle]
pub extern "C" fn frt_instance_read_from_device(handle: *mut c_void) -> c_int {
    instance_method_call(handle, |device| device.read_from_device())
}

#[no_mangle]
pub extern "C" fn frt_instance_exec(handle: *mut c_void) -> c_int {
    instance_method_call(handle, |device| device.exec())
}

/// Returns 1 if exec prepared a manual cosim run, 0 otherwise, or -1 for a null handle.
#[no_mangle]
pub extern "C" fn frt_instance_cosim_setup_only(handle: *const c_void) -> c_int {
    query(handle, |device| c_int::from(device.cosim_setup_only())).unwrap_or(-1)
}

#[no_mangle]
pub extern "C" fn frt_instance_finish(handle: *mut c_void) -> c_int {
    instance_method_call(handle, |device| device.finish())
}

#[no_mangle]
pub extern "C" fn frt_instance_kill(handle: *mut c_void) -> c_int {
    instance_method_call(handle, |device| device.kill())
}

/// Returns 1 when execution finished, 0 while it is running, or -1 on error.
#[no_mangle]
pub extern "C" fn frt_instance_is_finished(handle: *mut c_void) -> c_int {
    update(handle, |device| device.is_finished()).map_or(-1, c_int::from)
}

/// The launched compute's duration; an invalid handle maps to 0 (the error
/// is still recorded for `frt_last_error_message`).
#[no_mangle]
pub extern "C" fn frt_instance_compute_ns(handle: *mut c_void) -> u64 {
    query(handle, |device| device.compute_ns()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct ComputeDevice;

    impl Device for ComputeDevice {
        fn set_scalar_arg(&mut self, _: u32, _: &[u8]) -> crate::error::Result<()> {
            unreachable!()
        }

        fn set_buffer_arg(&mut self, _: u32, _: HostBuffer) -> crate::error::Result<()> {
            unreachable!()
        }

        fn set_stream_arg(&mut self, _: u32, _: &str) -> crate::error::Result<()> {
            unreachable!()
        }

        fn write_to_device(&mut self) -> crate::error::Result<()> {
            unreachable!()
        }

        fn read_from_device(&mut self) -> crate::error::Result<()> {
            unreachable!()
        }

        fn exec(&mut self) -> crate::error::Result<()> {
            unreachable!()
        }

        fn finish(&mut self) -> crate::error::Result<()> {
            unreachable!()
        }

        fn kill(&mut self) -> crate::error::Result<()> {
            unreachable!()
        }

        fn is_finished(&mut self) -> crate::error::Result<bool> {
            Ok(true)
        }

        fn compute_ns(&self) -> u64 {
            17
        }
    }

    #[test]
    fn simulator_names_parse() {
        assert!(matches!(
            parse_simulator(Some("verilator")),
            Ok(Simulator::Verilator)
        ));
        assert!(matches!(
            parse_simulator(Some("xsim")),
            Ok(Simulator::Xsim { .. })
        ));
        assert!(
            matches!(parse_simulator(None), Ok(Simulator::Xsim { .. })),
            "no name defaults to xsim",
        );
    }

    /// The legacy xsim spellings select the legacy mode directly; support
    /// for older Vivado versions is kept deliberately.
    #[test]
    fn legacy_simulator_spellings_parse_to_legacy_xsim() {
        for legacy in ["xsim-legacy", "xsim_legacy", "legacy-xsim"] {
            assert!(
                matches!(
                    parse_simulator(Some(legacy)),
                    Ok(Simulator::Xsim { legacy: true })
                ),
                "{legacy} must select the legacy xsim mode",
            );
        }
    }

    #[test]
    fn garbage_simulator_name_errors() {
        let err = parse_simulator(Some("not-a-simulator")).expect_err("garbage must error");
        assert_eq!(
            err,
            "unknown simulator `not-a-simulator`; expected `xsim` or `verilator`"
        );
    }

    #[test]
    fn impossible_host_ranges_never_reach_the_device() {
        let handle = Box::into_raw(Box::new(FrtInstanceHandle {
            device: Box::new(ComputeDevice),
        }))
        .cast::<c_void>();
        for (ptr, bytes) in [
            (std::ptr::null(), 1),
            (std::ptr::from_ref(&0_u8), usize::MAX),
            (std::ptr::without_provenance(usize::MAX), 2),
        ] {
            assert_eq!(frt_instance_set_scalar_bytes(handle, 0, ptr, bytes), -1);
            assert!(!frt_last_error_message().is_null());
            assert_eq!(
                frt_instance_set_buffer_arg_typed(
                    handle,
                    0,
                    ptr.cast_mut(),
                    bytes,
                    BufferAccess::ReadWrite as c_int
                ),
                -1
            );
            assert!(!frt_last_error_message().is_null());
        }
        frt_instance_close(handle);
    }

    #[test]
    fn is_finished_rejects_a_null_handle() {
        assert_eq!(frt_instance_is_finished(std::ptr::null_mut()), -1);
        let error = frt_last_error_message();
        assert!(!error.is_null());
        // SAFETY: the FFI error slot owns a NUL-terminated string until the
        // next FRT call on this thread.
        let error = unsafe { CStr::from_ptr(error) };
        assert_eq!(error.to_str(), Ok("handle is null"));
    }

    #[test]
    fn successful_completion_queries_and_close_clear_stale_errors() {
        set_last_error("stale");
        frt_instance_close(std::ptr::null_mut());
        assert!(frt_last_error_message().is_null());

        let handle = Box::into_raw(Box::new(FrtInstanceHandle {
            device: Box::new(ComputeDevice),
        }))
        .cast::<c_void>();
        set_last_error("stale");
        assert_eq!(frt_instance_compute_ns(handle), 17);
        assert!(frt_last_error_message().is_null());
        frt_instance_close(handle);
    }
}
