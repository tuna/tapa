use crate::context::DpiContext;

/// The memory of the mmap argument `port`, mapped from the host's segment,
/// and its size in `size`; null when there is none.
pub fn axi_memory_impl(ctx: &DpiContext, port: &str, size: &mut u64) -> *mut u8 {
    let Some(buffer) = ctx.buffers.get(port) else {
        *size = 0;
        return std::ptr::null_mut();
    };
    *size = buffer.segment.byte_len() as u64;
    buffer.segment.shared_ptr()
}

/// Transfer one AXI beat. A missing strobe vector means a read. Reject a
/// transfer crossing the bus even when the selected segment ends earlier.
///
/// # Safety
/// Provide the base, pointer and length of a live mapping disjoint from
/// the simulator buffers. Synchronize access to the mapped bytes this beat
/// reads or writes. A write requires one packed strobe bit per data lane.
pub unsafe fn transfer(
    (base, memory, len): (u64, *mut u8, u64),
    addr: u64,
    bytes: u32,
    data: &mut [u8],
    strobes: Option<&[u8]>,
) -> bool {
    let bytes = u64::from(bytes);
    let Some(lane) = addr.checked_rem(data.len() as u64) else {
        return false;
    };
    if lane + bytes > data.len() as u64 {
        return false;
    }
    if strobes.is_none() {
        data.fill(0);
    }

    // Clip before adding offsets so even the last bus word is representable.
    let start = addr.max(base);
    let skip = start - addr;
    let offset = start - base;
    if skip >= bytes || offset >= len {
        return true;
    }
    let count = (bytes - skip).min(len - offset) as usize;
    let mapped = memory.wrapping_add(offset as usize);
    let first = (lane + skip) as usize;
    let payload = &mut data[first..first + count];
    if let Some(mask) = strobes {
        for (i, &byte) in payload.iter().enumerate() {
            let lane = first + i;
            if mask[lane / 8] & (1 << (lane % 8)) != 0 {
                // SAFETY: only the enabled lane belongs to this write.
                unsafe { mapped.wrapping_add(i).write(byte) };
            }
        }
    } else {
        // SAFETY: the caller has read access to this clipped span.
        payload.copy_from_slice(unsafe { std::slice::from_raw_parts(mapped, count) });
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use frt_shm::MmapSegment;
    use std::collections::HashMap;

    #[test]
    fn masked_partial_write_preserves_host_updates_to_disabled_lanes() {
        // The testbench and host map the same five bytes. An eight-byte
        // transfer reaches those bytes on lanes 6..11 of a 16-byte bus.
        let mut host = MmapSegment::create("axi_lanes", 5).unwrap();
        host.as_mut_slice().copy_from_slice(b"abcde");
        let buffer = frt_shm::config::BufferEntry {
            base_addr: 0x106,
            segment: MmapSegment::open(host.path().to_str().unwrap()).unwrap(),
        };
        let ctx = DpiContext {
            buffers: HashMap::from([("port".to_owned(), buffer)]),
            streams: HashMap::new(),
            control: None,
        };
        let mut size = 0;
        let memory = axi_memory_impl(&ctx, "port", &mut size);
        assert!(!memory.is_null());
        assert_eq!(size, 5);
        let region = (ctx.buffers["port"].base_addr, memory, size);
        let mut bus = [0xff; 16];
        // SAFETY: the mapping stays live and the host is idle during each transfer.
        assert!(unsafe { transfer(region, 0x104, 8, &mut bus, None) });
        assert_eq!(&bus, b"\0\0\0\0\0\0abcde\0\0\0\0\0");
        host.as_mut_slice()[1] = b'y';
        host.as_mut_slice()[3] = b'z';
        bus[6..11].make_ascii_uppercase();
        // SAFETY: the mask enables lanes 6, 8 and 10 on the same live mapping.
        assert!(unsafe { transfer(region, 0x104, 8, &mut bus, Some(&[0x40, 0x05])) });
        assert_eq!(host.as_slice(), b"AyCzE");
    }

    #[test]
    fn crossing_the_bus_preserves_both_buffers() {
        let mut mapped = *b"host";
        let region = (u64::MAX - 3, mapped.as_mut_ptr(), 4);
        let mut data = *b"test";
        for mask in [None, Some(&[0x0f][..])] {
            // SAFETY: the test owns the mapping and all four data lanes.
            assert!(!unsafe { transfer(region, u64::MAX, 2, &mut data, mask) });
            assert_eq!(&data, b"test");
            assert_eq!(&mapped, b"host");
        }
        // SAFETY: a full beat can end at the maximum address.
        assert!(unsafe { transfer(region, u64::MAX - 3, 4, &mut data, None) });
        assert_eq!(&data, b"host");
    }

    #[test]
    fn missing_port_is_an_empty_mapping() {
        let ctx = DpiContext {
            buffers: HashMap::new(),
            streams: HashMap::new(),
            control: None,
        };
        let mut size = u64::MAX;
        let memory = axi_memory_impl(&ctx, "missing", &mut size);
        assert!(memory.is_null());
        assert_eq!(size, 0);
        let mut data = [0xff; 4];
        for mask in [Some(&[0x0f][..]), None] {
            // SAFETY: the empty mapping contributes no bytes to either transfer.
            assert!(unsafe { transfer((0, memory, size), 0, 4, &mut data, mask) });
        }
        assert_eq!(data, [0; 4]);
    }
}
