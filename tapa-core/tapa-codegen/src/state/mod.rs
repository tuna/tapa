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
    pins: tapa_protocol::HlsPins<'a, &'a Port>,
}

impl<'a> ChildPorts<'a> {
    pub fn new(module: &'a VerilogModule, task: Option<&'a tapa_ir::Task>) -> Self {
        let scalars = task
            .into_iter()
            .flat_map(|task| &task.ports)
            .filter(|port| port.cat.is_scalar())
            .map(|port| port.name.as_str());
        let pins = tapa_protocol::HlsPins::new(
            scalars,
            &module.ports.iter().map(|pin| (pin.name.as_str(), pin)),
            |pin, dir| pin.direction == dir.into(),
            |stem, writes| {
                task.is_some_and(|task| {
                    tapa_rtl::module::stream_is_peek(task, stem, writes).is_some()
                })
            },
        );
        Self { module, pins }
    }

    pub fn scalar(&self, name: &str) -> Option<&'a Port> {
        self.pins
            .scalar(name)
            .or_else(|| self.module.find_port(name))
    }

    pub fn stream(&self, name: &str, suffix: &str, peek: bool) -> Option<&'a Port> {
        tapa_rtl::module::resolve_stream_port(name, peek, |base| {
            let name = format!("{}{suffix}", self.pins.fifo(base));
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

    pub fn renamed(&self, name: &str) -> Option<&'a Port> {
        let inputs = self
            .module
            .ports
            .iter()
            .filter(|pin| pin.direction == Direction::Input)
            .map(|pin| (pin.name.as_str(), pin));
        self.pins.renamed_input(name, inputs).map(|(_, pin)| pin)
    }
}
