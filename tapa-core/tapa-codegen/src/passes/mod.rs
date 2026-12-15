//! Validate each task's connections and instrument a local copy of its
//! parent interface. Every child lookup uses the prepared source headers.

pub mod async_mmap;
mod axi_pipeline;
mod children;
mod cleanup;
mod distributed_control;
mod fifos;
mod frames;
pub mod m_axi;
mod rings;
mod s_axi;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ops::Bound::{Included, Unbounded};

use tapa_ir::floorplan::Slot;
use tapa_ir::port::ControlNames;
use tapa_ir::{Arg, ArgSource, MemoryGeometry, Task};
use tapa_rtl::builder::{Expr, PortArg};
use tapa_rtl::module::{identifier, sanitize_array_name, sanitize_identifier_name};
use tapa_rtl::mutation::MutableModule;
use tapa_rtl::port::Width;
use tapa_rtl::signal::{Signal, SignalKind::Wire};
use tapa_rtl::BuilderError::{DuplicatePort, DuplicateSignal};
use tapa_rtl::{BuilderError, VerilogModule};

use self::axi_pipeline::AxiPipeline;
use self::distributed_control::DistributedControlPlan;
use crate::error::CodegenError;
use crate::instance_signals::InstanceSignals;
use crate::rtl_state::MMapConnection;
use crate::state::{Interfaces, ModulePorts};

/// Check child identities and choose distinct names for private wires.
fn checked_children(
    interfaces: &Interfaces<'_>,
    task_name: &str,
) -> Result<WirePrefixes, CodegenError> {
    let state = interfaces.state;
    let graph = state.data_design();
    let task = &graph.tasks[task_name];
    let mut instance_names = BTreeMap::new();
    for (child_name, index, instance) in task.invocations() {
        let logical = instance.canonical_name(child_name, index);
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
    if let Some(projection) = state
        .flat_projection
        .as_ref()
        .filter(|_| task_name == graph.top)
    {
        for scope in projection.occurrences.iter().skip(1) {
            if scope.flat_endpoint.is_none() {
                instances.push(sanitize_identifier_name(&scope.global_name));
            }
        }
    }
    Ok(wire_prefixes(
        task,
        state.module_map.get(task_name).map(AsRef::as_ref),
        &instances,
    ))
}

/// Private nets can move. Task ports, retained declarations and physical
/// instance names must keep their spelling for RTL users and the floorplan.
struct WirePrefixes {
    child: String,
    control: String,
    axi: String,
}

fn wire_prefixes(
    task: &Task,
    module: Option<&VerilogModule>,
    instances: &[String],
) -> WirePrefixes {
    let mut reserved: BTreeSet<Cow<'_, str>> = task
        .ports
        .iter()
        .map(|port| sanitize_array_name(&port.name))
        .chain(task.fifos.keys().map(|name| sanitize_array_name(name)))
        .map(Cow::Owned)
        .chain(instances.iter().map(|name| Cow::Borrowed(name.as_str())))
        .collect();
    if let Some(module) = module {
        reserved.extend(module.declared_names().map(Cow::Borrowed));
    }
    let occupied = |prefix: &str| {
        reserved
            .range::<str, _>((Included(prefix), Unbounded))
            .next()
            .is_some_and(|name| name.starts_with(prefix))
    };
    let fresh = |stem: &str| {
        let mut prefix = stem.to_owned();
        while occupied(&prefix) {
            prefix.push('_');
        }
        prefix
    };
    let control = fresh("__tapa_control_");
    let axi = fresh("__tapa_axi_");
    // Check whole wire bases, including the separator. `worker`'s `_x`
    // and `worker_`'s `x` otherwise name the same net.
    let mut bases: Vec<_> = instances.iter().map(|name| format!("{name}__")).collect();
    bases.sort_unstable();
    let needs_escape = bases.windows(2).any(|pair| pair[1].starts_with(&pair[0]))
        || bases
            .iter()
            .any(|base| occupied(base) || base.starts_with(&control) || base.starts_with(&axi));
    let child = if needs_escape {
        fresh("__tapa_child_")
    } else {
        String::new()
    };
    WirePrefixes {
        child,
        control,
        axi,
    }
}

/// One controller owns a task's launches and completions throughout wiring.
enum TaskControl<'a> {
    Local {
        fsm: MutableModule,
        wire_prefix: &'a str,
        rings: &'a [tapa_ir::Ring],
    },
    Distributed(DistributedControlPlan),
}

/// Instrument one upper task in emission order. Distributed control owns
/// the handshake in place of a per-task FSM.
pub fn instrument_task(
    interfaces: &Interfaces<'_>,
    artifacts: &mut crate::ArtifactManifest,
    name: &str,
    connections: &BTreeMap<String, MMapConnection>,
    views: &mut impl FnMut(&str, &str) -> Option<u32>,
) -> Result<(), CodegenError> {
    let state = interfaces.state;
    let graph = state.data_design();
    let task = &graph.tasks[name];
    let top = name == graph.top;
    let wires = checked_children(interfaces, name)?;
    for conn in connections.values() {
        m_axi::validate_mmap_connection(conn)?;
    }
    let catalog;
    let pipelines = match interfaces.floorplan {
        Some(floorplan) if top => {
            catalog = interfaces.catalog_direct_interfaces(name, connections)?;
            AxiPipeline::plan(&catalog, floorplan, &wires.axi)?
        }
        _ => Vec::new(),
    };
    let (distributed, rings) = if top {
        (
            DistributedControlPlan::from_floorplan(interfaces, connections, &wires)?,
            graph.rings(),
        )
    } else {
        (None, Vec::new())
    };
    let source = interfaces.get(name);
    let mut parent = if let Some(source) = source {
        let mut module = MutableModule::from_interface(source.module.clone());
        let reset_n = distributed
            .as_ref()
            .map(DistributedControlPlan::fabric_reset_n);
        cleanup::cleanup_hls_artifacts(&mut module, reset_n)?;
        if top {
            let find = |key: &str| interfaces.declarations.port(name, key);
            module.inner.ports.retain(|pin| {
                !tapa_rtl::module::is_input_peek_port_with(find, &pin.name, &source.pins)
            });
        } else {
            frames::thread_views(interfaces, &mut module, name, source, views)?;
        }
        Some(module)
    } else {
        None
    };
    let retained = parent.as_ref().map_or(0, |m| m.inner.signals.len());
    let mut control = match distributed {
        Some(plan) => TaskControl::Distributed(plan),
        None => TaskControl::Local {
            fsm: crate::template::fsm_shell(&format!("{name}_fsm"))?,
            wire_prefix: &wires.child,
            rings: &rings,
        },
    };
    children::connect(
        interfaces,
        name,
        connections,
        parent.as_mut(),
        &mut control,
        &pipelines,
        views,
    )?;
    let ring_channels = fifos::instantiate_fifos(interfaces, parent.as_mut(), name)?;
    let empty = ControlNames::default();
    let controls = source.map_or(&empty, |s| &s.controls);
    rings::instantiate_rings(task, &rings, controls, parent.as_mut(), &ring_channels)?;
    m_axi::add_m_axi_and_crossbars(parent.as_mut(), artifacts, connections, source)?;
    if let Some(module) = &mut parent {
        for pipeline in pipelines {
            pipeline.instantiate(module)?;
        }
        if let TaskControl::Distributed(plan) = &control {
            plan.instantiate_global(module, &rings);
        }
        check_names(
            &module.inner.signals,
            retained,
            |s| &s.name,
            DuplicateSignal,
        )?;
    }
    if let TaskControl::Local { fsm, .. } = control {
        check_names(&fsm.inner.ports, 0, |p| &p.name, DuplicatePort)?;
        check_names(&fsm.inner.signals, 0, |s| &s.name, DuplicateSignal)?;
        artifacts.add_rtl(&fsm.inner.name, fsm.emit()?)?;
    }
    if let Some(mut module) = parent {
        if let Some(source) = source.filter(|_| top && state.top_instantiates_control_s_axi()) {
            s_axi::instantiate_top_control_s_axi(name, task, source, &mut module)?;
        }
        artifacts.add_rtl(name, module.emit()?)?;
    }
    Ok(())
}

fn add_wire(module: &mut MutableModule, name: impl Into<String>, bits: u32) {
    module
        .inner
        .signals
        .push(Signal::new(name, Wire, Width::bits(bits)));
}

/// Controllers and pipelines append declarations directly in RTL order.
/// Check each new name once, allowing repeated original HLS declarations
/// and keeping port and storage names in separate namespaces.
fn check_names<T>(
    entries: &[T],
    retained: usize,
    name: impl Fn(&T) -> &str,
    duplicate: fn(String) -> BuilderError,
) -> Result<(), BuilderError> {
    let mut seen = HashSet::with_capacity(entries.len());
    let (original, added) = entries.split_at(retained);
    seen.extend(original.iter().map(&name).map(identifier));
    for name in added.iter().map(name) {
        if name.is_empty() {
            return Err(BuilderError::EmptyName);
        }
        if !seen.insert(identifier(name)) {
            return Err(duplicate(name.to_owned()));
        }
    }
    Ok(())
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

fn concat_or_scalar(mut fields: Vec<Expr>) -> Expr {
    if fields.len() == 1 {
        fields.pop().expect("one field")
    } else {
        Expr::concat(fields)
    }
}

/// The optional AXI address-channel outputs (AW/AR LOCK/CACHE/PROT/QOS) and
/// the constants they tie off to, keyed by lowercase signal stem; use sites
/// adjust the case to their port spelling.
const OPTIONAL_AXI_ADDRESS_PORTS: [(&str, &str); 8] = [
    ("awlock", "1'b0"),
    ("awcache", "4'b0011"),
    ("awprot", "3'b000"),
    ("awqos", "4'b0000"),
    ("arlock", "1'b0"),
    ("arcache", "4'b0011"),
    ("arprot", "3'b000"),
    ("arqos", "4'b0000"),
];

/// A control argument comes either from this module's physical connections
/// or from the forwarding registers of a retained upper-task invocation.
#[derive(Clone, Copy)]
enum ControlSource<'a> {
    Parent(
        &'a BTreeMap<String, MMapConnection>,
        Option<&'a ModulePorts<'a>>,
    ),
    Scope {
        instance: &'a InstanceSignals,
        task: &'a Task,
    },
}

impl ControlSource<'_> {
    /// The local FSM and distributed Launch bundle carry the same scalars
    /// and base addresses. Streams have no control payload.
    fn drive(
        self,
        declaration: Option<&tapa_ir::Port>,
        instance: &InstanceSignals,
        port: &str,
        arg: &Arg,
        mut emit: impl FnMut(String, Expr) -> Result<(), CodegenError>,
    ) -> Result<(), CodegenError> {
        if arg.cat.is_scalar() {
            let driver = match &arg.arg {
                ArgSource::Literal(value) => Expr::lit(value.to_string()),
                ArgSource::Name(name) => {
                    let name = sanitize_array_name(name);
                    Expr::ident(match self {
                        Self::Parent(_, ports) => ports
                            .and_then(|p| p.pins.scalar(&name))
                            .map_or(name, str::to_owned),
                        Self::Scope { instance, .. } => instance.scalar_name(&name),
                    })
                }
            };
            return emit(instance.scalar_name(port), driver);
        }
        if let Some(parent) = arg.name().filter(|_| arg.cat.is_mmap_like()) {
            let count = declaration.and_then(|p| p.chan_count);
            for channel in crate::rtl_state::child_memory_channels(count) {
                emit(
                    instance.offset(&child_memory_interface(port, channel)),
                    self.offset(parent, declaration, channel)?,
                )?;
            }
        }
        Ok(())
    }

    /// A child hmap receives each channel's base, while a single mmap
    /// addressing the whole hmap always starts at zero.
    fn offset(
        self,
        parent: &str,
        port: Option<&tapa_ir::Port>,
        channel: Option<u32>,
    ) -> Result<Expr, CodegenError> {
        match self {
            Self::Scope { instance, task } => {
                if channel.is_none() && task.port(parent).is_some_and(|p| p.chan_count.is_some()) {
                    return Ok(Expr::lit("64'd0"));
                }
                Ok(Expr::ident(
                    instance.offset(&child_memory_interface(parent, channel)),
                ))
            }
            Self::Parent(connections, ports) => {
                let geometry = match (connections.get(parent), port) {
                    (Some(connection), _) => Some(connection.geometry),
                    // An unused upper hmap has no physical connection after
                    // flattening, but still has logical control registers.
                    (None, Some(port)) if port.chan_count.is_some() => {
                        Some(MMapConnection::axi_geometry(
                            format_args!("hmap `{parent}`"),
                            port.width,
                            port.chan_count,
                            port.chan_size,
                        )?)
                    }
                    _ => None,
                };
                if let Some(width) = geometry.and_then(MemoryGeometry::channel_addr_width) {
                    return Ok(m_axi::channel_base(channel.unwrap_or(0), width));
                }
                Ok(Expr::ident(ModulePorts::offset(
                    ports,
                    &sanitize_array_name(parent),
                )))
            }
        }
    }
}

/// Connect a named pin to its identically named parent signal.
fn passthrough(name: impl Into<String>) -> PortArg {
    let name = name.into();
    PortArg::signal(name.clone(), name)
}

/// A missing endpoint drives zero and leaves its peer's outputs open.
fn idle_stream_pin(pin: &tapa_protocol::StreamPort, driver: tapa_protocol::PortDir) -> Expr {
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
fn child_memory_interface(port: &str, channel: Option<u32>) -> String {
    let port = sanitize_array_name(port);
    match channel {
        Some(channel) => format!("{port}_{channel}"),
        None => port,
    }
}
