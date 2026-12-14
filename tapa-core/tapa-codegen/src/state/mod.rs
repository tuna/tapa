//! Enriched topology, attached RTL and memory connection plans.

use std::collections::{BTreeMap, HashMap};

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
        let mut interfaces = Interfaces {
            state: self,
            declarations: PortDeclarations::of_tasks(&self.design.tasks),
            modules: BTreeMap::new(),
        };
        for (name, rtl) in &self.module_map {
            interfaces.insert(name, rtl);
        }
        interfaces
    }
}

impl<'a> Interfaces<'a> {
    pub(super) fn insert(&mut self, name: &'a str, rtl: &'a VerilogModule) {
        let task = self.state.design.tasks.get(name);
        self.modules.insert(name, ModulePorts::new(rtl, task));
    }

    pub fn get(&self, name: &str) -> Option<&ModulePorts<'a>> {
        self.modules.get(name)
    }
}

/// A module's scalar pins belong to their arguments even when they match
/// the spelling of an AXI offset, channel or async FIFO pin.
pub struct ModulePorts<'a> {
    pub module: &'a VerilogModule,
    pub pins: tapa_protocol::HlsPins<'a>,
    pub controls: tapa_ir::port::ControlNames<'a>,
    pub async_mmaps: Vec<String>,
    task: Option<&'a tapa_ir::Task>,
    by_name: HashMap<&'a str, &'a Port>,
}

impl<'a> ModulePorts<'a> {
    pub fn new(module: &'a VerilogModule, task: Option<&'a tapa_ir::Task>) -> Self {
        // The first declaration wins, as in VerilogModule::find_port.
        let by_name = module
            .ports
            .iter()
            .rev()
            .map(|p| (p.name.as_str(), p))
            .collect();
        Self {
            module,
            pins: module.hls_pins(task),
            controls: task
                .filter(|task| task.level == tapa_ir::TaskLevel::Upper)
                .map(|task| tapa_ir::port::ControlNames::of_ports(&task.ports))
                .unwrap_or_default(),
            async_mmaps: task
                .into_iter()
                .flat_map(|t| &t.ports)
                .filter(|p| p.cat == tapa_ir::ArgCategory::AsyncMmap)
                .map(|p| tapa_ir::port::sanitize_array_name(&p.name))
                .collect(),
            task,
            by_name,
        }
    }

    pub fn pin(&self, name: &str) -> Option<&'a Port> {
        self.by_name.get(name).copied()
    }

    pub fn scalar(&self, name: &str) -> Option<&'a Port> {
        self.pin(self.pins.scalar(name).unwrap_or(name))
    }

    pub fn bus_pin(&self, name: &str) -> Option<&'a Port> {
        self.pin(name).filter(|_| !self.pins.is_scalar(name))
    }

    /// Native HLS and custom shells both collapse a one-channel array.
    /// A separate `q_0` can own the indexed spelling of `q[0]`.
    pub fn singleton(&self, name: &str) -> Option<&'a str> {
        let base = name.strip_suffix("[0]")?;
        let port = self.task?.port(name)?;
        (port.name == base && port.kernel_arg_count(tapa_ir::Target::XilinxHls) == 1)
            .then_some(port.name.as_str())
    }

    pub fn stream(&self, name: &str, suffix: &str, peek: bool) -> Option<&'a Port> {
        let find = |base: &str| {
            let base = if peek {
                self.pins.peek(base)?
            } else {
                self.pins.fifo(base)
            };
            self.bus_pin(&format!("{base}{suffix}"))
        };
        self.singleton(name)
            .into_iter()
            .chain([name])
            .find_map(|name| tapa_rtl::module::resolve_stream_port(name, peek, find))
    }

    /// A prefix alone cannot distinguish an async mmap member from an
    /// ordinary stream such as `mem_write_data_aux`. Only reserve the pin
    /// selected for the declared stream, even if its name ends in `_s`.
    pub fn is_stream_pin(&self, pin: &str, suffix: &str, writes: bool) -> bool {
        let Some((task, stem)) = self.task.zip(pin.strip_suffix(suffix)) else {
            return false;
        };
        tapa_protocol::fifo_is_peek(self.pins.logical_fifo(stem), writes, |base, index| {
            let indexed = index.map(|i| format!("{base}[{i}]"));
            let name = indexed.as_deref().unwrap_or(base);
            task.port(name)
                .is_some_and(|p| p.cat.is_stream() && p.cat.is_output_stream() == writes)
                && [false, true].into_iter().any(|peek| {
                    self.stream(name, suffix, peek)
                        .is_some_and(|p| p.name == pin)
                })
        })
        .is_some()
    }

    pub fn bus_ports(&self) -> impl Iterator<Item = &'a Port> + '_ {
        self.module
            .ports
            .iter()
            .filter(|pin| !self.pins.is_scalar(&pin.name))
    }
}
