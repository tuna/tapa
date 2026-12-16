use super::kernel_xml;
use super::{KernelSpec, Mode};
use crate::error::Result;

/// Read an `.xo`/`.zip` `kernel.xml` into a [`KernelSpec`]. The XML itself is
/// parsed by [`kernel_xml`], which the xclbin path shares; everything else on
/// a `KernelSpec` comes from the package around it.
pub fn parse_kernel_xml(xml: &str) -> Result<KernelSpec> {
    let parsed = kernel_xml::parse(xml)?;
    Ok(KernelSpec::new(parsed.top_name, Mode::Vitis, parsed.args))
}
