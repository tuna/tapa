//! RTL inputs and diagnostics shared by pass and full generation tests.

use tapa_rtl::{mutation::MutableModule, VerilogModule};

#[track_caller]
pub fn parse_module(src: &str) -> VerilogModule {
    VerilogModule::parse(src).expect("valid Verilog")
}

pub fn empty_module(name: &str) -> MutableModule {
    MutableModule::from_parsed(parse_module(&format!("module {name}(); endmodule")))
}

/// Print the full module at the first missing or unexpected fragment.
pub trait RtlAssertions {
    #[track_caller]
    fn assert_contains(&self, expected: &[&str]) -> &Self;
    #[track_caller]
    fn assert_excludes(&self, forbidden: &[&str]);
}

impl RtlAssertions for str {
    fn assert_contains(&self, expected: &[&str]) -> &Self {
        for needle in expected {
            assert!(self.contains(needle), "missing '{needle}':\n{self}");
        }
        self
    }

    fn assert_excludes(&self, forbidden: &[&str]) {
        for needle in forbidden {
            assert!(!self.contains(needle), "unexpected '{needle}':\n{self}");
        }
    }
}
