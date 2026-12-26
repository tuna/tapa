use crate::aiesim::AieSimDevice;
use crate::cosim::CosimDevice;
use crate::device::Device;
use crate::error::{FrtError, Result};
use std::path::Path;

#[derive(Clone, Debug)]
pub enum Simulator {
    Verilator,
    Xsim { legacy: bool },
}

/// Check for an AI Engine package before interpreting the extension.
/// Resolve the simulator only for cosim, even at the C boundary.
pub fn open_with(
    path: &Path,
    simulator: impl FnOnce() -> Result<Simulator>,
) -> Result<Box<dyn Device>> {
    if AieSimDevice::is_package(path) {
        return Ok(Box::new(AieSimDevice::open(path)?));
    }
    match path.extension().and_then(|e| e.to_str()) {
        Some("vbin") => crate::vrt::open(path),
        Some("xclbin") => crate::xrt::open(path),
        Some("xo" | "zip") => Ok(Box::new(CosimDevice::open(path, &simulator()?)?)),
        _ => Err(FrtError::NoDevice {
            path: path.to_owned(),
        }),
    }
}

/// Open `path`, letting its kind decide the backend. `sim` is consulted
/// only for a cosim package; hardware ignores it.
pub fn open(path: impl AsRef<Path>, sim: &Simulator) -> Result<Box<dyn Device>> {
    open_with(path.as_ref(), || Ok(sim.clone()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_file_kind_decides_the_backend() {
        let root = tempfile::tempdir().expect("empty dir");
        let failure = |name: &str| {
            open(root.path().join(name), &Simulator::Verilator)
                .err()
                .expect("missing file")
        };
        assert!(matches!(failure("k.vbin"), FrtError::Vrt(_)));
        assert!(matches!(failure("k.xclbin"), FrtError::Io(_)));
        for name in ["k.xo", "k.zip"] {
            assert!(matches!(failure(name), FrtError::Cosim(_)), "{name}");
        }
    }

    #[test]
    fn an_unrunnable_path_names_itself() {
        let err = open("kernel.bit", &Simulator::Verilator)
            .err()
            .expect("not runnable");
        assert!(err.to_string().contains("kernel.bit"), "{err}");
    }
}
