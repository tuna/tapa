//! Validate each task's connections and instrument a local copy of its
//! parent interface. Every child lookup uses the prepared source headers.

pub mod async_mmap;
mod axi_pipeline;
mod children;
mod controllers;
mod distributed_control;
mod fifos;
mod frames;
pub mod m_axi;
mod rings;
mod s_axi;

use std::borrow::Cow;
use std::cell::LazyCell;
use std::collections::{BTreeMap, HashMap};

use tapa_ir::floorplan::{stream_instance_name, FIFO_SUFFIX};
use tapa_ir::interconnect::EndpointRole;
use tapa_ir::port::{rtl_array_name, rtl_identifier};
use tapa_ir::task::Invocation;
use tapa_ir::{ArgSource, FifoBindings, Task, TaskInstance};
use tapa_protocol::{PortDir, HANDSHAKE_RST, HANDSHAKE_RST_N};
use tapa_rtl::builder::{Expr, ModuleInstance, ParamArg, PortArg};
use tapa_rtl::mutation::{Declarations, MutableModule};
use tapa_rtl::port::{Port, Width};
use tapa_rtl::signal::{Signal, SignalKind::Wire};
use tapa_rtl::{BuilderError, VerilogModule};

use self::axi_pipeline::AxiPipeline;
use self::distributed_control::DistributedControlPlan;
use crate::error::CodegenError;
use crate::instance_signals::InstanceSignals;
use crate::rtl_state::{Connections, MMapConnection};
use crate::state::{memory_channel, memory_lanes, Interfaces, ModulePorts};

type StreamBindings<'a> = BTreeMap<&'a str, FifoBindings<'a>>;

/// Bind children and their streams before choosing private wires.
fn plan_children<'a>(
    interfaces: &'a Interfaces<'_>,
    task_name: &str,
    views: &tapa_ir::graph::ForwardedPorts<'a, '_>,
) -> Result<WireNames<'a>, CodegenError> {
    let graph = interfaces.graph;
    let task = &graph.tasks[task_name];
    let top = task_name == graph.top;
    // Keep canonical names in invocation order for both controller paths.
    let mut children = Vec::with_capacity(task.tasks.values().map(Vec::len).sum());
    for call @ (definition, i, instance) in task.invocations() {
        children.push((call, instance.canonical_name(definition, i)));
    }
    let mut instances = HashMap::with_capacity(children.len());
    for (_, logical) in &children {
        if let Some(previous) = instances.insert(rtl_identifier(logical), logical.as_ref()) {
            return Err(CodegenError::InvalidChildInstanceNames(format!(
                "task `{task_name}`: `{previous}` and `{logical}` both produce RTL identifier `{}`",
                rtl_identifier(logical)
            )));
        }
    }

    let source = interfaces.get(task_name);
    let control_s_axi = top && interfaces.control_s_axi;
    let bindings = views.fifo_bindings(task_name)?;
    if let Some(projection) = interfaces.projection.filter(|_| top) {
        for scope in &projection.occurrences {
            if scope.flat_index.is_none() {
                instances.insert(rtl_identifier(&scope.global_name), &scope.global_name);
            }
        }
    }
    let mut wires = WireNames {
        top,
        bindings,
        control_s_axi,
        floorplan: interfaces
            .floorplan
            .filter(|_| top)
            .map(|plan| plan.routed(Some(task)))
            .transpose()
            .map_err(invalid_floorplan)?,
        axis: crate::task_target(graph, task_name) != tapa_ir::Target::XilinxHls,
        ..WireNames::default()
    };
    assign_wires(&mut wires, interfaces, task, source, &instances, views)?;
    wires.children = children;
    Ok(wires)
}

/// Private nets can move. Task ports, retained declarations and physical
/// instance names must keep their spelling for RTL users and the floorplan.
#[derive(Default)]
struct WireNames<'a> {
    children: Vec<(Invocation<'a>, Cow<'a, str>)>,
    floorplan: Option<tapa_ir::floorplan::RoutedFloorplan<'a>>,
    top: bool,
    control_s_axi: bool,
    axis: bool,
    prefix: String,
    bindings: StreamBindings<'a>,
    streams: BTreeMap<&'a str, PrivateStream<'a>>,
    rings: Vec<rings::RingPins>,
}

impl WireNames<'_> {
    fn assign_storage(&mut self, task: &Task) -> Result<(), CodegenError> {
        if let Some(plan) = &self.floorplan {
            // A placed queue keeps its route key. Sparse plans only fix
            // external frame banks whose physical key is present.
            for (name, base) in task.frame_storage_aliases(&self.bindings) {
                let key = stream_instance_name(&base, None);
                if !plan.regions.contains_key(&key) {
                    continue;
                }
                if plan.regions.contains_key(&name) {
                    return Err(invalid_floorplan(format!(
                        "frame bank `{name}` has both logical and physical placement keys"
                    )));
                }
                if let Some(bundle) = self.streams.get_mut(name.as_str()) {
                    bundle.owner = Some(base.into());
                }
            }
        } else {
            for (_, name) in task.fifo_conflicts() {
                if let Some(bundle) = self.streams.get_mut(name) {
                    bundle.owner = None;
                }
            }
        }
        Ok(())
    }

    fn register(&self, name: &str) -> String {
        format!("{}reg_{name}", self.prefix)
    }

    // AXI-Lite has its own physical pin names. Only a direct input
    // must share the spelling of a port in the enclosing module.
    fn input(&self, ports: Option<&ModulePorts<'_>>, name: Cow<'_, str>) -> String {
        if self.control_s_axi {
            self.register(&rtl_array_name(&name))
        } else {
            ModulePorts::scalar_name(ports, name).into_owned()
        }
    }

    fn offset(&self, ports: Option<&ModulePorts<'_>>, base: &str) -> String {
        let name = ports.map_or_else(|| format!("{base}_offset"), |p| p.controls.offset(base));
        self.input(ports, name.into())
    }
}

struct PrivateStream<'a> {
    stream: String,
    /// Width of the payload and end-of-transmission bit.
    width: u32,
    /// Logical or placed base. Displaced storage reuses the private wire base.
    owner: Option<Cow<'a, str>>,
}

impl PrivateStream<'_> {
    fn storage(&self, bank: Option<EndpointRole>) -> String {
        stream_instance_name(self.owner.as_deref().unwrap_or(&self.stream), bank)
    }

    fn payload_width(&self) -> u32 {
        self.width - 1
    }
}

/// Children and queues have independent, deterministic ordinals within
/// the private namespace. Neither depends on the length or spelling of
/// identifiers in the source.
fn assign_wires<'a>(
    wires: &mut WireNames<'a>,
    interfaces: &Interfaces<'_>,
    task: &'a Task,
    source: Option<&ModulePorts<'_>>,
    instances: &HashMap<Cow<'_, str>, &str>,
    views: &tapa_ir::graph::ForwardedPorts<'_, '_>,
) -> Result<(), CodegenError> {
    let bindings = &wires.bindings;
    let rings = if wires.top { views.rings() } else { Vec::new() };
    let fixed = || {
        source
            .map(|s| s.module)
            .into_iter()
            .flat_map(VerilogModule::declared_names)
            .chain(instances.keys().map(AsRef::as_ref))
    };
    wires.prefix = tapa_ir::port::private_prefix(
        "__tapa_",
        task.reserved_rtl_names().chain(fixed().map(Cow::Borrowed)),
    );
    // Placed queues and frame views keep their storage names in either
    // declaration order. A ring's element buffer has no placement key.
    let is_ring = |fifo: &FifoBindings<'_>| fifo.port.is_some_and(|p| p.ring.is_some());
    let placed = wires.floorplan.as_ref().map(|plan| plan.regions);
    let fixed_storage = |name: &str, fifo: &FifoBindings<'_>| {
        fifo.stream_depth().is_some()
            || fifo.frame.is_some()
                && (is_ring(fifo) || placed.is_some_and(|p| p.contains_key(name)))
    };
    // Fixed declarations have first claim. Preserve the ring's usual
    // name ahead of unplaced frame storage, regardless of key order.
    let mut storage = LazyCell::new(|| {
        let mut owners: HashMap<_, _> = fixed()
            .filter_map(|n| Some((Cow::Borrowed(n.strip_suffix(FIFO_SUFFIX)?), None)))
            .collect();
        for (&name, fifo) in bindings {
            if fixed_storage(name, fifo) {
                owners.insert(rtl_array_name(name), None);
            } else if is_ring(fifo) {
                owners.entry(rtl_array_name(name)).or_insert(Some(name));
            }
        }
        owners
    });
    let mut add = |name: &'a str, movable: bool, width| {
        let stream = [wires.prefix.as_str(), "q", &wires.streams.len().to_string()].concat();
        // Reserve each unplaced frame bank in FIFO order too.
        let keep =
            !movable || *storage.entry(rtl_array_name(name)).or_insert(Some(name)) == Some(name);
        let owner = keep.then_some(Cow::Borrowed(name));
        let private = PrivateStream {
            stream,
            width,
            owner,
        };
        wires.streams.insert(name, private);
    };
    for (&name, fifo) in bindings {
        if fifo.stream_depth().is_some() {
            add(name, false, interfaces.resolve_fifo_width(fifo, name)?);
        } else if wires.top {
            let buffered = fifo.frame.is_some() || is_ring(fifo);
            // Forward native HLS pins directly, even when each pin
            // has a different stem. Only storage and adapters need wires.
            if let Some(port) = fifo.port.filter(|_| buffered || wires.axis) {
                let width = if fifo.frame.is_some() && is_ring(fifo) {
                    interfaces.resolve_fifo_width(fifo, name)?
                } else {
                    crate::stream_wire_width(name, port.width)?
                };
                add(name, buffered && !fixed_storage(name, fifo), width);
            } else if fifo.port.is_none() && (buffered || fifo.definition.is_some()) {
                return Err(CodegenError::FifoWidthUnresolved(name.into()));
            }
        }
    }
    if !rings.is_empty() {
        // AI Engine rings have PLIO adapters without corresponding FIFOs.
        for port in &task.ports {
            if port.aie_plio.is_some() && !bindings.contains_key(port.name.as_str()) {
                let width = crate::stream_wire_width(&port.name, port.width)?;
                add(&port.name, false, width);
            }
        }
    }
    for ring in rings {
        let drained = (!ring.input)
            .then(|| format!("{}drained_{}", wires.prefix, rtl_array_name(&ring.port)));
        wires.rings.push(rings::RingPins { ring, drained });
    }
    Ok(())
}

/// One controller owns a task's launches and completions throughout wiring.
enum TaskControl<'a, 'g> {
    Local(LocalControl<'a>),
    Distributed(&'a mut DistributedControlPlan<'g>),
}

struct LocalControl<'a> {
    fsm: &'a mut Declarations<'a>,
    instance: ModuleInstance,
    completions: Vec<String>,
}

/// Instrument one upper task in emission order. Distributed control owns
/// the handshake in place of a per-task FSM.
pub fn instrument_task<'g>(
    interfaces: &'g Interfaces<'_>,
    artifacts: &mut crate::ArtifactManifest,
    name: &str,
    connections: Connections<'g>,
    views: &tapa_ir::graph::ForwardedPorts<'g, '_>,
) -> Result<(), CodegenError> {
    let task = &interfaces.graph.tasks[name];
    let mut wires = plan_children(interfaces, name, views)?;
    for (argument, conn) in &connections {
        m_axi::validate_crossbar(argument, conn)?;
    }
    let source = interfaces.get(name);
    let catalog;
    let pipelines = match &mut wires.floorplan {
        Some(floorplan) => {
            catalog = interfaces.catalog_direct_interfaces(name, &connections)?;
            AxiPipeline::take_routes(&catalog, floorplan, &wires.prefix, source)?
        }
        None => Vec::new(),
    };
    // Resolve bases before control borrows the wires. Report conflicts
    // at FIFO emission, after the child port diagnostics.
    let storage = wires.assign_storage(task);
    let mut distributed = DistributedControlPlan::from_floorplan(interfaces, &wires)?;
    let mut parent = None;
    let mut pins = if let Some(source) = source {
        let module = parent.insert(MutableModule::from_upper_task(
            source.module,
            wires.control_s_axi,
        ));
        let mut pins = if wires.top {
            module
                .inner
                .ports
                .retain(|pin| !source.is_input_peek(&pin.name));
            module.declarations()
        } else {
            frames::thread_views(module, task, source, &wires.bindings)?
        };
        // The AXI-Lite slave checks its own named argument list.
        if !wires.control_s_axi {
            for port in task.ports.iter().filter(|p| p.cat.is_scalar()) {
                pins.claim_pin(&ModulePorts::scalar_name(Some(source), (&port.name).into()))?;
            }
        }
        let attribute = pins.require_wire(HANDSHAKE_RST, 1)?;
        let reset_n = if let Some(plan) = &distributed {
            // Replicate the distributed fabric reset driver locally in each SLR.
            *attribute = Some("max_fanout = 256".to_owned());
            Expr::ident(plan.fabric_reset_n())
        } else {
            Expr::ident(HANDSHAKE_RST_N)
        };
        pins.drive(HANDSHAKE_RST, Expr::logical_not(reset_n));
        Some(pins)
    } else {
        None
    };
    let mut fsm = None;
    let control = if let Some(plan) = &mut distributed {
        TaskControl::Distributed(plan)
    } else {
        let name = format!("{name}_fsm");
        let controller = fsm.insert(crate::template::fsm_shell(&name)?);
        TaskControl::Local(LocalControl {
            fsm: &mut controller.declarations(),
            instance: ModuleInstance::new(name, "__tapa_fsm_unit")
                .with_ports(tapa_protocol::task_handshake().map(passthrough).collect()),
            completions: Vec::new(),
        })
    };
    children::connect(
        interfaces,
        (name, &wires),
        &connections,
        pins.as_mut(),
        control,
        &pipelines,
    )?;
    storage?;
    fifos::instantiate_fifos(interfaces, pins.as_mut(), (name, &wires), views)?;
    rings::instantiate_rings(interfaces, pins.as_mut().zip(source), &wires)?;
    if let Some((mut pins, source)) = pins.zip(source) {
        for port in task.ports.iter().filter(|p| p.cat.is_mmap_like()) {
            if !connections.contains_key(port.name.as_str()) {
                m_axi::idle_masters(&mut pins, source, port, wires.control_s_axi)?;
            }
        }
        for (argument, conn) in connections {
            m_axi::add_m_axi(&mut pins, source, argument, &conn, &wires)?;
        }
        for pipeline in pipelines {
            pipeline.instantiate(&mut pins)?;
        }
        if let Some(plan) = distributed {
            plan.instantiate_global(&mut pins, &wires.rings)?;
        }
        if wires.control_s_axi {
            s_axi::instantiate_top_control_s_axi(name, task, source, &wires, &mut pins)?;
        }
    }
    drop(wires); // Release the task plan before building the RTL text.
    if let Some(fsm) = fsm {
        // Only routed controllers need a placement boundary. The local
        // controllers in this FSM optimize together, as in flat RTL.
        let rtl = fsm.emit_with_instance_attribute(Some(r#"keep_hierarchy = "no""#))?;
        artifacts.add_rtl(&fsm.inner.name, rtl)?;
    }
    if let Some(module) = parent {
        artifacts.add_rtl(name, module.emit()?)?;
    }
    Ok(())
}

/// Start a datapath instance on the task clock and active-high fabric reset.
fn clocked(module: &str, name: impl Into<String>, reset: &str) -> ModuleInstance {
    let mut unit = ModuleInstance::new(module, name);
    // A complete FIFO interface has ten pins, including clock and reset.
    unit.ports.reserve(10);
    unit.ports.extend([
        PortArg::signal("clk", tapa_protocol::HANDSHAKE_CLK),
        PortArg::signal(reset, HANDSHAKE_RST),
    ]);
    unit
}

/// AXI payloads and dataflow streams share the same crossing primitive.
fn pipeline(name: String, width: u32, depth: u32, body: u32) -> ModuleInstance {
    clocked("tapa_hs_pipeline", name, "reset").with_params(vec![
        ParamArg::int("DATA_WIDTH", width),
        ParamArg::int("DEPTH", depth),
        ParamArg::int("BODY_LEVEL", body),
    ])
}

fn add_wire(
    module: &mut Declarations<'_>,
    name: impl Into<String>,
    bits: u32,
) -> Result<(), BuilderError> {
    module.add_signal(Signal::new(name, Wire, Width::bits(bits)))
}

/// A crossing must fit the physical FIFO capacity including ready feedback.
fn handshake_level(route: &tapa_ir::PipelineRoute, depth: u32) -> Result<u32, CodegenError> {
    let level = route.body_level().expect("checked path");
    tapa_ir::floorplan::handshake_tail_depth(depth, level)
        .ok_or_else(|| invalid_floorplan(format!("{} Tail depth overflows u32", route.channel)))?;
    Ok(level)
}

/// A floorplan-consistency failure, shared by the placement-reading passes.
fn invalid_floorplan(detail: impl Into<String>) -> CodegenError {
    CodegenError::InvalidFloorplan(detail.into())
}

/// A packed part-select keeps both bounds even for a one-bit field.
fn bit_range(value: Expr, high: u32, low: u32) -> Expr {
    Expr::range(value, Expr::int(high.into()), Expr::int(low.into()))
}

/// Launch fields and AXI lanes both start at the least-significant bit.
fn packed(mut fields: Vec<Expr>) -> Expr {
    fields.reverse();
    if fields.len() == 1 {
        fields.pop().expect("one field")
    } else {
        Expr::concat(fields)
    }
}

/// Distributed controllers retain every scalar. A local call only
/// requires a binding where the child actually exposes an input.
fn unbound_scalars<'a>(
    child: Option<&'a Task>,
    call: &'a TaskInstance,
) -> impl Iterator<Item = &'a str> {
    child
        .into_iter()
        .flat_map(|task| &task.ports)
        .filter(|p| p.cat.is_scalar())
        .map(|p| p.name.as_str())
        .filter(|&name| call.args.get(name).is_none_or(|arg| !arg.cat.is_scalar()))
}

/// A control argument comes either from this module's physical connections
/// or from the forwarding registers of a retained upper-task invocation.
#[derive(Clone, Copy)]
enum ControlSource<'a, 'rtl> {
    Parent(Option<&'a ModulePorts<'rtl>>, &'a WireNames<'a>),
    Scope(&'a InstanceSignals<'a>, &'a str),
}

/// Physical addresses always have the protocol width. For a scalar,
/// keep both the declaration and the HLS pin. A local stage can preserve
/// an RTL range while a Launch field needs a verified number of bits.
struct ControlWidth<'a> {
    port: &'a str,
    declared: Option<u32>,
    pin: Option<(&'a Port, Option<u32>)>,
}

impl ControlSource<'_, '_> {
    /// The flat datapath can have different bindings from this invocation.
    fn drive(
        self,
        interfaces: &Interfaces<'_>,
        child: &str,
        instance: &InstanceSignals,
        mut emit: impl FnMut(String, Expr, ControlWidth<'_>) -> Result<(), CodegenError>,
    ) -> Result<(), CodegenError> {
        let pins = interfaces.get(child);
        let declarations = &interfaces.declarations;
        for (port, arg, declared) in instance.invocation.launch_fields(child, declarations) {
            let width = |pin| ControlWidth {
                port,
                declared,
                pin,
            };
            if arg.cat.is_scalar() {
                let driver = match &arg.arg {
                    ArgSource::Literal(value) => Expr::lit(value.to_string()),
                    ArgSource::Name(name) => Expr::ident(match self {
                        Self::Parent(ports, wires) => wires.input(ports, name.into()),
                        Self::Scope(owner, _) => owner.scalar_name(name),
                    }),
                };
                let pin = pins.and_then(|p| p.scalar(port));
                emit(instance.scalar_name(port), driver, width(pin))?;
                continue;
            }
            let Some(parent) = arg.name() else { continue };
            let declaration = declarations.port(child, port);
            let count = declaration.and_then(|port| port.chan_count);
            // Flattening retains control registers even when no leaf uses the
            // memory. Project addresses from the original declarations.
            let source = match self {
                Self::Parent(ports, _) => ports.and_then(|p| p.declaration(parent)),
                Self::Scope(_, task) => declarations.port(task, parent),
            };
            let channel_bits = match (self, declaration) {
                (Self::Parent(..), Some(port)) if count.is_some() => MMapConnection::axi_geometry(
                    format_args!("hmap `{parent}`"),
                    port.width,
                    count,
                    port.chan_size,
                )?
                .channel_addr_width(),
                _ => None,
            };
            let formal = ModulePorts::memory(pins, port);
            for (channel, lane) in memory_lanes(&formal, count) {
                let base = match (self, channel, channel_bits) {
                    // A plain mmap indexes the entire hmap from zero.
                    (_, None, _) if source.is_some_and(|p| p.chan_count.is_some()) => {
                        Expr::lit("64'd0")
                    }
                    (Self::Scope(owner, task), _, _) => {
                        let bus = ModulePorts::memory(interfaces.get(task), parent);
                        Expr::ident(owner.offset(&memory_channel(&bus, channel)))
                    }
                    (_, Some(i), Some(bits)) => m_axi::channel_base(i, bits),
                    (Self::Parent(ports, wires), _, _) => {
                        Expr::ident(wires.offset(ports, &ModulePorts::memory(ports, parent)))
                    }
                };
                emit(instance.offset(&lane), base, width(None))?;
            }
        }
        Ok(())
    }
}

/// Connect a named pin to its identically named parent signal.
fn passthrough(name: impl Into<String>) -> PortArg {
    let name = name.into();
    PortArg::signal(name.clone(), name)
}

impl<'a> ModulePorts<'a> {
    fn required_stream_pin(
        &self,
        name: &str,
        writes: bool,
        i: usize,
    ) -> Result<&'a Port, BuilderError> {
        self.stream(name, writes, false)[i].ok_or_else(|| BuilderError::MissingPort {
            module: self.module.name.clone(),
            name: format!("{name}{}", tapa_protocol::stream_ports(writes)[i].suffix),
        })
    }

    /// Async FIFO data pins and memory offsets may carry extra high bits.
    pub(crate) fn check_pin(
        &self,
        pin: &Port,
        direction: PortDir,
        width: Option<u32>,
        padded: bool,
    ) -> Result<Option<u32>, BuilderError> {
        let bits = self.pin_width(&pin.name);
        let name = &pin.name;
        let conflict = |actual, expected| BuilderError::ConflictingDeclaration {
            module: self.module.name.clone(),
            existing: format!("{name} ({actual})"),
            required: format!("{name} ({expected})"),
        };
        if pin.direction != direction.into() {
            return Err(conflict(
                format!("{:?}", pin.direction),
                format!("{direction:?}"),
            ));
        }
        if let Some((want, actual)) = width
            .zip(bits)
            .filter(|(w, b)| b < w || (!padded && b != w))
        {
            let qualifier = if padded { "at least " } else { "" };
            return Err(conflict(
                format!("width {actual}"),
                format!("width {qualifier}{want}"),
            ));
        }
        Ok(bits)
    }

    // An output stream can retain an unused input-only peek. It need
    // not have the payload width, even on an async memory channel.
    fn unused_peek(&self, pin: &Port, args: Option<&mut Vec<PortArg>>) -> Result<(), BuilderError> {
        let bits = self.check_pin(pin, PortDir::Input, None, false)?;
        if let Some(args) = args {
            let zero = bits.map_or_else(|| "'d0".into(), |n| format!("{n}'d0"));
            args.push(PortArg::new(&pin.name, Expr::lit(zero)));
        }
        Ok(())
    }
}
