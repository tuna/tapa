use std::collections::HashMap;

use crate::error::Result;
use crate::metadata::KernelSpec;
use crate::tb::{Backend, MmapBus};

impl MmapBus<'_> {
    pub(super) fn cpp_memory(&self) -> String {
        self.select(
            |base| format!("0x{base:016x}ULL"),
            |arg| format!("mem_{}", arg.ident),
        )
    }
}

pub struct VerilatorTbGenerator<'a> {
    spec: &'a KernelSpec,
    base_addresses: &'a HashMap<String, u64>,
    scalar_values: &'a HashMap<u32, Vec<u8>>,
}

impl<'a> VerilatorTbGenerator<'a> {
    pub fn new(
        spec: &'a KernelSpec,
        base_addresses: &'a HashMap<String, u64>,
        scalar_values: &'a HashMap<u32, Vec<u8>>,
    ) -> Self {
        Self {
            spec,
            base_addresses,
            scalar_values,
        }
    }

    pub fn render_tb(&self) -> Result<String> {
        Backend::Verilator.render(self.spec, self.base_addresses, self.scalar_values)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metadata::{ArgKind, ArgSpec, Mode};

    #[test]
    fn control_write_address_does_not_truncate_large_offsets() {
        let spec = KernelSpec {
            top_name: "Top".to_owned(),
            mode: Mode::Vitis,
            args: vec![ArgSpec::new(
                0,
                "value".to_owned(),
                ArgKind::Scalar { width: 32 },
            )],
            part_num: None,
            verilog_files: vec![],
            tcl_files: vec![],
            xci_files: vec![],
            scalar_register_map: HashMap::from([("value".to_owned(), 0x100)]),
            host_tasks: Vec::new(),
            rings: Vec::new(),
        };
        let base_addresses = HashMap::new();
        let scalar_values = HashMap::from([(0, vec![0; 4])]);
        let tb = VerilatorTbGenerator::new(&spec, &base_addresses, &scalar_values)
            .render_tb()
            .expect("render testbench");

        assert!(tb.contains("static void ctrl_write(uint32_t addr"));
        assert!(tb.contains("ctrl_write(0x100"));
    }
}
