use crate::error::{FrtError, Result};
use frt_cosim::metadata::{ArgKind, ArgSpec};
use std::collections::BTreeSet;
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
}

/// HLS emits consecutive IDs and Vitis XML may leave gaps. Both readers
/// produce arguments in ID order, including after hiding ring registers.
pub fn argument(args: &[ArgSpec], index: u32) -> Option<&ArgSpec> {
    let pos = args.binary_search_by_key(&index, |arg| arg.id).ok()?;
    args.get(pos)
}

/// A frame ring is physically memory but requires a stream binding.
#[derive(Clone, Copy)]
pub enum Port {
    Scalar(u32),
    Buffer(u32),
    Ring(u32),
    Stream,
}

/// Each physical buffer has one slot in argument order. The host binding
/// and its backend storage change together after a successful rebind.
type BufferSlot<B> = Option<(HostBuffer, B)>;

pub struct Bindings<B> {
    pub args: Vec<(u32, Port)>,
    pub buffers: Vec<BufferSlot<B>>,
}

impl<B> Bindings<B> {
    pub fn new<'a>(
        args: &'a [ArgSpec],
        mut memory: impl FnMut(&'a ArgSpec, &mut Self) -> Result<Port>,
    ) -> Result<Self> {
        let mut bindings = Self {
            args: Vec::with_capacity(args.len()),
            buffers: Vec::new(),
        };
        for arg in args {
            let port = match arg.kind {
                ArgKind::Scalar { width } => Port::Scalar(width),
                ArgKind::Stream { .. } => Port::Stream,
                ArgKind::Mmap { .. } => memory(arg, &mut bindings)?,
            };
            bindings.args.push((arg.id, port));
        }
        Ok(bindings)
    }

    pub fn reserve_buffer(&mut self) -> Port {
        // The distinct u32 IDs bound the number of slots.
        let port = Port::Buffer(self.buffers.len() as u32);
        self.buffers.push(None);
        port
    }

    pub fn port(&self, index: u32) -> Option<(usize, Port)> {
        let pos = self.args.binary_search_by_key(&index, |&(id, _)| id).ok()?;
        Some((pos, self.args[pos].1))
    }

    pub fn scalar_width(&self, index: u32) -> Result<u32> {
        match self.port(index) {
            Some((_, Port::Scalar(width))) => Ok(width),
            _ => Err(FrtError::MetadataParse(format!(
                "the kernel metadata declares no scalar argument at index {index}"
            ))),
        }
    }

    pub fn buffer(&mut self, index: u32) -> Result<(usize, &mut BufferSlot<B>)> {
        match self.port(index) {
            Some((pos, Port::Buffer(slot))) => Ok((pos, &mut self.buffers[slot as usize])),
            Some((_, Port::Ring(_))) => Err(FrtError::MetadataParse(format!(
                "argument {index} is a frame ring and requires a stream"
            ))),
            _ => Err(FrtError::MetadataParse(format!(
                "the kernel metadata declares no mmap argument at index {index}"
            ))),
        }
    }

    pub fn schedule_readback(&mut self, pending: bool) {
        for (host, _) in self.buffers.iter_mut().flatten() {
            host.readback = pending;
        }
    }
}

/// Ring metadata for a frame or count PLIO of an AI Engine top.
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

/// One relay or pump per logical stream. A scalar can feed many
/// parameters, but cannot also occupy a stream argument.
pub fn validate_aie_streams<'a>(
    streams: impl Iterator<Item = &'a tapa_ir::aie::package::HostStream>,
    scalars: impl Iterator<Item = u32>,
) -> Result<()> {
    let mut names = BTreeSet::new();
    let mut indices = BTreeSet::new();
    indices.extend(scalars);
    for port in streams {
        let name = &port.name;
        if name.is_empty() || name.contains(['/', '\0']) || !names.insert(name) {
            return Err(FrtError::MetadataParse(format!(
                "invalid or repeated AI Engine stream name `{name}`"
            )));
        }
        if !indices.insert(port.index) {
            return Err(FrtError::MetadataParse(format!(
                "AI Engine stream `{name}` shares argument {} with another port",
                port.index
            )));
        }
    }
    Ok(())
}

/// The callback borrows names and ring descriptors only for the call.
pub type StreamVisitor<'a> = dyn FnMut(u32, &str, bool, Option<&HostRing>) + 'a;

pub trait Device: Send {
    /// Visit each index, name, kernel read direction and ring in binding order.
    fn visit_host_streams(&self, _visit: &mut StreamVisitor<'_>) {}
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
