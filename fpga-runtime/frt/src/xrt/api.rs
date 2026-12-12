//! XRT's C API, loaded from `libxrt_coreutil` when a design first runs on
//! hardware or in hardware emulation. Neither libfrt nor the host program
//! links XRT, so software simulation and cosimulation need no XRT install.

use std::ffi::{c_char, c_int, c_uint, c_void, CString};
use std::sync::OnceLock;

use crate::dl::dl_sym;
use crate::error::{FrtError, Result};

/// An opaque XRT handle (device, kernel, run, buffer or graph).
pub type Handle = *mut c_void;

/// Fails with what XRT was asked to do when a call returns non-zero.
pub(super) fn check(rc: c_int, action: impl std::fmt::Display) -> Result<()> {
    if rc == 0 {
        Ok(())
    } else {
        Err(FrtError::Xrt(format!(
            "cannot {action} (XRT returned {rc})"
        )))
    }
}

fn non_null(handle: Handle, action: impl std::fmt::Display) -> Result<Handle> {
    if handle.is_null() {
        Err(FrtError::Xrt(format!("cannot {action}")))
    } else {
        Ok(handle)
    }
}

/// An XRT object released once, including when setup fails. Graphs have
/// a void closer, while the other XRT close functions return an int.
pub(super) struct Owned<R = c_int> {
    handle: Handle,
    close: unsafe extern "C" fn(Handle) -> R,
}

impl<R> Owned<R> {
    /// # Safety
    /// `handle` must be null or newly owned, with the corresponding XRT
    /// closer. Its parent objects must stay open until it is dropped.
    pub(super) unsafe fn new(
        handle: Handle,
        close: unsafe extern "C" fn(Handle) -> R,
        action: impl std::fmt::Display,
    ) -> Result<Self> {
        Ok(Self {
            handle: non_null(handle, action)?,
            close,
        })
    }

    pub(super) fn raw(&self) -> Handle {
        self.handle
    }
}

// SAFETY: XRT handles are reference-counted objects callable from any
// thread. The owner alone closes the handle after all users have finished.
unsafe impl<R> Send for Owned<R> {}
// SAFETY: as above. All operations on a borrowed raw handle remain unsafe.
unsafe impl<R> Sync for Owned<R> {}

impl<R> Drop for Owned<R> {
    fn drop(&mut self) {
        // SAFETY: a live handle with its matching closer, owned since new.
        unsafe { (self.close)(self.handle) };
    }
}

/// `xclBOSyncDirection`.
pub(super) const SYNC_TO_DEVICE: c_int = 0;
pub(super) const SYNC_FROM_DEVICE: c_int = 1;

/// `ert_cmd_state` values a run reports.
pub(super) const RUN_COMPLETED: c_int = 4;
pub(super) const RUN_ERROR: c_int = 5;
pub(super) const RUN_ABORT: c_int = 6;
pub(super) const RUN_TIMEOUT: c_int = 8;
pub(super) const RUN_NORESPONSE: c_int = 9;
pub(super) const RUN_SKERROR: c_int = 10;
pub(super) const RUN_SKCRASHED: c_int = 11;

/// The entry points frt uses, resolved once per process.
pub struct Api {
    pub device_open: unsafe extern "C" fn(c_uint) -> Handle,
    pub device_open_by_bdf: unsafe extern "C" fn(*const c_char) -> Handle,
    pub device_close: unsafe extern "C" fn(Handle) -> c_int,
    pub device_load_xclbin_file: unsafe extern "C" fn(Handle, *const c_char) -> c_int,
    pub device_get_xclbin_uuid: unsafe extern "C" fn(Handle, *mut u8) -> c_int,
    pub kernel_open: unsafe extern "C" fn(Handle, *const u8, *const c_char) -> Handle,
    /// Opens a kernel whose registers the host reads and writes during a
    /// run: a top with rings.
    pub kernel_open_exclusive: unsafe extern "C" fn(Handle, *const u8, *const c_char) -> Handle,
    pub kernel_arg_offset: unsafe extern "C" fn(Handle, c_int) -> u32,
    pub kernel_read_register: unsafe extern "C" fn(Handle, u32, *mut u32) -> c_int,
    pub kernel_write_register: unsafe extern "C" fn(Handle, u32, u32) -> c_int,
    pub kernel_close: unsafe extern "C" fn(Handle) -> c_int,
    pub kernel_arg_group_id: unsafe extern "C" fn(Handle, c_int) -> c_int,
    pub bo_alloc: unsafe extern "C" fn(Handle, usize, u64, u32) -> Handle,
    pub bo_alloc_user_ptr: unsafe extern "C" fn(Handle, *mut c_void, usize, u64, u32) -> Handle,
    pub bo_free: unsafe extern "C" fn(Handle) -> c_int,
    pub bo_write: unsafe extern "C" fn(Handle, *const c_void, usize, usize) -> c_int,
    pub bo_read: unsafe extern "C" fn(Handle, *mut c_void, usize, usize) -> c_int,
    pub bo_sync: unsafe extern "C" fn(Handle, c_int, usize, usize) -> c_int,
    pub bo_map: unsafe extern "C" fn(Handle) -> *mut c_void,
    pub bo_address: unsafe extern "C" fn(Handle) -> u64,
    pub run_open: unsafe extern "C" fn(Handle) -> Handle,
    pub run_close: unsafe extern "C" fn(Handle) -> c_int,
    /// Variadic: XRT reads the value by the argument's type in the xclbin
    /// (see [`super::device`]'s scalar lowering).
    pub run_set_arg: unsafe extern "C" fn(Handle, c_int, ...) -> c_int,
    pub run_start: unsafe extern "C" fn(Handle) -> c_int,
    pub run_state: unsafe extern "C" fn(Handle) -> c_int,
    pub run_wait: unsafe extern "C" fn(Handle) -> c_int,
    pub graph_open: unsafe extern "C" fn(Handle, *const u8, *const c_char) -> Handle,
    pub graph_close: unsafe extern "C" fn(Handle),
    pub graph_reset: unsafe extern "C" fn(Handle) -> c_int,
    /// Iterations: `-1` runs forever.
    pub graph_run: unsafe extern "C" fn(Handle, c_int) -> c_int,
    /// Waits `cycles` AI Engine cycles since the run started, then stops
    /// the graph; `0` waits for it to finish.
    pub graph_wait: unsafe extern "C" fn(Handle, u64) -> c_int,
    pub graph_update_rtp:
        unsafe extern "C" fn(Handle, *const c_char, *const c_char, usize) -> c_int,
}

impl Api {
    /// Both the PL top and an AI Engine controller use a single reusable
    /// run. A ring also needs register access during that run.
    pub(super) fn kernel_run(
        &self,
        device: &Owned,
        uuid: &[u8; 16],
        name: &str,
        exclusive: bool,
    ) -> Result<(Owned, Owned)> {
        let c_name = CString::new(name).map_err(|e| FrtError::Xrt(format!("kernel name: {e}")))?;
        let open = if exclusive {
            self.kernel_open_exclusive
        } else {
            self.kernel_open
        };
        // SAFETY: live device, loaded UUID, and valid C string.
        let kernel = unsafe { open(device.raw(), uuid.as_ptr(), c_name.as_ptr()) };
        let action = format_args!("open kernel `{name}`");
        // SAFETY: fresh kernel, closed before its device.
        let kernel = unsafe { Owned::new(kernel, self.kernel_close, action) }?;
        // SAFETY: live kernel.
        let run = unsafe { (self.run_open)(kernel.raw()) };
        // SAFETY: fresh run, closed before its kernel.
        let run = unsafe { Owned::new(run, self.run_close, "create a kernel run") }?;
        Ok((kernel, run))
    }

    pub(super) fn open_graph(
        &self,
        device: &Owned,
        uuid: &[u8; 16],
        name: &str,
    ) -> Result<Owned<()>> {
        let c_name = CString::new(name).map_err(|e| FrtError::Xrt(format!("graph name: {e}")))?;
        // SAFETY: live device, loaded UUID and valid C string.
        let graph = unsafe { (self.graph_open)(device.raw(), uuid.as_ptr(), c_name.as_ptr()) };
        // SAFETY: fresh graph. The caller keeps the device open until it closes.
        unsafe {
            Owned::new(
                graph,
                self.graph_close,
                format_args!("open AI Engine graph `{name}`"),
            )
        }
    }

    /// A frame buffer and its host mapping. XRT unmaps the storage when
    /// the last owner frees the buffer.
    pub(super) fn mapped_buffer(
        &self,
        device: &Owned,
        bytes: usize,
        group: u32,
        name: impl std::fmt::Display,
    ) -> Result<(Owned, Handle)> {
        // SAFETY: the caller holds the device open for the buffer's life.
        let handle = unsafe { (self.bo_alloc)(device.raw(), bytes, 0, group) };
        // SAFETY: a newly allocated XRT buffer with its matching closer.
        let bo = unsafe { Owned::new(handle, self.bo_free, format_args!("allocate {name}")) }?;
        // SAFETY: live buffer handle.
        let map = unsafe { (self.bo_map)(bo.raw()) };
        Ok((bo, non_null(map, format_args!("map {name}"))?))
    }
}

/// XRT's core library by its soname.
const LIBRARY: &str = "libxrt_coreutil.so.2";

/// The XRT API, loading `libxrt_coreutil` on first use.
pub fn api() -> Result<&'static Api> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    API.get_or_init(load)
        .as_ref()
        .map_err(|reason| FrtError::NoXrtRuntime(reason.clone()))
}

/// Where the library is looked for, in order: the install `XILINX_XRT`
/// names, the loader's search path, then XRT's default prefix. XRT's
/// `setup.sh` puts its `lib` on `LD_LIBRARY_PATH`, but that only reaches
/// processes started after it is sourced.
fn candidates() -> Vec<String> {
    let installed = std::env::var_os("XILINX_XRT")
        .filter(|root| !root.is_empty())
        .map(|root| std::path::Path::new(&root).join("lib").join(LIBRARY));
    crate::dl::candidates_with_override(
        installed.as_deref().map(std::path::Path::as_os_str),
        [LIBRARY.to_owned(), format!("/opt/xilinx/xrt/lib/{LIBRARY}")],
    )
}

fn load() -> std::result::Result<Api, String> {
    let lib = crate::dl::open_library(
        &candidates(),
        libc::RTLD_NOW | libc::RTLD_GLOBAL,
        &format!("cannot load {LIBRARY} (is XRT installed and `XILINX_XRT` set?)"),
    )?;
    // Each field's type is the C signature of the XRT symbol of that name
    // (xrt_device.h, xrt_kernel.h, xrt_bo.h, xrt_graph.h).
    Ok(Api {
        device_open: dl_sym!(lib, LIBRARY, "xrtDeviceOpen"),
        device_open_by_bdf: dl_sym!(lib, LIBRARY, "xrtDeviceOpenByBDF"),
        device_close: dl_sym!(lib, LIBRARY, "xrtDeviceClose"),
        device_load_xclbin_file: dl_sym!(lib, LIBRARY, "xrtDeviceLoadXclbinFile"),
        device_get_xclbin_uuid: dl_sym!(lib, LIBRARY, "xrtDeviceGetXclbinUUID"),
        kernel_open: dl_sym!(lib, LIBRARY, "xrtPLKernelOpen"),
        kernel_open_exclusive: dl_sym!(lib, LIBRARY, "xrtPLKernelOpenExclusive"),
        kernel_arg_offset: dl_sym!(lib, LIBRARY, "xrtKernelArgOffset"),
        kernel_read_register: dl_sym!(lib, LIBRARY, "xrtKernelReadRegister"),
        kernel_write_register: dl_sym!(lib, LIBRARY, "xrtKernelWriteRegister"),
        kernel_close: dl_sym!(lib, LIBRARY, "xrtKernelClose"),
        kernel_arg_group_id: dl_sym!(lib, LIBRARY, "xrtKernelArgGroupId"),
        bo_alloc: dl_sym!(lib, LIBRARY, "xrtBOAlloc"),
        bo_alloc_user_ptr: dl_sym!(lib, LIBRARY, "xrtBOAllocUserPtr"),
        bo_free: dl_sym!(lib, LIBRARY, "xrtBOFree"),
        bo_write: dl_sym!(lib, LIBRARY, "xrtBOWrite"),
        bo_read: dl_sym!(lib, LIBRARY, "xrtBORead"),
        bo_sync: dl_sym!(lib, LIBRARY, "xrtBOSync"),
        bo_map: dl_sym!(lib, LIBRARY, "xrtBOMap"),
        bo_address: dl_sym!(lib, LIBRARY, "xrtBOAddress"),
        run_open: dl_sym!(lib, LIBRARY, "xrtRunOpen"),
        run_close: dl_sym!(lib, LIBRARY, "xrtRunClose"),
        run_set_arg: dl_sym!(lib, LIBRARY, "xrtRunSetArg"),
        run_start: dl_sym!(lib, LIBRARY, "xrtRunStart"),
        run_state: dl_sym!(lib, LIBRARY, "xrtRunState"),
        run_wait: dl_sym!(lib, LIBRARY, "xrtRunWait"),
        graph_open: dl_sym!(lib, LIBRARY, "xrtGraphOpen"),
        graph_close: dl_sym!(lib, LIBRARY, "xrtGraphClose"),
        graph_reset: dl_sym!(lib, LIBRARY, "xrtGraphReset"),
        graph_run: dl_sym!(lib, LIBRARY, "xrtGraphRun"),
        graph_wait: dl_sym!(lib, LIBRARY, "xrtGraphWait"),
        graph_update_rtp: dl_sym!(lib, LIBRARY, "xrtGraphUpdateRTP"),
    })
}

/// `xclBOSyncDirection` between a buffer and the AI Engine.
pub(super) const SYNC_GMIO_TO_AIE: c_int = 2;
pub(super) const SYNC_AIE_TO_GMIO: c_int = 3;

/// What a graph with GMIOs needs on top of [`Api`], which XRT's embedded
/// runtime alone provides. Resolve it only when such a graph opens so other
/// XRT installations do not need these symbols.
pub struct GmioApi {
    /// `xrtSyncBOAIENB(device, bo, gmio, direction, size, offset)`: posts a
    /// transfer of a buffer to or from a GMIO.
    pub sync_bo_nb:
        unsafe extern "C" fn(Handle, Handle, *const c_char, c_int, usize, usize) -> c_int,
    /// `xrtGMIOWait(device, gmio)`: waits for every transfer posted there.
    pub wait: unsafe extern "C" fn(Handle, *const c_char) -> c_int,
    pub graph_read_rtp: unsafe extern "C" fn(Handle, *const c_char, *mut c_char, usize) -> c_int,
}

/// The GMIO entry points, loading them on first use.
pub fn gmio_api() -> Result<&'static GmioApi> {
    static API: OnceLock<std::result::Result<GmioApi, String>> = OnceLock::new();
    API.get_or_init(load_gmio)
        .as_ref()
        .map_err(|reason| FrtError::NoXrtRuntime(reason.clone()))
}

fn load_gmio() -> std::result::Result<GmioApi, String> {
    let lib = crate::dl::open_library(
        &candidates(),
        libc::RTLD_NOW | libc::RTLD_GLOBAL,
        &format!("cannot load {LIBRARY} (is XRT installed and `XILINX_XRT` set?)"),
    )?;
    // XRT exports the two GMIO calls with C++ linkage only; their mangled
    // names pin the signatures above (xrt_aie.h).
    Ok(GmioApi {
        sync_bo_nb: dl_sym!(
            lib,
            LIBRARY,
            "_Z14xrtSyncBOAIENBPvS_PKc18xclBOSyncDirectionmm"
        ),
        wait: dl_sym!(lib, LIBRARY, "_Z11xrtGMIOWaitPvPKc"),
        graph_read_rtp: dl_sym!(lib, LIBRARY, "xrtGraphReadRTP"),
    })
}
