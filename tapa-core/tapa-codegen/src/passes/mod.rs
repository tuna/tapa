//! Validate each task's connections and instrument a local copy of its
//! parent interface. Every child lookup uses the prepared source headers.

pub mod async_mmap;
mod axi_pipeline;
mod children;
mod cleanup;
mod controllers;
mod distributed_control;
mod fifos;
mod frames;
pub mod m_axi;
mod rings;
mod s_axi;

use std::borrow::Cow;
use std::cell::LazyCell;
use std::collections::{BTreeMap, HashMap, HashSet};

use tapa_ir::floorplan::Slot;
use tapa_ir::port::rtl_array_name;
use tapa_ir::{ArgSource, FifoBindings, Task};
use tapa_rtl::builder::{AlwaysBlock, Expr, ModuleInstance, ParamArg, PortArg, Statement};
use tapa_rtl::module::{sanitize_array_name, sanitize_identifier_name};
use tapa_rtl::mutation::{Declarations, MutableModule};
use tapa_rtl::port::{Port, Width};
use tapa_rtl::signal::{Signal, SignalKind::Wire};
use tapa_rtl::{BuilderError, VerilogModule};

use self::axi_pipeline::AxiPipeline;
use self::distributed_control::DistributedControlPlan;
use crate::error::CodegenError;
use crate::instance_signals::InstanceSignals;
use crate::rtl_state::MMapConnection;
use crate::state::{Interfaces, ModulePorts};

/// Share the port projections and crossing levels between name selection
/// and storage. Propagate any routing error at the storage pass, after
/// checking child connections.
struct Streams<'a> {
    bindings: BTreeMap<&'a str, FifoBindings<'a>>,
    crossings: Result<BTreeMap<&'a str, u32>, CodegenError>,
    floorplan: Option<&'a tapa_ir::FloorplanResult>,
    top: bool,
    axis: bool,
}

/// Bind children and their streams before choosing private wires.
fn plan_children<'a>(
    interfaces: &'a Interfaces<'_>,
    task_name: &str,
    views: &mut impl FnMut(&str, &str) -> Option<u32>,
) -> Result<(WireNames, Streams<'a>), CodegenError> {
    let graph = interfaces.graph;
    let task = &graph.tasks[task_name];
    let top = task_name == graph.top;
    let bindings = interfaces
        .declarations
        .fifo_bindings_with_views(graph, task_name, task, |b| {
            views(b.invocation.0, b.port_name)
        });
    let floorplan = interfaces.floorplan.filter(|_| top);
    let streams = Streams {
        floorplan,
        top,
        axis: crate::uses_axis(graph, task_name),
        crossings: fifos::stream_crossings(&bindings, floorplan),
        bindings,
    };
    let mut instance_names = BTreeMap::new();
    for (child_name, index, instance) in task.invocations() {
        let logical = instance.canonical_name(child_name, index);
        if logical.is_empty() {
            return Err(CodegenError::InvalidChildInstanceNames(format!(
                "task `{task_name}`: `{child_name}` instance {index} has an empty RTL name"
            )));
        }
        let entry = instance_names.entry(sanitize_identifier_name(&logical));
        if let std::collections::btree_map::Entry::Occupied(previous) = entry {
            return Err(CodegenError::InvalidChildInstanceNames(format!(
                "task `{task_name}`: `{}` and `{logical}` both produce RTL identifier `{}`",
                previous.get(),
                previous.key()
            )));
        }
        entry.or_insert(logical);
    }

    // A local controller can use the RTL header when declarations are
    // absent. A present declaration must agree before any module is edited.
    for ((child, _, _), name, _) in task.arguments().filter(|(_, _, arg)| arg.cat.is_scalar()) {
        if let Some(port) = interfaces
            .declarations
            .port(child, name)
            .filter(|p| !p.cat.is_scalar())
        {
            return Err(tapa_ir::ParseError::Schema {
                path: format!("tasks.{task_name}.tasks.{child}.args.{name}"),
                message: format!(
                    "a scalar argument cannot bind the `{}` port `{child}.{name}`",
                    port.cat.as_str()
                ),
            }
            .into());
        }
    }

    let mut instances: Vec<_> = instance_names.into_keys().collect();
    if let Some(projection) = interfaces.projection.filter(|_| top) {
        for scope in projection.occurrences.iter().skip(1) {
            if scope.flat_index.is_none() {
                instances.push(sanitize_identifier_name(&scope.global_name));
            }
        }
    }
    let source = interfaces.get(task_name);
    let rings = if top { graph.rings() } else { Vec::new() };
    let mut wires = wire_names(task, source, &instances, &streams, rings);
    // A placed top already has distinct physical keys from flattening.
    // Moving a named instance here would invalidate supplied constraints.
    if streams.floorplan.is_none() {
        for (_, name) in task.fifo_conflicts() {
            if let Some(bundle) = wires.streams.get_mut(name) {
                bundle.rename_storage = true;
            }
        }
    }
    Ok((wires, streams))
}

/// Private nets can move. Task ports, retained declarations and physical
/// instance names must keep their spelling for RTL users and the floorplan.
#[derive(Default)]
struct WireNames {
    prefix: String,
    streams: BTreeMap<String, PrivateStream>,
    rings: Vec<rings::RingPins>,
}

struct PrivateStream {
    stream: String,
    rename_storage: bool,
    direct_port: bool,
}

/// Children and queues have independent, deterministic ordinals within
/// the private namespace. Neither depends on the length or spelling of
/// identifiers in the source.
fn wire_names(
    task: &Task,
    source: Option<&ModulePorts<'_>>,
    instances: &[String],
    streams: &Streams<'_>,
    rings: Vec<tapa_ir::Ring>,
) -> WireNames {
    let declared = task
        .ports
        .iter()
        .map(|p| p.name.as_str())
        .chain(task.fifos.keys().map(String::as_str))
        // Child bindings can introduce masters absent from the shell.
        .chain(task.arguments().filter_map(|(_, _, arg)| arg.name()))
        .map(rtl_array_name);
    let fixed = || {
        source
            .map(|s| s.module)
            .into_iter()
            .flat_map(VerilogModule::declared_names)
            .chain(instances.iter().map(String::as_str))
    };
    let prefix =
        tapa_ir::port::private_prefix("__tapa_", declared.chain(fixed().map(Cow::Borrowed)));
    let mut wires = WireNames {
        prefix,
        ..WireNames::default()
    };
    // Placed queues and frame views keep their storage names in either
    // declaration order. A ring's element buffer has no placement key.
    let is_ring = |fifo: &FifoBindings<'_>| fifo.port.is_some_and(|p| p.ring.is_some());
    let fixed_storage = |name: &str, fifo: &FifoBindings<'_>| {
        fifo.definition.depth.is_some()
            || fifo.frame.is_some() && is_ring(fifo)
            || streams
                .floorplan
                .is_some_and(|plan| plan.regions.contains_key(name))
    };
    // Fixed declarations have first claim. Preserve the ring's usual
    // name ahead of unplaced frame storage, regardless of key order.
    let storage = LazyCell::new(|| {
        let mut owners: HashMap<_, _> = fixed()
            .filter_map(|n| Some((Cow::Borrowed(n.strip_suffix("_fifo")?), None)))
            .collect();
        for (&name, fifo) in &streams.bindings {
            if fixed_storage(name, fifo) {
                owners.insert(rtl_array_name(name), None);
            } else if is_ring(fifo) {
                owners.entry(rtl_array_name(name)).or_insert(Some(name));
            }
        }
        owners
    });
    let mut add = |name: &str, movable: bool, direct_port: bool| {
        let stream = [wires.prefix.as_str(), "q", &wires.streams.len().to_string()].concat();
        let rename_storage = movable
            && storage
                .get(rtl_array_name(name).as_ref())
                .is_some_and(|&owner| owner != Some(name));
        wires.streams.insert(
            name.to_owned(),
            PrivateStream {
                stream,
                rename_storage,
                direct_port,
            },
        );
    };
    for (&name, fifo) in &streams.bindings {
        if fifo.definition.depth.is_some() {
            add(name, false, false);
        } else if streams.top {
            let ring = is_ring(fifo);
            let direct = !streams.axis
                && !ring
                && source.is_some_and(|s| fifos::direct_port(s, name, fifo.definition));
            let buffered = fifo.frame.is_some() || ring;
            if !direct || buffered {
                add(name, buffered && !fixed_storage(name, fifo), direct);
            }
        }
    }
    if !rings.is_empty() {
        // AI Engine rings have PLIO adapters without corresponding FIFOs.
        for port in &task.ports {
            if port.aie_plio.is_some() && !streams.bindings.contains_key(port.name.as_str()) {
                add(&port.name, false, false);
            }
        }
    }
    for ring in rings {
        let drained = (!ring.input)
            .then(|| format!("{}drained_{}", wires.prefix, rtl_array_name(&ring.port)));
        wires.rings.push(rings::RingPins { ring, drained });
    }
    wires
}

/// One controller owns a task's launches and completions throughout wiring.
enum TaskControl<'a> {
    Local(LocalControl<'a>),
    Distributed(&'a DistributedControlPlan<'a>),
}

struct LocalControl<'a> {
    fsm: Declarations<'a>,
    instance: ModuleInstance,
    completions: Vec<String>,
}

/// Instrument one upper task in emission order. Distributed control owns
/// the handshake in place of a per-task FSM.
pub fn instrument_task(
    interfaces: &Interfaces<'_>,
    artifacts: &mut crate::ArtifactManifest,
    name: &str,
    mut connections: BTreeMap<String, MMapConnection>,
    views: &mut impl FnMut(&str, &str) -> Option<u32>,
) -> Result<(), CodegenError> {
    let graph = interfaces.graph;
    let task = &graph.tasks[name];
    let top = name == graph.top;
    let (wires, streams) = plan_children(interfaces, name, views)?;
    for conn in connections.values() {
        m_axi::validate_mmap_connection(conn)?;
    }
    let source = interfaces.get(name);
    let catalog;
    let pipelines = match interfaces.floorplan {
        Some(floorplan) if top => {
            catalog = interfaces.catalog_direct_interfaces(name, &connections)?;
            AxiPipeline::plan(&catalog, floorplan, &wires.prefix, source)?
        }
        _ => Vec::new(),
    };
    let distributed = if top {
        DistributedControlPlan::from_floorplan(interfaces, &wires)?
    } else {
        None
    };
    let mut parent = None;
    let mut pins = if let Some(source) = source {
        // Only the physical bus base changes. Connections stay keyed by graph argument.
        for conn in connections.values_mut() {
            let bus = source.controls.memory(&conn.arg_name);
            if bus != conn.arg_name {
                conn.arg_name = bus.into_owned();
            }
        }
        let module = parent.insert(MutableModule::from_interface(source.module.clone()));
        let reset_n = distributed
            .as_ref()
            .map(DistributedControlPlan::fabric_reset_n);
        cleanup::cleanup_hls_artifacts(module, reset_n)?;
        Some(if top {
            let find = |key: &str| interfaces.declarations.port(name, key);
            module.inner.ports.retain(|pin| {
                !tapa_rtl::module::is_input_peek_port_with(find, &pin.name, &source.pins)
            });
            module.declarations()
        } else {
            frames::thread_views(interfaces, module, name, source, views)?
        })
    } else {
        None
    };
    let mut fsm = None;
    let control = if let Some(plan) = &distributed {
        TaskControl::Distributed(plan)
    } else {
        let name = format!("{name}_fsm");
        let controller = fsm.insert(crate::template::fsm_shell(&name)?);
        TaskControl::Local(LocalControl {
            fsm: controller.declarations(),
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
        views,
    )?;
    let ring_channels =
        fifos::instantiate_fifos(interfaces, pins.as_mut(), (name, &wires), streams, views)?;
    rings::instantiate_rings(
        interfaces,
        pins.as_mut().zip(source),
        &ring_channels,
        &wires,
    )?;
    if let Some(mut pins) = pins {
        m_axi::add_m_axi_and_crossbars(&mut pins, &connections, source, &wires)?;
        for pipeline in pipelines {
            pipeline.instantiate(&mut pins)?;
        }
        if let Some(plan) = distributed {
            plan.instantiate_global(&mut pins, &wires.rings)?;
        }
        if let Some(source) = source.filter(|_| top && interfaces.control_s_axi) {
            s_axi::instantiate_top_control_s_axi(name, task, source, &mut pins)?;
        }
    }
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
        PortArg::signal(reset, tapa_protocol::HANDSHAKE_RST),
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

/// One control pipeline stage, for local FSMs and retained scopes.
fn register(output: &str, value: Expr) -> AlwaysBlock {
    AlwaysBlock::posedge(
        tapa_protocol::HANDSHAKE_CLK,
        vec![Statement::NonblockingAssign {
            lhs: Expr::ident(output),
            rhs: value,
        }],
    )
}

/// Check the physical FIFO capacity before emitting a handshake pipeline.
fn handshake_level(
    route: &tapa_ir::PipelineRoute,
    depth: u32,
    describe: impl Fn() -> String,
) -> Result<u32, CodegenError> {
    validate_body_regions(&route.route, &route.reg_regions, &describe)?;
    let level = route
        .body_level()
        .ok_or_else(|| invalid_floorplan(format!("{} Body level exceeds u32", describe())))?;
    tapa_ir::floorplan::handshake_tail_depth(depth, level)
        .ok_or_else(|| invalid_floorplan(format!("{} Tail depth overflows u32", describe())))?;
    Ok(level)
}

/// A Body cell must be assigned to a slot on its own path.
fn validate_body_regions(
    path: &[Slot],
    regions: &[Slot],
    describe: impl Fn() -> String,
) -> Result<(), CodegenError> {
    // The planner lists registers in path order, including repeated
    // slots. Saved plans require membership only, so index the whole
    // path if the remaining registers are out of order.
    let mut pending = regions.iter().peekable();
    for slot in path {
        while pending.next_if_eq(&slot).is_some() {}
        if pending.peek().is_none() {
            return Ok(());
        }
    }
    let slots: HashSet<_> = path.iter().collect();
    if let Some(&region) = pending.find(|region| !slots.contains(region)) {
        return Err(invalid_floorplan(format!(
            "{} Body region `{}` is not on its route",
            describe(),
            tapa_ir::floorplan::slot_tag(region),
        )));
    }
    Ok(())
}

/// Routed channels must span at least one hop.
fn route_endpoints(
    path: &[Slot],
    describe: impl Fn() -> String,
) -> Result<(Slot, Slot), CodegenError> {
    match path {
        [source, .., destination] => Ok((*source, *destination)),
        _ => Err(invalid_floorplan(format!(
            "{} route must cross at least two slots",
            describe()
        ))),
    }
}

/// A floorplan-consistency failure, shared by the placement-reading passes.
fn invalid_floorplan(detail: impl Into<String>) -> CodegenError {
    CodegenError::InvalidFloorplan(detail.into())
}

/// A packed part-select keeps both bounds even for a one-bit field.
fn bit_range(value: Expr, high: u32, low: u32) -> Expr {
    Expr::range(value, Expr::int(high.into()), Expr::int(low.into()))
}

fn concat_or_scalar(mut fields: Vec<Expr>) -> Expr {
    if fields.len() == 1 {
        fields.pop().expect("one field")
    } else {
        Expr::concat(fields)
    }
}

/// A control argument comes either from this module's physical connections
/// or from the forwarding registers of a retained upper-task invocation.
#[derive(Clone, Copy)]
enum ControlSource<'a, 'rtl> {
    Parent(Option<&'a ModulePorts<'rtl>>),
    Scope(&'a InstanceSignals<'a>, &'a str),
}

/// Physical addresses always have the protocol width. For a scalar,
/// keep both the declaration and the HLS pin. A local stage can preserve
/// an RTL range while a Launch field needs a verified number of bits.
struct ControlWidth<'a> {
    name: &'a str,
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
        for (port, arg) in &instance.invocation.args {
            let declaration = interfaces.declarations.port(child, port);
            if arg.cat.is_scalar() {
                let driver = match &arg.arg {
                    ArgSource::Literal(value) => Expr::lit(value.to_string()),
                    ArgSource::Name(name) => {
                        let name = sanitize_array_name(name);
                        Expr::ident(match self {
                            Self::Parent(ports) => ports
                                .and_then(|p| p.scalar_name(&name))
                                .map_or(name, str::to_owned),
                            Self::Scope(owner, _) => owner.scalar_name(&name),
                        })
                    }
                };
                let width = ControlWidth {
                    name: port,
                    declared: declaration
                        .filter(|p| p.cat.is_scalar() && p.width > 0)
                        .map(|p| p.width),
                    pin: pins.and_then(|p| p.scalar(port)),
                };
                emit(instance.scalar_name(port), driver, width)?;
                continue;
            }
            let Some(parent) = arg.name().filter(|_| arg.cat.is_mmap_like()) else {
                continue;
            };
            let count = declaration.and_then(|port| port.chan_count);
            // Flattening retains control registers even when no leaf uses the
            // memory. Project addresses from the original declarations.
            let source = match self {
                Self::Parent(ports) => ports.and_then(|p| p.declaration(parent)),
                Self::Scope(_, task) => interfaces.declarations.port(task, parent),
            };
            let width = match (self, declaration) {
                (Self::Parent(_), Some(port)) if count.is_some() => MMapConnection::axi_geometry(
                    format_args!("hmap `{parent}`"),
                    port.width,
                    count,
                    port.chan_size,
                )?
                .channel_addr_width(),
                _ => None,
            };
            for channel in crate::rtl_state::child_memory_channels(count) {
                let base = match (self, channel, width) {
                    // A plain mmap indexes the entire hmap from zero.
                    (_, None, _) if source.is_some_and(|p| p.chan_count.is_some()) => {
                        Expr::lit("64'd0")
                    }
                    (Self::Scope(owner, task), _, _) => Expr::ident(owner.offset(
                        &child_memory_interface(interfaces.get(task), parent, channel),
                    )),
                    (_, Some(i), Some(bits)) => m_axi::channel_base(i, bits),
                    (Self::Parent(ports), _, _) => Expr::ident(ModulePorts::offset(
                        ports,
                        &child_memory_interface(ports, parent, None),
                    )),
                };
                let name = instance.offset(&child_memory_interface(pins, port, channel));
                let address = ControlWidth {
                    name: port,
                    declared: Some(tapa_protocol::AXI_ADDR_WIDTH),
                    pin: None,
                };
                emit(name, base, address)?;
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

// HLS can retain the input-only peek on an output stream. Its width
// includes any token padding and can differ from the payload width.
fn unused_peek(module: &ModulePorts<'_>, pin: &Port) -> PortArg {
    let zero = match module.pin_width(&pin.name) {
        Some(width) => format!("{width}'d0"),
        None => "'d0".into(),
    };
    PortArg::new(&pin.name, Expr::lit(zero))
}

/// A missing endpoint drives zero and leaves its peer's outputs open.
fn idle_stream_pin(pin: tapa_protocol::StreamPort, driver: tapa_protocol::PortDir) -> Expr {
    if pin.direction != driver {
        Expr::lit("")
    } else if pin.is_data {
        Expr::lit("'d0")
    } else {
        Expr::lit("1'b0")
    }
}

/// The child's M-AXI interface through which its port `port` reaches
/// memory, or channel `channel` of it for an upper task's hmap port
/// (`rtl_state::child_memory_channels`): an `mmaps` region's port is an
/// array element (`m[0]`), which Verilog spells `m_0`, and channel `i` of
/// the hmap port `g` is `g_i`.
fn child_memory_interface<'a>(
    module: Option<&'a ModulePorts<'_>>,
    port: &'a str,
    channel: Option<u32>,
) -> Cow<'a, str> {
    let port = ModulePorts::memory(module, port);
    match channel {
        Some(channel) => Cow::Owned(format!("{port}_{channel}")),
        None => port,
    }
}
