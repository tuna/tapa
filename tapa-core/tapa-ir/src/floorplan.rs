//! The floorplan contract: the plain-data result the `tapa floorplan` planner
//! writes into [`WorkState`](crate::WorkState) and codegen reads back.
//!
//! `tapa-floorplan` (the planner) and `tapa-codegen` (the consumer) never
//! depend on each other; they meet only here, through these contract
//! types — serde records plus the shared [`Coor`] region-tag geometry.
//! The planner assigns every flattened instance to a physical grid *region*
//! and records how each cross-region channel is pipelined; codegen turns
//! those stream records into Head/Body/Tail handshake pipelines and pblock
//! constraints.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use strum::{EnumString, IntoStaticStr};

use crate::connectivity::MemoryBank;
use crate::error::WireText;
use crate::interconnect::EndpointRole;
use crate::port::rtl_identifier;
use crate::transforms::{FlatProjection, TaskOccurrence};

/// Physical storage depth used for a shallow FIFO while floorplanning.
///
/// A shallow co-located FIFO uses an almost-full Tail with one cycle of
/// registered ready feedback. Allocate one grace entry and four safety
/// entries beyond the requested depth. Deeper FIFOs retain their depth.
#[must_use]
pub const fn floorplanned_fifo_storage_depth(logical_depth: u32) -> u32 {
    if logical_depth <= 64 {
        logical_depth + 5
    } else {
        logical_depth
    }
}

/// Resource counts for the five classes TAPA floorplans on.
///
/// One count model with one spelling: the device tables, the floorplan
/// result, and the [`Task::self_area`](crate::Task::self_area) /
/// [`Task::total_area`](crate::Task::total_area) annotations all serialize
/// as these five fields. They are exactly the resources the HLS and
/// utilization report readers produce. A resource absent from a document is
/// zero of that resource; a value that is not a count fails to parse rather
/// than silently becoming zero.
///
/// Fields are stored in struct order `lut, ff, bram_18k, dsp, uram`; the
/// upstream `RESOURCES` iteration order is `FF, LUT, BRAM_18K, DSP, URAM`,
/// which consumers reproduce where solver parity matters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Area {
    pub lut: u64,
    pub ff: u64,
    pub bram_18k: u64,
    pub dsp: u64,
    pub uram: u64,
}

impl Area {
    /// Component-wise sum, refusing to wrap.
    ///
    /// Returns `None` on overflow so callers can name the object whose
    /// aggregate blew up.
    #[must_use]
    pub fn checked_add(self, other: Self) -> Option<Self> {
        self.checked_add_scaled(other, 1)
    }

    /// Component-wise difference, refusing to wrap.
    ///
    /// Returns `None` when `other` exceeds `self` in any resource, so callers
    /// can name the accounting invariant that broke.
    #[must_use]
    pub fn checked_sub(self, other: Self) -> Option<Self> {
        self.checked_combine(other, u64::checked_sub)
    }

    /// Add `count` instances' worth of `other`, refusing to wrap.
    ///
    /// Returns `None` on overflow so callers can name the task whose
    /// aggregate blew up.
    #[must_use]
    pub fn checked_add_scaled(self, other: Self, count: u64) -> Option<Self> {
        self.checked_combine(other, |a, b| a.checked_add(b.checked_mul(count)?))
    }

    fn checked_combine(
        self,
        other: Self,
        combine: impl Fn(u64, u64) -> Option<u64>,
    ) -> Option<Self> {
        Self::try_from_amounts(|r| combine(r.amount(&self), r.amount(&other)).ok_or(())).ok()
    }

    /// Build an area by asking `amount` for each resource class.
    pub fn from_amounts(mut amount: impl FnMut(Resource) -> u64) -> Self {
        let Ok(area) = Self::try_from_amounts::<Infallible>(|r| Ok(amount(r)));
        area
    }

    /// [`Area::from_amounts`] for a fallible source, such as a report whose
    /// counts are text that may not parse.
    pub fn try_from_amounts<E>(
        mut amount: impl FnMut(Resource) -> Result<u64, E>,
    ) -> Result<Self, E> {
        Ok(Self {
            lut: amount(Resource::Lut)?,
            ff: amount(Resource::Ff)?,
            bram_18k: amount(Resource::Bram18k)?,
            dsp: amount(Resource::Dsp)?,
            uram: amount(Resource::Uram)?,
        })
    }
}

/// The five FPGA resource classes, in solver iteration order
/// (`FF, LUT, BRAM_18K, DSP, URAM`).
///
/// This is the single naming and iteration authority for the classes an
/// [`Area`] counts: HLS report parsing, the floorplan ILP, and the published
/// synthesis report use uppercase names. Device tables use lowercase.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, IntoStaticStr, EnumString, Serialize,
)]
#[strum(serialize_all = "lowercase")]
#[serde(into = "&'static str")]
pub enum Resource {
    Ff,
    Lut,
    #[strum(serialize = "bram_18k")]
    Bram18k,
    Dsp,
    Uram,
}

impl<'de> Deserialize<'de> for Resource {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let WireText(name) = WireText::deserialize(de)?;
        name.parse().map_err(|_| {
            serde::de::Error::invalid_value(
                serde::de::Unexpected::Str(&name),
                &"a planned resource name: lut, ff, dsp, bram_18k, uram",
            )
        })
    }
}

impl Resource {
    /// All five classes, for iterating capacity constraints.
    pub const ALL: [Self; 5] = [Self::Ff, Self::Lut, Self::Bram18k, Self::Dsp, Self::Uram];

    /// This class's amount within an [`Area`].
    #[must_use]
    pub fn amount(self, area: &Area) -> u64 {
        match self {
            Self::Ff => area.ff,
            Self::Lut => area.lut,
            Self::Bram18k => area.bram_18k,
            Self::Dsp => area.dsp,
            Self::Uram => area.uram,
        }
    }

    /// The uppercase annotation-key name of this class.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Ff => "FF",
            Self::Lut => "LUT",
            Self::Bram18k => "BRAM_18K",
            Self::Dsp => "DSP",
            Self::Uram => "URAM",
        }
    }

    /// Whether this class is fine-grained logic rather than a hard block.
    ///
    /// The two groups are budgeted separately: logic absorbs pipeline
    /// registers, hard blocks do not.
    #[must_use]
    pub fn is_logic(self) -> bool {
        matches!(self, Self::Ff | Self::Lut)
    }
}

/// An inclusive integer rectangle of grid slots: the region spanning
/// `[dl_x, ur_x] × [dl_y, ur_y]`. A single slot is `dl == ur`.
///
/// [`fmt::Display`] emits the `SLOT_X{dl_x}Y{dl_y}_TO_SLOT_X{ur_x}Y{ur_y}` tag used
/// by [`FloorplanResult::regions`] and pblock names. [`PipelineRoute`] uses
/// [`slot_tag`] for each atomic coordinate and decodes the tags on input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Coor {
    pub dl_x: u32,
    pub dl_y: u32,
    pub ur_x: u32,
    pub ur_y: u32,
}

impl fmt::Display for Coor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}_TO_{}",
            SlotTag((self.dl_x, self.dl_y)),
            SlotTag((self.ur_x, self.ur_y))
        )
    }
}

impl Serialize for Coor {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Coor {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let WireText(name) = WireText::deserialize(de)?;
        Self::from_region_or_slot_name(&name)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid region `{name}`")))
    }
}

impl Coor {
    /// The one-slot region at grid `(x, y)`.
    #[must_use]
    pub fn slot(x: u32, y: u32) -> Self {
        Self::span(x, y, x, y)
    }

    /// The region spanning `(dl_x, dl_y)` to `(ur_x, ur_y)` inclusive.
    #[must_use]
    pub fn span(dl_x: u32, dl_y: u32, ur_x: u32, ur_y: u32) -> Self {
        Self {
            dl_x,
            dl_y,
            ur_x,
            ur_y,
        }
    }

    /// Slot count along x (inclusive).
    #[must_use]
    pub fn width(&self) -> u64 {
        u64::from(self.ur_x.saturating_sub(self.dl_x)) + 1
    }

    /// Slot count along y (inclusive).
    #[must_use]
    pub fn height(&self) -> u64 {
        u64::from(self.ur_y.saturating_sub(self.dl_y)) + 1
    }

    // Overlapping axes give an inclusive interval. On a separated
    // axis the bounds are reversed and their difference is the gap.
    fn common_bounds(self, other: Self) -> Self {
        Self::span(
            self.dl_x.max(other.dl_x),
            self.dl_y.max(other.dl_y),
            self.ur_x.min(other.ur_x),
            self.ur_y.min(other.ur_y),
        )
    }

    // A controller occupies one slot inside both constraints.
    fn intersection(self, other: Self) -> Option<Self> {
        let shared = self.common_bounds(other);
        (shared.dl_x <= shared.ur_x && shared.dl_y <= shared.ur_y).then_some(shared)
    }

    /// Minimum number of grid hops between two rectangles. Overlap gives
    /// zero, a shared edge gives one and diagonal contact gives two.
    /// At distance one, `self.ur_x < other.dl_x` places self to the west.
    #[must_use]
    pub fn distance(self, other: Self) -> u64 {
        let bounds = self.common_bounds(other);
        u64::from(bounds.dl_x.saturating_sub(bounds.ur_x))
            + u64::from(bounds.dl_y.saturating_sub(bounds.ur_y))
    }

    /// `self` is contained within `other` (inclusive).
    #[must_use]
    pub fn is_inside(&self, other: &Self) -> bool {
        self.dl_x >= other.dl_x
            && self.dl_y >= other.dl_y
            && self.ur_x <= other.ur_x
            && self.ur_y <= other.ur_y
    }

    /// Visit atomic grid cells in row-major order without allocating a grid.
    pub fn slot_coors(self) -> impl Iterator<Item = (u32, u32)> {
        (self.dl_y..=self.ur_y).flat_map(move |y| (self.dl_x..=self.ur_x).map(move |x| (x, y)))
    }

    /// The one slot covered by a placement, if it is atomic.
    #[must_use]
    pub fn atomic_slot(self) -> Option<Slot> {
        (self.dl_x == self.ur_x && self.dl_y == self.ur_y).then_some((self.dl_x, self.dl_y))
    }

    /// Parse a rectangle tag produced by [`fmt::Display`].
    ///
    /// Reversed ranges (`dl > ur` on either axis) are rejected rather than
    /// silently reinterpreted as their down-left slot.
    #[must_use]
    pub fn from_region_name(name: &str) -> Option<Self> {
        let (lhs, rhs) = name.split_once("_TO_")?;
        let (dl_x, dl_y) = parse_slot_tag(lhs)?;
        let (ur_x, ur_y) = parse_slot_tag(rhs)?;
        if dl_x > ur_x || dl_y > ur_y {
            return None;
        }
        Some(Self::span(dl_x, dl_y, ur_x, ur_y))
    }

    /// Parse a bare single-slot tag `SLOT_X{x}Y{y}` into a [`Coor`].
    #[must_use]
    pub fn from_slot_name(name: &str) -> Option<Self> {
        let (x, y) = parse_slot_tag(name)?;
        Some(Self::slot(x, y))
    }

    /// Parse either a region tag ([`from_region_name`](Coor::from_region_name))
    /// or a bare single-slot tag `SLOT_X{x}Y{y}` into a [`Coor`].
    #[must_use]
    pub fn from_region_or_slot_name(name: &str) -> Option<Self> {
        Self::from_region_name(name).or_else(|| Self::from_slot_name(name))
    }
}

/// Parse a single-slot tag `SLOT_X{x}Y{y}` into its grid coordinates.
fn parse_slot_tag(tag: &str) -> Option<(u32, u32)> {
    let rest = tag.strip_prefix("SLOT_X")?;
    let (x, y) = rest.split_once('Y')?;
    Some((x.parse().ok()?, y.parse().ok()?))
}

/// Child-side identity of an M-AXI interface routed to external memory.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AxiEndpoint {
    /// Canonical flattened child instance name.
    pub instance: String,
    /// M-AXI port name on the child instance.
    pub port: String,
    /// Corresponding top-level kernel port.
    pub top_port: String,
}

impl fmt::Display for AxiEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "direct M-AXI endpoint `{}.{}` (top port `{}`)",
            self.instance, self.port, self.top_port
        )
    }
}

/// One independently pipelined AXI protocol channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AxiChannel {
    ReadAddress,
    ReadData,
    WriteAddress,
    WriteData,
    WriteResponse,
}

impl AxiChannel {
    pub const READ: [Self; 2] = [Self::ReadAddress, Self::ReadData];
    pub const WRITE: [Self; 3] = [Self::WriteAddress, Self::WriteData, Self::WriteResponse];

    /// FIFO and physical routing order.
    pub fn all() -> impl Iterator<Item = Self> {
        Self::READ.into_iter().chain(Self::WRITE)
    }

    /// Master pins in RTL declaration order.
    #[must_use]
    pub const fn info(self) -> &'static tapa_protocol::AxiChannelInfo {
        match self {
            Self::ReadAddress => &tapa_protocol::AXI_AR,
            Self::ReadData => &tapa_protocol::AXI_R,
            Self::WriteAddress => &tapa_protocol::AXI_AW,
            Self::WriteData => &tapa_protocol::AXI_W,
            Self::WriteResponse => &tapa_protocol::AXI_B,
        }
    }

    /// Whether the payload and VALID travel from the task to the memory
    /// terminal. READY always travels in the opposite direction.
    #[must_use]
    pub const fn flows_to_memory(self) -> bool {
        matches!(self.info().direction, tapa_protocol::PortDir::Output)
    }

    /// Stable short name used in generated AXI pipeline hierarchy.
    #[must_use]
    pub const fn rtl_name(self) -> &'static str {
        self.info().rtl_name
    }

    /// Pipeline instance of this channel on a resolved physical memory bus.
    #[must_use]
    pub fn pipeline_instance_name(self, bus: &str) -> String {
        pipeline_name("__tapa_axi_", bus, self.rtl_name())
    }
}

/// Deterministic generated instance name for an async-mmap-to-AXI bridge.
///
/// The name is derived from the external top port rather than an internal
/// signal prefix, so inserting an AXI pipeline does not change RTL hierarchy.
#[must_use]
pub fn async_mmap_bridge_instance_name(top_port: &str) -> String {
    [rtl_identifier(top_port).as_ref(), "__m_axi"].concat()
}

/// Local storage and the crossing copy pipeline share this suffix.
pub const FIFO_SUFFIX: &str = "_fifo";
pub(crate) const FRAME_BANK_SUFFIXES: [&str; 2] = ["_send", "_recv"];

/// Physical cell of a queue, shared channel, or one of its split banks.
#[must_use]
pub fn stream_instance_name(base: &str, bank: Option<EndpointRole>) -> String {
    let mut name = String::with_capacity(base.len() + FIFO_SUFFIX.len());
    write_stream_instance(&mut name, base, bank);
    name
}

pub(crate) fn write_stream_instance(dst: &mut String, base: &str, bank: Option<EndpointRole>) {
    crate::port::write_array_name(dst, base);
    let [send, recv] = FRAME_BANK_SUFFIXES;
    dst.push_str(bank.map_or(FIFO_SUFFIX, |role| role.select(send, recv)));
}

/// Deterministic generated instance names of both halves of a frame
/// channel split across floorplan slots, producer first.
#[must_use]
pub fn frame_channel_half_instance_names(fifo: &str) -> [String; 2] {
    [EndpointRole::Producer, EndpointRole::Consumer]
        .map(|end| stream_instance_name(fifo, Some(end)))
}

/// Deterministic generated instance name for the global task controller.
#[must_use]
pub const fn global_controller_instance_name() -> &'static str {
    "__tapa_global_controller"
}

/// Deterministic generated instance name for a nested upper scope's controller.
#[must_use]
pub fn scope_controller_instance_name(scope: &str) -> String {
    ["__tapa_control_scope_", &rtl_identifier(scope)].concat()
}

/// Deterministic generated instance name for a flattened task's local
/// controller.
#[must_use]
pub fn local_controller_instance_name(instance: &str) -> String {
    ["__tapa_local_controller_", &rtl_identifier(instance)].concat()
}

/// AXI halves enabled on a FIFO-to-AXI bridge after tie-off analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AxiDirections {
    pub read: bool,
    pub write: bool,
}

impl AxiDirections {
    #[must_use]
    pub fn enabled(self, channel: AxiChannel) -> bool {
        if AxiChannel::READ.contains(&channel) {
            self.read
        } else {
            self.write
        }
    }
}

/// One compact M-AXI bus. Physical widths include VALID and READY.
/// A bridge can prune a whole read or write group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AxiBus {
    pub endpoint: AxiEndpoint,
    widths: [u32; 5],
    data_width: u32,
    id_width: u32,
    bridge_instance: Option<String>,
}

impl AxiBus {
    /// Derive all five physical channel widths from a complete compact master.
    pub fn compact(endpoint: AxiEndpoint, data_width: u32, id_width: u32) -> Result<Self, String> {
        if id_width == 0 || data_width == 0 || !data_width.is_multiple_of(8) {
            return Err(format!(
                "invalid M-AXI data/ID widths {data_width}/{id_width}"
            ));
        }
        let mut widths = [0; 5];
        for channel in AxiChannel::all() {
            widths[channel as usize] = channel
                .info()
                .compact_width(data_width, tapa_protocol::AXI_ADDR_WIDTH, id_width)
                .ok_or_else(|| {
                    let name = channel.rtl_name().to_ascii_uppercase();
                    format!("a channel width exceeding u32 on {name}")
                })?;
        }
        Ok(Self {
            endpoint,
            widths,
            data_width,
            id_width,
            bridge_instance: None,
        })
    }

    /// A direct FIFO bridge moves one element per beat, carries no
    /// crossbar routing bits and may disable either AXI direction.
    pub fn bridge(
        endpoint: AxiEndpoint,
        element_width: u32,
        active: AxiDirections,
        base: &str,
    ) -> Result<Self, String> {
        crate::ArgCategory::AsyncMmap.check_async_mmap_width(
            &endpoint.instance,
            &endpoint.port,
            element_width,
        )?;
        let mut bus = Self::compact(endpoint, element_width, tapa_protocol::AXI_ID_WIDTH)?;
        for channel in AxiChannel::all().filter(|&c| !active.enabled(c)) {
            bus.widths[channel as usize] = 0;
        }
        bus.bridge_instance = Some(async_mmap_bridge_instance_name(base));
        Ok(bus)
    }

    #[must_use]
    pub fn bridge_instance(&self) -> Option<&str> {
        self.bridge_instance.as_deref()
    }

    #[must_use]
    pub const fn data_width(&self) -> u32 {
        self.data_width
    }

    #[must_use]
    pub const fn id_width(&self) -> u32 {
        self.id_width
    }

    #[must_use]
    pub const fn physical_width(&self, channel: AxiChannel) -> u32 {
        self.widths[channel as usize]
    }

    /// Include pruned bridge channels with width zero, in routing order.
    pub fn channels(&self) -> impl Iterator<Item = (AxiChannel, u32)> + '_ {
        AxiChannel::all().map(move |channel| (channel, self.physical_width(channel)))
    }

    /// Only channels present in the placement and routing graph.
    pub fn enabled_channels(&self) -> impl Iterator<Item = (AxiChannel, u32)> + '_ {
        self.channels().filter(|(_, width)| *width != 0)
    }
}

/// A distributed-control bundle with uniform routing semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlChannel {
    /// Start/release, scalar arguments, and mmap offsets sent to a child.
    Launch,
    /// Reset distribution, which requires reset-specific pipeline semantics.
    Reset,
    /// Completion returned from a child to the global controller.
    Completion,
}

impl ControlChannel {
    /// All control channels in placement order.
    pub const ALL: [Self; 3] = [Self::Launch, Self::Reset, Self::Completion];

    /// Source, destination and bit count for a pair of vertices, slots or RTL signals.
    /// The Launch width includes the invocation header and all payload fields.
    #[must_use]
    pub fn connection<T>(self, global: T, child: T, launch_width: u32) -> (T, T, u32) {
        match self {
            Self::Launch => (global, child, launch_width),
            Self::Reset => (global, child, 1),
            Self::Completion => (child, global, 1),
        }
    }

    /// Stable short name used in generated control-pipeline hierarchy.
    #[must_use]
    pub const fn rtl_name(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Reset => "reset",
            Self::Completion => "completion",
        }
    }
}

/// Deterministic generated instance name for one flattened task's control
/// pipeline.
#[must_use]
pub fn control_pipeline_instance_name(instance: &str, channel: ControlChannel) -> String {
    pipeline_name("__tapa_control_", instance, channel.rtl_name())
}

fn pipeline_name(prefix: &str, owner: &str, channel: &str) -> String {
    [prefix, &rtl_identifier(owner), "_", channel].concat()
}

/// Identity of one channel carried by a [`PipelineRoute`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RoutedChannel {
    /// One internal `tapa::stream`, identified by its flattened FIFO name.
    Stream { fifo: String },
    /// One AXI protocol channel between a child endpoint and a memory bank.
    Axi {
        endpoint: AxiEndpoint,
        bank: MemoryBank,
        #[serde(deserialize_with = "crate::error::label")]
        channel: AxiChannel,
    },
    /// One control bundle associated with a flattened child instance.
    Control {
        instance: String,
        #[serde(deserialize_with = "crate::error::label")]
        channel: ControlChannel,
    },
}

/// One physical grid location, in (column, row) order.
pub type Slot = (u32, u32);

/// The short tag carried by a route step in the work state.
#[must_use]
pub fn slot_tag(slot: Slot) -> String {
    SlotTag(slot).to_string()
}

struct SlotTag(Slot);

impl fmt::Display for SlotTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (x, y) = self.0;
        write!(f, "SLOT_X{x}Y{y}")
    }
}

impl Serialize for SlotTag {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for SlotTag {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let WireText(name) = WireText::deserialize(de)?;
        Coor::from_region_or_slot_name(&name)
            .and_then(Coor::atomic_slot)
            .map(Self)
            .ok_or_else(|| serde::de::Error::custom(format!("invalid slot `{name}`")))
    }
}

fn write_path<S: Serializer>(path: &[Slot], serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_seq(path.iter().copied().map(SlotTag))
}

fn read_path<'de, D: Deserializer<'de>>(de: D) -> Result<Vec<Slot>, D::Error> {
    let path = Vec::<SlotTag>::deserialize(de)?;
    Ok(path.into_iter().map(|tag| tag.0).collect())
}

// Usage is per slot. Keep the rectangle spelling on disk and reject
// repeated keys even when two spellings designate the same coordinate.
fn write_usage<S: Serializer>(
    usage: &BTreeMap<Slot, Area>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_map(usage.iter().map(|(&(x, y), area)| (Coor::slot(x, y), area)))
}

fn read_usage<'de, D: Deserializer<'de>>(de: D) -> Result<BTreeMap<Slot, Area>, D::Error> {
    de.deserialize_map(crate::error::UniqueMap {
        expected: "per-slot resource usage",
        entries: BTreeMap::new(),
        key: |region: Coor| {
            region
                .atomic_slot()
                .ok_or_else(|| format!("usage key `{region}` is not an atomic slot"))
        },
        duplicate: |&(x, y)| format!("duplicate usage for `{}`", Coor::slot(x, y)),
    })
}

/// Physical route and register placement for one typed channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineRoute {
    /// Channel-specific identity; unrelated identities cannot be combined.
    pub channel: RoutedChannel,
    /// The slot path the channel takes, head to tail, e.g.
    /// `["SLOT_X0Y0", "SLOT_X0Y1"]`.
    #[serde(serialize_with = "write_path", deserialize_with = "read_path")]
    pub route: Vec<Slot>,
    /// How registers are distributed across the route's hops.
    #[serde(deserialize_with = "crate::error::label")]
    pub scheme: PipelineScheme,
    /// Ordered per-Body-cell slot assignment (one entry per Body cell).
    #[serde(serialize_with = "write_path", deserialize_with = "read_path")]
    pub reg_regions: Vec<Slot>,
}

/// Logical FIFO depth of every routed AXI channel. Both the resource
/// estimate and the generated handshake pipeline use this depth.
pub const AXI_PIPELINE_DEPTH: u32 = 2;

/// Physical storage in a `tapa_hs_pipeline` Tail. The registered ready path
/// needs two entries per Body, two for the ends, and four safety entries.
#[must_use]
pub fn handshake_tail_depth(logical_depth: u32, body_level: u32) -> Option<u32> {
    body_level
        .checked_mul(2)?
        .checked_add(6)?
        .checked_add(logical_depth)
}

/// How pipeline registers are distributed across a route's hops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineScheme {
    /// One register per intermediate slot.
    Single,
    /// Two registers per hop.
    Double,
    /// Horizontal hops behave like `Single` (one register per intermediate
    /// slot); each vertical (SLR) hop adds one register in each of its two
    /// endpoint slots, i.e. two per vertical hop.
    SingleHDoubleV,
}

/// The planner's output for one design: where every instance lands and how
/// every cross-region channel is pipelined.
///
/// Stored in [`WorkState`](crate::WorkState) so it is resumable and
/// inspectable in `tapa.json`; read by codegen and by XDC emission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FloorplanResult {
    /// Resolved device key, e.g. `"u280"`.
    pub device: String,
    /// Floorplan grid as `(cols, rows)`.
    pub grid: (u32, u32),
    /// Flattened instance canonical name → physical region, serialized as e.g.
    /// `"SLOT_X0Y0_TO_SLOT_X1Y0"`.
    ///
    /// A stream that also appears in [`routes`](Self::routes) is *split* across
    /// that route: its entry here names only where its Tail storage lives, and
    /// `routes` is authoritative for where each Head/Body/Tail stage goes. Do
    /// not read a routed stream's entry as the placement of the whole channel.
    #[serde(deserialize_with = "crate::error::named_map")]
    pub regions: BTreeMap<String, Coor>,
    /// One entry per pipelined channel.
    pub routes: Vec<PipelineRoute>,
    /// Achieved per-slot resource usage, including generated stream pipeline
    /// storage and registers, keyed by slot for reporting and DRCs.
    #[serde(serialize_with = "write_usage", deserialize_with = "read_usage")]
    pub slot_usage: BTreeMap<Slot, Area>,
}

/// Checked paths grouped by stream, control endpoint and memory interface.
#[derive(Debug)]
pub struct RoutedFloorplan<'a> {
    /// Known placements of instances and FIFO Tails.
    pub regions: &'a BTreeMap<String, Coor>,
    /// One path per crossing FIFO.
    pub streams: BTreeMap<&'a str, &'a PipelineRoute>,
    /// Longest reset plus completion or data path, in cycles.
    pub flush_cycles: u32,
    /// Paths indexed by child and [`ControlChannel`].
    pub controls: BTreeMap<&'a str, [Option<&'a PipelineRoute>; ControlChannel::ALL.len()]>,
    /// The fabric bank and channel paths indexed by [`AxiChannel`].
    pub buses: BTreeMap<&'a AxiEndpoint, (MemoryBank, [Option<&'a PipelineRoute>; 5])>,
    /// One slot per routed fabric bank across all interfaces.
    pub terminals: BTreeMap<MemoryBank, Slot>,
}

impl fmt::Display for RoutedChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stream { fifo } => write!(f, "stream `{fifo}`"),
            Self::Axi {
                endpoint, channel, ..
            } => write!(f, "{endpoint} {channel:?}"),
            Self::Control { instance, channel } => write!(f, "child `{instance}` {channel:?}"),
        }
    }
}

// Only declared placements require other routes. Each path nevertheless
// pins an endpoint to one slot, even in a larger or missing placement.
type Pin = Cell<Option<Coor>>;
type Children<'a> = BTreeMap<Cow<'a, str>, (Pin, bool, Option<&'a crate::TaskInstance>)>;

impl PipelineRoute {
    /// XDC assigns one register region to each emitted Body cell.
    #[must_use]
    pub fn body_level(&self) -> Option<u32> {
        u32::try_from(self.reg_regions.len()).ok()
    }

    fn check_ends(&self, ends: [(&str, Option<&Pin>); 2]) -> Result<(), String> {
        let [head, .., tail] = self.route.as_slice() else {
            unreachable!("checked path")
        };
        for ((role, region), &(x, y)) in ends.into_iter().zip([head, tail]) {
            let Some(region) = region else {
                continue;
            };
            let pin = Coor::slot(x, y);
            if let Some(r) = region.replace(Some(pin)).filter(|r| !pin.is_inside(r)) {
                return Err(format!(
                    "{} route conflicts with {role} placement `{r}` (inconsistent direction or slot `{}`)",
                    self.channel, SlotTag((x, y))
                ));
            }
        }
        Ok(())
    }

    /// A crossing adds a Head and Tail even when it has no Body cells.
    /// The planner lists Body slots in path order, including repetitions.
    /// Other saved plans require membership only.
    fn checked_latency(&self) -> Result<u32, String> {
        let name = &self.channel;
        let [source, .., destination] = self.route.as_slice() else {
            return Err(format!("{name} route must cross at least two slots"));
        };
        if source == destination {
            return Err(format!(
                "{name} has a route despite co-located endpoints (both endpoints are in {})",
                SlotTag(*source)
            ));
        }
        let latency = self
            .body_level()
            .and_then(|body| body.checked_add(2))
            .ok_or_else(|| format!("{name} pipeline latency exceeds u32"))?;
        let mut pending = self.reg_regions.iter().peekable();
        for slot in &self.route {
            while pending.next_if_eq(&slot).is_some() {}
            if pending.peek().is_none() {
                return Ok(latency);
            }
        }
        let slots: std::collections::HashSet<_> = self.route.iter().collect();
        if let Some(&region) = pending.find(|region| !slots.contains(region)) {
            return Err(format!(
                "{name} Body region `{}` is not on its route",
                SlotTag(region)
            ));
        }
        Ok(latency)
    }
}

impl FloorplanResult {
    /// All physical regions referenced in the plan, including individual
    /// slots used for resource accounting and pipeline stages. May repeat.
    pub fn referenced_regions(&self) -> impl Iterator<Item = Coor> + '_ {
        let paths = self
            .routes
            .iter()
            .flat_map(|r| r.route.iter().chain(&r.reg_regions));
        let cells = self
            .slot_usage
            .keys()
            .chain(paths)
            .map(|&(x, y)| Coor::slot(x, y));
        self.regions.values().copied().chain(cells)
    }

    /// When a key names both storage and a task, the global controller
    /// and a colocated local controller confirm it also places the task.
    #[must_use]
    pub fn controller_confirms_child(&self, name: &str) -> bool {
        self.regions.contains_key(global_controller_instance_name())
            && self.regions.get(name).is_some_and(|slot| {
                self.regions.get(&local_controller_instance_name(name)) == Some(slot)
            })
    }

    fn check_grid(&self) -> Result<(), String> {
        let (cols, rows) = self.grid;
        if let Some(region) = self
            .referenced_regions()
            .find(|r| r.dl_x > r.ur_x || r.dl_y > r.ur_y || r.ur_x >= cols || r.ur_y >= rows)
        {
            return Err(format!(
                "invalid region `{region}` for the {cols}x{rows} floorplan grid"
            ));
        }
        Ok(())
    }

    /// Check the saved paths and index them by logical channel.
    ///
    /// Supply the flattened PL top to check FIFO and control crossings.
    /// Supplied paths must agree on each known endpoint. Requiring a
    /// missing crossing still needs explicit, unambiguous placements.
    pub fn routed(&self, top: Option<&crate::Task>) -> Result<RoutedFloorplan<'_>, String> {
        self.route_index(top, &[])
    }

    /// Include placements of the upper scopes that own the flattened leaves.
    pub fn routed_projection(
        &self,
        projection: &FlatProjection,
    ) -> Result<RoutedFloorplan<'_>, String> {
        let graph = &projection.flat;
        let top = graph
            .tasks
            .get(&graph.top)
            .ok_or("missing projected top task")?;
        self.route_index(Some(top), &projection.occurrences)
    }

    fn route_index(
        &self,
        top: Option<&crate::Task>,
        origins: &[TaskOccurrence],
    ) -> Result<RoutedFloorplan<'_>, String> {
        self.check_grid()?;
        let mut checked = RoutedFloorplan {
            regions: &self.regions,
            streams: BTreeMap::new(),
            controls: BTreeMap::new(),
            buses: BTreeMap::new(),
            terminals: BTreeMap::new(),
            flush_cycles: 0,
        };
        if self.routes.is_empty() && self.regions.is_empty() {
            return Ok(checked);
        }
        let global = self.regions.get(global_controller_instance_name());
        // A unique call identifies the binding and join policy even if
        // it has no explicit placement. Duplicate labels prove neither.
        let mut placements = Children::new();
        if let Some(top) = top {
            for (task, index, call) in top.invocations() {
                let name = call.canonical_name(task, index);
                let declared = self.regions.get(name.as_ref()).copied();
                placements
                    .entry(name)
                    .and_modify(|(_, _, call)| *call = None)
                    .or_insert_with(|| (Pin::new(declared), declared.is_some(), Some(call)));
            }
            for key in top.storage_keys() {
                if let Some((pin, declared, _)) = placements.get_mut(key) {
                    if !self.controller_confirms_child(key) {
                        pin.set(None);
                        *declared = false;
                    }
                }
            }
        }
        let endpoints = |fifo: &crate::InterconnectDefinition| {
            [&fifo.produced_by, &fifo.consumed_by].map(|endpoint| {
                let (task, index, call) = top?.invocation(endpoint.as_ref()?)?;
                let (name, (pin, declared, owner)) =
                    placements.get_key_value(call.canonical_name(task, index).as_ref())?;
                owner.map(|_| (name.as_ref(), pin, *declared))
            })
        };
        for route in &self.routes {
            let latency = route.checked_latency()?;
            if let (Some(task), RoutedChannel::Stream { fifo }) = (top, &route.channel) {
                let Some(stream) = task.fifos.get(fifo).filter(|f| f.depth.is_some()) else {
                    return Err(format!("stream route names unknown internal FIFO `{fifo}`"));
                };
                let [src, dst] = endpoints(stream).map(|end| end.map(|(_, pin, _)| pin));
                route.check_ends([("producer", src), ("consumer", dst)])?;
            }
            checked.insert(route, latency)?;
        }
        let mut inferred = Children::new();
        let owners = if top.is_none() {
            let buses = checked.buses.keys().map(|e| e.instance.as_str());
            for name in checked.controls.keys().copied().chain(buses) {
                let slot = self.regions.get(name).copied();
                inferred.insert(name.into(), (Pin::new(slot), slot.is_some(), None));
            }
            &inferred
        } else {
            &placements
        };
        checked.resolve_banks(owners)?;
        let root = checked.resolve_controls(global.copied(), origins, owners)?;
        // An unrouted child shares the final controller slot, including
        // any narrowing by its siblings. Only declared endpoints count.
        // Without a global placement, follow links between overlapping
        // regions. Shorten each chain on lookup. A single slot is final.
        let mut joined = BTreeMap::<&str, (&str, &Pin)>::new();
        for (name, fifo) in top.into_iter().flat_map(|t| &t.fifos) {
            if fifo.depth.is_none() || checked.streams.contains_key(name.as_str()) {
                continue;
            }
            let [Some((a, left, x)), Some((b, right, y))] = endpoints(fifo).map(|p| {
                let (mut name, mut pin, true) = p? else {
                    return None;
                };
                while let Some(&parent) = joined.get(name) {
                    if let Some(&next) = joined.get(parent.0) {
                        joined.insert(name, next);
                    }
                    (name, pin) = parent;
                }
                let region = root
                    .filter(|_| !checked.controls.contains_key(name))
                    .or_else(|| pin.get())?;
                Some((name, pin, region))
            }) else {
                continue;
            };
            let Some(shared) = x.intersection(y) else {
                return Err(format!("cross-slot stream `{name}` is missing its route"));
            };
            if root.is_none() && a != b {
                left.set(Some(shared));
                right.set(Some(shared));
                if shared.atomic_slot().is_none() {
                    joined.insert(a, (b, right));
                }
            }
        }
        Ok(checked)
    }
}

impl<'a> RoutedFloorplan<'a> {
    fn insert(&mut self, route: &'a PipelineRoute, latency: u32) -> Result<(), String> {
        match &route.channel {
            RoutedChannel::Control { instance, channel } => {
                let paths = self.controls.entry(instance.as_str()).or_default();
                if paths[*channel as usize].replace(route).is_some() {
                    return Err(format!(
                        "child `{instance}` has more than one {channel:?} route"
                    ));
                }
                return Ok(());
            }
            RoutedChannel::Stream { fifo } => {
                if self.streams.insert(fifo.as_str(), route).is_some() {
                    return Err(format!("stream `{fifo}` has more than one route"));
                }
            }
            RoutedChannel::Axi {
                endpoint,
                bank,
                channel,
            } => {
                let (expected, paths) = self.buses.entry(endpoint).or_insert((*bank, [None; 5]));
                if paths[*channel as usize].replace(route).is_some() {
                    return Err(format!("{endpoint} has more than one {channel:?} route"));
                }
                if expected != bank {
                    return Err(format!(
                        "{endpoint} routes channels to both {expected} and {bank}"
                    ));
                }
            }
        }
        self.flush_cycles = self.flush_cycles.max(latency);
        Ok(())
    }

    fn local_region(&self, instance: &str, child: Coor) -> Result<Coor, String> {
        let local = local_controller_instance_name(instance);
        let Some(&region) = self.regions.get(&local) else {
            return Ok(child);
        };
        child.intersection(region).ok_or_else(|| {
            format!("local controller `{local}` is placed in `{region}`, expected `{child}`")
        })
    }

    fn resolve_controls(
        &mut self,
        declared: Option<Coor>,
        origins: &[TaskOccurrence],
        placements: &Children,
    ) -> Result<Option<Coor>, String> {
        let root = Cell::new(declared);
        let data_latency = self.flush_cycles;
        for (&instance, paths) in &self.controls {
            let (child, placed, call) = placements.get(instance).ok_or_else(|| {
                format!("control route names unknown child instance `{instance}`")
            })?;
            for (channel, path) in ControlChannel::ALL.into_iter().zip(paths) {
                if let Some(path) = path {
                    let (src, dst, _) = channel.connection(
                        ("global controller", Some(&root)),
                        ("child", Some(child)),
                        0,
                    );
                    path.check_ends([src, dst])?;
                }
            }
            if let Some(slot) = child.get() {
                self.local_region(instance, slot)?;
            }
            let [launch, reset, completion] = *paths;
            if let Some(call) = call {
                if call.is_autorun() && completion.is_some() {
                    return Err(format!(
                        "autorun child `{instance}` must not have a Completion route"
                    ));
                }
                if *placed && declared.is_some() {
                    for channel in call.control_channels() {
                        if paths[channel as usize].is_none() {
                            return Err(format!(
                                "cross-slot child `{instance}` is missing its {channel:?} route"
                            ));
                        }
                    }
                }
            }
            if let Some((a, b)) = launch.zip(reset) {
                if a.route != b.route || a.scheme != b.scheme || a.reg_regions != b.reg_regions {
                    return Err(format!(
                        "child `{instance}` Launch and Reset routes must be identical"
                    ));
                }
            }
            // A reset must flush both the completion path and the longest data path.
            let latency = |r: Option<&PipelineRoute>| {
                r.map_or(0, |p| p.body_level().expect("checked path") + 2)
            };
            let flush = latency(reset)
                .checked_add(latency(completion).max(data_latency))
                .ok_or_else(|| format!("child `{instance}` reset flush latency exceeds u32"))?;
            self.flush_cycles = self.flush_cycles.max(flush);
        }
        let mut root = root.get();
        let pairs = origins.iter().filter_map(TaskOccurrence::scope_controllers);
        for name in pairs.flatten() {
            if let Some(&slot) = self.regions.get(&name) {
                root = Some(root.unwrap_or(slot).intersection(slot).ok_or_else(|| {
                    format!(
                        "upper scope controller `{name}` must be placed with the global controller"
                    )
                })?);
            }
        }
        // Only an explicit placement requires more control routes. An
        // unrouted child must fit the same slot as all its local siblings.
        let mut global = declared.and(root);
        if declared.is_some() || !self.controls.is_empty() {
            for (name, (child, placed, call)) in placements {
                if !placed || call.is_none() || self.controls.contains_key(name.as_ref()) {
                    continue;
                }
                let leaf = self.local_region(name, child.get().expect("placed child"))?;
                child.set(Some(leaf));
                if let Some(region) = &mut global {
                    *region = region.intersection(leaf).ok_or_else(|| {
                        format!("cross-slot child `{name}` is missing its Launch route")
                    })?;
                }
            }
        }
        Ok(global)
    }

    fn resolve_banks(&mut self, placements: &Children) -> Result<(), String> {
        // Resolve child and bank placements once per bus. Channels follow
        // protocol order even when a saved plan interleaves several buses.
        for (endpoint, (bank, paths)) in &self.buses {
            let unknown = || format!("AXI route names unknown {endpoint}");
            let (region, _, child) = placements
                .get(endpoint.instance.as_str())
                .ok_or_else(unknown)?;
            if let Some(call) = child {
                let memory = call
                    .args
                    .get(&endpoint.port)
                    .filter(|arg| arg.cat.is_mmap_like());
                if memory.and_then(crate::Arg::name) != Some(&endpoint.top_port) {
                    return Err(unknown());
                }
            }
            let mut common = None;
            for (channel, path) in AxiChannel::all().zip(paths) {
                let Some(route) = path else { continue };
                let source = route.route[0];
                let destination = *route.route.last().expect("checked path");
                let (child, terminal, position) = if channel.flows_to_memory() {
                    (source, destination, "start")
                } else {
                    (destination, source, "end")
                };
                let pin = Coor::slot(child.0, child.1);
                if let Some(region) = region.replace(Some(pin)).filter(|r| !pin.is_inside(r)) {
                    let slot = region
                        .atomic_slot()
                        .map_or_else(|| region.to_string(), slot_tag);
                    return Err(format!(
                        "{endpoint} {channel:?} route must {position} at child slot {slot}, got {}",
                        SlotTag(child)
                    ));
                }
                let expected =
                    *common.get_or_insert_with(|| *self.terminals.entry(*bank).or_insert(terminal));
                if expected != terminal {
                    return Err(format!(
                        "{endpoint} and other routes to {bank} use different bank-side slots ({}, {})",
                        SlotTag(expected),
                        SlotTag(terminal)
                    ));
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::expect_error;

    use serde_json::json;

    #[test]
    fn parses_region_slot_and_atomic_names() {
        let slot = Coor::span(1, 2, 1, 2);
        for (tag, expected, atomic) in [
            ("SLOT_X1Y2", slot, Some((1, 2))),
            ("SLOT_X1Y2_TO_SLOT_X1Y2", slot, Some((1, 2))),
            ("SLOT_X1Y2_TO_SLOT_X2Y2", Coor::span(1, 2, 2, 2), None),
            ("SLOT_X1Y2_TO_SLOT_X2Y3", Coor::span(1, 2, 2, 3), None),
        ] {
            assert_eq!(Coor::from_region_or_slot_name(tag), Some(expected), "{tag}");
            let path = read_path(json!([tag]));
            assert_eq!(path.ok(), atomic.map(|slot| vec![slot]), "{tag}");
        }
    }

    #[test]
    fn reversed_region_tags_are_rejected() {
        // One reversed axis invalidates the entire rectangle.
        for tag in [
            "SLOT_X2Y0_TO_SLOT_X1Y0",
            "SLOT_X0Y2_TO_SLOT_X0Y1",
            "SLOT_X2Y2_TO_SLOT_X1Y1",
            "SLOT_X0Y1_TO_SLOT_X1Y0",
        ] {
            assert_eq!(Coor::from_region_name(tag), None, "{tag}");
            assert_eq!(Coor::from_region_or_slot_name(tag), None, "{tag}");
            assert!(read_path(json!([tag])).is_err(), "{tag}");
        }
    }

    #[test]
    fn distance_counts_axis_gaps_without_wrapping() {
        let base = Coor::span(0, 0, 2, 1);
        for (region, hops) in [
            (Coor::span(2, 1, 3, 3), 0),
            (Coor::span(3, 1, 4, 4), 1),
            (Coor::span(1, 2, 3, 3), 1),
            (Coor::slot(3, 2), 2),
            (Coor::slot(u32::MAX, u32::MAX), 2 * u64::from(u32::MAX) - 3),
        ] {
            assert_eq!(base.distance(region), hops, "{region}");
            assert_eq!(region.distance(base), hops, "{region}");
        }
    }

    #[test]
    fn inside_checks_inclusion() {
        let region = Coor::span(0, 0, 1, 1);
        let cell = Coor::slot(1, 0);
        assert!(cell.is_inside(&region), "cell inside the 2x2 region");
        assert!(!Coor::slot(0, 0).is_inside(&Coor::slot(1, 0)));
    }

    #[test]
    fn width_height_and_cells() {
        let region = Coor::span(0, 0, 1, 1);
        assert_eq!((region.width(), region.height()), (2, 2));
        assert_eq!(
            region.slot_coors().collect::<Vec<_>>(),
            vec![(0, 0), (1, 0), (0, 1), (1, 1)],
            "cells are enumerated row-major",
        );

        let full = Coor::span(0, 0, u32::MAX, u32::MAX);
        assert_eq!((full.width(), full.height()), (1 << 32, 1 << 32));
        assert_eq!(
            full.slot_coors().take(2).collect::<Vec<_>>(),
            [(0, 0), (1, 0)]
        );
    }

    #[test]
    fn area_round_trips_its_five_counts() {
        let counts = json!({"lut": 10, "ff": 20, "bram_18k": 3, "dsp": 4, "uram": 5});
        let area: Area = serde_json::from_value(counts.clone()).expect("parse area");
        assert_eq!(
            area,
            Area {
                lut: 10,
                ff: 20,
                bram_18k: 3,
                dsp: 4,
                uram: 5
            },
        );
        assert_eq!(
            serde_json::to_value(area).expect("serialize area"),
            counts,
            "one spelling for every document that carries counts",
        );
    }

    #[test]
    fn area_rejects_a_value_that_is_not_a_count() {
        // The old reader turned this into a silent zero on one path and an
        // error on another.
        serde_json::from_value::<Area>(json!({"lut": "lots"})).expect_err("non-count lut");
    }

    fn area(lut: u64, bram_18k: u64) -> Area {
        Area {
            lut,
            bram_18k,
            ..Area::default()
        }
    }

    #[test]
    fn scaled_accumulation_refuses_to_wrap() {
        let one = area(1, 0);
        assert_eq!(Area::default().checked_add_scaled(one, 3), Some(area(3, 0)));
        assert_eq!(area(u64::MAX, 0).checked_add_scaled(one, 1), None);
    }

    #[test]
    fn component_wise_arithmetic_refuses_to_wrap_in_either_direction() {
        let one = area(1, 1);
        let two = area(2, 2);
        assert_eq!(one.checked_add(one), Some(two));
        assert_eq!(two.checked_sub(one), Some(one));
        assert_eq!(
            one.checked_sub(two),
            None,
            "underflow is an accounting error"
        );
        assert_eq!(area(u64::MAX, 0).checked_add(one), None);
    }

    #[test]
    fn async_mmap_bridge_name_is_stable_and_sanitized() {
        assert_eq!(async_mmap_bridge_instance_name("mem[2]"), "mem_2__m_axi");
        assert_eq!(
            async_mmap_bridge_instance_name("mem-data"),
            "mem_data__m_axi"
        );
    }

    #[test]
    fn area_missing_entries_are_zero() {
        let partial: Area = serde_json::from_value(json!({"lut": 7})).expect("parse area");
        assert_eq!(
            partial,
            area(7, 0),
            "an unannotated resource occupies nothing"
        );
    }

    #[test]
    fn axi_channels_reach_one_terminal_in_their_protocol_direction() {
        use AxiChannel::{ReadAddress, ReadData, WriteAddress, WriteData, WriteResponse};
        const CHILD: Slot = (0, 0);
        const TERMINAL: Slot = (1, 0);
        const BANK: MemoryBank = MemoryBank::Hbm { index: 0 };
        let mut plan = sample_result();
        plan.routes.clear();
        let endpoint = AxiEndpoint {
            instance: "Top/a".into(),
            port: "mem".into(),
            top_port: "data".into(),
        };
        // Keep the expected directions independent of flows_to_memory().
        for (channel, from, to, reason) in [
            (ReadAddress, CHILD, TERMINAL, "must start at child slot"),
            (WriteAddress, CHILD, TERMINAL, "must start at child slot"),
            (WriteData, CHILD, TERMINAL, "must start at child slot"),
            (ReadData, TERMINAL, CHILD, "must end at child slot"),
            (WriteResponse, TERMINAL, CHILD, "must end at child slot"),
        ] {
            plan.routes.push(PipelineRoute {
                channel: RoutedChannel::Axi {
                    endpoint: endpoint.clone(),
                    bank: BANK,
                    channel,
                },
                route: vec![to, from],
                scheme: PipelineScheme::Single,
                reg_regions: vec![],
            });
            let error = plan.routed(None).unwrap_err();
            assert!(error.contains(reason), "{channel:?}: {error}");
            plan.routes.last_mut().unwrap().route.reverse();
            assert_eq!(plan.routed(None).unwrap().terminals[&BANK], TERMINAL);
        }
        for (path, bank, reason) in [
            (vec![CHILD], BANK, "must cross at least two slots"),
            (vec![CHILD, CHILD], BANK, "both endpoints are in"),
            (
                vec![CHILD, TERMINAL],
                MemoryBank::Hbm { index: 1 },
                "routes channels to both",
            ),
            (vec![CHILD, (0, 1)], BANK, "different bank-side slots"),
        ] {
            let mut bad = plan.clone();
            bad.routes[0].route = path;
            bad.routes[0].channel = RoutedChannel::Axi {
                endpoint: endpoint.clone(),
                bank,
                channel: ReadAddress,
            };
            expect_error(bad.routed(None), &[reason]);
        }
        let mut second = plan.routes[0].clone();
        second.channel = RoutedChannel::Axi {
            endpoint: AxiEndpoint {
                port: "other".into(),
                top_port: "other_mem".into(),
                ..endpoint
            },
            bank: BANK,
            channel: ReadAddress,
        };
        plan.routes.push(second);
        assert_eq!(plan.routed(None).unwrap().buses.len(), 2);
        plan.routes.last_mut().unwrap().route[1] = (0, 1);
        expect_error(plan.routed(None), &["different bank-side slots"]);
        // The same child must also occupy one slot across both buses
        // when the saved plan has no explicit instance placement.
        plan.regions.clear();
        plan.routes.last_mut().unwrap().route = vec![(0, 1), TERMINAL];
        expect_error(plan.routed(None), &["must start at child slot"]);
    }

    fn sample_result() -> FloorplanResult {
        FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: BTreeMap::from([
                ("Top/a".to_string(), Coor::slot(0, 0)),
                ("Top/b".to_string(), Coor::slot(1, 2)),
            ]),
            routes: vec![
                PipelineRoute {
                    channel: RoutedChannel::Stream {
                        fifo: "fifo_a_b".to_string(),
                    },
                    route: vec![(0, 0), (1, 2)],
                    scheme: PipelineScheme::Double,
                    reg_regions: vec![(0, 1), (1, 1)],
                },
                PipelineRoute {
                    channel: RoutedChannel::Axi {
                        endpoint: AxiEndpoint {
                            instance: "reader_0".to_string(),
                            port: "mem".to_string(),
                            top_port: "arg_mem".to_string(),
                        },
                        bank: MemoryBank::Hbm { index: 0 },
                        channel: AxiChannel::ReadData,
                    },
                    route: vec![(1, 2), (1, 0)],
                    scheme: PipelineScheme::SingleHDoubleV,
                    reg_regions: vec![(1, 1)],
                },
                PipelineRoute {
                    channel: RoutedChannel::Control {
                        instance: "reader_0".to_string(),
                        channel: ControlChannel::Launch,
                    },
                    route: vec![(0, 0), (1, 2)],
                    scheme: PipelineScheme::Double,
                    reg_regions: vec![(0, 1)],
                },
            ],
            slot_usage: BTreeMap::from([(
                (0, 0),
                Area {
                    lut: 100,
                    ff: 200,
                    bram_18k: 1,
                    dsp: 2,
                    uram: 0,
                },
            )]),
        }
    }

    #[test]
    fn floorplan_result_round_trips() {
        let result = sample_result();
        let json = serde_json::to_string(&result).expect("serialize");
        let back: FloorplanResult = serde_json::from_str(&json).expect("parse");
        assert_eq!(back, result, "the contract must survive a JSON round trip");
        let duplicate = json.replace("Top/b", "Top/a");
        expect_error(
            serde_json::from_str::<FloorplanResult>(&duplicate),
            &["duplicate key `Top/a`"],
        );
        let mut wire = serde_json::to_value(&result).unwrap();
        wire["slot_usage"]["SLOT_X0Y0"] = wire["slot_usage"]["SLOT_X0Y0_TO_SLOT_X0Y0"].clone();
        expect_error(
            serde_json::from_value::<FloorplanResult>(wire),
            &["duplicate usage"],
        );
        for bad in ["NOT_A_REGION", "SLOT_X1Y1_TO_SLOT_X0Y1"] {
            let mut wire = serde_json::to_value(&result).unwrap();
            wire["regions"]["Top/a"] = bad.into();
            expect_error(serde_json::from_value::<FloorplanResult>(wire), &[bad]);
        }
    }

    #[test]
    fn both_route_paths_require_atomic_slots() {
        let mut route = serde_json::to_value(&sample_result().routes[0]).unwrap();
        assert_eq!(route["route"][1], "SLOT_X1Y2");
        for field in ["route", "reg_regions"] {
            let saved = route[field][1].clone();
            for stage in [
                "NOT_A_SLOT",
                "SLOT_X1Y0_TO_SLOT_X1Y1",
                "SLOT_X0Y0_TO_SLOT_X4294967295Y0",
                "SLOT_X0Y0_TO_SLOT_X0Y4294967295",
            ] {
                route[field][1] = stage.into();
                let parsed = crate::error::parse_json::<PipelineRoute>(&route.to_string());
                expect_error(parsed, &[stage, &format!("{field}[1]")]);
            }
            route[field][1] = saved;
        }
    }

    #[test]
    fn enum_tags_are_snake_case() {
        // The JSON tags are the CLI's `--pp-scheme` spellings; pin them.
        assert_eq!(
            serde_json::to_string(&AxiChannel::WriteAddress).unwrap(),
            r#""write_address""#
        );
        assert_eq!(
            serde_json::to_string(&ControlChannel::Completion).unwrap(),
            r#""completion""#
        );
        assert_eq!(
            serde_json::to_string(&PipelineScheme::SingleHDoubleV).unwrap(),
            r#""single_h_double_v""#,
        );
    }

    #[test]
    fn axi_pipeline_name_uses_the_unique_emitted_top_port() {
        assert_eq!(
            AxiChannel::ReadData.pipeline_instance_name("mem[3]"),
            "__tapa_axi_mem_3_r",
        );
    }

    #[test]
    fn distributed_control_names_share_identifier_sanitization() {
        assert_eq!(
            global_controller_instance_name(),
            "__tapa_global_controller"
        );
        assert_eq!(
            local_controller_instance_name("Module1Func#1"),
            "__tapa_local_controller_Module1Func_1",
        );
        assert_eq!(
            scope_controller_instance_name("Module1Func#1_Top"),
            "__tapa_control_scope_Module1Func_1_Top",
        );
        assert_eq!(
            control_pipeline_instance_name("worker[3]", ControlChannel::Completion),
            "__tapa_control_worker_3_completion",
        );
        assert_eq!(ControlChannel::Launch.rtl_name(), "launch");
        assert_eq!(ControlChannel::Reset.rtl_name(), "reset");
    }

    #[test]
    fn routed_channel_rejects_fields_from_another_variant() {
        let invalid = json!({
            "kind": "stream",
            "fifo": "q",
            "bank": {"kind": "hbm", "index": 0}
        });
        serde_json::from_value::<RoutedChannel>(invalid)
            .expect_err("a stream cannot carry AXI identity");
    }

    #[test]
    fn floorplan_result_rejects_unknown_fields() {
        let json = serde_json::to_string(&sample_result()).expect("serialize");
        let patched = json.replacen('{', r#"{"bogus":1,"#, 1);
        serde_json::from_str::<FloorplanResult>(&patched)
            .expect_err("unknown field must be rejected");
    }
}
