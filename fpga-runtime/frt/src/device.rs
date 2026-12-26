use crate::error::{FrtError, Result};
use frt_cosim::metadata::{ArgKind, ArgSpec};
use std::mem::MaybeUninit;
use std::ptr::NonNull;

/// What the *kernel* does with a buffer, which is what decides the
/// transfers: a buffer the kernel reads has to be loaded from the host
/// first, one it writes has to be stored back.
///
/// The discriminants are the wire values; cbindgen exports this enum into
/// `c_api.h`, so tapa-lib names these same cases rather than declaring a
/// parallel enum in the host's own perspective and inverting twice.
#[repr(i32)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BufferAccess {
    PlaceHolder = 0,
    ReadOnly = 1,
    WriteOnly = 2,
    ReadWrite = 3,
}

impl BufferAccess {
    /// The wire value, or `None` when the integer names no case.
    pub fn from_wire(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::PlaceHolder),
            1 => Some(Self::ReadOnly),
            2 => Some(Self::WriteOnly),
            3 => Some(Self::ReadWrite),
            _ => None,
        }
    }

    pub fn loads_from_host(self) -> bool {
        matches!(self, Self::ReadOnly | Self::ReadWrite)
    }

    pub fn stores_to_host(self) -> bool {
        matches!(self, Self::WriteOnly | Self::ReadWrite)
    }
}

/// Host storage retained by a device. Only the C boundary or an explicit
/// unsafe Rust caller can supply the lifetime guarantee for this binding.
pub struct HostBuffer {
    data: NonNull<[MaybeUninit<u8>]>,
    access: BufferAccess,
    /// A deferred download belongs to this binding, even after polling.
    /// Replacing the binding retires only its own request.
    pub(crate) readback: bool,
}

// SAFETY: the caller permits the device to access this range on its owner
// thread. Moving the device transfers that permission, without sharing it.
unsafe impl Send for HostBuffer {}

pub fn range_fits(ptr: *const u8, bytes: usize) -> bool {
    isize::try_from(bytes).is_ok() && ptr.addr().checked_add(bytes).is_some()
}

impl HostBuffer {
    /// Accept a null pointer only for an empty buffer.
    ///
    /// # Safety
    /// For a nonempty range that passes the address and length checks, keep
    /// one allocation live and stable until the binding is replaced or the
    /// device is closed. The device may move to another thread. Provide
    /// initialized, readable bytes during uploads and exclusive writable
    /// storage during downloads. Do not race the device, including DMA.
    pub unsafe fn from_raw_parts(
        ptr: *mut u8,
        bytes: usize,
        access: BufferAccess,
    ) -> std::result::Result<Self, &'static str> {
        if ptr.is_null() && bytes != 0 {
            return Err("the buffer pointer is null");
        }
        if !range_fits(ptr, bytes) {
            return Err("buffer byte range is too large");
        }
        // Empty arguments carry no host storage, even for a null pointer.
        let start = NonNull::new(ptr.cast()).unwrap_or_else(NonNull::dangling);
        Ok(Self {
            data: NonNull::slice_from_raw_parts(start, bytes),
            access,
            readback: false,
        })
    }

    pub(crate) fn access(&self) -> BufferAccess {
        self.access
    }

    pub(crate) fn raw_parts(&self) -> (*mut u8, usize) {
        (self.data.as_ptr().cast(), self.bytes())
    }

    pub(crate) fn bytes(&self) -> usize {
        self.data.len()
    }

    /// XRT and VRT need an address even for an empty argument. Allocate
    /// one placeholder page without changing the host transfer length.
    pub(crate) fn allocation_bytes(&self) -> usize {
        match self.bytes() {
            0 => 4096,
            size => size,
        }
    }

    pub(crate) fn upload(&self) -> Option<(*mut u8, usize)> {
        (self.bytes() != 0 && self.access.loads_from_host()).then(|| self.raw_parts())
    }

    pub(crate) fn download(&self) -> Option<(*mut u8, usize)> {
        (self.bytes() != 0 && self.access.stores_to_host()).then(|| self.raw_parts())
    }

    pub(crate) fn input(&self) -> Option<&[u8]> {
        self.upload().map(|(ptr, bytes)| {
            // SAFETY: the nonempty range is readable throughout this upload.
            unsafe { std::slice::from_raw_parts(ptr, bytes) }
        })
    }

    pub(crate) fn output(&mut self) -> Option<&mut [MaybeUninit<u8>]> {
        self.download()?;
        // SAFETY: the caller permits an exclusive write for this transfer.
        // Write-only storage can contain uninitialized bytes.
        Some(unsafe { self.data.as_mut() })
    }

    /// Device allocations may include page padding beyond the host range.
    pub(crate) fn copy_back(&mut self, data: &[u8]) {
        if let Some(output) = self.output() {
            let len = output.len().min(data.len());
            output[..len].write_copy_of_slice(&data[..len]);
        }
    }
}

/// HLS emits consecutive IDs and Vitis XML may leave gaps. Both readers
/// produce arguments in ID order, including after hiding ring registers.
pub fn argument(args: &[ArgSpec], index: u32) -> Option<&ArgSpec> {
    let pos = args.binary_search_by_key(&index, |arg| arg.id).ok()?;
    args.get(pos)
}

pub fn scalar_width(args: &[ArgSpec], index: u32) -> Result<u32> {
    let Some(ArgKind::Scalar { width }) = argument(args, index).map(|arg| &arg.kind) else {
        return Err(FrtError::MetadataParse(format!(
            "the kernel metadata declares no scalar argument at index {index}"
        )));
    };
    Ok(*width)
}

/// A frame ring is physically an mmap, but the host binds a stream.
/// Replacing its backing storage disconnects the pump from the kernel.
pub fn mmap_name(
    args: &[ArgSpec],
    index: u32,
    is_ring: impl FnOnce(&ArgSpec) -> bool,
) -> Result<&str> {
    let Some(arg) = argument(args, index).filter(|arg| matches!(arg.kind, ArgKind::Mmap { .. }))
    else {
        return Err(FrtError::MetadataParse(format!(
            "the kernel metadata declares no mmap argument at index {index}"
        )));
    };
    if is_ring(arg) {
        return Err(FrtError::MetadataParse(format!(
            "argument {index} is a frame ring and requires a stream"
        )));
    }
    Ok(&arg.name)
}

/// A stream argument the host binds, as the kernel metadata declares it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostStream {
    pub index: u32,
    pub name: String,
    /// Whether the kernel reads the stream (the host writes it).
    pub kernel_reads: bool,
    /// A PLIO of the ring of an AI Engine top's stream argument, in the PL
    /// kernel TAPA builds for the top (see `tapa_ir::RingPlio`).
    pub ring: Option<HostRing>,
}

/// The ring a [`HostStream`] is a PLIO of.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct HostRing {
    /// The top's argument the ring carries.
    pub arg: u32,
    /// The stream carries the frame count of a run, not the frames.
    pub count: bool,
    /// Elements in a frame.
    pub frame: u32,
}

/// One launch per instance. Only a completed run has a compute time.
#[derive(Clone, Copy)]
pub enum ExecutionState<R = std::time::Instant> {
    Idle,
    Running(R),
    Finished(u64),
}

impl<R> ExecutionState<R> {
    pub fn ensure_not_running(&self, action: &'static str, kernel: &'static str) -> Result<()> {
        if matches!(self, Self::Running(_)) {
            Err(FrtError::Busy { action, kernel })
        } else {
            Ok(())
        }
    }

    pub fn compute_ns(&self) -> u64 {
        match self {
            Self::Finished(ns) => *ns,
            Self::Idle | Self::Running(_) => 0,
        }
    }
}

pub use tapa_ir::aie::package::AieSimulation;

pub trait Device: Send {
    /// The stream arguments the host binds, in argument order. A backend
    /// without host streams has none.
    fn host_streams(&self) -> Vec<HostStream> {
        Vec::new()
    }
    /// The top body and its calls in preorder. Empty for a device with
    /// no compiler-supplied hybrid plan.
    fn host_tasks(&self) -> &[tapa_ir::HostTask] {
        &[]
    }
    /// How the device meets the host's software tasks when it runs only a
    /// design's AI Engine graph; `None` for any other device.
    fn aie_simulation(&self) -> Option<AieSimulation> {
        None
    }
    fn set_scalar_arg(&mut self, index: u32, value: &[u8]) -> Result<()>;
    fn set_buffer_arg(&mut self, index: u32, buffer: HostBuffer) -> Result<()>;
    fn set_stream_arg(&mut self, index: u32, shm_path: &str) -> Result<()>;
    fn write_to_device(&mut self) -> Result<()>;
    fn read_from_device(&mut self) -> Result<()>;
    fn exec(&mut self) -> Result<()>;
    /// Whether the last launch prepared a cosim work directory for a manual run.
    fn cosim_setup_only(&self) -> bool {
        false
    }
    fn finish(&mut self) -> Result<()>;
    fn kill(&mut self) -> Result<()>;
    /// Whether the launched compute has completed.
    ///
    /// Contract shared by every backend: `false` until [`Self::exec`]
    /// has launched something (a fresh instance is not "finished"),
    /// `true` once the launched compute completed or the instance was
    /// killed. `frt_instance_close` relies on this to decide between
    /// a clean drop and a [`Self::kill`].
    fn is_finished(&mut self) -> Result<bool>;
    fn compute_ns(&self) -> u64;
}

#[cfg(test)]
mod tests {
    use super::BufferAccess;

    #[test]
    fn wire_values_name_the_kernels_view_of_a_buffer() {
        // tapa-lib sends these through `frt_instance_set_buffer_arg_typed`
        // as plain integers; the pairing is the whole contract.
        assert_eq!(BufferAccess::from_wire(0), Some(BufferAccess::PlaceHolder));
        assert_eq!(BufferAccess::from_wire(1), Some(BufferAccess::ReadOnly));
        assert_eq!(BufferAccess::from_wire(2), Some(BufferAccess::WriteOnly));
        assert_eq!(BufferAccess::from_wire(3), Some(BufferAccess::ReadWrite));
        assert_eq!(BufferAccess::from_wire(4), None);
        assert_eq!(BufferAccess::from_wire(-1), None);
    }

    #[test]
    fn transfers_follow_what_the_kernel_does() {
        // A buffer the kernel reads has to be loaded from the host first;
        // one it writes has to be stored back.
        assert!(BufferAccess::ReadOnly.loads_from_host());
        assert!(!BufferAccess::ReadOnly.stores_to_host());
        assert!(BufferAccess::WriteOnly.stores_to_host());
        assert!(!BufferAccess::WriteOnly.loads_from_host());
        assert!(BufferAccess::ReadWrite.loads_from_host());
        assert!(BufferAccess::ReadWrite.stores_to_host());
        assert!(!BufferAccess::PlaceHolder.loads_from_host());
        assert!(!BufferAccess::PlaceHolder.stores_to_host());
    }
}
