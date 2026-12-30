//! SLASH VBIN backends.

mod api;
mod ctrl;
mod device;
mod sim;
mod vbin;
mod zmq;

use crate::device::Device;
use crate::error::{FrtError, Result};
use std::ffi::{CString, OsStr};
use std::path::Path;
use vbin::{Platform, Vbin};

fn cstring(value: impl AsRef<OsStr>, what: &str) -> Result<CString> {
    CString::new(value.as_ref().as_encoded_bytes())
        .map_err(|error| FrtError::Vrt(format!("invalid {what}: {error}")))
}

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

    #[test]
    fn dispatch_rejects_invalid_packages_before_loading_libvrtd() {
        let temp = tempfile::tempdir().expect("temp dir");
        let path = temp.path().join("design.vbin");
        let max_hz = u64::from(u32::MAX);
        for (platform, hz, reason) in [
            (Platform::Simulation, max_hz + 1, "vpp_sim"),
            (Platform::Emulation, 300_000_000, "unsupported"),
            (Platform::Hardware, max_hz, "no PDI"),
            (Platform::Hardware, max_hz + 1, "clock cannot be programmed"),
        ] {
            let xml = format!(
                "<SystemMap><Platform>{platform}</Platform><ClockFrequency>{hz}</ClockFrequency><Kernel><Name>k</Name><BaseAddress>0x20200000000</BaseAddress><Range>0x1000</Range></Kernel></SystemMap>"
            );
            std::fs::write(&path, vbin_bytes(&xml, &[])).expect("write VBIN");
            let Err(error) = open(&path) else {
                panic!("invalid {platform} VBIN unexpectedly opened");
            };
            assert!(error.to_string().contains(reason), "{error}");
            assert!(!error.to_string().contains("libvrtd"), "{error}");
        }
    }
}
