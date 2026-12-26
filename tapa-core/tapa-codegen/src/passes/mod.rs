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
use tapa_protocol::{frame_signals, stream_ports};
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
    top: bool,
    axis: bool,
}

/// Bind children and their streams before choosing private wires.
fn plan_children<'a>(
    interfaces: &'a Interfaces<'_>,
    task_name: &str,
    connections: &BTreeMap<String, MMapConnection>,
    views: &mut impl FnMut(&str, &str) -> Option<u32>,
) -> Result<(WirePrefixes, Streams<'a>), CodegenError> {
    let graph = interfaces.graph;
    let task = &graph.tasks[task_name];
    let top = task_name == graph.top;
    let bindings = interfaces
        .declarations
        .fifo_bindings_with_views(graph, task_name, task, |b| {
            views(b.invocation.0, b.port_name)
        });
    let streams = Streams {
        top,
        axis: crate::uses_axis(graph, task_name),
        crossings: fifos::stream_crossings(&bindings, interfaces.floorplan.filter(|_| top)),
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
            if scope.flat_endpoint.is_none() {
                instances.push(sanitize_identifier_name(&scope.global_name));
            }
        }
    }
    let source = interfaces.get(task_name);
    let rings = if top { graph.rings() } else { Vec::new() };
    let wires = wire_prefixes(task, source, connections, instances, &streams, rings);
    Ok((wires, streams))
}

/// Private nets can move. Task ports, retained declarations and physical
/// instance names must keep their spelling for RTL users and the floorplan.
#[derive(Default)]
struct WirePrefixes {
    child: String,
    control: String,
    axi: String,
    reserved_axi: HashSet<String>,
    reserved_bridges: HashSet<String>,
    streams: BTreeMap<String, PrivateStream>,
    rings: Vec<rings::RingPins>,
}

const AXIS_ADAPTER: &str = "tapa_axis_";

struct PrivateStream {
    stream: String,
    adapter: Option<String>,
    storage: bool,
}

// A generated prefix can overlap a child only at a double underscore.
// Keep the separator so `q_` reserves `q__`, and a prefix such as
// `q__write_` cannot be mistaken for an actual `q__write` pin.
fn child_overlap(mut base: Cow<'_, str>) -> Option<Cow<'_, str>> {
    if !base.ends_with('_') && !base.contains("__") {
        return None;
    }
    base.to_mut().push('_');
    Some(base)
}

// Keep claims sparse on modules with thousands of unrelated AXI pins.
fn stream_claim(name: &str, frames: bool, axis: bool) -> bool {
    axis && name.starts_with(AXIS_ADAPTER)
        || [false, true].into_iter().any(|out| {
            stream_ports(out).iter().any(|p| name.ends_with(p.suffix))
                || frames
                    && frame_signals(out)
                        .iter()
                        .any(|(suffix, ..)| name.ends_with(suffix))
        })
}

impl WirePrefixes {
    fn child_conflict(&self, mut bases: Vec<String>, fixed: &[Cow<'_, str>]) -> bool {
        // Check whole wire bases. `worker`'s `_x` and `worker_`'s `x` otherwise
        // name the same net. For disjoint bases only the last one preceding
        // a fixed name in lexical order could be its prefix.
        for name in &mut bases {
            name.push_str("__");
        }
        bases.sort_unstable();
        bases.windows(2).any(|pair| pair[1].starts_with(&pair[0]))
            || bases.iter().any(|base| {
                base.starts_with('$')
                    || base.starts_with(&self.control)
                    || base.starts_with(&self.axi)
            })
            || fixed.iter().any(|name| {
                let end = bases.partition_point(|base| base.as_str() <= name.as_ref());
                bases[..end]
                    .last()
                    .is_some_and(|base| name.starts_with(base))
            })
    }

    // A child base or private prefix contains "__". Retain ordinary
    // stream pin names too when a local queue can claim them.
    fn fixed_names<'a>(
        &mut self,
        task: &'a Task,
        module: Option<&'a VerilogModule>,
        connections: &BTreeMap<String, MMapConnection>,
        instances: &[String],
        stream_pin: impl Fn(&str) -> bool,
    ) -> Vec<Cow<'a, str>> {
        let mut fixed = Vec::new();
        for port in &task.ports {
            let pin = rtl_array_name(&port.name);
            if port.cat.is_scalar() {
                self.reserve_axi(&pin);
            } else if port.has_base_address()
                && (!port.cat.is_mmap_like() || port.chan_count.is_none())
            {
                self.reserve_master(&pin);
            }
            if pin.contains("__") || port.cat.is_scalar() && stream_pin(&pin) {
                fixed.push(pin);
            }
        }
        for name in module.into_iter().flat_map(VerilogModule::declared_names) {
            self.reserve_axi(name);
            if name.contains("__") || stream_pin(name) {
                fixed.push(Cow::Borrowed(name));
            }
        }
        // A generated bus may own a child prefix even when the original
        // header or graph omits the port.
        let mut check_buses = false;
        for name in instances {
            self.reserve_axi(name);
            check_buses |= name.starts_with(tapa_protocol::M_AXI_PREFIX.trim_end_matches('_'));
        }
        if check_buses {
            let rings = task
                .ports
                .iter()
                .filter_map(|p| p.ring.as_ref().map(|_| &p.name));
            let buses = connections
                .keys()
                .chain(rings)
                .map(|name| Cow::Owned(m_axi::wire_prefix(name)));
            fixed.extend(buses.filter_map(child_overlap));
        }
        let fifos = task.fifos.keys().map(|name| rtl_array_name(name));
        fixed.extend(fifos.filter_map(child_overlap));
        let children = instances.iter().map(String::as_str);
        let names = fixed.iter().map(AsRef::as_ref).chain(children.clone());
        // A pin, child or local queue can own part of `<base>_<channel>__<pin>`.
        self.reserved_bridges = names
            .filter_map(|name| name.rsplit_once("__").map(|(base, _)| base))
            .chain(children)
            .filter_map(async_mmap::bridge_owner)
            .map(sanitize_array_name)
            .collect();

        fixed
    }
}

/// Probe all active pins with one buffer. Every complete side includes
/// its data wire, so only that wire needs to survive for peer checks.
fn channel_wires(
    (wire, peers): &mut (String, Vec<String>),
    base: &str,
    (shape, split): (Option<tapa_ir::FrameChannel>, bool),
    external: Option<bool>,
    hls: Option<&ModulePorts<'_>>,
    pins: &HashSet<&str>,
    claimed: &HashMap<String, &str>,
) -> bool {
    let mut occupied = false;
    peers.clear();
    let mut test = |parts: &[&str], data: bool, public: Option<&ModulePorts<'_>>| {
        let peer = data && (shape.is_some() || !claimed.is_empty());
        if !peer && pins.is_empty() {
            return;
        }
        wire.clear();
        wire.extend(parts.iter().copied());
        if public.is_none_or(|s| s.pin(wire).is_none()) {
            occupied |= pins.contains(wire.as_str());
            // Only frames reserve names. Ordinary queues need to retain
            // a name only when a frame has already claimed it.
            if peer && (shape.is_some() || claimed.contains_key(wire)) {
                peers.push(wire.clone());
            }
        }
    };
    let halves = LazyCell::new(|| tapa_ir::frame_channel_half_instance_names(base));
    let views = shape.map_or([false; 2], |f| [f.producer_view, f.consumer_view]);
    for (view, writes) in views.into_iter().zip([true, false]) {
        // PLIO adapters need an element side even on views. Only the
        // external side can be supplied by existing HLS pins.
        if external.map_or(!view || split, |out| out == writes || shape.is_some()) {
            let public = hls.filter(|_| external == Some(writes));
            for pin in stream_ports(writes) {
                test(&[base, pin.suffix], pin.is_data, public);
            }
        }
        if view {
            let data = [true, false].map(|out| stream_ports(out)[0].suffix);
            for &(suffix, ..) in frame_signals(writes) {
                let token = data.iter().any(|s| suffix.ends_with(s));
                test(&frames::frame_wire(base, writes, suffix), token, None);
            }
            if split {
                let half = &halves[usize::from(!writes)];
                for pin in stream_ports(!writes) {
                    test(&[half, pin.suffix], pin.is_data, None);
                }
            }
        }
    }
    occupied
}

impl Streams<'_> {
    fn local(&self, fifo: &FifoBindings<'_>) -> bool {
        fifo.definition.depth.is_some() || self.top && fifo.port.is_some_and(|p| p.ring.is_some())
    }

    /// Frame groups claim token and copy streams before the element queues.
    /// A ring on an AI Engine graph has only the data and count PLIOs.
    fn channels<'a>(
        &'a self,
        task: &'a Task,
        rings: bool,
    ) -> impl Iterator<Item = (&'a str, Option<tapa_ir::FrameChannel>, Option<bool>)> {
        let bindings = self.bindings.iter();
        let views = bindings.clone().filter(|(_, f)| f.frame.is_some());
        let plain = bindings.filter(|(_, f)| f.frame.is_none());
        let channels = views.chain(plain).filter_map(|(&name, fifo)| {
            let external = if self.local(fifo) {
                None
            } else {
                Some(fifo.port.filter(|_| self.top)?.cat.is_output_stream())
            };
            Some((name, fifo.frame, external))
        });
        let plios = task
            .ports
            .iter()
            .filter(move |p| {
                rings && p.aie_plio.is_some() && !self.bindings.contains_key(p.name.as_str())
            })
            .map(|p| (p.name.as_str(), None, Some(p.cat.is_output_stream())));
        channels.chain(plios)
    }
}

fn wire_prefixes(
    task: &Task,
    source: Option<&ModulePorts<'_>>,
    connections: &BTreeMap<String, MMapConnection>,
    bases: Vec<String>,
    streams: &Streams<'_>,
    rings: Vec<tapa_ir::Ring>,
) -> WirePrefixes {
    let mut wires = WirePrefixes::default();
    let has_rings = !rings.is_empty();
    let mut channels = streams.channels(task, has_rings).peekable();
    let generated = channels.peek().is_some();
    let frames = channels.peek().is_some_and(|(_, f, _)| f.is_some());
    let stream_pin = |name: &str| {
        generated && stream_claim(name, frames, streams.axis)
            || has_rings && name.ends_with("_drained")
    };
    let module = source.map(|s| s.module);
    let mut fixed = wires.fixed_names(task, module, connections, &bases, stream_pin);
    let hls = source.filter(|_| !streams.axis);
    let children = bases.iter().map(String::as_str);
    let names = fixed.iter().map(AsRef::as_ref).chain(children.clone());
    let fresh = |stem| tapa_ir::port::private_prefix(stem, names.clone());
    wires.control = fresh("__tapa_control_");
    wires.axi = fresh("__tapa_axi_");
    let locals = streams.bindings.iter().filter(|(_, f)| streams.local(f));
    let stems = locals.map(|(name, _)| rtl_array_name(name));
    let queued = LazyCell::new(|| stems.collect::<HashSet<_>>());
    let reserved = names.clone().filter(|name| stream_pin(name));
    let pins = LazyCell::new(|| reserved.collect::<HashSet<_>>());
    let instances = LazyCell::new(|| children.collect::<HashSet<_>>());
    let internal = LazyCell::new(|| fresh("__tapa_fifo_"));
    let projected = LazyCell::new(|| fresh("__tapa_plio_"));
    let crossings = streams.crossings.as_ref().ok();
    for ring in rings {
        let drained = (!ring.input).then(|| {
            let mut name = format!("{}_drained", rtl_array_name(&ring.port));
            if pins.contains(name.as_str()) {
                name.insert_str(0, &internal);
            }
            name
        });
        wires.rings.push(rings::RingPins { ring, drained });
    }
    let mut scratch = (String::new(), Vec::new());
    let mut claimed = HashMap::<String, &str>::new();
    let isolated = LazyCell::new(|| fresh("__tapa_channel_"));
    for (index, (name, frame, external)) in channels.enumerate() {
        let local = external.is_none();
        if local && !frames && pins.is_empty() {
            continue;
        }
        let pin = &*rtl_array_name(name);
        let displaced = !local
            && (queued.contains(pin)
                || !streams.axis
                    && frame.is_some()
                    && instances.contains(format!("{pin}_fifo").as_str()));
        let mut adapter = (!local && streams.axis).then(|| format!("{AXIS_ADAPTER}{pin}"));
        let occupied = adapter.as_deref().is_some_and(|a| pins.contains(a));
        let view = (frame, crossings.is_some_and(|c| c.contains_key(name)));
        let mut project =
            |base: &str| channel_wires(&mut scratch, base, view, external, hls, &pins, &claimed);
        // A relocated stream still needs its group checked against other frames.
        let mut private = (occupied || displaced || project(pin)).then(|| {
            let prefix = if local { &*internal } else { &*projected };
            let stream = format!("{prefix}{pin}");
            if frames {
                project(&stream);
            }
            stream
        });
        // Equal queue stems still go through the storage instance check.
        let (_, group) = &mut scratch;
        let mut owners = group.iter().filter_map(|wire| claimed.get(wire));
        if owners.any(|peer| rtl_array_name(peer) != pin) {
            // A peer may already have moved to the same private prefix.
            private = Some(format!("{}{index}_{pin}", *isolated));
        } else if frame.is_some() {
            claimed.extend(group.drain(..).map(|wire| (wire, name)));
        }
        if let Some(stream) = private {
            if occupied {
                adapter = Some(format!("{stream}_axis"));
            }
            let route = PrivateStream {
                storage: displaced || adapter.is_some(),
                stream,
                adapter,
            };
            wires.streams.insert(name.to_owned(), route);
        }
    }
    let child = fresh("__tapa_child_");
    fixed.extend(wires.streams.values().map(|p| Cow::from(&p.stream)));
    if wires.child_conflict(bases, &fixed) {
        wires.child = child;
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
    let (mut wires, streams) = plan_children(interfaces, name, &connections, views)?;
    for conn in connections.values() {
        m_axi::validate_mmap_connection(conn)?;
    }
    let source = interfaces.get(name);
    let catalog;
    let pipelines = match interfaces.floorplan {
        Some(floorplan) if top => {
            catalog = interfaces.catalog_direct_interfaces(name, &connections)?;
            AxiPipeline::plan(&catalog, floorplan, &wires.axi, source)?
        }
        _ => Vec::new(),
    };
    let distributed = if top {
        DistributedControlPlan::from_floorplan(interfaces, &wires)?
    } else {
        None
    };
    let mut parent = if let Some(source) = source {
        wires.lower_masters(&mut connections, source);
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
    let mut pins = parent.as_mut().map(MutableModule::declarations);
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
