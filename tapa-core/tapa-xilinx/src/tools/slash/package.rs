//! K5 package extraction and typed kernel-interface recovery.

use std::io::Read as _;

use camino::Utf8Path;
use tapa_protocol::{kernel_port_index, M_AXI_PREFIX};

use crate::connectivity::SlashPorts;
use crate::error::Result;

use super::super::KernelDocument;
use super::slash_error;

/// Extract `impl/ip` and the metadata location slashkit infers from the
/// extracted component path, replacing what an earlier link extracted. Only
/// the package layout is interpreted here; packaging and register-map
/// generation belong to K5.
pub(super) fn extract_package(
    package: &Utf8Path,
    ip_dir: &Utf8Path,
    hls_data_path: &Utf8Path,
) -> Result<(String, SlashPorts<'static>)> {
    if ip_dir.exists() {
        fs_err::remove_dir_all(ip_dir)?;
    }
    fs_err::create_dir_all(ip_dir)?;
    let file = fs_err::File::open(package)?;
    let mut archive = crate::open_archive(&file)?;
    let mut kernel_xml = None;
    let mut hls_data = None;

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let name = entry.name()?.to_string();
        let metadata = match name.as_str() {
            "kernel.xml" => &mut kernel_xml,
            "hls_data.json" => &mut hls_data,
            _ if name.starts_with("impl/ip/") && !entry.is_dir() => {
                let enclosed = entry
                    .enclosed_name()
                    .ok_or_else(|| slash_error(format!("unsafe SLASH package entry `{name}`")))?;
                let relative = enclosed
                    .strip_prefix("impl/ip")
                    .map_err(|_| slash_error(format!("unsafe SLASH IP entry `{name}`")))?;
                let relative = Utf8Path::from_path(relative)
                    .ok_or_else(|| slash_error(format!("non-UTF-8 SLASH IP entry `{name}`")))?;
                let destination = ip_dir.join(relative);
                if let Some(parent) = destination.parent() {
                    fs_err::create_dir_all(parent)?;
                }
                let mut output = fs_err::File::create(destination)?;
                std::io::copy(&mut entry, &mut output)?;
                continue;
            }
            _ => continue,
        };
        if metadata.is_some() {
            return Err(slash_error(format!(
                "SLASH package contains duplicate {name}"
            )));
        }
        entry.read_to_end(metadata.insert(Vec::new()))?;
    }

    let kernel_xml = kernel_xml
        .ok_or_else(|| slash_error(format!("SLASH package `{package}` has no root kernel.xml")))?;
    let hls_data = hls_data.ok_or_else(|| {
        slash_error(format!(
            "SLASH package `{package}` has no root hls_data.json"
        ))
    })?;
    if !ip_dir.join("component.xml").is_file() {
        return Err(slash_error(format!(
            "SLASH package `{package}` has no impl/ip/component.xml"
        )));
    }
    if let Some(parent) = hls_data_path.parent() {
        fs_err::create_dir_all(parent)?;
    }
    super::stage_file(hls_data_path.to_owned(), hls_data.as_slice())?;

    parse_kernel_xml(
        std::str::from_utf8(&kernel_xml)
            .map_err(|error| slash_error(format!("SLASH kernel.xml is not UTF-8: {error}")))?,
    )
}

fn parse_kernel_xml(xml: &str) -> Result<(String, SlashPorts<'static>)> {
    let document: KernelDocument = quick_xml::de::from_str(xml)
        .map_err(|error| slash_error(format!("cannot parse SLASH kernel.xml: {error}")))?;
    let kernel = document.kernel;
    if kernel.hw_control_protocol != "ap_ctrl_hs" {
        return Err(slash_error(format!(
            "SLASH kernel `{}` must use ap_ctrl_hs",
            kernel.name
        )));
    }
    let physical_ports = kernel_port_index(kernel.ports.ports.iter().map(|p| (p.name.as_ref(), p)))
        .map_err(slash_error)?;
    let mut ports = SlashPorts::with_capacity(physical_ports.len());
    for arg in kernel.args.args {
        if arg.address_qualifier != 1 {
            continue;
        }
        let physical = physical_ports
            .get(arg.port.as_ref())
            .filter(|p| p.mode == "master")
            .ok_or_else(|| {
                slash_error(format!(
                    "SLASH kernel argument `{}` has no master port `{}`",
                    arg.name, arg.port
                ))
            })?;
        if !physical.name.starts_with(M_AXI_PREFIX) {
            return Err(slash_error(format!(
                "SLASH M-AXI port `{}` lacks the m_axi_ prefix",
                physical.name
            )));
        }
        ports
            .entry(arg.port.into_owned())
            .or_insert_with(|| Vec::with_capacity(1))
            .push(arg.name.into_owned().into());
    }
    Ok((kernel.name.into_owned(), ports))
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;

    #[test]
    fn shared_bundles_require_one_physical_width() {
        let xml = include_str!("../../../testdata/slash/vadd-kernel.xml")
            .replace("m_axi_b", "m_axi_&#97;");
        let (_, shared) = parse_kernel_xml(&xml).expect("two arguments sharing one memory");
        assert_eq!(shared["m_axi_a"], ["a", "b"]);
        let exact = xml.replace("m_axi_c", "m_axi_q[0]");
        let (_, mapped) = parse_kernel_xml(&exact).unwrap();
        assert_eq!(mapped["m_axi_q[0]"], ["c"]);
        assert!(!mapped.contains_key("m_axi_q_0"));
        let conflict = xml.replacen("dataWidth=\"32\"", "dataWidth=\"512\"", 1);
        let error = parse_kernel_xml(&conflict).expect_err("conflicting memory widths");
        assert!(error.to_string().contains("m_axi_a"), "{error}");
    }

    #[test]
    fn extracts_real_k5_layout_and_recovers_typed_ports() {
        let temp = tempfile::tempdir().expect("tempdir");
        let root = crate::util::utf8(temp.path());
        let work = root.join("work").join("link");
        let stale = work.join("ip").join("Stale.v");
        fs_err::create_dir_all(work.join("ip")).expect("earlier link's IP");
        fs_err::write(&stale, "").expect("earlier link's file");
        let (top, ports) = extract_package(
            &Utf8PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/testdata/slash/vadd-package.zip"
            )),
            &work.join("ip"),
            &root.join("work").join("hls_data.json"),
        )
        .expect("extract K5 package");
        assert_eq!(top, "VecAdd");
        assert_eq!(ports.len(), 3);
        assert_eq!(ports["m_axi_a"], ["a"]);
        assert!(work.join("ip").join("component.xml").is_file());
        assert!(work.join("ip").join("VecAdd.v").is_file());
        assert!(!stale.exists(), "a new link replaces the earlier IP");
        assert!(root.join("work").join("hls_data.json").is_file());

        let config = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/testdata/slash/vadd-config.cfg"
        ));
        crate::connectivity::parse_slash_config(
            config,
            &top,
            &ports,
            crate::find_slash_platform("slash_v80_service").expect("service"),
            Some(300_000_000),
        )
        .expect("real config matches real typed ports");
    }
}
