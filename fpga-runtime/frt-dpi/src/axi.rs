use std::sync::{LazyLock, Mutex};

use crate::context::DpiContext;

type Region<'a> = (u64, Option<&'a frt_shm::MmapSegment>);
type Buses = Vec<Vec<Region<'static>>>;

// Both testbenches register every master in order before the first beat.
// The simulator and its DPI context live for the duration of the process.
static SETUP: Mutex<Option<Buses>> = Mutex::new(Some(Vec::new()));

pub fn axi_bind_impl(ctx: &'static DpiContext, port: &str, bus: u32, base: u64) {
    let mut setup = SETUP.lock().unwrap();
    let buses = setup.as_mut().expect("AXI registration after first beat");
    if bus as usize == buses.len() {
        buses.push(Vec::new());
    }
    buses[bus as usize].push((base, ctx.buffers.get(port).map(|buffer| &buffer.segment)));
}

#[inline]
pub fn regions(bus: u32) -> &'static [Region<'static>] {
    static BUSES: LazyLock<Buses> = LazyLock::new(|| SETUP.lock().unwrap().take().unwrap());
    &BUSES[bus as usize]
}

/// Transfer one AXI beat. A missing strobe vector means a read. Reject a
/// transfer crossing the bus even when the selected segment ends earlier.
///
/// # Safety
/// Synchronize access to the mapped bytes this beat reads or writes and
/// keep the simulator buffers disjoint from the mappings. A write requires
/// one packed strobe bit per data lane.
#[inline]
pub unsafe fn transfer(
    regions: &[Region<'_>],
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

    // The greatest base at or below the address wins. Below all bases,
    // clip against the first mapping instead.
    let upper = regions.partition_point(|&(base, _)| base <= addr);
    let Some(&(base, Some(memory))) = regions.get(upper.saturating_sub(1)) else {
        return true;
    };
    // Clip before adding offsets so even the last bus word is representable.
    let len = memory.byte_len() as u64;
    let start = addr.max(base);
    let skip = start - addr;
    let offset = start - base;
    if skip >= bytes || offset >= len {
        return true;
    }
    let count = (bytes - skip).min(len - offset) as usize;
    let mapped = memory.shared_ptr().wrapping_add(offset as usize);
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

    #[test]
    fn masked_partial_write_preserves_host_updates_to_disabled_lanes() {
        // The testbench and host map the same five bytes. An eight-byte
        // transfer reaches those bytes on lanes 6..11 of a 16-byte bus.
        let mut host = MmapSegment::create("axi_lanes", 5).unwrap();
        host.as_mut_slice().copy_from_slice(b"abcde");
        let mapping = MmapSegment::open(host.path().to_str().unwrap()).unwrap();
        let regions = &[(0x106, Some(&mapping))];
        let mut bus = [0xff; 16];
        // SAFETY: the mapping stays live and the host is idle during each transfer.
        assert!(unsafe { transfer(regions, 0x104, 8, &mut bus, None) });
        assert_eq!(&bus, b"\0\0\0\0\0\0abcde\0\0\0\0\0");
        host.as_mut_slice()[1] = b'y';
        host.as_mut_slice()[3] = b'z';
        bus[6..11].make_ascii_uppercase();
        // SAFETY: the mask enables lanes 6, 8 and 10 on the same live mapping.
        assert!(unsafe { transfer(regions, 0x104, 8, &mut bus, Some(&[0x40, 0x05])) });
        assert_eq!(host.as_slice(), b"AyCzE");
    }

    #[test]
    fn crossing_the_bus_preserves_both_buffers() {
        let mut mapped = MmapSegment::create("full_beat", 4).unwrap();
        mapped.as_mut_slice().copy_from_slice(b"host");
        let regions = &[(u64::MAX - 3, Some(&mapped))];
        let mut data = *b"test";
        for mask in [None, Some(&[0x0f][..])] {
            // SAFETY: the test owns the mapping and all four data lanes.
            assert!(!unsafe { transfer(regions, u64::MAX, 2, &mut data, mask) });
            assert_eq!(&data, b"test");
            assert_eq!(mapped.as_slice(), b"host");
        }
        // SAFETY: a full beat can end at the maximum address.
        assert!(unsafe { transfer(regions, u64::MAX - 3, 4, &mut data, None) });
        assert_eq!(&data, b"host");
    }

    #[test]
    fn a_missing_region_does_not_alias_its_neighbors() {
        let mut low = MmapSegment::create("low", 4).unwrap();
        let mut high = MmapSegment::create("high", 4).unwrap();
        low.as_mut_slice().copy_from_slice(b"left");
        high.as_mut_slice().copy_from_slice(b"top!");
        let regions = &[(0, Some(&low)), (4, None), (8, Some(&high))];
        let mut data = [0xff; 4];
        // SAFETY: this test owns both mappings and the mask covers every lane.
        assert!(unsafe { transfer(regions, 4, 4, &mut data, Some(&[0x0f])) });
        for (addr, expected) in [(4, &[0; 4]), (8, b"top!"), (0, b"left")] {
            // SAFETY: the host is idle throughout the read.
            assert!(unsafe { transfer(regions, addr, 4, &mut data, None) });
            assert_eq!(&data, expected);
        }
    }
}
