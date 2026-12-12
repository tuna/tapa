//! Enriched topology, attached RTL and memory connection plans.

use std::collections::BTreeMap;

use tapa_ir::task::PortDeclarations;
use tapa_rtl::port::Port;
use tapa_rtl::VerilogModule;

mod mmap;
pub mod rtl_state;

/// Candidate floorplans share source headers. Only the active parent
/// needs an editable copy.
pub type ModuleTable = BTreeMap<String, std::sync::Arc<VerilogModule>>;

/// Borrow each task's original interface once for a generation or a
/// floorplan query. Retained scopes still have their source definitions.
pub struct Interfaces<'a> {
    pub state: &'a rtl_state::TopologyWithRtl,
    pub declarations: PortDeclarations<'a>,
    modules: BTreeMap<&'a str, ModulePorts<'a>>,
}

impl rtl_state::TopologyWithRtl {
    pub(crate) fn interfaces(&self) -> Interfaces<'_> {
        let tasks = &self.design.tasks;
        let modules = self
            .module_map
            .iter()
            .map(|(name, rtl)| (name.as_str(), ModulePorts::new(rtl, tasks.get(name))))
            .collect();
        Interfaces {
            state: self,
            declarations: PortDeclarations::of_tasks(tasks),
            modules,
        }
    }
}

impl<'a> Interfaces<'a> {
    pub fn get(&self, name: &str) -> Option<&ModulePorts<'a>> {
        self.modules.get(name)
    }
}

/// A module's scalar pins belong to their arguments even when they match
/// the spelling of an AXI offset, channel or async FIFO pin.
pub struct ModulePorts<'a> {
    pub module: &'a VerilogModule,
    pub pins: tapa_protocol::HlsPins<'a>,
}

impl<'a> ModulePorts<'a> {
    pub fn new(module: &'a VerilogModule, task: Option<&'a tapa_ir::Task>) -> Self {
        Self {
            module,
            pins: module.hls_pins(task),
        }
    }

    pub fn scalar(&self, name: &str) -> Option<&'a Port> {
        self.module
            .find_port(self.pins.scalar(name).unwrap_or(name))
    }

    pub fn stream(&self, name: &str, suffix: &str, peek: bool) -> Option<&'a Port> {
        tapa_rtl::module::resolve_stream_port(name, peek, |base| {
            let base = if peek {
                self.pins.peek(base)?
            } else {
                self.pins.fifo(base)
            };
            let name = format!("{base}{suffix}");
            self.module
                .find_port(&name)
                .filter(|_| !self.pins.is_scalar(&name))
        })
    }

    pub fn bus_ports(&self) -> impl Iterator<Item = &'a Port> + '_ {
        self.module
            .ports
            .iter()
            .filter(|pin| !self.pins.is_scalar(&pin.name))
    }
}
