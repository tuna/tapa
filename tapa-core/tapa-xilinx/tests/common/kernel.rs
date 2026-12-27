//! Kernel interfaces shared by XML emission, connectivity and packaging tests.

use tapa_xilinx::{KernelXmlArgs, KernelXmlPort, PortCategory};

pub fn kernel(top: &str, ports: impl Into<Vec<KernelXmlPort>>) -> KernelXmlArgs {
    KernelXmlArgs {
        top_name: top.into(),
        ports: ports.into(),
    }
}

/// Use the argument's own interface unless the fixture overrides `port`.
pub fn port(name: &str, category: PortCategory, width: u32, ctype: &str) -> KernelXmlPort {
    KernelXmlPort {
        name: name.into(),
        category,
        width,
        port: String::new(),
        ctype: ctype.into(),
    }
}
