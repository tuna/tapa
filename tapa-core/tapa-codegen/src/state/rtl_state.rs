//! Enriched topology + RTL state for code generation.
//!
//! `TopologyWithRtl` wraps a `Design` with attached Verilog modules
//! parsed from HLS output. Generation reads their original interfaces.

use std::borrow::Borrow;

pub use crate::state::mmap::direct::DirectMmapInterface;
#[cfg(test)]
pub(crate) use crate::state::mmap::MMapSlave;
pub(crate) use crate::state::mmap::{child_memory_channels, Connections, MMapConnection};

use tapa_ir::task::TaskLevel;
use tapa_ir::transforms::FlatProjection;
use tapa_ir::Design;
use tapa_rtl::VerilogModule;

use crate::error::CodegenError;

/// Enriched state combining topology with RTL modules.
#[derive(Clone)]
pub struct TopologyWithRtl<D = Design> {
    /// Synthesis owns the design. Floorplanning borrows the checkpoint.
    pub design: D,
    /// Transient physical graph with references to the original control scopes.
    pub flat_projection: Option<FlatProjection>,
    /// Source interfaces for HLS tasks and port-only shells, keyed by task name.
    pub module_map: super::ModuleTable,
}

impl<D: Borrow<Design>> From<D> for TopologyWithRtl<D> {
    fn from(design: D) -> Self {
        Self {
            design,
            flat_projection: None,
            module_map: super::ModuleTable::new(),
        }
    }
}

impl<D: Borrow<Design>> TopologyWithRtl<D> {
    /// The graph used for physical datapath generation.
    #[must_use]
    pub fn data_design(&self) -> &Design {
        self.flat_projection
            .as_ref()
            .map_or_else(|| self.design.borrow(), |projection| &projection.flat)
    }

    /// Both controllers need an instrumented upper task and its RTL header.
    fn top_interface(&self) -> Option<(&tapa_ir::Task, &VerilogModule)> {
        let design = self.design.borrow();
        let task = design.tasks.get(&design.top)?;
        let module = self.module_map.get(&design.top)?;
        (task.level == TaskLevel::Upper && task.synth != tapa_ir::SynthTarget::Ignore)
            .then_some((task, module))
    }

    /// Whether codegen can emit the distributed controller for the top task.
    ///
    /// This deliberately checks the same upper-task boundary used by
    /// [`crate::render_rtl`]. Callers preparing a floorplan can use it to
    /// avoid requesting controller hierarchy that codegen would not create.
    #[must_use]
    pub fn supports_distributed_control(&self) -> bool {
        self.top_interface()
            .is_some_and(|(task, _)| task.call_groups().next().is_some())
    }

    /// Whether the generated top will instantiate the AXI-Lite control block.
    ///
    /// The floorplanner reads this directly. The generation passes share
    /// the answer prepared with the original module interfaces.
    #[must_use]
    pub fn top_instantiates_control_s_axi(&self) -> bool {
        self.top_interface()
            .is_some_and(|(task, module)| module.has_control_s_axi(Some(task)))
    }

    /// Attach a parsed HLS module to the task it declares.
    pub fn attach_module(&mut self, module: VerilogModule) -> Result<(), CodegenError> {
        let name = tapa_rtl::module::identifier(&module.name);
        if !self.design.borrow().tasks.contains_key(name) {
            return Err(CodegenError::TaskNotFound(module.name));
        }
        if self.module_map.contains_key(name) {
            return Err(CodegenError::ModuleAlreadyAttached(module.name));
        }
        self.module_map.insert(name.to_owned(), module.into());
        Ok(())
    }
}

pub(crate) fn routing_id_bits(n: u32) -> u32 {
    n.saturating_sub(1).bit_width()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{design, leaf, port, task};
    use serde_json::json;

    fn sample_program() -> Design {
        let top = task("top_task", "upper", |t| {
            t["tasks"]["child_a"] = json!([{"args": {"data": {"arg": "data", "cat": "istream"}}}]);
        });
        let child = leaf("child_a", [port("istream", "data", "float", 32)]);
        design("top_task", "xilinx-hls", [top, child])
    }

    #[test]
    fn attached_modules_must_name_a_unique_task() {
        let mut state = TopologyWithRtl::from(sample_program());
        let mut attach = |rtl| state.attach_module(crate::rtl_fixture::parse_module(rtl));
        assert!(matches!(
            attach("module unknown(); endmodule"),
            Err(CodegenError::TaskNotFound(_))
        ));
        attach(r"module \child_a (input x); endmodule").unwrap();
        assert!(matches!(
            attach("module child_a(); endmodule"),
            Err(CodegenError::ModuleAlreadyAttached(_))
        ));
        assert!(state.module_map["child_a"].find_port("x").is_some());
    }

    #[test]
    fn create_fsm_for_upper_task() {
        let state = TopologyWithRtl::from(sample_program());
        let manifest = crate::render_rtl(&state, None).unwrap();
        assert!(manifest.files().contains_key("rtl/top_task_fsm.v"));
    }
}
