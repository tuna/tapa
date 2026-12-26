//! XRT's C API, loaded from `libxrt_coreutil` when a design first runs on
//! hardware or in hardware emulation. Neither libfrt nor the host program
//! links XRT, so software simulation and cosimulation need no XRT install.

use std::ffi::{c_char, c_int, c_uint, c_void, CStr, CString};
use std::ptr::NonNull;
use std::sync::Arc;

use crate::dl::{dl_api, Library};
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

fn non_null(handle: Handle, action: impl std::fmt::Display) -> Result<NonNull<c_void>> {
    NonNull::new(handle).ok_or_else(|| FrtError::Xrt(format!("cannot {action}")))
}

/// An XRT object released once, including when setup fails. Graphs have
/// a void closer, while the other XRT close functions return an int.
#[derive(Debug)]
pub(super) struct Owned<R = c_int> {
    handle: NonNull<c_void>,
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
        self.handle.as_ptr()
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
        unsafe { (self.close)(self.raw()) };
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

dl_api! {
    /// XRT C signatures from `xrt_device.h`, `xrt_kernel.h`, `xrt_bo.h` and `xrt_graph.h`.
    pub struct Api = api(open, LIBRARY, FrtError::NoXrtRuntime) {
        device_open(c_uint) -> Handle = c"xrtDeviceOpen";
        device_open_by_bdf(*const c_char) -> Handle = c"xrtDeviceOpenByBDF";
        device_close(Handle) -> c_int = c"xrtDeviceClose";
        device_load_xclbin_file(Handle, *const c_char) -> c_int = c"xrtDeviceLoadXclbinFile";
        device_get_xclbin_uuid(Handle, *mut u8) -> c_int = c"xrtDeviceGetXclbinUUID";
        kernel_open(Handle, *const u8, *const c_char) -> Handle = c"xrtPLKernelOpen";
        /// Opens a kernel whose registers the host reads and writes during a
        /// run: a top with rings.
        kernel_open_exclusive(Handle, *const u8, *const c_char) -> Handle =
            c"xrtPLKernelOpenExclusive";
        kernel_arg_offset(Handle, c_int) -> u32 = c"xrtKernelArgOffset";
        kernel_read_register(Handle, u32, *mut u32) -> c_int = c"xrtKernelReadRegister";
        kernel_write_register(Handle, u32, u32) -> c_int = c"xrtKernelWriteRegister";
        kernel_close(Handle) -> c_int = c"xrtKernelClose";
        kernel_arg_group_id(Handle, c_int) -> c_int = c"xrtKernelArgGroupId";
        bo_alloc(Handle, usize, u64, u32) -> Handle = c"xrtBOAlloc";
        bo_alloc_user_ptr(Handle, *mut c_void, usize, u64, u32) -> Handle = c"xrtBOAllocUserPtr";
        bo_free(Handle) -> c_int = c"xrtBOFree";
        bo_write(Handle, *const c_void, usize, usize) -> c_int = c"xrtBOWrite";
        bo_read(Handle, *mut c_void, usize, usize) -> c_int = c"xrtBORead";
        bo_sync(Handle, c_int, usize, usize) -> c_int = c"xrtBOSync";
        bo_map(Handle) -> *mut c_void = c"xrtBOMap";
        bo_address(Handle) -> u64 = c"xrtBOAddress";
        run_open(Handle) -> Handle = c"xrtRunOpen";
        run_close(Handle) -> c_int = c"xrtRunClose";
        /// Variadic: XRT reads the value by the argument's type in the xclbin
        /// (see [`super::device`]'s scalar lowering).
        run_set_arg(Handle, c_int, ...) -> c_int = c"xrtRunSetArg";
        run_start(Handle) -> c_int = c"xrtRunStart";
        run_state(Handle) -> c_int = c"xrtRunState";
        run_wait(Handle) -> c_int = c"xrtRunWait";
        graph_open(Handle, *const u8, *const c_char) -> Handle = c"xrtGraphOpen";
        graph_close(Handle) = c"xrtGraphClose";
        graph_reset(Handle) -> c_int = c"xrtGraphReset";
        /// Iterations: `-1` runs forever.
        graph_run(Handle, c_int) -> c_int = c"xrtGraphRun";
        /// Waits `cycles` AI Engine cycles since the run started, then stops
        /// the graph; `0` waits for it to finish.
        graph_wait(Handle, u64) -> c_int = c"xrtGraphWait";
        graph_update_rtp(Handle, *const c_char, *const c_char, usize) -> c_int = c"xrtGraphUpdateRTP";
    }
}

/// Every kernel or graph must close before its parent device, even if a
/// ring worker or graph thread outlives the host's instance.
pub(super) struct Program<R> {
    api: &'static Api,
    handle: Owned<R>,
    device: Arc<Owned>,
}

impl<R> Program<R> {
    pub fn api(&self) -> &'static Api {
        self.api
    }

    pub fn raw(&self) -> Handle {
        self.handle.raw()
    }

    pub fn device(&self) -> &Arc<Owned> {
        &self.device
    }
}

pub(super) type Kernel = Program<c_int>;
pub(super) type NativeGraph = Program<()>;

impl NativeGraph {
    pub fn reset(&self) -> c_int {
        // SAFETY: the graph and its device are live.
        unsafe { (self.api.graph_reset)(self.raw()) }
    }

    pub fn run(&self, iterations: c_int) -> c_int {
        // SAFETY: the graph and its device are live.
        unsafe { (self.api.graph_run)(self.raw(), iterations) }
    }

    pub fn wait(&self, cycles: u64) -> c_int {
        // SAFETY: the graph and its device are live.
        unsafe { (self.api.graph_wait)(self.raw(), cycles) }
    }

    pub fn update(&self, alias: &CStr, value: &[u8]) -> c_int {
        let graph = self.raw();
        // SAFETY: live graph, a C string and exactly value.len() bytes.
        unsafe {
            (self.api.graph_update_rtp)(graph, alias.as_ptr(), value.as_ptr().cast(), value.len())
        }
    }
}

/// XRT reads exactly one variadic argument, chosen from the type in the
/// loaded xclbin. Buffer arguments borrow their live BO for the call.
#[derive(Debug, Clone, Copy)]
pub(super) enum VaArg<'a> {
    U32(u32),
    U64(u64),
    Double(f64),
    Buffer(&'a Owned),
}

impl Kernel {
    pub fn bind(&self, run: &Owned, index: c_int, value: VaArg<'_>) -> c_int {
        let set = self.api.run_set_arg;
        let run = run.raw();
        match value {
            // SAFETY: live run; the xclbin declares a 32-bit word.
            VaArg::U32(v) => unsafe { set(run, index, v) },
            // SAFETY: live run; XRT reads a size_t.
            VaArg::U64(v) => unsafe { set(run, index, v) },
            // SAFETY: live run; XRT reads a promoted float or a double.
            VaArg::Double(v) => unsafe { set(run, index, v) },
            // SAFETY: live run and buffer handles for an mmap argument.
            VaArg::Buffer(bo) => unsafe { set(run, index, bo.raw()) },
        }
    }

    pub fn group(&self, index: c_int, missing: impl std::fmt::Display) -> Result<u32> {
        // SAFETY: live kernel handle, checked argument index.
        let group = unsafe { (self.api.kernel_arg_group_id)(self.raw(), index) };
        u32::try_from(group).map_err(|e| FrtError::Xrt(format!("{missing}: {e}")))
    }
}

pub(super) fn arg_index(index: u32) -> Result<c_int> {
    c_int::try_from(index).map_err(|e| FrtError::Xrt(format!("argument index {index}: {e}")))
}

impl Api {
    /// Both the PL top and an AI Engine controller use a single reusable
    /// run. A ring also needs register access during that run.
    pub(super) fn kernel_run(
        &'static self,
        device: &Arc<Owned>,
        uuid: &[u8; 16],
        name: &str,
        exclusive: bool,
    ) -> Result<(Kernel, Owned)> {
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
        let kernel = Kernel {
            api: self,
            handle: kernel,
            device: Arc::clone(device),
        };
        Ok((kernel, run))
    }

    pub(super) fn open_graph(
        &'static self,
        device: Arc<Owned>,
        uuid: &[u8; 16],
        name: &str,
    ) -> Result<NativeGraph> {
        let c_name = CString::new(name).map_err(|e| FrtError::Xrt(format!("graph name: {e}")))?;
        // SAFETY: live device, loaded UUID and valid C string.
        let graph = unsafe { (self.graph_open)(device.raw(), uuid.as_ptr(), c_name.as_ptr()) };
        let action = format_args!("open AI Engine graph `{name}`");
        // SAFETY: fresh graph, closed before its parent device.
        let handle = unsafe { Owned::new(graph, self.graph_close, action) }?;
        Ok(NativeGraph {
            api: self,
            handle,
            device,
        })
    }

    /// A frame buffer and its host mapping. XRT unmaps the storage when
    /// the last owner frees the buffer.
    pub(super) fn mapped_buffer(
        &self,
        device: &Owned,
        bytes: usize,
        group: u32,
        name: impl std::fmt::Display,
    ) -> Result<(Owned, *mut u8)> {
        // SAFETY: the caller holds the device open for the buffer's life.
        let handle = unsafe { (self.bo_alloc)(device.raw(), bytes, 0, group) };
        // SAFETY: a newly allocated XRT buffer with its matching closer.
        let bo = unsafe { Owned::new(handle, self.bo_free, format_args!("allocate {name}")) }?;
        // SAFETY: live buffer handle.
        let map = unsafe { (self.bo_map)(bo.raw()) };
        let map = non_null(map, format_args!("map {name}"))?;
        Ok((bo, map.as_ptr().cast()))
    }
}

/// XRT's core library by its soname.
const LIBRARY: &str = "libxrt_coreutil.so.2";

/// Where the library is looked for, in order: the install `XILINX_XRT`
/// names, the loader's search path, then XRT's default prefix. XRT's
/// `setup.sh` puts its `lib` on `LD_LIBRARY_PATH`, but that only reaches
/// processes started after it is sourced.
fn open() -> std::result::Result<Library, String> {
    let installed = std::env::var_os("XILINX_XRT")
        .filter(|root| !root.is_empty())
        .map(|root| std::path::Path::new(&root).join("lib").join(LIBRARY));
    let candidates = crate::dl::candidates(
        installed.as_deref().map(std::path::Path::as_os_str),
        &[LIBRARY],
        &["/opt/xilinx/xrt/lib"],
    );
    crate::dl::open_library(
        &candidates,
        libc::RTLD_NOW | libc::RTLD_GLOBAL,
        format_args!("cannot load {LIBRARY} (is XRT installed and `XILINX_XRT` set?)"),
    )
}

/// `xclBOSyncDirection` between a buffer and the AI Engine.
pub(super) const SYNC_GMIO_TO_AIE: c_int = 2;
pub(super) const SYNC_AIE_TO_GMIO: c_int = 3;

dl_api! {
    /// What a graph with GMIOs needs on top of [`Api`], which XRT's embedded
    /// runtime alone provides. Resolve it only when such a graph opens so other
    /// XRT installations do not need these symbols.
    pub struct GmioApi = gmio_api(open, LIBRARY, FrtError::NoXrtRuntime) {
        // XRT exports the two GMIO calls with C++ linkage (xrt_aie.h).
        /// `xrtSyncBOAIENB(device, bo, gmio, direction, size, offset)`: posts a
        /// transfer of a buffer to or from a GMIO.
        sync_bo_nb(Handle, Handle, *const c_char, c_int, usize, usize) -> c_int =
            c"_Z14xrtSyncBOAIENBPvS_PKc18xclBOSyncDirectionmm";
        /// `xrtGMIOWait(device, gmio)`: waits for every transfer posted there.
        wait(Handle, *const c_char) -> c_int = c"_Z11xrtGMIOWaitPvPKc";
        graph_read_rtp(Handle, *const c_char, *mut c_char, usize) -> c_int = c"xrtGraphReadRTP";
    }
}
