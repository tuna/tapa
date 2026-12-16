//! SLASH VBIN backends.

mod api;
mod ctrl;
mod device;
mod sim;
mod vbin;
mod zmq;

use crate::device::Device;
use crate::error::{FrtError, Result};
use std::path::Path;
use vbin::{Platform, Vbin};

/// Extract once and dispatch on the platform recorded in `system_map.xml`.
/// Parsing and rejection happen before any attempt to load libvrtd.
pub fn open(path: &Path) -> Result<Box<dyn Device>> {
    let vbin = Vbin::open(path)?;
    match vbin.metadata.platform {
        Platform::Hardware => Ok(Box::new(device::VrtDevice::open(vbin)?)),
        Platform::Simulation => Ok(Box::new(sim::SimDevice::open(vbin)?)),
        Platform::Emulation => Err(FrtError::Vrt(
            "SLASH emulation VBINs are unsupported: TAPA packages contain RTL, not HLS C models"
                .into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::{open, Platform};
    use std::path::Path;
    use tar::{Builder, Header};

    pub(super) fn vbin_bytes(xml: &str, members: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut archive = Builder::new(Vec::new());
        let map = ("system_map.xml", xml.as_bytes(), 0o644);
        for (path, bytes, mode) in std::iter::once(map).chain(members.iter().copied()) {
            let mut header = Header::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(mode);
            // Write the name directly so the traversal fixture can represent a
            // malicious archive that tar::Builder would itself refuse to create.
            header.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
            header.set_cksum();
            archive
                .append(&header, bytes)
                .expect("append fixture member");
        }
        archive.into_inner().expect("finish fixture tar")
    }

    fn vbin(path: &Path, platform: Platform) {
        let platform = match platform {
            Platform::Hardware => "Hardware",
            Platform::Simulation => "Simulation",
            Platform::Emulation => "Emulation",
        };
        let xml = format!(
            "<SystemMap><Platform>{platform}</Platform><ClockFrequency>300000000</ClockFrequency><Kernel><Name>k</Name><BaseAddress>0x20200000000</BaseAddress><Range>0x1000</Range></Kernel></SystemMap>"
        );
        std::fs::write(path, vbin_bytes(&xml, &[])).expect("write VBIN");
    }

    #[test]
    fn simulation_dispatches_without_loading_libvrtd_and_emulation_is_rejected() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("design.vbin");
        vbin(&path, Platform::Simulation);
        let Err(error) = open(&path) else {
            panic!("simulation VBIN without vpp_sim unexpectedly opened");
        };
        assert!(error.to_string().contains("vpp_sim"), "{error}");
        assert!(!error.to_string().contains("libvrtd"), "{error}");

        vbin(&path, Platform::Emulation);
        let Err(error) = open(&path) else {
            panic!("emulation VBIN unexpectedly opened");
        };
        assert!(error.to_string().contains("unsupported"), "{error}");
    }
}
