//! Unannotated kernel arguments for runtime and testbench fixtures.

use frt_cosim::metadata::{ArgKind, ArgSpec, StreamDir, StreamProtocol};

/// Host buffers use a 64-bit bus address. Data widths are in bits.
pub fn mmap(id: u32, name: &str, data_width: u32) -> ArgSpec {
    ArgSpec::new(
        id,
        name.into(),
        ArgKind::Mmap {
            data_width,
            addr_width: 64,
        },
    )
}

pub fn scalar(id: u32, name: impl Into<String>, width: u32) -> ArgSpec {
    ArgSpec::new(id, name.into(), ArgKind::Scalar { width })
}

pub fn stream32(
    id: u32,
    name: &str,
    dir: StreamDir,
    protocol: StreamProtocol,
    depth: u32,
) -> ArgSpec {
    ArgSpec::new(
        id,
        name.into(),
        ArgKind::Stream {
            width: 32,
            depth,
            dir,
            protocol,
        },
    )
}
