//! Enriched topology, attached RTL and memory connection plans.

use std::borrow::Cow;
use std::cell::{OnceCell, RefCell};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use tapa_ir::task::PortDeclarations;
use tapa_ir::transforms::FlatProjection;
use tapa_ir::{Design, Task, TaskInstance};
use tapa_protocol::{stream_ports, HlsPins, PortDir};
use tapa_rtl::module::identifier;
use tapa_rtl::port::{Direction, Port};
use tapa_rtl::VerilogModule;

mod mmap;
pub mod rtl_state;

/// Candidate floorplans share source headers. Only the active parent
/// needs an editable copy.
pub type ModuleTable = BTreeMap<String, Arc<VerilogModule>>;

/// Address controls and both sides of a crossbar use the same numbered lanes.
pub fn memory_lanes(
    bus: &str,
    count: Option<u32>,
) -> impl Iterator<Item = (Option<u32>, Cow<'_, str>)> {
    mmap::memory_channels(count).map(move |i| (i, memory_channel(bus, i)))
}

pub fn memory_channel(bus: &str, channel: Option<u32>) -> Cow<'_, str> {
    channel.map_or(Cow::Borrowed(bus), |i| Cow::Owned(format!("{bus}_{i}")))
}

/// Scalar and address inputs of an upper task in C++ signature order.
/// The AXI-Lite slave has the same inputs followed by ring counters.
pub fn control_inputs(
    task: &Task,
    controls: &tapa_ir::port::ControlNames<'_>,
) -> Vec<(String, u32)> {
    let mut inputs = Vec::new();
    for port in &task.ports {
        if port.cat.is_scalar() {
            inputs.push((tapa_ir::port::sanitize_array_name(&port.name), port.width));
        } else if port.has_base_address() {
            let bus = controls.memory(&port.name);
            let count = port.chan_count.filter(|_| port.cat.is_mmap_like());
            for (_, lane) in memory_lanes(&bus, count) {
                inputs.push((controls.offset(&lane), tapa_protocol::AXI_ADDR_WIDTH));
            }
        }
    }
    inputs
}

/// Borrow each task's original interface once for a generation or a
/// floorplan query. Retained scopes still have their source definitions.
pub struct Interfaces<'a> {
    pub(crate) design: &'a Design,
    pub(crate) graph: &'a Design,
    pub(crate) projection: Option<&'a FlatProjection>,
    pub(crate) distributed_control: bool,
    pub(crate) control_s_axi: bool,
    pub(crate) floorplan: Option<&'a tapa_ir::FloorplanResult>,
    pub(crate) declarations: Arc<PortDeclarations<'a>>,
    modules: Vec<(&'a str, ModulePorts<'a>)>,
}

impl<D: std::borrow::Borrow<Design>> rtl_state::TopologyWithRtl<D> {
    /// Index the physical task pins for memory and stream queries.
    #[must_use]
    pub fn interfaces(&self) -> Interfaces<'_> {
        self.with_shells([])
    }

    pub(super) fn with_shells<'a>(
        &'a self,
        shells: impl IntoIterator<Item = (&'a str, &'a VerilogModule)>,
    ) -> Interfaces<'a> {
        let design = self.design.borrow();
        let graph = self.data_design();
        let rtl = self
            .module_map
            .iter()
            .map(|(name, rtl)| (name.as_str(), rtl.as_ref()));
        // Sort references before building the larger pin indexes. With a
        // stable sort, a generated shell wins over its source header.
        let mut headers: Vec<_> = shells.into_iter().chain(rtl).collect();
        headers.sort_by_key(|entry| entry.0);
        headers.dedup_by_key(|entry| entry.0);
        let mut interfaces = Interfaces {
            design,
            graph,
            projection: self.flat_projection.as_ref(),
            distributed_control: self.supports_distributed_control(),
            control_s_axi: self.top_instantiates_control_s_axi(),
            floorplan: None,
            declarations: Arc::new(PortDeclarations::of_tasks(&design.tasks)),
            modules: Vec::with_capacity(headers.len()),
        };
        for (name, rtl) in headers {
            let header = ModulePorts::new(rtl, Some((name, &interfaces)));
            interfaces.modules.push((name, header));
        }
        // All calls share one physical interface. A partial header can
        // collapse lane zero even when some callers omit that argument.
        for (child, calls) in graph.tasks.values().flat_map(Task::call_groups) {
            if let Some(i) = interfaces.index(child) {
                interfaces.modules[i].1.calls.push(calls);
            }
        }
        interfaces
    }
}

impl<'a> Interfaces<'a> {
    fn index(&self, name: &str) -> Option<usize> {
        self.modules.binary_search_by_key(&name, |p| p.0).ok()
    }

    pub(crate) fn get(&self, name: &str) -> Option<&ModulePorts<'a>> {
        Some(&self.modules[self.index(name)?].1)
    }
}

// Actual pins in protocol order. Data and handshake can use different stems.
// Each logical lane resolves its primary and optional peek independently.
type Group<'a> = [Option<&'a Port>; tapa_protocol::ISTREAM_PORTS.len()];
type Streams<'a> = BTreeMap<Cow<'a, str>, [Option<Group<'a>>; 2]>;

/// A module's scalar pins belong to their arguments even when they match
/// the spelling of an AXI offset, channel or async FIFO pin.
pub struct ModulePorts<'a> {
    pub module: &'a VerilogModule,
    pub pins: HlsPins<'a>,
    pub controls: tapa_ir::port::ControlNames<'a>,
    pub async_fifos: OnceCell<crate::passes::async_mmap::FifoMembers<'a>>,
    pub task: Option<&'a Task>,
    declarations: Option<(&'a str, Arc<PortDeclarations<'a>>)>,
    calls: Vec<&'a [TaskInstance]>,
    streams: [OnceCell<RefCell<Streams<'a>>>; 2],
    widths: tapa_rtl::port::Widths<'a>,
    by_name: HashMap<&'a str, (&'a Port, OnceCell<Option<u32>>)>,
}

impl<'a> ModulePorts<'a> {
    pub fn new(module: &'a VerilogModule, source: Option<(&'a str, &Interfaces<'a>)>) -> Self {
        let task = source.and_then(|(name, interfaces)| interfaces.design.tasks.get(name));
        // Match identifiers, retaining the first declaration's Verilog spelling.
        let by_name = module
            .ports
            .iter()
            .rev()
            .map(|p| (identifier(&p.name), (p, OnceCell::new())))
            .collect();
        let mut ports = Self {
            module,
            pins: HlsPins::default(),
            controls: task
                .zip(source)
                .map(|(t, (name, interfaces))| {
                    t.control_names(crate::task_target(interfaces.design, name))
                })
                .unwrap_or_default(),
            async_fifos: OnceCell::new(),
            calls: Vec::new(),
            streams: Default::default(),
            task,
            declarations: source.map(|(name, interfaces)| (name, interfaces.declarations.clone())),
            widths: tapa_rtl::port::Widths::new(&module.parameters),
            by_name,
        };
        let inputs = source.and_then(|(name, interfaces)| {
            let graph = interfaces.graph;
            let upper = graph.tasks.get(name)?;
            if upper.level != tapa_ir::TaskLevel::Upper
                || upper.synth == tapa_ir::SynthTarget::Ignore
                || (name == graph.top && interfaces.control_s_axi)
            {
                return None;
            }
            // Partial headers need not enumerate every channel of a sparse hmap.
            let addresses: u64 = upper
                .ports
                .iter()
                .filter(|p| p.cat.is_mmap_like())
                .map(|p| u64::from(p.kernel_arg_count()))
                .sum();
            (addresses > 0 && addresses <= module.ports.len() as u64).then(|| {
                if interfaces.projection.is_none() {
                    control_inputs(upper, &ports.controls)
                } else {
                    control_inputs(upper, &upper.control_names(crate::task_target(graph, name)))
                }
            })
        });
        ports.pins = ports.resolve(inputs);
        ports
    }

    fn resolve(&self, controls: Option<Vec<(String, u32)>>) -> HlsPins<'a> {
        use tapa_ir::TaskLevel::Lower;
        let module = self.module;
        let reported = module
            .fifos
            .values()
            .flat_map(|fifo| tapa_protocol::fifo_signals(&fifo.primary, &fifo.peek, fifo.writes));
        let physical = module.ports.iter().map(|pin| {
            let dir = match pin.direction {
                Direction::Input => Some(PortDir::Input),
                Direction::Output => Some(PortDir::Output),
                Direction::Inout => None,
            };
            (identifier(&pin.name), dir)
        });
        // Every channel of a stream array shares its declaration order.
        let order = |name: &str, index: Option<&str>, writes| {
            let (_, port) = self.stream_declaration(name, index, writes)?;
            let source = &self.task?.ports;
            Some(source.subslice_range(std::slice::from_ref(port))?.start)
        };
        if let Some(inputs) = controls {
            return HlsPins::with_controls(
                inputs.into_iter().map(|(name, _)| {
                    match self.by_name.get_key_value(name.as_str()) {
                        Some((&pin, _)) => Cow::Borrowed(pin),
                        None => Cow::Owned(name),
                    }
                }),
                physical,
                order,
                reported,
            );
        }
        if let Some(leaf) = &module.leaf_ports {
            return HlsPins::from_report(&leaf.scalars, &leaf.memories, reported);
        }
        // An upper shell can project its addresses onto physical inputs.
        // A control slave owns all its scalar and address pins instead.
        let leaf = self.task.is_some_and(|t| t.level == Lower);
        let task = self
            .task
            .filter(|_| leaf || !module.has_control_s_axi(self.task));
        let direct = task.into_iter().flat_map(|t| &t.ports).filter_map(|p| {
            let memory = leaf && p.cat == tapa_ir::ArgCategory::Mmap;
            (memory || p.cat.is_scalar()).then_some((p.name.as_str(), memory))
        });
        HlsPins::with_fifos(direct, physical, order, reported)
    }

    fn stream_declaration<'b>(
        &self,
        base: &'b str,
        index: Option<&str>,
        writes: bool,
    ) -> Option<(Cow<'b, str>, &'a tapa_ir::Port)> {
        let lane = index.map_or(Cow::Borrowed(base), |i| Cow::Owned(format!("{base}[{i}]")));
        let port = self.declaration(&lane)?;
        (port.cat.is_stream() && port.cat.is_output_stream() == writes).then_some((lane, port))
    }

    pub(crate) fn is_input_peek(&self, pin: &str) -> bool {
        let pin = identifier(pin);
        if let Some(peek) = self.pins.reported_peek(pin) {
            return peek;
        }
        let Some(stem) = tapa_protocol::ISTREAM_PORTS
            .iter()
            .find_map(|p| pin.strip_suffix(p.suffix))
        else {
            return false;
        };
        if self.pins.is_scalar(pin) || self.declaration(pin).is_some_and(|p| !p.cat.is_scalar()) {
            return false;
        }
        match self.pins.peek(stem) {
            None => false,
            Some(peek) if peek != self.pins.fifo(stem) => peek == stem,
            Some(_) => {
                tapa_protocol::fifo_is_peek(self.pins.logical_fifo(stem), false, |name, index| {
                    self.stream_declaration(name, index, false).is_some()
                }) == Some(true)
            }
        }
    }

    /// Missing module headers use the original lane spelling.
    pub fn memory<'b>(module: Option<&'b Self>, name: &'b str) -> Cow<'b, str> {
        module.map_or_else(
            || tapa_ir::port::rtl_array_name(name),
            |m| m.controls.memory(name),
        )
    }

    pub fn address_pin(&self, base: &str) -> Option<&'a Port> {
        if self.task?.level != tapa_ir::TaskLevel::Upper {
            return None;
        }
        self.scalar(&self.controls.offset(base)).map(|(pin, _)| pin)
    }

    pub fn pin(&self, name: &str) -> Option<&'a Port> {
        self.by_name.get(identifier(name)).map(|entry| entry.0)
    }

    /// Prefer the reported or exact pin, including escaped identifiers.
    /// Only then lower an indexed name to the shell's channel spelling.
    pub fn scalar(&self, name: &str) -> Option<(&'a Port, Option<u32>)> {
        let pin = self.pins.scalar(name).unwrap_or(name);
        self.pin_with_width(pin).or_else(|| {
            let Cow::Owned(base) = tapa_ir::port::rtl_array_name(pin) else {
                return None;
            };
            self.pin_with_width(self.pins.scalar(&base).unwrap_or(&base))
                .or_else(|| self.pin_with_width(self.pins.renamed_input(&base)?))
        })
    }

    pub fn scalar_name<'b>(module: Option<&'b Self>, mut name: Cow<'b, str>) -> Cow<'b, str> {
        if let Some(ports) = module {
            if let Some((pin, _)) = ports.scalar(&name) {
                return Cow::Borrowed(&pin.name);
            }
            if let Some(pin) = ports.pins.scalar(&name) {
                name = Cow::Borrowed(pin);
            }
        }
        match tapa_ir::port::rtl_array_name(&name) {
            Cow::Owned(base) => Cow::Owned(base),
            Cow::Borrowed(_) => name,
        }
    }

    pub fn pin_width(&self, name: &str) -> Option<u32> {
        self.pin_with_width(name)?.1
    }

    /// Resolve parameter bounds at most once per physical pin,
    /// regardless of how many times the task is instantiated.
    pub fn pin_with_width(&self, name: &str) -> Option<(&'a Port, Option<u32>)> {
        let (pin, width) = self.by_name.get(identifier(name))?;
        let bits = width.get_or_init(|| self.widths.bits(pin));
        Some((pin, *bits))
    }

    pub fn bus_pin(&self, name: &str) -> Option<(&'a Port, Option<u32>)> {
        self.pin_with_width(name)
            .filter(|_| !self.pins.is_scalar(identifier(name)))
    }

    pub(crate) fn declaration(&self, port: &str) -> Option<&'a tapa_ir::Port> {
        let (task, declarations) = self.declarations.as_ref()?;
        declarations.port(task, port)
    }

    /// Native HLS and custom shells both collapse a one-channel array.
    /// A separate `q_0` can own the indexed spelling of `q[0]`.
    fn singleton(&self, name: &str) -> Option<&'a str> {
        let base = name.strip_suffix("[0]")?;
        let port = self.declaration(name)?;
        (port.name == base && port.kernel_arg_count() == 1).then_some(port.name.as_str())
    }

    // Bind longer names first, so q_peek_s can force q_peek to keep
    // its bare pins before q looks for a peek. Array lanes are sparse.
    fn primary_pins(&self, writes: bool) -> RefCell<Streams<'a>> {
        let mut ports: Vec<_> = self
            .task
            .into_iter()
            .flat_map(|t| &t.ports)
            .filter(|p| p.cat.is_stream() && p.cat.is_output_stream() == writes)
            .collect();
        ports.sort_unstable_by_key(|p| Reverse(p.name.len()));
        let mut primary = Streams::new();
        for port in ports {
            let Some(lane) = self.first_lane(port) else {
                continue;
            };
            let pins = self.resolve_group(&lane, writes, false, &primary);
            if lane != port.name {
                primary.insert(Cow::Borrowed(&port.name), [Some(pins), None]);
            }
            primary.insert(lane, [Some(pins), None]);
        }
        RefCell::new(primary)
    }

    fn resolve_group(
        &self,
        name: &str,
        writes: bool,
        peek: bool,
        primary: &Streams<'a>,
    ) -> Group<'a> {
        let signals = stream_ports(writes).map(|p| p.suffix);
        let suffixes = if writes && peek { &[""][..] } else { &signals };
        let mut pins = Group::default();
        if let Some(names) = self.module.fifos.get(name) {
            if let Some(base) = names.pin_group(peek) {
                for (&suffix, slot) in suffixes.iter().zip(&mut pins) {
                    *slot = self.pin(&[base, suffix].concat());
                }
            }
            return pins;
        }
        for lane in self.singleton(name).into_iter().chain([name]) {
            let stem = tapa_ir::port::rtl_array_name(lane);
            let array = tapa_ir::port::array_parts(lane);
            // A single stream prefers the host spelling before native HLS infixes.
            let host =
                (!peek && array.is_none()).then(|| tapa_protocol::stream_port_name(lane, ""));
            let native = tapa_protocol::fifo_names(&stem, array, peek);
            for base in host.into_iter().chain(native) {
                let owner = primary.get(base.as_str()).and_then(|p| p[0]);
                for (i, (&suffix, slot)) in suffixes.iter().zip(&mut pins).enumerate() {
                    if slot.is_some() {
                        continue;
                    }
                    let candidate = self.pins.fifo_candidate(&base, suffix, peek);
                    let other = owner.and_then(|p| p[i]).filter(|_| base != stem);
                    *slot = candidate
                        .and_then(|id| self.pin(&id))
                        .filter(|p| other.is_none_or(|q| p.name != q.name));
                }
                if pins[..suffixes.len()].iter().all(Option::is_some) {
                    return pins;
                }
            }
        }
        pins
    }

    pub fn stream(&self, name: &str, writes: bool, peek: bool) -> Group<'a> {
        let index = usize::from(peek);
        let mut lanes = self.streams[usize::from(writes)]
            .get_or_init(|| self.primary_pins(writes))
            .borrow_mut();
        if let Some(group) = lanes.get(name).and_then(|pins| pins[index]) {
            return group;
        }
        let pins = self.resolve_group(name, writes, peek, &lanes);
        lanes.entry(Cow::Owned(name.to_owned())).or_default()[index] = Some(pins);
        pins
    }

    // An unindexed stem can be a collapsed lane zero. A sparse
    // multi-lane declaration alone never claims a bridge member.
    fn first_lane(&self, port: &'a tapa_ir::Port) -> Option<Cow<'a, str>> {
        let lane = port.stream_names().next()?;
        let mut calls = self.calls.iter().flat_map(|&group| group);
        (port.kernel_arg_count() == 1 || calls.any(|call| call.args.contains_key(lane.as_ref())))
            .then_some(lane)
    }

    /// A prefix alone cannot distinguish an async mmap member from an
    /// ordinary stream such as `mem_write_data_aux`. Only reserve the pin
    /// selected for the declared stream, even if its name ends in `_s`.
    pub fn is_stream_pin(&self, pin: &str, suffix: &str, writes: bool) -> bool {
        let Some(stem) = pin.strip_suffix(suffix) else {
            return false;
        };
        if self.pins.reported_peek(pin).is_some() {
            return true;
        }
        // An output's extra input is a bare peek, never a group of signals.
        let primary_only = writes && !suffix.is_empty();
        tapa_protocol::fifo_is_peek(self.pins.logical_fifo(stem), primary_only, |base, index| {
            let Some((name, port)) = self.stream_declaration(base, index, writes) else {
                return false;
            };
            let Some(name) = index.map_or_else(|| self.first_lane(port), |_| Some(name)) else {
                return false;
            };
            let owns = |peek| {
                self.stream(&name, writes, peek)
                    .into_iter()
                    .flatten()
                    .any(|p| identifier(&p.name) == pin)
            };
            !suffix.is_empty() && owns(false) || !primary_only && owns(true)
        })
        .is_some()
    }

    pub fn bus_ports(&self) -> impl Iterator<Item = (&'a str, &'a Port)> + '_ {
        self.module.ports.iter().filter_map(|pin| {
            let name = identifier(&pin.name);
            (!self.pins.is_scalar(name)).then_some((name, pin))
        })
    }
}
