//! Enriched topology, attached RTL and memory connection plans.

use std::collections::BTreeMap;

use tapa_rtl::port::{Direction, Port};
use tapa_rtl::VerilogModule;

mod mmap;
pub mod rtl_state;

/// Candidate floorplans share source headers. Only the active parent
/// needs an editable copy.
pub type ModuleTable = BTreeMap<String, std::sync::Arc<VerilogModule>>;

/// The child's scalar pins belong to their arguments even when they match
/// the spelling of an AXI offset, channel or async FIFO pin.
pub struct ChildPorts<'a> {
    pub module: &'a VerilogModule,
    // Reserve both the logical argument name and its HLS spelling.
    scalars: BTreeMap<&'a str, Option<&'a Port>>,
}

impl<'a> ChildPorts<'a> {
    pub fn new(module: &'a VerilogModule, task: Option<&'a tapa_ir::Task>) -> Self {
        let scalars = task
            .into_iter()
            .flat_map(|task| &task.ports)
            .filter(|port| port.cat.is_scalar())
            .map(|port| port.name.as_str());
        let scalars = tapa_protocol::scalar_pins(
            scalars,
            module.ports.iter().map(|pin| (pin.name.as_str(), pin)),
            |pin| pin.direction == Direction::Input,
        );
        Self { module, scalars }
    }

    pub fn scalar(&self, name: &str) -> Option<&'a Port> {
        self.scalars
            .get(name)
            .copied()
            .unwrap_or_else(|| self.module.find_port(name))
    }

    pub fn bus_ports(&self) -> impl Iterator<Item = &'a Port> + '_ {
        self.module
            .ports
            .iter()
            .filter(|pin| !self.scalars.contains_key(pin.name.as_str()))
    }

    pub fn renamed(&self, name: &str) -> Option<&'a Port> {
        let inputs = self
            .module
            .ports
            .iter()
            .filter(|pin| pin.direction == Direction::Input)
            .map(|pin| (pin.name.as_str(), pin));
        tapa_protocol::renamed_input(name, &self.scalars, inputs).map(|(_, pin)| pin)
    }
}
