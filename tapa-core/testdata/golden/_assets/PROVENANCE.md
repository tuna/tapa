# Shared Verilog support files

Every RTL tree includes the sources embedded from
`tapa-codegen/assets/verilog/`. The `golden_rtl.rs` harness compares
`support_assets::files()` with this directory once for all designs.
Each design's own tree covers its generated files and custom templates.
