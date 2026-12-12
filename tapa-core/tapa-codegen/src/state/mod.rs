//! Enriched topology, attached RTL and memory connection plans.

use std::collections::BTreeMap;

use tapa_ir::task::PortDeclarations;
use tapa_protocol::PortDir;
use tapa_rtl::port::{Direction, Port};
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
        let scalars = task
            .into_iter()
            .flat_map(|task| &task.ports)
            .filter(|port| port.cat.is_scalar())
            .map(|port| port.name.as_str());
        let pins = tapa_protocol::HlsPins::new(
            scalars,
            module.ports.iter().map(|pin| {
                let dir = match pin.direction {
                    Direction::Input => Some(PortDir::Input),
                    Direction::Output => Some(PortDir::Output),
                    Direction::Inout => None,
                };
                (pin.name.as_str(), dir)
            }),
            |stem, writes| {
                task.is_some_and(|task| {
                    tapa_rtl::module::stream_is_peek(task, stem, writes).is_some()
                })
            },
        );
        Self { module, pins }
    }

    pub fn scalar(&self, name: &str) -> Option<&'a Port> {
        self.module
            .find_port(self.pins.scalar(name).unwrap_or(name))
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

    pub fn renamed(&self, name: &str) -> Option<&'a str> {
        let inputs = self
            .module
            .ports
            .iter()
            .filter(|pin| pin.direction == Direction::Input)
            .map(|pin| pin.name.as_str());
        self.pins.renamed_input(name, inputs)
    }
}
