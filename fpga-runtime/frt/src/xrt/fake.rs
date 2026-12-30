//! A stand-in for XRT's C API in tests, which run without XRT.
//!
//! Every device, kernel, run and graph handle points at one [`Fake`], which
//! logs each call made through it and holds the kernel's registers; a
//! buffer handle points at a [`Bo`] that knows its `Fake`.

use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::sync::Mutex;

use super::api::{Api, GmioApi, Handle};

pub(super) struct Fake {
    calls: Mutex<Vec<String>>,
    registers: Mutex<HashMap<u32, u32>>,
    state: Mutex<c_int>,
}

impl Fake {
    /// A fake that lives for the rest of the test process, as the handles
    /// a device leaves to its threads may.
    pub fn leak() -> &'static Self {
        Box::leak(Box::new(Self {
            calls: Mutex::new(Vec::new()),
            registers: Mutex::new(HashMap::new()),
            state: Mutex::new(super::api::RUN_COMPLETED),
        }))
    }

    pub fn handle(&'static self) -> Handle {
        std::ptr::from_ref(self).cast_mut().cast()
    }

    pub fn device(&'static self) -> std::sync::Arc<super::api::Owned> {
        // SAFETY: the fake device has a matching fake closer and lives for the test.
        let handle =
            unsafe { super::api::Owned::new(self.handle(), API.device_close, "open fake") };
        std::sync::Arc::new(handle.expect("fake device"))
    }

    /// The calls so far, each as its name and arguments.
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().expect("calls").clone()
    }

    /// How many calls so far are to `name`.
    pub fn count(&self, name: &str) -> usize {
        self.calls()
            .iter()
            .filter(|call| call.split(' ').next() == Some(name))
            .count()
    }

    pub fn set_run_state(&self, state: c_int) {
        *self.state.lock().expect("run state") = state;
    }

    pub fn set_register(&self, offset: u32, value: u32) {
        self.registers
            .lock()
            .expect("registers")
            .insert(offset, value);
    }

    fn log(&self, call: String) {
        self.calls.lock().expect("calls").push(call);
    }
}

/// A buffer object: its fake and its bytes.
struct Bo {
    fake: &'static Fake,
    data: Vec<u8>,
}

/// The fake behind a device, kernel, run or graph handle.
fn fake(handle: Handle) -> &'static Fake {
    // SAFETY: every such handle the fake API hands out is `Fake::handle`.
    unsafe { &*handle.cast::<Fake>() }
}

/// The buffer behind a buffer handle.
fn bo(handle: Handle) -> &'static mut Bo {
    // SAFETY: every buffer handle is a leaked `Bo`, used by one thread at a
    // time as XRT's buffer objects are.
    unsafe { &mut *handle.cast::<Bo>() }
}

fn new_bo(device: Handle, bytes: usize) -> Handle {
    let bo = Box::new(Bo {
        fake: fake(device),
        data: vec![0; bytes],
    });
    Box::into_raw(bo).cast()
}

// Keep the C callback and its table entry together. Assign the same fake
// to other fields only when the API also agrees on its signature.
macro_rules! fake_api {
    ($table:ident: $api:ident {
        $($name:ident($($args:tt)*) $(-> $ret:ty)? $body:block)*
    } $($alias:ident: $handler:ident,)*) => {
        $(unsafe extern "C" fn $name($($args)*) $(-> $ret)? $body)*
        pub(super) static $table: $api = $api { $($name,)* $($alias: $handler,)* };
    };
}

fake_api! {
    API: Api {
        device_open(_: c_uint) -> Handle { Fake::leak().handle() }
        device_open_by_bdf(_: *const c_char) -> Handle { Fake::leak().handle() }
        device_close(device: Handle) -> c_int {
            fake(device).log("device_close".into());
            0
        }
        device_load_xclbin_file(device: Handle, path: *const c_char) -> c_int {
            // SAFETY: the loader passes a C string for the duration of the call.
            let path = unsafe { std::ffi::CStr::from_ptr(path) };
            fake(device).log(format!("device_load_xclbin_file {path:?}"));
            0
        }
        device_get_xclbin_uuid(_: Handle, _: *mut u8) -> c_int { 0 }
        kernel_open(device: Handle, _: *const u8, _: *const c_char) -> Handle { device }
        kernel_arg_offset(_: Handle, index: c_int) -> u32 { 0x10 + 8 * index.cast_unsigned() }
        kernel_read_register(kernel: Handle, offset: u32, value: *mut u32) -> c_int {
            let registers = fake(kernel).registers.lock().expect("registers");
            // SAFETY: the caller passes a writable word.
            unsafe { *value = registers.get(&offset).copied().unwrap_or(0) };
            0
        }
        kernel_write_register(kernel: Handle, offset: u32, value: u32) -> c_int {
            fake(kernel).set_register(offset, value);
            0
        }
        kernel_close(kernel: Handle) -> c_int {
            fake(kernel).log("kernel_close".into());
            0
        }
        kernel_arg_group_id(_: Handle, _: c_int) -> c_int { 0 }
        bo_alloc(device: Handle, bytes: usize, _: u64, _: u32) -> Handle {
            fake(device).log(format!("bo_alloc {bytes}"));
            new_bo(device, bytes)
        }
        bo_alloc_user_ptr(device: Handle, _: *mut c_void, bytes: usize, _: u64, _: u32) -> Handle {
            fake(device).log(format!("bo_alloc_user_ptr {bytes}"));
            new_bo(device, bytes)
        }
        bo_free(handle: Handle) -> c_int {
            bo(handle).fake.log("bo_free".into());
            0
        }
        bo_write(handle: Handle, _: *const c_void, bytes: usize, at: usize) -> c_int {
            bo(handle).fake.log(format!("bo_write {bytes} {at}"));
            0
        }
        bo_read(handle: Handle, _: *mut c_void, bytes: usize, at: usize) -> c_int {
            bo(handle).fake.log(format!("bo_read {bytes} {at}"));
            0
        }
        bo_sync(handle: Handle, direction: c_int, bytes: usize, at: usize) -> c_int {
            bo(handle)
                .fake
                .log(format!("bo_sync {direction} {bytes} {at}"));
            0
        }
        bo_map(handle: Handle) -> *mut c_void { bo(handle).data.as_mut_ptr().cast() }
        bo_address(handle: Handle) -> u64 { handle as u64 }
        run_open(kernel: Handle) -> Handle { kernel }
        run_close(run: Handle) -> c_int {
            fake(run).log("run_close".into());
            0
        }
        run_set_arg(run: Handle, index: c_int, _: ...) -> c_int {
            fake(run).log(format!("run_set_arg {index}"));
            0
        }
        run_set_scalar(run: Handle, index: c_int, value: *const c_void, len: usize) -> c_int {
            // SAFETY: the caller passes len readable bytes for this call.
            let bytes = unsafe { std::slice::from_raw_parts(value.cast::<u8>(), len) };
            fake(run).log(format!("run_set_scalar {index} {bytes:?}"));
            0
        }
        run_start(run: Handle) -> c_int {
            fake(run).log("run_start".into());
            0
        }
        run_state(run: Handle) -> c_int { *fake(run).state.lock().expect("run state") }
        graph_close(graph: Handle) { fake(graph).log("graph_close".into()); }
        graph_reset(graph: Handle) -> c_int {
            fake(graph).log("graph_reset".into());
            0
        }
        graph_run(graph: Handle, iterations: c_int) -> c_int {
            fake(graph).log(format!("graph_run {iterations}"));
            0
        }
        graph_wait(graph: Handle, cycles: u64) -> c_int {
            fake(graph).log(format!("graph_wait {cycles}"));
            0
        }
        graph_update_rtp(graph: Handle, name: *const c_char, _: *const c_char, _: usize) -> c_int {
            // SAFETY: the caller passes a C string.
            let name = unsafe { std::ffi::CStr::from_ptr(name) }.to_string_lossy();
            fake(graph).log(format!("graph_update_rtp {name}"));
            0
        }
    }
    kernel_open_exclusive: kernel_open,
    graph_open: kernel_open,
    run_wait: run_state,
}

unsafe extern "C" fn fail_sync(_: Handle, _: c_int, _: usize, _: usize) -> c_int {
    -1
}

pub(super) static SYNC_FAILURE: Api = Api {
    bo_sync: fail_sync,
    ..API
};

fake_api! {
    GMIO: GmioApi {
        sync_bo_nb(
            device: Handle,
            _: Handle,
            _: *const c_char,
            direction: c_int,
            bytes: usize,
            _: usize,
        ) -> c_int {
            fake(device).log(format!("sync_bo_nb {direction} {bytes}"));
            0
        }
        wait(_: Handle, _: *const c_char) -> c_int { 0 }
        graph_read_rtp(_: Handle, _: *const c_char, value: *mut c_char, bytes: usize) -> c_int {
            // SAFETY: the caller passes `bytes` writable bytes.
            unsafe { std::ptr::write_bytes(value, 0, bytes) };
            0
        }
    }
}

#[test]
fn xrt_loads_the_exact_path_that_supplied_the_metadata() {
    use std::os::unix::ffi::OsStrExt;

    let bytes = c"design-\xff.xclbin";
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(bytes.to_bytes()));
    let (device, _) = super::device::load_xclbin(&API, path).expect("load");
    assert_eq!(
        fake(device.raw()).calls(),
        [format!("device_load_xclbin_file {bytes:?}")]
    );
}
