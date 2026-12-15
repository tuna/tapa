use crate::ffi::{clear_last_error, set_last_error};
use frt_shm::SharedMemoryQueue;
use std::ffi::{c_char, c_int, c_void};
use std::mem::MaybeUninit;

fn with_queue(handle: *const c_void, f: impl FnOnce(&SharedMemoryQueue) -> c_int) -> c_int {
    clear_last_error();
    // SAFETY: A non-null handle comes from frt_shmq_create and the caller
    // keeps the allocation alive throughout the operation.
    let Some(queue) = (unsafe { handle.cast::<SharedMemoryQueue>().as_ref() }) else {
        set_last_error("shm queue handle is null");
        return -1;
    };
    f(queue)
}

fn check_width(queue: &SharedMemoryQueue, len: usize, direction: &str) -> bool {
    if queue.width() == len {
        return true;
    }
    set_last_error(format!(
        "{direction} size mismatch: queue width is {} bytes, got {len}",
        queue.width()
    ));
    false
}

#[no_mangle]
pub extern "C" fn frt_shmq_create(
    depth: u32,
    width: u32,
    out_path: *mut c_char,
    out_path_len: usize,
) -> *mut c_void {
    clear_last_error();
    let depth = depth.max(1);
    let width = width.max(1);
    let queue = match SharedMemoryQueue::create("stream", depth, width) {
        Ok(queue) => queue,
        Err(e) => {
            set_last_error(format!("cannot create the shared-memory queue: {e}"));
            return std::ptr::null_mut();
        }
    };
    let path = queue.path().to_string_lossy();
    let required = path.len() + 1;
    if out_path.is_null() || out_path_len < required {
        set_last_error(format!(
            "out_path buffer is null or too small: {required} bytes required, \
             {out_path_len} provided"
        ));
        return std::ptr::null_mut();
    }
    // SAFETY: The caller's writable buffer holds the whole path and its NUL.
    let dst =
        unsafe { std::slice::from_raw_parts_mut(out_path.cast::<MaybeUninit<u8>>(), required) };
    dst[..path.len()].write_copy_of_slice(path.as_bytes());
    dst[path.len()].write(0);
    Box::into_raw(Box::new(queue)).cast()
}

#[no_mangle]
pub extern "C" fn frt_shmq_destroy(handle: *mut c_void) {
    clear_last_error();
    if handle.is_null() {
        return;
    }
    // SAFETY: handle was created by frt_shmq_create via Box::into_raw,
    // and this function is the only place that reclaims it.
    let _ = unsafe { Box::from_raw(handle.cast::<SharedMemoryQueue>()) };
}

#[no_mangle]
pub extern "C" fn frt_shmq_empty(handle: *const c_void) -> c_int {
    with_queue(handle, |queue| i32::from(queue.is_empty()))
}

#[no_mangle]
pub extern "C" fn frt_shmq_full(handle: *const c_void) -> c_int {
    with_queue(handle, |queue| i32::from(queue.is_full()))
}

#[no_mangle]
pub extern "C" fn frt_shmq_push(handle: *mut c_void, data: *const u8, len: usize) -> c_int {
    with_queue(handle, |queue| {
        if data.is_null() {
            set_last_error("data is null");
            return -1;
        }
        if !check_width(queue, len, "input") {
            return -1;
        }
        // SAFETY: The caller supplies one readable element of the checked width.
        let bytes = unsafe { std::slice::from_raw_parts(data, len) };
        if let Err(e) = queue.try_push(bytes) {
            set_last_error(format!("cannot push to the shared-memory queue: {e}"));
            return -1;
        }
        0
    })
}

fn read(handle: *const c_void, out: *mut u8, len: usize, consume: bool) -> c_int {
    with_queue(handle, |queue| {
        if out.is_null() {
            set_last_error("out is null");
            return -1;
        }
        if !check_width(queue, len, "output") {
            return -1;
        }
        // SAFETY: The caller supplies one writable element of the checked
        // width. The C++ stream passes uninitialized storage.
        let buf = unsafe { std::slice::from_raw_parts_mut(out.cast::<MaybeUninit<u8>>(), len) };
        if queue.read_into_uninit(buf, consume).is_some() {
            0
        } else {
            let operation = if consume { "pop" } else { "front" };
            set_last_error(format!("{operation} failed: queue is empty"));
            -1
        }
    })
}

#[no_mangle]
pub extern "C" fn frt_shmq_front(handle: *const c_void, out: *mut u8, len: usize) -> c_int {
    read(handle, out, len, false)
}

#[no_mangle]
pub extern "C" fn frt_shmq_pop(handle: *mut c_void, out: *mut u8, len: usize) -> c_int {
    read(handle, out, len, true)
}
