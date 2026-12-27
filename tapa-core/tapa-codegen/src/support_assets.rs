//! Static Verilog support assets emitted alongside generated RTL.

use std::{collections::BTreeMap, sync::LazyLock};

/// Relative output paths and UTF-8 sources, shared by every design.
pub static FILES: LazyLock<BTreeMap<String, &str>> = LazyLock::new(|| {
    static RTL: include_dir::Dir = include_dir::include_dir!("$CARGO_MANIFEST_DIR/assets/verilog");
    RTL.find("**/*")
        .unwrap()
        .filter_map(include_dir::DirEntry::as_file)
        .map(|file| {
            (
                format!("rtl/{}", file.path().display()),
                file.contents_utf8().expect("Verilog is UTF-8"),
            )
        })
        .collect()
});

pub fn files() -> impl Iterator<Item = (&'static str, &'static str)> {
    FILES.iter().map(|(path, &text)| (path.as_str(), text))
}

#[cfg(test)]
mod tests {
    use super::FILES;

    #[test]
    fn handshake_head_pipelines_ready_valid_and_data() {
        let source = FILES["rtl/tapa_hs_pipeline.v"];

        let module = |name| {
            source
                .split_once(name)
                .and_then(|(_, text)| text.split_once("endmodule"))
                .expect("pipeline stage")
                .0
        };
        let head = module("module tapa_hs_pipeline_head #(");
        let body = module("module tapa_hs_pipeline_body #(");

        // A combinational valid/data shortcut would restore the long path.
        assert!(head.contains("always @(posedge clk)"));
        assert!(head.contains("{if_full_n, if_empty_n, if_dout} <= {if_read, if_write, if_din};"));
        assert!(body.contains("tapa_hs_pipeline_head #(.DATA_WIDTH(DATA_WIDTH))"));
        assert!(source.contains("GRACE_PERIOD = BODY_LEVEL * 2 + 2"));

        // Resetting every wide Head/Body register creates a long, high-fanout
        // control net. The resettable Tail drains these fixed-latency stages
        // while reset remains asserted.
        assert!(!head.contains("if (reset)"));
        assert!(!body.contains("if (reset)"));
    }

    /// IR validation keeps tasks off the names of the modules these assets
    /// declare; the list it checks must be exactly those modules.
    #[test]
    fn ir_support_modules_are_the_modules_the_assets_declare() {
        let mut declared: Vec<_> = FILES
            .values()
            .flat_map(|source| source.lines())
            .filter_map(|line| line.trim_start().strip_prefix("module "))
            .map(|rest| {
                rest.split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .next()
                    .unwrap()
            })
            .collect();
        declared.sort_unstable();
        let mut listed: Vec<&str> = tapa_ir::SUPPORT_MODULES.to_vec();
        listed.sort_unstable();
        assert_eq!(declared, listed);
    }

    #[test]
    fn async_mmap_catalog_constants_match_embedded_bridge() {
        let source = FILES["rtl/async_mmap.v"];

        assert!(source.contains(&format!(
            "parameter AxiSideAddrWidth  = {},",
            tapa_protocol::AXI_ADDR_WIDTH
        )));
        let id_range = format!("[{}:0]", tapa_protocol::AXI_ID_WIDTH - 1);
        for port in ["m_axi_AWID", "m_axi_BID", "m_axi_ARID", "m_axi_RID"] {
            assert!(
                source
                    .lines()
                    .any(|line| line.contains(&id_range) && line.contains(port)),
                "{port} must match the cataloged bridge ID width"
            );
        }
    }
}
