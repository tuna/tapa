//! Hardware execution of one SLASH VBIN through vrtd.

use super::api::{
    api, Api, BarFile, VrtdBuffer, ALLOC_DIR_BIDIRECTIONAL, ALLOC_DIR_DEVICE_TO_HOST,
    ALLOC_DIR_HOST_TO_DEVICE, ALLOC_TYPE_DDR, ALLOC_TYPE_HBM, ALLOC_TYPE_HBM_VNOC,
    CLOCK_REGION_USER, MM_CHANNEL_AUTO,
};
use super::vbin::{MemoryTarget, Vbin};
use crate::device::{BufferAccess, Device};
use crate::error::{FrtError, Result};
use frt_shm::env_non_empty;
use std::ffi::{c_int, CString};
use std::mem::MaybeUninit;
use std::path::Path;
use std::ptr;
use std::time::Duration;

use super::ctrl::{Backend, Control};

const VRTD_SOCKET: &str = "/run/vrtd.sock";
const PROGRAM_SETTLE: Duration = Duration::from_secs(1);

const DMA_BUF_SYNC_START_READ: u64 = 1;
const DMA_BUF_SYNC_START_WRITE: u64 = 2;
const DMA_BUF_SYNC_END_READ: u64 = 1 | (1 << 2);
const DMA_BUF_SYNC_END_WRITE: u64 = 2 | (1 << 2);

pub(super) struct Buffer {
    api: &'static Api,
    index: u32,
    handle: ptr::NonNull<VrtdBuffer>,
}

// SAFETY: the device owns the allocation exclusively, including its
// staging map, and moves it together with its connection.
unsafe impl Send for Buffer {}

impl Buffer {
    fn info(&self) -> &VrtdBuffer {
        // SAFETY: buffer_open pins the returned handle until buffer_close.
        unsafe { self.handle.as_ref() }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: libvrtd consumes this handle even on a daemon error.
        let rc = unsafe { (self.api.buffer_close)(self.handle.as_ptr()) };
        if rc != 0 {
            tracing::warn!(
                argument = self.index,
                code = rc,
                "failed to close a VRT buffer"
            );
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Allocation {
    kind: u32,
    direction: u32,
    region: u64,
}

fn allocation(target: MemoryTarget, access: BufferAccess) -> Allocation {
    let (kind, region) = match target {
        MemoryTarget::Ddr => (ALLOC_TYPE_DDR, 0),
        MemoryTarget::Hbm(region) => (ALLOC_TYPE_HBM, u64::from(region)),
        MemoryTarget::HbmVnoc => (ALLOC_TYPE_HBM_VNOC, 0),
    };
    let direction = match access {
        BufferAccess::ReadOnly => ALLOC_DIR_HOST_TO_DEVICE,
        BufferAccess::WriteOnly => ALLOC_DIR_DEVICE_TO_HOST,
        BufferAccess::PlaceHolder | BufferAccess::ReadWrite => ALLOC_DIR_BIDIRECTIONAL,
    };
    Allocation {
        kind,
        direction,
        region,
    }
}

pub struct VrtDevice {
    api: &'static Api,
    fd: c_int,
    device_index: u32,
    bar: Option<BarFile>,
}

// SAFETY: a VrtDevice is moved, never shared: all operations require &mut self
// and all native handles are exclusively owned. The host pointers obey the
// same caller-lifetime contract as XRT's raw buffer bindings.
unsafe impl Send for VrtDevice {}

fn check(rc: c_int, action: impl std::fmt::Display) -> Result<()> {
    if rc == 0 {
        return Ok(());
    }
    let name = match rc {
        1 => "BAD_LIB_CALL",
        2 => "BAD_CONN",
        3 => "BAD_REQUEST",
        4 => "INVALID_ARGUMENT",
        5 => "NOEXIST",
        6 => "INTERNAL_ERROR",
        7 => "AUTH_ERROR",
        8 => "BUSY",
        9 => "SHELL_LOCKED",
        _ => "UNKNOWN",
    };
    Err(FrtError::Vrt(format!(
        "cannot {action} (vrtd returned {name}, code {rc})"
    )))
}

fn cstring(value: &str, what: &str) -> Result<CString> {
    CString::new(value).map_err(|error| FrtError::Vrt(format!("invalid {what}: {error}")))
}

fn path_cstring(path: &Path) -> Result<CString> {
    let text = path
        .to_str()
        .ok_or_else(|| FrtError::Vrt(format!("non-UTF-8 path `{}`", path.display())))?;
    cstring(text, "VBIN member path")
}

/// Match libvrtd++'s board-level lookup: strip an optional PF function and
/// prepend the default domain to a short `BB:DD` address.
fn normalize_bdf(bdf: &str) -> String {
    let board = bdf.rsplit_once('.').map_or(bdf, |(board, _function)| board);
    if board.matches(':').count() == 1 {
        format!("0000:{board}")
    } else {
        board.to_owned()
    }
}

impl VrtDevice {
    pub fn open(vbin: Vbin) -> Result<Control<Self>> {
        if vbin.pdi_paths.is_empty() {
            return Err(FrtError::Vrt(
                "hardware VBIN contains no PDI to program".into(),
            ));
        }
        let requested_bdf = env_non_empty(frt_shm::env::FRT_VRT_BDF).ok_or_else(|| {
            FrtError::Vrt(format!(
                "set --vrt_bdf or {} before opening a hardware VBIN",
                frt_shm::env::FRT_VRT_BDF
            ))
        })?;
        let bdf = normalize_bdf(&requested_bdf);
        if bdf != requested_bdf {
            tracing::warn!(requested = %requested_bdf, normalized = %bdf, "normalized VRT board BDF");
        }
        let bdf = cstring(&bdf, "VRT BDF")?;
        let api = api()?;
        let socket = cstring(VRTD_SOCKET, "vrtd socket path")?;
        // SAFETY: socket is a live C string; the returned descriptor is owned
        // by the VrtDevice constructed immediately below.
        let fd = unsafe { (api.connect)(socket.as_ptr()) };
        if fd < 0 {
            return Err(FrtError::Vrt(format!(
                "cannot connect to {VRTD_SOCKET}: {}",
                std::io::Error::last_os_error()
            )));
        }
        let mut this = Self {
            api,
            fd,
            device_index: 0,
            bar: None,
        };
        let mut device_index = 0;
        // SAFETY: live socket and C string; device_index points to writable
        // storage retained until the call returns.
        let rc = unsafe { (api.get_device_by_bdf)(fd, bdf.as_ptr(), &raw mut device_index) };
        check(rc, "select the requested VRT board")?;
        this.device_index = device_index;

        for pdi in &vbin.pdi_paths {
            let path = path_cstring(pdi)?;
            tracing::info!(path = %pdi.display(), device = device_index, "programming VRT PDI");
            // SAFETY: live socket and path; vrtd closes the file it opens.
            let rc = unsafe {
                (api.design_write_file)(fd, device_index, path.as_ptr(), vbin.shell as u8)
            };
            check(rc, format_args!("program PDI `{}`", pdi.display()))?;
        }
        std::thread::sleep(PROGRAM_SETTLE);
        this.program_clock(vbin.clock_frequency_hz)?;
        this.bar = Some(this.open_bar()?);
        Ok(Control::new(vbin.kernel, this))
    }

    fn program_clock(&self, recorded_hz: u64) -> Result<()> {
        let recorded_hz = u32::try_from(recorded_hz).map_err(|error| {
            FrtError::Vrt(format!("recorded VBIN clock cannot be programmed: {error}"))
        })?;
        let mut set_achieved_hz = 0;
        // SAFETY: live socket and writable output pointer.
        let rc = unsafe {
            (self.api.clock_set_rate_round_down)(
                self.fd,
                self.device_index,
                CLOCK_REGION_USER,
                recorded_hz,
                &raw mut set_achieved_hz,
            )
        };
        check(rc, "program the recorded USER clock")?;
        let mut achieved_hz = 0;
        // SAFETY: live socket and writable output pointer.
        let rc = unsafe {
            (self.api.clock_get_rate)(
                self.fd,
                self.device_index,
                CLOCK_REGION_USER,
                &raw mut achieved_hz,
            )
        };
        check(rc, "read back the USER clock")?;
        tracing::info!(recorded_hz, achieved_hz, "VRT USER clock programmed");
        if set_achieved_hz != achieved_hz {
            tracing::debug!(
                set_achieved_hz,
                achieved_hz,
                "vrtd clock set/get rates differ"
            );
        }
        Ok(())
    }

    fn open_bar(&self) -> Result<BarFile> {
        let mut bar = BarFile {
            map: ptr::null_mut(),
            len: 0,
            fd: -1,
            transport: 0,
        };
        // SAFETY: live socket and a correctly laid-out output BarFile.
        let rc = unsafe { (self.api.open_bar_file)(self.fd, self.device_index, 0, &raw mut bar) };
        check(rc, "open BAR0")?;
        if bar.map.is_null() || bar.len < 4 {
            // SAFETY: open returned success, so this is its one owned mapping.
            unsafe { (self.api.close_bar_file)(&raw mut bar) };
            return Err(FrtError::Vrt(
                "vrtd returned an invalid BAR0 mapping".into(),
            ));
        }
        Ok(bar)
    }

    /// Mirrors SLASH-dev's inline `slash_bar_file_sync`.
    fn bar_sync(bar: &BarFile, flags: u64) -> Result<()> {
        let fd = bar.fd;
        let rc = if bar.transport == 1 {
            let how = if flags & 4 != 0 {
                libc::LOCK_UN
            } else if flags & 2 != 0 {
                libc::LOCK_EX
            } else {
                libc::LOCK_SH
            };
            loop {
                // SAFETY: fd belongs to the live BAR mapping; flock borrows it.
                let rc = unsafe { libc::flock(fd, how) };
                if rc != -1 || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
                    break rc;
                }
            }
        } else {
            // Linux generic _IOW('b', 0, struct dma_buf_sync { __u64 flags; }).
            // SAFETY: fd is a live dma-buf; flags has the exact uapi layout.
            unsafe { libc::ioctl(fd, 0x4008_6200 as libc::c_ulong, &raw const flags) }
        };
        if rc == -1 {
            Err(FrtError::Vrt(format!(
                "BAR synchronization failed: {}",
                std::io::Error::last_os_error()
            )))
        } else {
            Ok(())
        }
    }

    fn register_ptr(bar: &BarFile, absolute_address: u64) -> Result<*mut u32> {
        if !absolute_address.is_multiple_of(4) {
            return Err(FrtError::Vrt(format!(
                "BAR address {absolute_address:#x} is not 32-bit aligned"
            )));
        }
        let bar_len = u64::try_from(bar.len)
            .map_err(|error| FrtError::Vrt(format!("invalid BAR length: {error}")))?;
        if bar_len == 0 || bar.map.is_null() {
            return Err(FrtError::Vrt("BAR0 is not mapped".into()));
        }
        let offset = absolute_address % bar_len;
        if offset.checked_add(4).is_none_or(|end| end > bar_len) {
            return Err(FrtError::Vrt(format!(
                "32-bit BAR access at {absolute_address:#x} exceeds the mapping"
            )));
        }
        let offset = usize::try_from(offset)
            .map_err(|error| FrtError::Vrt(format!("invalid BAR offset: {error}")))?;
        // SAFETY: the modulo and end check put all four bytes inside the live
        // mapping; both the mapping and address are 32-bit aligned.
        Ok(unsafe { bar.map.cast::<u8>().add(offset).cast::<u32>() })
    }

    /// Resolve an absolute address against the open BAR and return it with the mapped
    /// register pointer.
    fn register_access(&self, address: u64) -> Result<(&BarFile, *mut u32)> {
        let bar = self
            .bar
            .as_ref()
            .ok_or_else(|| FrtError::Vrt("BAR0 is closed".into()))?;
        let pointer = Self::register_ptr(bar, address)?;
        Ok((bar, pointer))
    }
}

impl Drop for VrtDevice {
    fn drop(&mut self) {
        if let Some(mut bar) = self.bar.take() {
            // SAFETY: the BAR is open, no register access is active, and this
            // is its one close. Buffers were released first.
            unsafe { (self.api.close_bar_file)(&raw mut bar) };
        }
        if self.fd >= 0 {
            // SAFETY: this is the owned vrtd connection, closed once after all
            // dependent native resources.
            let rc = unsafe { libc::close(self.fd) };
            if rc != 0 {
                tracing::warn!(
                    "failed to close vrtd socket: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
    }
}

impl Backend for VrtDevice {
    const LABEL: &'static str = "VRT";
    const CLOSE: &'static str =
        "finish is bounded and a hung kernel's buffers are retained on close";

    fn ctrl_read(&mut self, address: u64) -> Result<u32> {
        let (bar, pointer) = self.register_access(address)?;
        Self::bar_sync(bar, DMA_BUF_SYNC_START_READ)?;
        // SAFETY: pointer is aligned, in bounds, and bracketed for a single
        // volatile MMIO read; &mut VrtDevice prevents concurrent BAR access.
        let value = unsafe { ptr::read_volatile(pointer) };
        Self::bar_sync(bar, DMA_BUF_SYNC_END_READ)?;
        Ok(value)
    }

    fn ctrl_write(&mut self, address: u64, value: u32) -> Result<()> {
        let (bar, pointer) = self.register_access(address)?;
        Self::bar_sync(bar, DMA_BUF_SYNC_START_WRITE)?;
        // SAFETY: pointer is aligned, in bounds, and bracketed for a single
        // volatile MMIO write; &mut VrtDevice prevents concurrent BAR access.
        unsafe { ptr::write_volatile(pointer, value) };
        Self::bar_sync(bar, DMA_BUF_SYNC_END_WRITE)
    }

    type Buffer = Buffer;

    fn address(buffer: &Buffer) -> u64 {
        buffer.info().phys_addr
    }

    fn allocate(
        &mut self,
        index: u32,
        access: BufferAccess,
        target: MemoryTarget,
        size: u64,
        _: Option<&Buffer>,
    ) -> Result<Buffer> {
        let allocation = allocation(target, access);
        let mut handle = ptr::null_mut();
        // SAFETY: live vrtd connection and valid output pointer. No host
        // pointer crosses this call; libvrtd allocates its own DMA staging map.
        let rc = unsafe {
            (self.api.buffer_open)(
                self.fd,
                self.device_index,
                allocation.kind,
                allocation.direction,
                allocation.region,
                size,
                MM_CHANNEL_AUTO,
                &raw mut handle,
            )
        };
        check(rc, format_args!("allocate buffer argument {index}"))?;
        let buffer = Buffer {
            index,
            api: self.api,
            handle: ptr::NonNull::new(handle).ok_or_else(|| {
                FrtError::Vrt(format!("vrtd returned no buffer for argument {index}"))
            })?,
        };
        if buffer.info().buf.is_null() || buffer.info().size < size {
            return Err(FrtError::Vrt(format!(
                "vrtd returned an invalid staging buffer for argument {index}"
            )));
        }
        Ok(buffer)
    }

    fn upload(&mut self, index: u32, buffer: &Buffer, bytes: &[u8]) -> Result<()> {
        let staging = buffer.info().buf.cast::<u8>();
        // SAFETY: allocate verified a separate staging region covering these
        // bytes. The binding and its connection outlive the synchronous copy.
        unsafe { staging.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len()) };
        // SAFETY: this allocation covers the entire copied range.
        let rc = unsafe {
            (self.api.buffer_sync_to_device)(buffer.handle.as_ptr(), 0, bytes.len() as u64)
        };
        check(
            rc,
            format_args!("write buffer argument {index} to the device"),
        )
    }

    fn download(
        &mut self,
        index: u32,
        buffer: &Buffer,
        bytes: &mut [MaybeUninit<u8>],
    ) -> Result<()> {
        // SAFETY: allocation checked the buffer size for this binding.
        let rc = unsafe {
            (self.api.buffer_sync_from_device)(buffer.handle.as_ptr(), 0, bytes.len() as u64)
        };
        check(
            rc,
            format_args!("read buffer argument {index} from the device"),
        )?;
        let staging = buffer.info().buf.cast::<MaybeUninit<u8>>();
        // SAFETY: the host has exclusive write access to the destination
        // and the synchronized map is disjoint and at least as long.
        unsafe {
            bytes
                .as_mut_ptr()
                .copy_from_nonoverlapping(staging, bytes.len());
        };
        Ok(())
    }

    fn before_close(device: &mut Control<Self>) {
        if let Err(error) = device.finish() {
            tracing::warn!(%error, "retaining VRT resources because a running kernel cannot be cancelled");
            // Closing the socket would make vrtd free allocations that
            // hardware may still address. Retain all native resources.
            device.backend.fd = -1;
            device.backend.bar = None;
            for (_, (_, buffer)) in std::mem::take(&mut device.buffers) {
                let _in_flight = std::mem::ManuallyDrop::new(buffer);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{allocation, normalize_bdf, Allocation};
    use crate::device::BufferAccess;
    use crate::vrt::api::{
        ALLOC_DIR_DEVICE_TO_HOST, ALLOC_DIR_HOST_TO_DEVICE, ALLOC_TYPE_DDR, ALLOC_TYPE_HBM,
    };
    use crate::vrt::vbin::MemoryTarget;

    #[test]
    fn board_bdf_lookup_matches_vrtd_normalization() {
        assert_eq!(normalize_bdf("a1:00"), "0000:a1:00");
        assert_eq!(normalize_bdf("0000:a1:00.0"), "0000:a1:00");
        assert_eq!(normalize_bdf("0000:a1:00"), "0000:a1:00");
    }

    #[test]
    fn connections_choose_allocation_type_region_and_direction() {
        assert_eq!(
            allocation(MemoryTarget::Hbm(17), BufferAccess::ReadOnly),
            Allocation {
                kind: ALLOC_TYPE_HBM,
                direction: ALLOC_DIR_HOST_TO_DEVICE,
                region: 17,
            }
        );
        assert_eq!(
            allocation(MemoryTarget::Ddr, BufferAccess::WriteOnly),
            Allocation {
                kind: ALLOC_TYPE_DDR,
                direction: ALLOC_DIR_DEVICE_TO_HOST,
                region: 0,
            }
        );
    }
}
