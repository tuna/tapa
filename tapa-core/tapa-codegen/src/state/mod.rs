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
        let mut pins = Self {
            module,
            scalars: scalars.clone().map(|name| (name, None)).collect(),
        };
        if pins.scalars.is_empty() {
            return pins;
        }
        for pin in &module.ports {
            if let Some(slot) = pins.scalars.get_mut(pin.name.as_str()) {
                slot.get_or_insert(pin);
            }
        }
        for name in scalars {
            if pins.scalars[name].is_none() {
                if let Some(pin) = pins.renamed(name) {
                    pins.scalars.insert(name, Some(pin));
                    pins.scalars.insert(&pin.name, Some(pin));
                }
            }
        }
        pins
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

    /// Vitis HLS appends `_r` and, if that name belongs to another argument,
    /// a tool-selected number. Only a unique unclaimed input can be the alias.
    pub fn renamed(&self, name: &str) -> Option<&'a Port> {
        let alias = format!("{name}_r");
        if !self.scalars.contains_key(alias.as_str()) {
            return self
                .module
                .find_port(&alias)
                .filter(|pin| pin.direction == Direction::Input);
        }
        let mut candidates = self.bus_ports().filter(|pin| {
            pin.direction == Direction::Input
                && pin.name.strip_prefix(&alias).is_some_and(|tail| {
                    !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit())
                })
        });
        let candidate = candidates.next()?;
        candidates.next().is_none().then_some(candidate)
    }
}
