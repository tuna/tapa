// Workspace lints enforce pedantic+nursery+restriction; the allows below
// cover idiomatic-in-this-crate patterns that don't add reader value.
#![allow(
    clippy::doc_markdown,
    reason = "doc comments include tool names and file-like identifiers"
)]
#![allow(
    clippy::assigning_clones,
    reason = "tool-runner builders assemble Vecs then pass through"
)]
#![allow(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "Xilinx archive extensions are always lowercase on disk"
)]
#![allow(
    clippy::redundant_closure_for_method_calls,
    reason = "clearer at the Err(...) call site"
)]
#![allow(
    clippy::semicolon_outside_block,
    reason = "scoped writer blocks keep lifetimes tight"
)]
#![allow(
    clippy::too_long_first_doc_paragraph,
    reason = "module docs summarize several Xilinx tool responsibilities"
)]
#![allow(
    clippy::wildcard_enum_match_arm,
    reason = "test assertions on error kinds use _ intentionally"
)]

//! Rust wrappers around the Xilinx toolchain: Vitis HLS, Vivado, `.xo`
//! packaging, platform XML parsing, and remote SSH execution.
//!
//! Layout: `runtime/` provides infrastructure (tool discovery, CFLAGS,
//! remote config, subprocess abstraction, SSH control-master session,
//! remote tool runner); `platform/` owns pure parsers and emitters
//! (`.xpfm`, `kernel.xml`), referencing only `error` and `util`;
//! `connectivity` parses and rewrites Vitis/SLASH `.ini` connectivity
//! configs; `tools/` composes the rest into tool orchestrators (HLS,
//! Vivado, `.xo` packaging).

pub mod connectivity;
pub mod error;
pub mod platform;
pub mod runtime;
pub mod tools;
mod util;
pub use util::{copy_file, copy_tree, is_zip_staging_dir, open_archive, publish_zip, utf8};

pub use runtime::value::ToolValue;

pub use error::{Result, XilinxError};
pub use platform::device::{
    parse_device_info, parse_hpfm_xml, parse_platform_info, parse_xpfm, platform_is_versal,
    DeviceInfo,
};
pub use platform::kernel_xml::{
    emit_kernel_xml, emit_slash_hls_data, render_slash_registers, KernelXmlArgs, KernelXmlPort,
    PortCategory,
};
pub use platform::slash::{find_slash_platform, SlashPlatform, SLASH_PLATFORMS};
pub use runtime::config::RemoteConfig;
pub use runtime::process::{
    LocalToolRunner, MockToolRunner, ToolInvocation, ToolOutput, ToolRunner,
};
pub use runtime::remote::RemoteToolRunner;
pub use runtime::ssh::SshSession;
pub use runtime::vendor::sync_remote_vendor_includes;
pub use tools::hls::report::{
    csynth_report_path, normalize_hls_report_text, parse_csynth_xml, parse_utilization_root,
    parse_utilization_rpt, CsynthReport, UtilizationReport,
};
pub use tools::hls::{run_hls_with_retry, HlsJob, HlsOutput};
pub use tools::package_xo::{
    pack_ip, pack_xo, pack_xo_without_redaction, redact_xo, PackageXoInputs, PackagedIp,
};
pub use tools::vitis::timing::KernelTiming;
pub use tools::vitis::{
    run_vitis_link, run_vitis_link_with_task, target_frequency_mhz, VitisLinkJob, VitisLinkMode,
};
pub use tools::vivado::{run_vivado, VivadoJob, VivadoOutput};
pub use tools::{LinkOutput, RoutedTiming};

#[cfg(test)]
extern crate self as tapa_xilinx;
#[cfg(test)]
#[path = "../tests/common/kernel.rs"]
mod fixtures;
