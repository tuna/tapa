//! Implementation XDC emission: turn a [`FloorplanResult`] plus its [`Device`]
//! into the placement and timing constraints Vivado applies during implementation.
//!
//! Cells are matched with hierarchical wildcards so they still resolve once
//! `v++` places the kernel below a platform prefix and synthesis flattens names.

use std::borrow::Cow;
use std::collections::{hash_map::Entry, BTreeMap, HashMap};
use std::fmt::{self, Write};

use tapa_ir::floorplan::slot_tag;
use tapa_ir::port::{rtl_array_name, rtl_identifier};
use tapa_ir::{
    control_pipeline_instance_name, global_controller_instance_name, FloorplanResult,
    PipelineRoute, PipelineScheme, RoutedChannel,
};

use crate::device::model::{Coor, Device, DeviceValidationError, PlacementStyle};
use crate::pipeline::plan::channel_label;

macro_rules! line {
    ($out:expr, $($args:tt)*) => {
        writeln!($out, $($args)*).expect("String write is infallible")
    };
}

/// Why a [`FloorplanResult`] could not be rendered as XDC constraints.
#[derive(Debug, thiserror::Error)]
pub enum XdcError {
    /// A custom device carries invalid Tcl constraints.
    #[error(transparent)]
    InvalidDevice(#[from] DeviceValidationError),
    /// The result was produced for a different device than the one selected
    /// for rendering.
    #[error("floorplan device `{result}` does not match render device `{device}`")]
    DeviceMismatch {
        /// `FloorplanResult::device`.
        result: String,
        /// The device table's key.
        device: String,
    },
    /// The result's grid does not match the selected device.
    #[error("floorplan grid {result:?} does not match device grid {device:?}")]
    GridMismatch {
        /// `FloorplanResult::grid` as `(cols, rows)`.
        result: (u32, u32),
        /// The device table's `(cols, rows)`.
        device: (u32, u32),
    },
    /// A placement or route stage conflicts with the device or the graph.
    #[error("invalid region `{region}`: {detail}")]
    InvalidRegion {
        /// The offending tag.
        region: String,
        /// Why it is invalid.
        detail: String,
    },
    /// A pipeline route with no route slots cannot be constrained; skipping
    /// it would leave its (already excluded) FIFO entirely unconstrained.
    #[error("pipeline route for {channel} has no route slots")]
    EmptyRoute {
        /// The routed channel, for diagnostics.
        channel: String,
    },
    /// A persisted route conflicts with the physical plan.
    #[error("invalid pipeline route: {0}")]
    InvalidRoute(String),
    /// Two names claim the same RTL hierarchy, including the optional
    /// `_fifo` suffix used when the storage role is unknown.
    #[error("region keys `{first}` and `{second}` collide under the optional `_fifo` cell-pattern suffix")]
    AmbiguousFifoSuffix {
        /// The base key.
        first: String,
        /// The conflicting placement or routed stream key.
        second: String,
    },
}

/// Tcl dictionary entries pairing a relative path with its diagnostic.
#[derive(Default)]
struct RegionCells {
    placed: String,
    // Guided registers reuse the same complete path and label pair.
    guided: Vec<std::ops::Range<usize>>,
}

impl RegionCells {
    fn add(&mut self, path: impl fmt::Display, name: impl fmt::Display, guide: bool) {
        let start = self.placed.len();
        write!(self.placed, r#" {{{path}}} "{name}""#).expect("String write is infallible");
        if guide {
            self.guided.push(start..self.placed.len());
        }
    }

    fn apply(&self, xdc: &mut String, placement: CellQuery<'_>) {
        if !self.placed.is_empty() {
            placement.batch(xdc, &self.placed);
        }
        if !self.guided.is_empty() {
            let guided = fmt::from_fn(|f| {
                for range in &self.guided {
                    f.write_str(&self.placed[range.clone()])?;
                }
                Ok(())
            });
            CellQuery::Sequential.batch(xdc, guided);
        }
    }
}

fn placement_cells<'a>(
    result: &'a FloorplanResult,
    flat_top: Option<&tapa_ir::Task>,
    routed_streams: &BTreeMap<&str, &PipelineRoute>,
) -> Result<BTreeMap<Coor, RegionCells>, XdcError> {
    let mut storage = HashMap::new();
    if let Some(top) = flat_top {
        storage.extend(top.storage_keys().map(|key| (key, false)));
        for (task, index, call) in top.invocations() {
            let name = call.canonical_name(task, index);
            if let Some(shared) = storage.get_mut(name.as_ref()) {
                *shared = result.controller_confirms_child(&name);
            }
        }
    }
    let collision = |first: &str, second: &str| XdcError::AmbiguousFifoSuffix {
        first: first.into(),
        second: second.into(),
    };
    let mut owners = HashMap::<_, [Option<&String>; 2]>::with_capacity(result.regions.len());
    let claim = |slot: &mut Option<&'a String>, key: &'a String| match slot.replace(key) {
        Some(first) => Err(collision(first, key)),
        None => Ok(()),
    };
    // Reserve the pipeline parent even for a route without a placement key.
    let routed = |name: &str| routed_streams.contains_key(name);
    let absent = result.routes.iter().filter_map(|route| {
        let RoutedChannel::Stream { fifo } = &route.channel else {
            return None;
        };
        (!result.regions.contains_key(fifo)).then_some(fifo)
    });
    for key in absent.chain(result.regions.keys().filter(|key| routed(key))) {
        claim(&mut owners.entry(rtl_array_name(key)).or_default()[1], key)?;
    }
    let mut groups = BTreeMap::<Coor, RegionCells>::new();
    let mut cell = CellName::default();
    let mut place = |key: &'a String, region, storage: Option<bool>| -> Result<(), XdcError> {
        let owner = owners.entry(rtl_identifier(key));
        let fifo = storage.or_else(|| matches!(owner, Entry::Occupied(_)).then_some(false));
        let (path, label) = cell.escape(owner.key(), fifo, key);
        let [bare, storage] = owner.or_default();
        if fifo != Some(true) {
            claim(bare, key)?;
        }
        if fifo != Some(false) {
            claim(storage, key)?;
        }
        groups.entry(region).or_default().add(path, label, false);
        Ok(())
    };
    for (key, &region) in &result.regions {
        let shared = storage.get(key.as_str());
        let fifo = flat_top.map(|_| shared.is_some());
        // A shared key requires a separate match for the child even
        // when only the stages of a split FIFO are constrained below.
        if shared == Some(&true) {
            place(key, region, Some(false))?;
        }
        if !routed(key) {
            place(key, region, fifo)?;
        }
    }
    let conflicts = owners.iter().filter_map(|(stem, &[bare, _])| {
        let base = stem.strip_suffix("_fifo")?;
        Some((base, owners.get(base)?[1]?, bare?))
    });
    if let Some((_, first, second)) = conflicts.min() {
        return Err(collision(first, second));
    }
    Ok(groups)
}

fn region_matches(
    result: &FloorplanResult,
    device: &Device,
    flat_top: Option<&tapa_ir::Task>,
) -> Result<BTreeMap<Coor, RegionCells>, XdcError> {
    let routed_streams = validate_result(result, device, flat_top)?;
    let mut by_region = placement_cells(result, flat_top, &routed_streams)?;
    // Pipeline instances use memory bases only, before any AXIS expansion.
    let controls = flat_top
        .map(|t| t.control_names(tapa_ir::Target::XilinxHls))
        .unwrap_or_default();
    let mut cell = CellName::default();
    let mut display = String::new();
    for route in &result.routes {
        let stem = match &route.channel {
            RoutedChannel::Stream { fifo } => rtl_array_name(fifo),
            RoutedChannel::Axi {
                endpoint, channel, ..
            } => Cow::Owned(channel.pipeline_instance_name(&controls.memory(&endpoint.top_port))),
            RoutedChannel::Control { instance, channel } => {
                Cow::Owned(control_pipeline_instance_name(instance, *channel))
            }
        };
        let fifo = matches!(route.channel, RoutedChannel::Stream { .. });
        display.clear();
        write!(display, "{}", channel_label(&route.channel)).expect("String write is infallible");
        let (path, label) = cell.escape(&stem, Some(fifo), &display);
        let mut stage = |&(x, y), suffix: fmt::Arguments<'_>, name: fmt::Arguments<'_>, guide| {
            by_region.entry(Coor::slot(x, y)).or_default().add(
                format_args!("{path}/{suffix}"),
                format_args!("{label} {name}"),
                guide,
            );
        };
        let (head, tail) = route
            .route
            .first()
            .zip(route.route.last())
            .expect("validate_result rejects a route with no slots");
        stage(
            head,
            format_args!("TAPA_HS_HEAD(_GATE)?"),
            format_args!("Head"),
            false,
        );
        let regions = &route.reg_regions;
        for (i, region) in regions.iter().enumerate() {
            // Guide both Body groups around a vertical transition on
            // Double and Single-H/Double-V routes, never on Single.
            let guide = route.scheme != PipelineScheme::Single
                && ((i > 0 && regions[i - 1].1 != region.1)
                    || regions.get(i + 1).is_some_and(|next| next.1 != region.1));
            stage(
                region,
                format_args!(r"TAPA_HS_BODY\[{i}\].*TAPA_HS_BODY_REG"),
                format_args!("Body {i}"),
                guide,
            );
        }
        stage(
            tail,
            format_args!("TAPA_HS_TAIL"),
            format_args!("Tail"),
            false,
        );
    }

    Ok(by_region)
}

/// Render the floorplan as XDC constraints, terminated by a newline.
///
/// Pass the flattened top as for [`crate::render_xdc`] to check stream and
/// control crossings and disambiguate hierarchy names. In either mode the result
/// must match `device`, every region and stage must lie within the grid,
/// crossing registers must lie on their paths, and cell selections must be
/// disjoint. Pblock placement requires valid range lists and parent names
/// even for a custom table. Without a graph the `_fifo` suffix can be ambiguous.
pub fn emit_xdc(
    result: &FloorplanResult,
    device: &Device,
    flat_top: Option<&tapa_ir::Task>,
) -> Result<String, XdcError> {
    let regions = region_matches(result, device, flat_top)?;

    let mut xdc = String::new();
    let nests_in_platform =
        device.placement == PlacementStyle::Pblock && device.user_pblock_name.is_some();
    if nests_in_platform {
        device.validate_parent()?;
        // Vivado can reparent platform pblocks when a growing slot covers them.
        // On U250, clipping the slot then leaves the shell outside its new
        // parent (HDPR-23). Save the parents before creating any slots.
        xdc.push_str(
            "set tapa_platform_pblocks [dict create]
foreach pblock [get_pblocks -quiet] {
  dict set tapa_platform_pblocks $pblock [get_property PARENT $pblock]
}
",
        );
    }
    for (region, matches) in regions {
        match device.placement {
            // V80 assigns one SLR per hierarchy without restricting RM capacity.
            PlacementStyle::SlrAssignment => {
                matches.apply(&mut xdc, CellQuery::Slr(region.dl_y));
            }
            PlacementStyle::Pblock => add_region_pblock(&mut xdc, region, &matches, device)?,
        }
    }
    if nests_in_platform {
        xdc.push_str(
            "dict for {pblock parent} $tapa_platform_pblocks {
  if {[get_property PARENT [get_pblocks $pblock]] ne $parent} {
    set_property PARENT $parent [get_pblocks $pblock]
  }
}
",
        );
    }

    // Reset deassertion across SLRs is not a per-cycle setup concern. The
    // controller output identifies it even if a user owns the usual net name.
    // Resolve each reset tree to one top net, ignoring absent platform pins.
    let controller = global_controller_instance_name();
    line!(xdc, "set tapa_reset_pins [get_pins -quiet -of_objects [get_cells -quiet -hierarchical {controller}] -filter {{REF_PIN_NAME == fabric_reset_n}}]");
    xdc.push_str("set tapa_reset_nets [concat [get_nets -quiet -of_objects $tapa_reset_pins] [get_nets -quiet -hierarchical *peripheral_aresetn*]]
if {[llength $tapa_reset_nets]} {
  set_false_path -quiet -through [get_nets -quiet -top_net_of_hierarchical_group -segments $tapa_reset_nets]
}
");
    Ok(xdc)
}

/// Validate the persisted coordinates. A crossing FIFO is placed by stage,
/// so the hierarchy of its monolithic parent must remain unconstrained.
fn validate_result<'a>(
    result: &'a FloorplanResult,
    device: &Device,
    flat_top: Option<&tapa_ir::Task>,
) -> Result<BTreeMap<&'a str, &'a PipelineRoute>, XdcError> {
    if result.device != device.key {
        return Err(XdcError::DeviceMismatch {
            result: result.device.clone(),
            device: device.key.clone(),
        });
    }
    if result.grid != (device.cols, device.rows) {
        return Err(XdcError::GridMismatch {
            result: result.grid,
            device: (device.cols, device.rows),
        });
    }
    for region in result.referenced_regions() {
        validate_placement(device, region)?;
    }
    if let Some(path) = result.routes.iter().find(|p| p.route.is_empty()) {
        return Err(XdcError::EmptyRoute {
            channel: format!("{:?}", path.channel),
        });
    }
    let routes = result.routed(flat_top).map_err(XdcError::InvalidRoute)?;
    for (bank, &slot) in &routes.terminals {
        if !device
            .slots_with_tag(&bank.to_string())
            .any(|s| (s.x, s.y) == slot)
        {
            return Err(XdcError::InvalidRegion {
                region: slot_tag(slot),
                detail: format!("no fabric terminal for {bank} on `{}`", device.key),
            });
        }
    }
    Ok(routes.streams)
}

/// Validate the whole rectangle before applying the device's placement rule.
fn validate_placement(device: &Device, region: Coor) -> Result<(), XdcError> {
    let invalid = |detail| XdcError::InvalidRegion {
        region: region.to_string(),
        detail,
    };
    if region.dl_x > region.ur_x || region.dl_y > region.ur_y {
        return Err(invalid("reversed rectangle".into()));
    }
    if let Some((x, y)) = region
        .slot_coors()
        .find(|&(x, y)| device.slot(x, y).is_none())
    {
        return Err(invalid(format!(
            "slot ({x}, {y}) is outside device `{}`",
            device.key
        )));
    }
    if device.placement == PlacementStyle::SlrAssignment && region.atomic_slot().is_none() {
        return Err(invalid(
            "SLR-only placement requires one atomic SLR per instance".into(),
        ));
    }
    Ok(())
}

enum CellQuery<'a> {
    Pblock(&'a str),
    Slr(u32),
    Sequential,
}

impl CellQuery<'_> {
    /// Query each region once. Repeated hierarchy searches can cost an
    /// hour on a large Versal shell. Both the union and per-path checks
    /// use the same patterns, with the anchors outside the alternation.
    fn batch(self, xdc: &mut String, entries: impl fmt::Display) {
        // A hierarchy assignment covers its descendants, so SLRs select
        // roots only. Check cheap Vivado properties before matching names.
        let (variable, filter, suffix) = match self {
            Self::Pblock(_) => ("cells", "", "(/.*)?"),
            Self::Slr(_) => ("cells", "IS_PRIMITIVE == 0 && ", ""),
            Self::Sequential => ("sll_regs", "IS_SEQUENTIAL == 1 && ", "(/.*)?"),
        };
        line!(
            xdc,
            r#"set expected_cells [dict create{entries}]
set {variable} [get_cells -quiet -hierarchical -regexp -filter [format {{{filter}NAME =~ "^(.*/)?(%s){suffix}$"}} [join [dict keys $expected_cells] |]]]"#
        );
        let failure = if matches!(self, Self::Sequential) {
            xdc.push_str(
                "set sll_reg_parent_set [dict create]
if {[llength $sll_regs]} {
  foreach name [get_property NAME $sll_regs] {
    dict set sll_reg_parent_set [regsub {/[^/]*$} $name {}] 1
  }
}
set cell_names [dict keys $sll_reg_parent_set]
",
            );
            "expected sequential cells in `$description` were not found"
        } else {
            xdc.push_str("set cell_names {}\nif {[llength $cells]} { set cell_names [get_property NAME $cells] }\n");
            "expected cell `$description` was not found"
        };
        line!(
            xdc,
            r#"dict for {{path description}} $expected_cells {{
  if {{[lsearch -regexp $cell_names [format {{^(.*/)?%s{suffix}$}} $path]] < 0}} {{
    error "TAPA floorplan ERROR: {failure}"
  }}
}}"#
        );
        match self {
            Self::Pblock(name) => line!(xdc, "add_cells_to_pblock {name} $cells"),
            Self::Slr(slr) => line!(xdc, "set_property USER_SLR_ASSIGNMENT SLR{slr} $cells"),
            Self::Sequential => xdc.push_str("set_property USER_SLL_REG TRUE $sll_regs\n"),
        }
    }
}

fn add_region_pblock(
    xdc: &mut String,
    coor: Coor,
    matches: &RegionCells,
    device: &Device,
) -> Result<(), XdcError> {
    let region = &coor.to_string();
    // IS_SOFT must follow EXCLUDE_PLACEMENT, which can reset it.
    line!(
        xdc,
        "create_pblock {region}
set_property EXCLUDE_PLACEMENT 0 [get_pblocks {region}]
set_property CONTAIN_ROUTING 0 [get_pblocks {region}]
set_property IS_SOFT 1 [get_pblocks {region}]"
    );
    if let Some(parent) = &device.user_pblock_name {
        line!(xdc, "set_property PARENT {parent} [get_pblocks {region}]");
    }
    let mut slots = Vec::new();
    for (x, y) in coor.slot_coors() {
        let slot = device.slot(x, y).expect("validated slot");
        slots.push(slot.pblock_operations()?);
    }
    // A removal must not subtract a neighboring slot. In this case only,
    // build each slot independently before unioning its derived ranges.
    let isolate = slots.len() > 1 && slots.iter().flatten().any(|&(op, _)| op == "-remove");
    for (index, ranges) in slots.into_iter().enumerate() {
        let slot = isolate.then(|| format!("TAPA_SLOT_UNION_{region}_{index}"));
        let pblock = slot.as_deref().unwrap_or(region);
        if isolate {
            line!(xdc, "create_pblock {pblock}");
        }
        for (operation, payload) in ranges {
            line!(xdc, "resize_pblock {pblock} {operation} {{{payload}}}");
        }
        if isolate {
            transfer_ranges(xdc, pblock, region, "-add", "slot_ranges");
            line!(xdc, "delete_pblock -quiet {pblock}");
        }
    }
    matches.apply(xdc, CellQuery::Pblock(region));
    if let Some(parent) = &device.user_pblock_name {
        // Remove the part of this region outside its platform parent.
        let clip = format!("TAPA_PARENT_CLIP_{region}");
        line!(xdc, "create_pblock {clip}");
        transfer_ranges(xdc, region, &clip, "-add", "derived_ranges");
        transfer_ranges(xdc, parent, &clip, "-remove", "derived_ranges");
        transfer_ranges(xdc, &clip, region, "-remove", "derived_ranges");
        line!(xdc, "delete_pblock -quiet {clip}");
    }
    Ok(())
}

/// Reuse the escaped stem and diagnostic across all stages of a pipeline.
#[derive(Default)]
struct CellName {
    path: String,
    label: String,
}

impl CellName {
    fn escape(&mut self, stem: &str, fifo: Option<bool>, name: &str) -> (&str, &str) {
        self.path.clear();
        for c in stem.chars() {
            if matches!(
                c,
                '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
            ) {
                self.path.push('\\');
            }
            self.path.push(c);
        }
        self.path.push_str(match fifo {
            Some(true) => "_fifo",
            Some(false) => "",
            None => "(_fifo)?",
        });
        // Escape command and variable substitution in a double-quoted
        // Tcl label. Keep the original spelling in Vivado's diagnostics.
        self.label.clear();
        for c in name.chars() {
            match c {
                '\\' | '"' | '$' | '[' | '{' | '}' => self.label.extend(['\\', c]),
                '\n' => self.label.push_str("\\n"),
                '\r' => self.label.push_str("\\r"),
                _ => self.label.push(c),
            }
        }
        (&self.path, &self.label)
    }
}

/// Resize `target` only if `source` has derived ranges.
fn transfer_ranges(xdc: &mut String, source: &str, target: &str, operation: &str, variable: &str) {
    line!(
        xdc,
        r#"set {variable} [get_property DERIVED_RANGES [get_pblocks {source}]]
if {{${variable} ne ""}} {{
  resize_pblock {target} {operation} ${variable}
}}"#
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::select_device;
    use tapa_ir::floorplan::Slot;
    use tapa_ir::{
        async_mmap_bridge_instance_name, control_pipeline_instance_name,
        local_controller_instance_name, Area, AxiChannel, AxiEndpoint, ControlChannel, MemoryBank,
        PipelineRoute, PipelineScheme,
    };

    fn instance_pattern(instance: &str) -> String {
        format!("{{{}(_fifo)?}}", rtl_identifier(instance))
    }

    fn pipeline_body_regex(instance: &str, index: usize) -> String {
        format!(r"{instance}/TAPA_HS_BODY\[{index}\].*TAPA_HS_BODY_REG")
    }

    fn slot_section(xdc: &str, (x, y): Slot) -> &str {
        pblock_section(xdc, &format!("SLOT_X{x}Y{y}_TO_SLOT_X{x}Y{y}"))
    }

    /// Check each stage against an independent placement and the diagnostic
    /// attached to that exact cell query, including zero-body pipelines.
    fn assert_pipeline(xdc: &str, instance: &str, description: &str, slots: &[Slot]) {
        let [head, body @ .., tail] = slots else {
            panic!("expected Head and Tail")
        };
        let check = |slot, pattern: String, label: &str| {
            let section = slot_section(xdc, slot);
            let name = format!("{description} {label}");
            assert!(
                section.contains(&format!(r#"{{{pattern}}} "{name}""#)),
                "{section}"
            );
            assert_missing_cell_is_fatal(section, &name);
        };
        let first = format!("{instance}/TAPA_HS_HEAD(_GATE)?");
        let last = format!("{instance}/TAPA_HS_TAIL");
        check(*head, first, "Head");
        for (i, &slot) in body.iter().enumerate() {
            check(slot, pipeline_body_regex(instance, i), &format!("Body {i}"));
        }
        check(*tail, last, "Tail");
        assert!(!xdc.contains("TAPA floorplan WARNING"), "{xdc}");
    }

    #[test]
    #[allow(
        clippy::literal_string_with_formatting_args,
        reason = "the golden XDC contains literal Tcl braces, not format args"
    )]
    fn golden_xdc_for_a_colocated_design() {
        // Every shipped table now names a platform pblock to nest under, so
        // clear it here to keep the plain, unparented emission covered.
        // `golden_xdc_for_a_platform_child_pblock` covers the nested form.
        let mut device = select_device("u250", None).expect("u250").clone();
        device.user_pblock_name = None;

        let slot = Coor::slot(0, 0);
        let mut result = placement(
            &device,
            &[("A_0", slot), ("B_0", slot), ("fifo_VecAdd", slot)],
            Vec::new(),
        );
        result.slot_usage.insert(
            (0, 0),
            Area {
                lut: 150,
                ff: 260,
                ..Area::default()
            },
        );

        let expected = "\
create_pblock SLOT_X0Y0_TO_SLOT_X0Y0
set_property EXCLUDE_PLACEMENT 0 [get_pblocks SLOT_X0Y0_TO_SLOT_X0Y0]
set_property CONTAIN_ROUTING 0 [get_pblocks SLOT_X0Y0_TO_SLOT_X0Y0]
set_property IS_SOFT 1 [get_pblocks SLOT_X0Y0_TO_SLOT_X0Y0]
resize_pblock SLOT_X0Y0_TO_SLOT_X0Y0 -add {CLOCKREGION_X0Y0:CLOCKREGION_X3Y3}
set expected_cells [dict create {A_0(_fifo)?} \"A_0\" {B_0(_fifo)?} \"B_0\" {fifo_VecAdd(_fifo)?} \"fifo_VecAdd\"]
set cells [get_cells -quiet -hierarchical -regexp -filter [format {NAME =~ \"^(.*/)?(%s)(/.*)?$\"} [join [dict keys $expected_cells] |]]]
set cell_names {}
if {[llength $cells]} { set cell_names [get_property NAME $cells] }
dict for {path description} $expected_cells {
  if {[lsearch -regexp $cell_names [format {^(.*/)?%s(/.*)?$} $path]] < 0} {
    error \"TAPA floorplan ERROR: expected cell `$description` was not found\"
  }
}
add_cells_to_pblock SLOT_X0Y0_TO_SLOT_X0Y0 $cells
set tapa_reset_pins [get_pins -quiet -of_objects [get_cells -quiet -hierarchical __tapa_global_controller] -filter {REF_PIN_NAME == fabric_reset_n}]
set tapa_reset_nets [concat [get_nets -quiet -of_objects $tapa_reset_pins] [get_nets -quiet -hierarchical *peripheral_aresetn*]]
if {[llength $tapa_reset_nets]} {
  set_false_path -quiet -through [get_nets -quiet -top_net_of_hierarchical_group -segments $tapa_reset_nets]
}
";
        assert_eq!(emit_xdc(&result, &device, None).expect("render"), expected);
    }

    #[test]
    #[allow(
        clippy::literal_string_with_formatting_args,
        reason = "the golden XDC contains literal Tcl braces, not format args"
    )]
    fn golden_xdc_for_a_platform_child_pblock() {
        let xdc = render("u280", &[("Worker_0", Coor::slot(1, 1))], Vec::new());
        let expected = "\
set tapa_platform_pblocks [dict create]
foreach pblock [get_pblocks -quiet] {
  dict set tapa_platform_pblocks $pblock [get_property PARENT $pblock]
}
create_pblock SLOT_X1Y1_TO_SLOT_X1Y1
set_property EXCLUDE_PLACEMENT 0 [get_pblocks SLOT_X1Y1_TO_SLOT_X1Y1]
set_property CONTAIN_ROUTING 0 [get_pblocks SLOT_X1Y1_TO_SLOT_X1Y1]
set_property IS_SOFT 1 [get_pblocks SLOT_X1Y1_TO_SLOT_X1Y1]
set_property PARENT pblock_dynamic_region [get_pblocks SLOT_X1Y1_TO_SLOT_X1Y1]
resize_pblock SLOT_X1Y1_TO_SLOT_X1Y1 -add {SLICE_X176Y240:SLICE_X196Y479}
resize_pblock SLOT_X1Y1_TO_SLOT_X1Y1 -add {DSP48E2_X25Y90:DSP48E2_X28Y185}
resize_pblock SLOT_X1Y1_TO_SLOT_X1Y1 -add {LAGUNA_X24Y120:LAGUNA_X27Y359}
resize_pblock SLOT_X1Y1_TO_SLOT_X1Y1 -add {RAMB18_X11Y96:RAMB18_X11Y191}
resize_pblock SLOT_X1Y1_TO_SLOT_X1Y1 -add {RAMB36_X11Y48:RAMB36_X11Y95}
resize_pblock SLOT_X1Y1_TO_SLOT_X1Y1 -add {URAM288_X4Y64:URAM288_X4Y127}
resize_pblock SLOT_X1Y1_TO_SLOT_X1Y1 -add {CLOCKREGION_X0Y4:CLOCKREGION_X5Y7}
resize_pblock SLOT_X1Y1_TO_SLOT_X1Y1 -remove {CLOCKREGION_X0Y4:CLOCKREGION_X3Y7}
set expected_cells [dict create {Worker_0(_fifo)?} \"Worker_0\"]
set cells [get_cells -quiet -hierarchical -regexp -filter [format {NAME =~ \"^(.*/)?(%s)(/.*)?$\"} [join [dict keys $expected_cells] |]]]
set cell_names {}
if {[llength $cells]} { set cell_names [get_property NAME $cells] }
dict for {path description} $expected_cells {
  if {[lsearch -regexp $cell_names [format {^(.*/)?%s(/.*)?$} $path]] < 0} {
    error \"TAPA floorplan ERROR: expected cell `$description` was not found\"
  }
}
add_cells_to_pblock SLOT_X1Y1_TO_SLOT_X1Y1 $cells
create_pblock TAPA_PARENT_CLIP_SLOT_X1Y1_TO_SLOT_X1Y1
set derived_ranges [get_property DERIVED_RANGES [get_pblocks SLOT_X1Y1_TO_SLOT_X1Y1]]
if {$derived_ranges ne \"\"} {
  resize_pblock TAPA_PARENT_CLIP_SLOT_X1Y1_TO_SLOT_X1Y1 -add $derived_ranges
}
set derived_ranges [get_property DERIVED_RANGES [get_pblocks pblock_dynamic_region]]
if {$derived_ranges ne \"\"} {
  resize_pblock TAPA_PARENT_CLIP_SLOT_X1Y1_TO_SLOT_X1Y1 -remove $derived_ranges
}
set derived_ranges [get_property DERIVED_RANGES [get_pblocks TAPA_PARENT_CLIP_SLOT_X1Y1_TO_SLOT_X1Y1]]
if {$derived_ranges ne \"\"} {
  resize_pblock SLOT_X1Y1_TO_SLOT_X1Y1 -remove $derived_ranges
}
delete_pblock -quiet TAPA_PARENT_CLIP_SLOT_X1Y1_TO_SLOT_X1Y1
dict for {pblock parent} $tapa_platform_pblocks {
  if {[get_property PARENT [get_pblocks $pblock]] ne $parent} {
    set_property PARENT $parent [get_pblocks $pblock]
  }
}
set tapa_reset_pins [get_pins -quiet -of_objects [get_cells -quiet -hierarchical __tapa_global_controller] -filter {REF_PIN_NAME == fabric_reset_n}]
set tapa_reset_nets [concat [get_nets -quiet -of_objects $tapa_reset_pins] [get_nets -quiet -hierarchical *peripheral_aresetn*]]
if {[llength $tapa_reset_nets]} {
  set_false_path -quiet -through [get_nets -quiet -top_net_of_hierarchical_group -segments $tapa_reset_nets]
}
";
        assert_eq!(xdc, expected);
    }

    #[test]
    fn v80_assigns_hierarchies_to_slrs_without_slot_pblocks() {
        let xdc = render("v80", &[("Worker_0", Coor::slot(0, 2))], Vec::new());

        assert!(xdc.contains("-filter [format {IS_PRIMITIVE == 0 && NAME =~ \""));
        assert!(xdc.contains("set_property USER_SLR_ASSIGNMENT SLR2 $cells"));
        let query = xdc
            .lines()
            .find(|line| line.starts_with("set cells "))
            .expect("placement query");
        assert!(query.contains("(%s)$"), "{query}");
        assert!(!query.contains("(/.*)?$"), "{query}");
        assert!(!xdc.contains("create_pblock"));
        assert!(!xdc.contains("resize_pblock"));
        assert!(!xdc.contains("add_cells_to_pblock"));
        assert!(!xdc.contains("pblock_slash"));
    }

    #[test]
    fn v80_crossing_pipeline_stages_keep_slr_and_sll_constraints() {
        let xdc = render(
            "v80",
            &[],
            vec![PipelineRoute {
                channel: stream("crossing_fifo"),
                route: vec![(0, 0), (0, 1), (0, 2)],
                scheme: PipelineScheme::Double,
                reg_regions: vec![(0, 0), (0, 1), (0, 2)],
            }],
        );

        for slr in 0..3 {
            assert!(
                xdc.contains(&format!("set_property USER_SLR_ASSIGNMENT SLR{slr} $cells")),
                "{xdc}"
            );
        }
        assert!(xdc.contains("set_property USER_SLL_REG TRUE $sll_regs"));
        for line in xdc.lines().filter(|line| line.starts_with("set cells ")) {
            assert!(
                line.contains("-filter [format {IS_PRIMITIVE == 0 && NAME =~ \""),
                "{line}"
            );
            assert!(!line.contains("(/.*)?$"), "stage roots only: {line}");
        }
        let sll_queries: Vec<_> = xdc
            .lines()
            .filter(|line| line.starts_with("set sll_regs "))
            .collect();
        assert!(!sll_queries.is_empty(), "{xdc}");
        for line in sll_queries {
            assert!(
                line.contains("-filter [format {IS_SEQUENTIAL == 1 && NAME =~ \""),
                "{line}"
            );
            assert!(line.contains("(/.*)?$"), "{line}");
        }
        assert!(!xdc.contains("create_pblock"));
        assert!(!xdc.contains("resize_pblock"));
    }

    #[test]
    fn v80_rejects_a_task_region_that_spans_slrs() {
        let device = select_device("v80", None).expect("v80");
        let result = placement(device, &[("Worker_0", Coor::span(0, 1, 0, 2))], Vec::new());
        let error =
            emit_xdc(&result, device, None).expect_err("one task cannot span multiple SLRs");

        assert!(error.to_string().contains("one atomic SLR per instance"));
    }

    #[test]
    fn large_pblocks_batch_hierarchy_queries_and_keep_missing_cell_checks() {
        let device = select_device("u250", None).expect("u250");
        let mut result = placement(device, &[], Vec::new());
        result.regions = (0..40)
            .map(|index| (format!("Worker_{index}"), Coor::slot(0, 0)))
            .collect();
        let xdc = emit_xdc(&result, device, None).expect("render");
        let section = pblock_section(&xdc, "SLOT_X0Y0_TO_SLOT_X0Y0");

        assert_eq!(section.matches("set cells [get_cells ").count(), 1);
        let query = section
            .lines()
            .find(|line| line.starts_with("set cells [get_cells "))
            .expect("batched cell query");
        assert_eq!(
            query.matches("^(.*/)?").count(),
            1,
            "common hierarchy prefix must be factored once: {query}"
        );
        assert!(
            query.contains("(%s)(/.*)?$\"} [join [dict keys $expected_cells] |]"),
            "{query}"
        );
        assert!(section.contains(&instance_pattern("Worker_39")));
        assert!(section.contains("dict for {path description} $expected_cells "));
        assert!(section.contains("lsearch -regexp $cell_names [format {^(.*/)?%s(/.*)?$} $path]"));
        assert!(section.contains("expected cell `$description` was not found"));
    }

    #[test]
    fn batched_sll_matches_are_marked_after_sequential_cell_validation() {
        let routes = (0..20)
            .map(|i| PipelineRoute {
                channel: stream(&format!("fifo_{i}")),
                route: vec![(0, 1), (0, 2)],
                scheme: PipelineScheme::Double,
                reg_regions: vec![(0, 1), (0, 2)],
            })
            .collect::<Vec<_>>();
        let xdc = render("u280", &[], routes.clone());
        assert_eq!(
            xdc.matches("get_cells -quiet -hierarchical -regexp")
                .count(),
            4
        );
        assert!(!xdc.contains("sll_cells"), "{xdc}");
        let sll_query = xdc
            .lines()
            .find(|line| line.starts_with("set sll_regs [get_cells "))
            .expect("batched SLL query");
        assert!(
            sll_query.contains("-filter [format {IS_SEQUENTIAL == 1 && NAME =~ \"^(.*/)?("),
            "{sll_query}"
        );
        assert_eq!(sll_query.matches("^(.*/)?").count(), 1, "{sll_query}");
        assert!(
            sll_query.contains("(%s)(/.*)?$\"} [join [dict keys $expected_cells] |]"),
            "{sll_query}"
        );
        assert!(
            xdc.contains("dict set sll_reg_parent_set [regsub {/[^/]*$} $name {}] 1"),
            "{xdc}"
        );
        assert!(!xdc.contains("lmap "), "{xdc}");
        let (_, after) = xdc
            .split_once("set cell_names [dict keys $sll_reg_parent_set]")
            .expect("sequential parent names");
        let (check, _) = after
            .split_once("set_property USER_SLL_REG TRUE $sll_regs")
            .expect("SLL cells marked");
        assert!(
            check.contains("lsearch -regexp $cell_names [format {^(.*/)?%s(/.*)?$} $path]"),
            "{check}"
        );
        assert!(
            check.contains("expected sequential cells in `$description` were not found"),
            "{check}"
        );

        let hierarchy_xdc = render("v80", &[], routes);
        let hierarchy_query = hierarchy_xdc
            .lines()
            .find(|line| line.starts_with("set cells [get_cells "))
            .expect("batched SLR query");
        assert!(
            hierarchy_query.contains("-filter [format {IS_PRIMITIVE == 0 && NAME =~ \"^(.*/)?("),
            "{hierarchy_query}"
        );
        assert_eq!(
            hierarchy_query.matches("^(.*/)?").count(),
            1,
            "{hierarchy_query}"
        );
        assert!(
            hierarchy_query.contains("(%s)$\"} [join [dict keys $expected_cells] |]"),
            "{hierarchy_query}"
        );
        assert!(!hierarchy_query.contains("(/.*)?$"), "{hierarchy_query}");
    }

    #[test]
    fn every_final_pblock_is_soft_with_ordered_properties() {
        let xdc = render(
            "u280",
            &[("A_0", Coor::slot(0, 0)), ("B_0", Coor::slot(1, 1))],
            Vec::new(),
        );

        let pblock_count = xdc.matches("create_pblock SLOT_").count();
        assert_eq!(pblock_count, 2);
        assert_eq!(
            xdc.matches("set_property EXCLUDE_PLACEMENT 0 ").count(),
            pblock_count
        );
        assert_eq!(
            xdc.matches("set_property CONTAIN_ROUTING 0 ").count(),
            pblock_count
        );
        assert_eq!(xdc.matches("set_property IS_SOFT 1 ").count(), pblock_count);

        for pblock in ["SLOT_X0Y0_TO_SLOT_X0Y0", "SLOT_X1Y1_TO_SLOT_X1Y1"] {
            let section = pblock_section(&xdc, pblock);
            let exclude = section
                .find("set_property EXCLUDE_PLACEMENT 0 ")
                .expect("EXCLUDE_PLACEMENT property");
            let contain = section
                .find("set_property CONTAIN_ROUTING 0 ")
                .expect("CONTAIN_ROUTING property");
            let soft = section
                .find("set_property IS_SOFT 1 ")
                .expect("IS_SOFT property");
            let resize = section.find("resize_pblock ").expect("pblock resize");
            assert!(
                exclude < contain && contain < soft && soft < resize,
                "{section}"
            );
        }
    }

    #[test]
    fn xdc_separates_a_task_and_a_fifo_with_the_same_rtl_stem() {
        use crate::graph::fixtures;
        use crate::{plan_with_inputs, render_xdc, PlanInputs, PlanOptions};

        let large = Area {
            lut: 120_000,
            ..Area::default()
        };
        // B and the named task cannot share a slot. Name the producer for a
        // crossing, then an independent task for a local FIFO. Swap the
        // bracketed spellings so the keys alone cannot identify the FIFO.
        for (owner, producer, task, fifo) in [
            ("A", large, "q_0[1]_Top", "q[0]_1"),
            ("C", Area::default(), "q[0]_1_Top", "q_0[1]"),
        ] {
            let mut graph = fixtures::design("Top", &[("A", producer), ("B", large), ("C", large)]);
            fixtures::connect(&mut graph, fifo, ("A", "out"), ("B", "in"), 32, 2);
            let top = graph.tasks.get_mut("Top").unwrap();
            top.tasks.get_mut(owner).unwrap()[0].name = Some(task.into());
            graph.validate().unwrap();
            let mut state = tapa_ir::WorkState::new(graph);
            state.flow.part_num = Some("xcu280-fsvh2892-2L-e".into());
            let flat = tapa_ir::transforms::flatten_with_origins(&state.graph).unwrap();
            let inputs = PlanInputs {
                projection: Some(&flat),
                ..PlanInputs::default()
            };
            let mut result = plan_with_inputs(&state, &PlanOptions::default(), &inputs).unwrap();
            let top = &flat.flat.tasks["Top"];
            let xdc = render_xdc(&result, Some(top)).unwrap();
            let cells = |key: &str| pblock_section(&xdc, &result.regions[key].to_string());
            assert_ne!(result.regions[task], result.regions["B_0"]);
            assert!(!xdc.contains("q_0_1_Top(_fifo)?"));
            assert!(cells(task).contains("{q_0_1_Top}"));
            if owner == "A" {
                assert!(cells("B_0").contains("{q_0_1_Top_fifo/TAPA_HS_TAIL}"));
                let standalone = render_xdc(&result, None).unwrap();
                assert!(!standalone.contains("q_0_1_Top(_fifo)?"));
                assert!(standalone.contains("{q_0_1_Top}"));
                assert!(standalone.contains("{q_0_1_Top_fifo/TAPA_HS_TAIL}"));
                let mut sparse = result.clone();
                sparse.regions.remove(&format!("{fifo}_Top")).unwrap();
                assert_eq!(standalone, render_xdc(&sparse, None).unwrap());
                // A later valid occurrence must not mask a reversed route
                // for the named producer, even with the same RTL stem.
                let mut reversed = result
                    .routes
                    .iter()
                    .find(|r| matches!(r.channel, RoutedChannel::Stream { .. }))
                    .unwrap()
                    .clone();
                reversed.route.reverse();
                result.routes.insert(0, reversed);
                let error = render_xdc(&result, Some(&flat.flat.tasks["Top"])).unwrap_err();
                assert!(error
                    .to_string()
                    .contains("conflicts with producer placement"));
            } else {
                assert!(cells("B_0").contains("{q_0_1_Top_fifo}"));
                let error = render_xdc(&result, None).unwrap_err().to_string();
                assert!(error.contains(task) && error.contains(fifo), "{error}");
                for name in [task, &format!("{fifo}_Top")] {
                    let mut sparse = result.clone();
                    sparse.regions.remove(name).unwrap();
                    let output = render_xdc(&sparse, Some(top)).unwrap();
                    assert!(!output.contains("q_0_1_Top(_fifo)?"));
                    assert!(output.contains(if name == task {
                        "{q_0_1_Top_fifo}"
                    } else {
                        "{q_0_1_Top}"
                    }));
                }
            }
        }
    }

    #[test]
    fn unrouted_streams_need_a_common_slot_across_a_chain() {
        use crate::graph::fixtures::{connect, design};
        let mut graph = design("Top", &["A", "B", "C", "D"].map(|n| (n, Area::default())));
        // The middle link is checked first, before either end fixes its slot.
        for (fifo, a, b) in [("q", "B", "C"), ("r", "A", "B"), ("s", "C", "D")] {
            connect(&mut graph, fifo, (a, "out"), (b, "in"), 32, 2);
        }
        let top = Some(&graph.tasks["Top"]);
        let wide = Coor::span(0, 0, 1, 0);
        let mut plan = placement(
            select_device("u280", None).unwrap(),
            &[
                ("A_0", Coor::slot(0, 0)),
                ("B_0", wide),
                ("C_0", wide),
                ("D_0", Coor::slot(1, 0)),
            ],
            Vec::new(),
        );
        let err = crate::render_xdc(&plan, top).unwrap_err();
        assert!(err.to_string().contains("missing its route"), "{err}");
        plan.regions.remove("B_0");
        crate::render_xdc(&plan, top).unwrap();
    }

    #[test]
    fn a_placement_key_selects_only_its_declared_cells() {
        use crate::graph::fixtures;
        let mut graph = fixtures::design("Top", &[("A", Area::default()), ("B", Area::default())]);
        let top = graph.tasks.get_mut("Top").unwrap();
        top.tasks.get_mut("A").unwrap()[0].name = Some("foo".into());
        top.tasks.get_mut("B").unwrap()[0].name = Some("foo_fifo".into());
        let mut plan = placement(
            select_device("u280", None).unwrap(),
            &[("foo", Coor::slot(0, 0)), ("foo_fifo", Coor::slot(0, 1))],
            Vec::new(),
        );
        let xdc = crate::render_xdc(&plan, Some(top)).unwrap();
        assert!(slot_section(&xdc, (0, 0)).contains("{foo}"));
        assert!(slot_section(&xdc, (0, 1)).contains("{foo_fifo}"));
        plan.regions.remove("foo_fifo");
        let sparse = crate::render_xdc(&plan, Some(top)).unwrap();
        assert!(sparse.contains("{foo}"));
        assert!(!sparse.contains("foo_fifo"));

        // A direct plan can use the very same key for a task and a FIFO.
        top.tasks.get_mut("B").unwrap()[0].name = None;
        fixtures::connect(&mut graph, "foo", ("A", "out"), ("B", "in"), 32, 2);
        let top = &graph.tasks["Top"];
        let fifo = crate::render_xdc(&plan, Some(top)).unwrap();
        assert!(fifo.contains("{foo_fifo}") && !fifo.contains("{foo}"));
        // The Tail key leaves the producer free. Its Launch and stream
        // paths must still agree on where that producer actually sits.
        plan.routes.push(PipelineRoute {
            channel: RoutedChannel::Control {
                instance: "foo".into(),
                channel: ControlChannel::Launch,
            },
            route: vec![(0, 0), (1, 0)],
            scheme: PipelineScheme::Single,
            reg_regions: Vec::new(),
        });
        crate::render_xdc(&plan, Some(top)).unwrap();
        plan.routes.push(PipelineRoute {
            channel: stream("foo"),
            route: vec![(0, 1), (0, 0)],
            ..plan.routes[0].clone()
        });
        let error = crate::render_xdc(&plan, Some(top)).unwrap_err();
        assert!(
            error.to_string().contains("conflicts with child placement"),
            "{error}"
        );
        plan.routes.clear();
        let slot = Coor::slot(0, 0);
        plan.regions
            .insert(global_controller_instance_name().into(), slot);
        plan.regions
            .insert(local_controller_instance_name("foo"), slot);
        let both = crate::render_xdc(&plan, Some(top)).unwrap();
        assert!(both.contains("{foo_fifo}") && both.contains("{foo}"));
    }

    #[test]
    fn inferred_frame_banks_own_the_suffixed_path() {
        use crate::graph::fixtures::{arg, task_graph, typed_port};
        use crate::graph::{FloorGraph, GraphError};

        let mut lanes = typed_port("ostreams", "q", "int", 32);
        lanes["chan_count"] = 1.into();
        let mut frame = typed_port("oframes", "out", "int", 32);
        frame["frame"] = 4.into();
        let fixture = |name| {
            task_graph(
                "Top",
                tapa_ir::Target::XilinxHls,
                serde_json::json!({
                    "Top": {"level": "upper", "ports": [lanes], "tasks": {
                        "A": [{"name": name, "args": {}}],
                        "B": [{"args": {"out": arg("q[0]", "oframes")}}]
                    }},
                    "A": {"level": "lower", "ports": []},
                    "B": {"level": "lower", "ports": [frame]}
                }),
            )
        };
        let graph = fixture("q_0");
        let floor = FloorGraph::build(&graph).unwrap();
        let mut result = placement(select_device("u280", None).unwrap(), &[], Vec::new());
        result.regions = floor.materialize_regions(&[(1, 1), (0, 0)]).unwrap();
        let xdc = crate::render_xdc(&result, Some(&graph.tasks["Top"])).unwrap();
        assert!(slot_section(&xdc, (1, 1)).contains("{q_0}"));
        assert!(slot_section(&xdc, (0, 0)).contains("{q_0_fifo}"));
        // A confirmed shared key names both the task and the inferred bank.
        let shared = fixture("q[0]");
        let slot = Coor::slot(0, 0);
        result
            .regions
            .insert(global_controller_instance_name().into(), slot);
        result
            .regions
            .insert(local_controller_instance_name("q[0]"), slot);
        result.regions.remove("q_0");
        let xdc = crate::render_xdc(&result, Some(&shared.tasks["Top"])).unwrap();
        let cells = slot_section(&xdc, (0, 0));
        assert!(cells.contains("{q_0}") && cells.contains("{q_0_fifo}"));
        assert!(matches!(
            FloorGraph::build(&fixture("q_0_fifo")),
            Err(GraphError::NameConflict { name, .. }) if name == "q_0_fifo"
        ));
    }

    #[test]
    fn cell_regex_disambiguates_prefix_indices_and_matches_fifo_suffix() {
        let slot = Coor::slot(0, 0);
        let xdc = render(
            "u280",
            &[
                ("PEG_Xvec_1", slot),
                ("PEG_Xvec_10", slot),
                ("PE_inst[13]_Serpens", slot),
                ("Arbiter_Y_3", slot),
                ("Module1Func#1", slot),
            ],
            Vec::new(),
        );
        let query = slot_section(&xdc, (0, 0));
        // Both names must end at a path boundary, with or without the
        // literal FIFO suffix. PEG_Xvec_1 cannot capture PEG_Xvec_10.
        for stem in [
            "PEG_Xvec_1",
            "PEG_Xvec_10",
            "PE_inst_13_Serpens",
            "Arbiter_Y_3",
            "Module1Func_1",
        ] {
            assert!(query.contains(&format!("{{{stem}(_fifo)?}}")), "{query}");
        }
        assert!(query.contains("^(.*/)?(%s)(/.*)?$"), "{query}");
        assert!(
            query.contains("[join [dict keys $expected_cells] |]"),
            "{query}"
        );
    }

    #[test]
    #[allow(
        clippy::literal_string_with_formatting_args,
        reason = "the expected XDC contains literal Tcl braces, not format args"
    )]
    fn multi_range_operations_emit_one_braced_tcl_argument() {
        let mut device = crate::device::model::test_grid("custom", 1, 1);
        device.slots[0].pblock_ranges = vec![
            "-add CLOCKREGION_X0Y0:CLOCKREGION_X1Y1 CLOCKREGION_X2Y0:CLOCKREGION_X3Y3".to_string(),
            "-remove CLOCKREGION_X0Y0:CLOCKREGION_X0Y0".to_string(),
            "-add {CLOCKREGION_X0Y0:CLOCKREGION_X1Y1 CLOCKREGION_X2Y0:CLOCKREGION_X3Y3}"
                .to_string(),
        ];
        let region = device.slots[0].coor();
        let plan = placement(&device, &[("T", region)], Vec::new());
        let xdc = emit_xdc(&plan, &device, None).unwrap();
        let prefix = format!("resize_pblock {region} ");
        assert_eq!(
            xdc.lines()
                .filter_map(|s| s.strip_prefix(&prefix))
                .collect::<Vec<_>>(),
            [
                "-add {CLOCKREGION_X0Y0:CLOCKREGION_X1Y1 CLOCKREGION_X2Y0:CLOCKREGION_X3Y3}",
                "-remove {CLOCKREGION_X0Y0:CLOCKREGION_X0Y0}",
                "-add {CLOCKREGION_X0Y0:CLOCKREGION_X1Y1 CLOCKREGION_X2Y0:CLOCKREGION_X3Y3}",
            ],
            "every payload is exactly one Tcl list argument",
        );

        device.slots[0].pblock_ranges = vec!["-add {  }".into()];
        let error = device.validate().unwrap_err();
        assert!(
            matches!(emit_xdc(&plan, &device, None), Err(XdcError::InvalidDevice(e)) if e == error)
        );
    }

    #[test]
    #[allow(
        clippy::literal_string_with_formatting_args,
        reason = "the expected XDC contains literal Tcl braces, not format args"
    )]
    fn multi_slot_region_unions_ranges() {
        let xdc = render("u280", &[("T", Coor::span(0, 1, 1, 1))], Vec::new());
        assert!(
            xdc.contains(
                "resize_pblock TAPA_SLOT_UNION_SLOT_X0Y1_TO_SLOT_X1Y1_0 -remove \
                 {CLOCKREGION_X4Y4:CLOCKREGION_X7Y7}"
            ),
            "left slot must subtract only the right half:\n{xdc}"
        );
        assert!(
            xdc.contains(
                "resize_pblock TAPA_SLOT_UNION_SLOT_X0Y1_TO_SLOT_X1Y1_1 -remove \
                 {CLOCKREGION_X0Y4:CLOCKREGION_X3Y7}"
            ),
            "right slot must subtract only the left half:\n{xdc}"
        );
        assert_eq!(
            xdc.matches("set slot_ranges [get_property DERIVED_RANGES")
                .count(),
            2,
            "each atomic slot must be derived independently before union"
        );
        assert_eq!(
            xdc.matches("resize_pblock SLOT_X0Y1_TO_SLOT_X1Y1 -add $slot_ranges")
                .count(),
            2,
        );
    }

    #[test]
    fn crossing_pipeline_children_are_constrained_stage_by_stage() {
        let xdc = render(
            "u280",
            &[
                ("producer_0", Coor::slot(0, 0)),
                ("consumer_0", Coor::slot(1, 1)),
                // This old alias must not pin the whole split pipeline.
                ("fifo_0", Coor::slot(1, 1)),
            ],
            vec![PipelineRoute {
                channel: stream("fifo_0"),
                route: vec![(0, 0), (1, 0), (1, 1)],
                scheme: PipelineScheme::Double,
                reg_regions: vec![(0, 0), (1, 0)],
            }],
        );

        assert_pipeline(
            &xdc,
            "fifo_0_fifo",
            "fifo_0",
            &[(0, 0), (0, 0), (1, 0), (1, 1)],
        );
        assert!(slot_section(&xdc, (1, 1)).contains(&instance_pattern("consumer_0")));
        assert!(
            !xdc.contains(&instance_pattern("fifo_0")),
            "the crossing's monolithic parent must not receive a placement constraint:\n{xdc}"
        );
    }

    #[test]
    fn zero_body_crossing_still_constrains_head_and_tail() {
        let xdc = render(
            "u280",
            &[("fifo_adjacent", Coor::slot(0, 1))],
            vec![PipelineRoute {
                channel: stream("fifo_adjacent"),
                route: vec![(0, 0), (0, 1)],
                scheme: PipelineScheme::Single,
                reg_regions: Vec::new(),
            }],
        );

        assert_pipeline(
            &xdc,
            "fifo_adjacent_fifo",
            "fifo_adjacent",
            &[(0, 0), (0, 1)],
        );
        assert!(!xdc.contains("TAPA_HS_BODY\\["), "{xdc}");
    }

    #[test]
    fn sll_guidance_marks_both_vertical_body_groups_only() {
        let xdc = render(
            "u280",
            &[],
            vec![
                PipelineRoute {
                    channel: stream("double_vertical"),
                    route: vec![(0, 0), (0, 1)],
                    scheme: PipelineScheme::Double,
                    reg_regions: vec![(0, 0), (0, 1)],
                },
                PipelineRoute {
                    channel: stream("mixed"),
                    route: vec![(0, 0), (1, 0), (1, 1)],
                    scheme: PipelineScheme::SingleHDoubleV,
                    reg_regions: vec![(1, 0), (1, 0), (1, 1)],
                },
                PipelineRoute {
                    channel: stream("single_vertical"),
                    route: vec![(0, 0), (0, 1), (0, 2)],
                    scheme: PipelineScheme::Single,
                    reg_regions: vec![(0, 1)],
                },
            ],
        );

        for (pipeline, body, guided) in [
            ("double_vertical_fifo", 0, true),
            ("double_vertical_fifo", 1, true),
            ("mixed_fifo", 0, false),
            ("mixed_fifo", 1, true),
            ("mixed_fifo", 2, true),
            ("single_vertical_fifo", 0, false),
        ] {
            let pattern = pipeline_body_regex(pipeline, body);
            // Placement checks every path. Only vertical double stages
            // appear a second time in the sequential register query.
            assert_eq!(
                xdc.matches(&pattern).count(),
                1 + usize::from(guided),
                "{xdc}"
            );
        }
        assert_eq!(
            xdc.matches("set_property USER_SLL_REG TRUE $sll_regs")
                .count(),
            4,
            "{xdc}"
        );
    }

    #[test]
    fn axi_channel_pipeline_uses_its_typed_hierarchy_and_route_direction() {
        let instance = "Reader_0";
        let endpoint = AxiEndpoint {
            instance: instance.into(),
            port: "mem".to_string(),
            top_port: "data".to_string(),
        };
        let pipeline = "__tapa_axi_data_r";
        let bridge = async_mmap_bridge_instance_name(&endpoint.top_port);
        let description = format!(
            "{}.{} {}",
            endpoint.instance,
            endpoint.port,
            AxiChannel::ReadData.rtl_name(),
        );
        let device = select_device("u280", None).unwrap();
        let mut plan = placement(
            device,
            &[(instance, Coor::slot(1, 0)), (&bridge, Coor::slot(1, 0))],
            vec![PipelineRoute {
                channel: RoutedChannel::Axi {
                    endpoint,
                    bank: MemoryBank::Hbm { index: 0 },
                    channel: AxiChannel::ReadData,
                },
                // Read data runs from the bank to the child.
                route: vec![(0, 0), (1, 0)],
                scheme: PipelineScheme::Double,
                reg_regions: vec![(0, 0), (1, 0)],
            }],
        );

        let xdc = emit_xdc(&plan, device, None).unwrap();
        assert_pipeline(
            &xdc,
            pipeline,
            &description,
            &[(0, 0), (0, 0), (1, 0), (1, 0)],
        );
        let child = slot_section(&xdc, (1, 0));
        assert!(child.contains(&instance_pattern(&bridge)), "{child}");
        assert_missing_cell_is_fatal(&xdc, &bridge);

        // The route still reaches its child, but HBM[0] is not in X1Y1.
        plan.routes[0].route[0] = (1, 1);
        plan.routes[0].reg_regions[0] = (1, 1);
        let error = emit_xdc(&plan, device, None).unwrap_err().to_string();
        assert!(error.contains("no fabric terminal for HBM[0]"), "{error}");
    }

    #[test]
    fn distributed_controllers_and_control_stages_are_constrained() {
        let instance = "worker#0";
        let global = global_controller_instance_name();
        let local = local_controller_instance_name(instance);
        let pipeline = control_pipeline_instance_name(instance, ControlChannel::Launch);
        let xdc = render(
            "u280",
            &[
                (global, Coor::slot(0, 0)),
                ("control_s_axi_U", Coor::slot(0, 0)),
                (instance, Coor::slot(0, 2)),
                (&local, Coor::slot(0, 2)),
            ],
            vec![PipelineRoute {
                channel: RoutedChannel::Control {
                    instance: instance.to_string(),
                    channel: ControlChannel::Launch,
                },
                route: vec![(0, 0), (0, 1), (0, 2)],
                scheme: PipelineScheme::Single,
                reg_regions: vec![(0, 1)],
            }],
        );

        assert_pipeline(
            &xdc,
            &pipeline,
            "worker#0 launch",
            &[(0, 0), (0, 1), (0, 2)],
        );
        for (slot, name) in [
            ((0, 0), global),
            ((0, 0), "control_s_axi_U"),
            ((0, 2), local.as_str()),
        ] {
            let section = slot_section(&xdc, slot);
            assert!(section.contains(&instance_pattern(name)), "{section}");
            assert_missing_cell_is_fatal(&xdc, name);
        }
    }

    fn stream(fifo: &str) -> RoutedChannel {
        RoutedChannel::Stream { fifo: fifo.into() }
    }

    fn render(part: &str, regions: &[(&str, Coor)], routes: Vec<PipelineRoute>) -> String {
        let device = select_device(part, None).expect("test device");
        emit_xdc(&placement(device, regions, routes), device, None).expect("render")
    }

    fn placement(
        device: &Device,
        regions: &[(&str, Coor)],
        routes: Vec<PipelineRoute>,
    ) -> FloorplanResult {
        FloorplanResult {
            device: device.key.clone(),
            grid: (device.cols, device.rows),
            regions: regions
                .iter()
                .map(|&(name, slot)| (name.into(), slot))
                .collect(),
            routes,
            slot_usage: BTreeMap::new(),
        }
    }

    #[test]
    fn malformed_results_are_rejected_instead_of_emitted() {
        let device = select_device("u280", None).expect("u280");
        let slot = Coor::slot(0, 0);

        let wrong_device = placement(select_device("u250", None).expect("u250"), &[], Vec::new());
        assert!(matches!(
            emit_xdc(&wrong_device, device, None),
            Err(XdcError::DeviceMismatch { .. })
        ));

        let wrong_grid = FloorplanResult {
            grid: (1, 3),
            ..placement(device, &[], Vec::new())
        };
        assert!(matches!(
            emit_xdc(&wrong_grid, device, None),
            Err(XdcError::GridMismatch { .. })
        ));

        for bad in [
            Coor::slot(9, 9),
            Coor::span(1, 1, 0, 1),
            Coor::span(0, 0, u32::MAX, 0),
            Coor::span(0, 0, 0, u32::MAX),
        ] {
            let result = placement(device, &[("T", bad)], Vec::new());
            assert!(
                matches!(
                    emit_xdc(&result, device, None),
                    Err(XdcError::InvalidRegion { .. })
                ),
                "{bad} must fail"
            );
        }

        let mut routed = placement(
            device,
            &[("fifo_0", slot)],
            vec![PipelineRoute {
                channel: stream("fifo_0"),
                route: Vec::new(),
                scheme: PipelineScheme::Double,
                reg_regions: Vec::new(),
            }],
        );
        assert!(matches!(
            emit_xdc(&routed, device, None),
            Err(XdcError::EmptyRoute { .. })
        ));

        routed.routes[0].route = vec![(0, 0), (9, 9)];
        assert!(matches!(
            emit_xdc(&routed, device, None),
            Err(XdcError::InvalidRegion { .. })
        ));
        routed.routes[0].route[1] = (0, 1);
        routed.routes[0].reg_regions.push((9, 9));
        assert!(matches!(
            emit_xdc(&routed, device, None),
            Err(XdcError::InvalidRegion { .. })
        ));

        // A real slot is still invalid for a Body outside this FIFO's path.
        routed.routes[0].reg_regions[0] = (1, 0);
        let error = emit_xdc(&routed, device, None).unwrap_err();
        assert!(matches!(error, XdcError::InvalidRoute(detail)
            if detail.contains("fifo_0") && detail.contains("SLOT_X1Y0")));

        let ambiguous = placement(device, &[("foo", slot), ("foo_fifo", slot)], Vec::new());
        assert!(matches!(
            emit_xdc(&ambiguous, device, None),
            Err(XdcError::AmbiguousFifoSuffix { .. })
        ));
    }

    #[test]
    fn missing_cell_diagnostic_escapes_tcl_syntax() {
        // A diagnostic label is Tcl data. Quotes and substitutions must
        // preserve the original text and never run embedded commands.
        for (name, escaped) in [
            ("fifo[0]$quoted\"", "fifo\\[0]\\$quoted\\\""),
            ("worker{", r"worker\{"),
            ("worker}", r"worker\}"),
            (r"worker\}", r"worker\\\}"),
            (r"worker\\{", r"worker\\\\\{"),
        ] {
            let xdc = render("u280", &[(name, Coor::slot(0, 0))], Vec::new());

            assert_missing_cell_is_fatal(&xdc, escaped);
            assert!(xdc.contains(&format!(r#"}} "{escaped}"]"#)), "{xdc}");
        }
    }

    fn assert_missing_cell_is_fatal(xdc: &str, description: &str) {
        let label = format!(r#""{description}""#);
        assert!(xdc.contains(&label), "missing {label} in:\n{xdc}");
        assert!(
            xdc.contains(
                r#"if {[lsearch -regexp $cell_names [format {^(.*/)?%s(/.*)?$} $path]] < 0} {
    error "TAPA floorplan ERROR: expected cell `$description` was not found""#
            ),
            "{xdc}"
        );
        assert!(
            xdc.contains("get_cells -quiet -hierarchical -regexp"),
            "{xdc}"
        );
        assert!(!xdc.contains("TAPA floorplan WARNING"), "{xdc}");
    }

    fn pblock_section<'a>(xdc: &'a str, pblock: &str) -> &'a str {
        let marker = format!("create_pblock {pblock}\n");
        let start = xdc.find(&marker).expect("pblock exists");
        let rest = &xdc[start + marker.len()..];
        let end = rest.find("\ncreate_pblock ").unwrap_or(rest.len());
        &rest[..end]
    }
}
