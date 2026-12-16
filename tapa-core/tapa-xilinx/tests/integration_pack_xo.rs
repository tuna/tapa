//! End-to-end `.xo` packaging integration. Gated `#[ignore]`; the
//! body runs only when a `VARS.local.bzl`-style remote Xilinx host
//! is configured. The Vivado invocation flows through
//! `RemoteToolRunner`; local Vivado on the development host is
//! intentionally out of scope for this module.
//!
//! Exercises the full Rust `pack_xo` path: `emit_kernel_xml` →
//! Vivado `package_xo` TCL → real Vivado invocation via
//! `RemoteToolRunner` → download → reproducibility redaction.
//! After the Rust pipeline finishes, the test takes the
//! pre-redaction `.xo` Rust just produced, redacts it with Rust's
//! supported `redact_xo`, checks redaction idempotence, and verifies
//! the canonical inner `kernel.xml` byte-for-byte.

mod common;

use std::io::Read;
use std::sync::Arc;

use tapa_xilinx::{
    emit_kernel_xml, pack_xo_without_redaction, redact_xo, DeviceInfo, KernelXmlArgs,
    KernelXmlPort, PackageXoInputs, PortCategory, RemoteToolRunner, SshSession,
};

/// Filename, size, DOS timestamp and SHA-256 digest for each archive entry.
type ZipEntryInventory = (String, u64, zip::DateTime, String);

/// Keep the first kernel.xml while hashing the archive. Vivado can nest it
/// inside a directory. Sorting the inventory must not affect this choice.
fn zip_inventory(path: &camino::Utf8Path) -> (Vec<ZipEntryInventory>, Option<Vec<u8>>) {
    use sha2::{Digest, Sha256};
    let file = std::fs::File::open(path).expect("read rust.xo");
    let mut archive = zip::ZipArchive::new(file).expect("open archive for inventory");
    let mut out = Vec::with_capacity(archive.len());
    let mut xml = None;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).expect("archive index");
        let name = entry.name().unwrap().into_owned();
        let size = entry.size();
        let dt = entry.last_modified().expect("mtime");
        let mut buf = Vec::new();
        entry.read_to_end(&mut buf).expect("read entry");
        let digest = hex::encode(Sha256::digest(&buf));
        if xml.is_none() && (name.ends_with("/kernel.xml") || name == "kernel.xml") {
            xml = Some(buf);
        }
        out.push((name, size, dt, digest));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    (out, xml)
}

fn kernel_xml_args() -> KernelXmlArgs {
    // The real vadd.v fixture bundles all three pointers onto m_axi_gmem.
    let pointer = |name: &str| KernelXmlPort {
        name: name.into(),
        category: PortCategory::MAxi,
        width: 32,
        port: "gmem".into(),
        ctype: "int*".into(),
    };
    KernelXmlArgs {
        top_name: "vadd".into(),
        ports: vec![
            pointer("a"),
            pointer("b"),
            pointer("c"),
            KernelXmlPort {
                name: "n".into(),
                category: PortCategory::Scalar,
                width: 32,
                port: String::new(),
                ctype: "int".into(),
            },
        ],
    }
}

#[test]
#[ignore = "requires real Vivado or configured remote host"]
fn live_pack_xo_roundtrips_vadd_rtl() {
    // This module is intentionally remote-only: the Vivado
    // invocation goes through `RemoteToolRunner`. A local-Vivado
    // path is out of scope here.
    let Some(cfg) = common::has_remote_config() else {
        eprintln!("integration_pack_xo: no REMOTE_HOST; skipping live package_xo");
        return;
    };
    let real_hdl = common::repo_root()
        .join("tapa-core")
        .join("tapa-xilinx")
        .join("testdata")
        .join("xilinx")
        .join("real");
    if !real_hdl.join("vadd.v").is_file() {
        eprintln!(
            "integration_pack_xo: real vadd.v fixture missing at {}; skipping",
            real_hdl.as_str()
        );
        return;
    }

    let tmp = tempfile::tempdir().expect("tempdir");
    let hdl_dir = common::utf8(tmp.path().join("hdl"));
    std::fs::create_dir_all(&hdl_dir).expect("mkdir hdl");
    std::fs::copy(real_hdl.join("vadd.v"), hdl_dir.join("vadd.v")).expect("stage HDL fixture");
    let xo_out = common::utf8(tmp.path().join("vadd.xo"));
    let inputs = PackageXoInputs::builder()
        .hdl_dir(hdl_dir)
        .device_info(DeviceInfo {
            part_num: "xcu250-figd2104-2L-e".into(),
            clock_period: tapa_ir::ClockPeriod::from_picoseconds(3330),
        })
        .kernel_xml(kernel_xml_args())
        .kernel_out_path(xo_out)
        .build();

    let session = Arc::new(SshSession::new(cfg));
    session.ensure_established().expect("ssh setup");
    let runner = RemoteToolRunner::new(session);

    // Drive Rust's live `pack_xo` pipeline but stop short of the
    // reproducibility redaction pass so the test can exercise
    // `redact_xo` directly.
    let produced = pack_xo_without_redaction(&runner, &inputs)
        .expect("live pack_xo_without_redaction must succeed");
    assert!(
        produced.is_file(),
        "pack_xo returned {} but the file is missing",
        produced.as_str()
    );

    let rust_xo = common::utf8(tmp.path().join("rust.xo"));
    std::fs::copy(&produced, &rust_xo).expect("copy to rust side");

    redact_xo(&rust_xo).expect("rust redact_xo must succeed");
    let (once_inventory, _) = zip_inventory(&rust_xo);
    redact_xo(&rust_xo).expect("rust redact_xo must be idempotent");
    let (twice_inventory, xml) = zip_inventory(&rust_xo);
    assert_eq!(
        once_inventory, twice_inventory,
        "redact_xo changed the archive on a second pass"
    );

    let xml = xml.unwrap_or_else(|| {
        panic!(
            "produced .xo does not contain any kernel.xml entry: {:?}",
            twice_inventory
                .iter()
                .map(|entry| &entry.0)
                .collect::<Vec<_>>()
        )
    });
    let kernel_xml_body = std::io::read_to_string(xml.as_slice()).expect("read kernel.xml");
    let rust_emitted = emit_kernel_xml(&inputs.kernel_xml).expect("emit");
    let canonical = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(
        canonical(&kernel_xml_body),
        canonical(&rust_emitted),
        "kernel.xml inside live-packaged .xo must match Rust emit_kernel_xml"
    );

    let epoch = zip::DateTime::from_date_and_time(1980, 1, 1, 0, 0, 0).expect("MS-DOS epoch");
    for (name, _, dt, _) in twice_inventory {
        assert_eq!(dt, epoch, "entry {name} kept a non-epoch timestamp: {dt:?}");
    }
}
