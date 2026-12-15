//! Implementation XDC emission: turn a [`FloorplanResult`] plus its [`Device`]
//! into the placement and timing constraints Vivado applies during implementation.
//!
//! Cells are matched with hierarchical wildcards so they still resolve once
//! `v++` places the kernel below a platform prefix and synthesis flattens names.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{self, Write};

use tapa_ir::floorplan::slot_tag;
use tapa_ir::port::{sanitize_array_name, sanitize_identifier_name};
use tapa_ir::{
    axi_pipeline_instance_name, control_pipeline_instance_name, global_controller_instance_name,
    FloorplanResult, PipelineRoute, PipelineScheme, RoutedChannel,
};

use crate::device::model::{pblock_operation, Coor, Device, PlacementStyle};

const BATCHED_CELL_MATCH_THRESHOLD: usize = 16;

macro_rules! line {
    ($out:expr, $($args:tt)*) => {
        writeln!($out, $($args)*).expect("String write is infallible")
    };
}

/// Why a [`FloorplanResult`] could not be rendered as XDC constraints.
#[derive(Debug, thiserror::Error)]
pub enum XdcError {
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
    /// A region or route stage is not a valid in-device slot rectangle.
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
    /// One region key is another key plus the `_fifo` suffix, so the first
    /// key's cell pattern would also claim the second key's hierarchy.
    #[error("region keys `{first}` and `{second}` collide under the optional `_fifo` cell-pattern suffix")]
    AmbiguousFifoSuffix {
        /// The base key.
        first: String,
        /// The key equal to `{first}_fifo` after sanitization.
        second: String,
    },
}

struct CellMatch {
    /// Path relative to any platform prefix, without hierarchy anchors.
    path: String,
    description: String,
    user_sll_reg: bool,
}

fn region_matches(
    result: &FloorplanResult,
    flat_top: Option<&tapa_ir::Task>,
    routed_streams: &BTreeSet<&str>,
) -> Result<BTreeMap<Coor, Vec<CellMatch>>, XdcError> {
    // A task and a FIFO can share a sanitized stem, e.g. q_0_Top and
    // q[0]_Top. Only the FIFO owns the suffixed hierarchy. Routes identify
    // split FIFOs even when rendering a persisted result without the graph.
    let is_fifo = |key: &str| {
        routed_streams.contains(key) || flat_top.is_some_and(|top| top.fifos.contains_key(key))
    };
    let mut sanitized = BTreeMap::new();
    let mut exact = BTreeMap::new();
    for key in result.regions.keys() {
        if let Some(previous) = sanitized.insert(sanitize_identifier_name(key), key) {
            let (task, fifo) = match (is_fifo(previous), is_fifo(key)) {
                (true, false) => (key, previous),
                (false, true) => (previous, key),
                _ => continue,
            };
            let stem = regex_escape(&sanitize_identifier_name(task));
            exact.insert(fifo, format!("{stem}_fifo"));
            exact.insert(task, stem);
        }
    }
    for (name, first) in &sanitized {
        if let Some(second) = sanitized.get(&format!("{name}_fifo")) {
            return Err(XdcError::AmbiguousFifoSuffix {
                first: (*first).clone(),
                second: (*second).clone(),
            });
        }
    }

    // Group cell matches by physical region so each placement constraint is emitted once.
    let mut by_region: BTreeMap<Coor, Vec<CellMatch>> = BTreeMap::new();
    let mut add_cell = |region: Coor, path, description, user_sll_reg| {
        by_region.entry(region).or_default().push(CellMatch {
            path,
            description,
            user_sll_reg,
        });
    };
    for (instance, region) in &result.regions {
        if routed_streams.contains(instance.as_str()) {
            continue;
        }
        let path = exact
            .remove(instance)
            .unwrap_or_else(|| cell_path(instance));
        add_cell(*region, path, instance.clone(), false);
    }

    for route in &result.routes {
        let (pipeline_instance, description) = match &route.channel {
            RoutedChannel::Stream { fifo } => {
                (format!("{}_fifo", sanitize_array_name(fifo)), fifo.clone())
            }
            RoutedChannel::Axi {
                endpoint, channel, ..
            } => (
                axi_pipeline_instance_name(endpoint, *channel),
                format!(
                    "{}.{} {}",
                    endpoint.instance,
                    endpoint.port,
                    channel.rtl_name()
                ),
            ),
            RoutedChannel::Control { instance, channel } => (
                control_pipeline_instance_name(instance, *channel),
                format!("{instance} {}", channel.rtl_name()),
            ),
        };
        let path = regex_escape(&pipeline_instance);
        let (head_region, tail_region) = route
            .route
            .first()
            .zip(route.route.last())
            .expect("validate_result rejects a route with no slots");

        add_cell(
            Coor::slot(head_region.0, head_region.1),
            // The combinational gate may retain its own hierarchy.
            format!("{path}/TAPA_HS_HEAD(_GATE)?"),
            format!("{description} Head"),
            false,
        );
        for (index, region) in route.reg_regions.iter().enumerate() {
            add_cell(
                Coor::slot(region.0, region.1),
                // Vivado separates a named generate scope with `/` or `.`.
                format!(r"{path}/TAPA_HS_BODY\[{index}\].*TAPA_HS_BODY_REG"),
                format!("{description} Body {index}"),
                user_sll_body(route, index),
            );
        }
        add_cell(
            Coor::slot(tail_region.0, tail_region.1),
            format!("{path}/TAPA_HS_TAIL"),
            format!("{description} Tail"),
            false,
        );
    }

    Ok(by_region)
}

/// Render the floorplan as XDC constraints, terminated by a newline.
///
/// The result is validated first: it must belong to `device`, every region
/// and route stage must be a valid in-device rectangle, every route must have
/// slots, and no two region keys may collide under the optional `_fifo`
/// cell-pattern suffix. Malformed persisted results are a hard error rather
/// than silently wrong or injectable Tcl.
pub fn emit_xdc(result: &FloorplanResult, device: &Device) -> Result<String, XdcError> {
    emit_xdc_with_top(result, device, None)
}

pub(crate) fn emit_xdc_with_top(
    result: &FloorplanResult,
    device: &Device,
    flat_top: Option<&tapa_ir::Task>,
) -> Result<String, XdcError> {
    let routed_streams = validate_result(result, device)?;
    let regions = region_matches(result, flat_top, &routed_streams)?;

    let mut xdc = String::new();
    let nests_in_platform =
        device.placement == PlacementStyle::Pblock && device.user_pblock_name.is_some();
    if nests_in_platform {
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
                add_cell_matches(&mut xdc, &matches, CellQuery::Slr(region.dl_y));
            }
            PlacementStyle::Pblock => add_region_pblock(&mut xdc, region, &matches, device),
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
) -> Result<BTreeSet<&'a str>, XdcError> {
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
    for &region in result.regions.values() {
        validate_region_rectangle(device, region)?;
        if device.placement == PlacementStyle::SlrAssignment && region.atomic_slot().is_none() {
            return Err(XdcError::InvalidRegion {
                region: region.to_string(),
                detail: "SLR-only placement requires one atomic SLR per instance".to_string(),
            });
        }
    }
    let mut routed_streams = BTreeSet::new();
    for route in &result.routes {
        if let RoutedChannel::Stream { fifo } = &route.channel {
            routed_streams.insert(fifo.as_str());
        }
        if route.route.is_empty() {
            return Err(XdcError::EmptyRoute {
                channel: format!("{:?}", route.channel),
            });
        }
        for &(x, y) in route.route.iter().chain(&route.reg_regions) {
            if device.slot(x, y).is_none() {
                return Err(XdcError::InvalidRegion {
                    region: slot_tag((x, y)),
                    detail: format!("slot is outside device `{}`", device.key),
                });
            }
        }
    }
    Ok(routed_streams)
}

/// A placement region must cover only slots that exist.
fn validate_region_rectangle(device: &Device, coor: Coor) -> Result<(), XdcError> {
    if coor.dl_x > coor.ur_x || coor.dl_y > coor.ur_y {
        return Err(XdcError::InvalidRegion {
            region: coor.to_string(),
            detail: "reversed rectangle".into(),
        });
    }
    if coor.ur_x >= device.cols || coor.ur_y >= device.rows {
        return Err(XdcError::InvalidRegion {
            region: coor.to_string(),
            detail: format!(
                "slot ({}, {}) is outside device `{}`",
                coor.ur_x, coor.ur_y, device.key,
            ),
        });
    }
    for (x, y) in coor.slot_coors() {
        if device.slot(x, y).is_none() {
            return Err(XdcError::InvalidRegion {
                region: coor.to_string(),
                detail: format!("slot ({x}, {y}) is outside device `{}`", device.key),
            });
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum CellQuery<'a> {
    Pblock(&'a str),
    Slr(u32),
    Sequential,
}

impl CellQuery<'_> {
    // A hierarchy assignment covers its descendants, so an SLR query selects
    // roots only. Pblocks and sequential register marking need descendants.
    fn pattern(self, path: impl fmt::Display) -> impl fmt::Display {
        let suffix = if matches!(self, Self::Slr(_)) {
            "$"
        } else {
            "(/.*)?$"
        };
        fmt::from_fn(move |f| write!(f, "^(.*/)?{path}{suffix}"))
    }

    fn select(self, xdc: &mut String, path: impl fmt::Display) {
        // The cheap property first lets Vivado short-circuit the regexp.
        let (variable, filter) = match self {
            Self::Pblock(_) => ("cells", ""),
            Self::Slr(_) => ("cells", "IS_PRIMITIVE == 0 && "),
            Self::Sequential => ("sll_regs", "IS_SEQUENTIAL == 1 && "),
        };
        let pattern = self.pattern(path);
        line!(
            xdc,
            r#"set {variable} [get_cells -quiet -hierarchical -regexp -filter {{{filter}NAME =~ "{pattern}"}}]"#
        );
    }

    fn apply(self, xdc: &mut String) {
        match self {
            Self::Pblock(name) => line!(xdc, "add_cells_to_pblock {name} $cells"),
            Self::Slr(slr) => line!(xdc, "set_property USER_SLR_ASSIGNMENT SLR{slr} $cells"),
            Self::Sequential => xdc.push_str("set_property USER_SLL_REG TRUE $sll_regs\n"),
        }
    }

    /// Query the whole region once, then require a match per path. Repeated
    /// hierarchy searches can cost an hour on a large Versal shell. Keep both
    /// anchors outside the alternation so Vivado scans each prefix only once.
    fn batch(self, xdc: &mut String, matches: &[CellMatch]) {
        let sequential = matches!(self, Self::Sequential);
        let paths = matches
            .iter()
            .filter(|cell| !sequential || cell.user_sll_reg)
            .map(|cell| cell.path.as_str())
            .collect::<Vec<_>>();
        if paths.is_empty() {
            return;
        }
        self.select(xdc, format_args!("({})", paths.join("|")));
        if sequential {
            xdc.push_str(r#"if {![llength $sll_regs]} { error "TAPA floorplan ERROR: expected sequential pipeline cells were not found" }
set sll_reg_parent_set [dict create]
foreach name [get_property NAME $sll_regs] {
  dict set sll_reg_parent_set [regsub {/[^/]*$} $name {}] 1
}
set sll_reg_parents [dict keys $sll_reg_parent_set]
set expected_sll_patterns [list"#);
        } else {
            xdc.push_str(r#"if {![llength $cells]} { error "TAPA floorplan ERROR: no expected cells were found" }
set cell_names [get_property NAME $cells]
set expected_patterns [list"#);
        }
        for path in paths {
            write!(xdc, " {{{}}}", self.pattern(path)).expect("String write is infallible");
        }
        xdc.push_str(if sequential {
            r#"]
foreach pattern $expected_sll_patterns {
  if {[lsearch -regexp $sll_reg_parents $pattern] < 0} {
    error "TAPA floorplan ERROR: expected sequential cells matching `$pattern` were not found"
  }
}
"#
        } else {
            r#"]
foreach pattern $expected_patterns {
  if {[lsearch -regexp $cell_names $pattern] < 0} {
    error "TAPA floorplan ERROR: expected cell matching `$pattern` was not found"
  }
}
"#
        });
        self.apply(xdc);
    }
}

fn add_region_pblock(xdc: &mut String, coor: Coor, matches: &[CellMatch], device: &Device) {
    let region = &coor.region_name();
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
    add_slot_ranges(xdc, region, coor, device);
    add_cell_matches(xdc, matches, CellQuery::Pblock(region));
    if let Some(parent) = &device.user_pblock_name {
        // Remove the part of this region outside its platform parent.
        let clip = format!("TAPA_PARENT_CLIP_{region}");
        line!(xdc, "create_pblock {clip}");
        transfer_ranges(xdc, region, &clip, "-add", "derived_ranges");
        transfer_ranges(xdc, parent, &clip, "-remove", "derived_ranges");
        transfer_ranges(xdc, &clip, region, "-remove", "derived_ranges");
        line!(xdc, "delete_pblock -quiet {clip}");
    }
}

fn add_cell_matches(xdc: &mut String, matches: &[CellMatch], placement: CellQuery<'_>) {
    if matches.len() >= BATCHED_CELL_MATCH_THRESHOLD {
        placement.batch(xdc, matches);
        CellQuery::Sequential.batch(xdc, matches);
        return;
    }

    for cell in matches {
        placement.select(xdc, &cell.path);
        let description = tcl_double_quote_escape(&cell.description);
        line!(
            xdc,
            r#"if {{![llength $cells]}} {{ error "TAPA floorplan ERROR: expected cell `{description}` was not found" }}"#
        );
        if cell.user_sll_reg {
            if matches!(placement, CellQuery::Slr(_)) {
                CellQuery::Sequential.select(xdc, &cell.path);
            } else {
                xdc.push_str("set sll_regs [filter $cells {IS_SEQUENTIAL == 1}]\n");
            }
            line!(
                xdc,
                r#"if {{![llength $sll_regs]}} {{ error "TAPA floorplan ERROR: expected sequential cells in `{description}` were not found" }}"#
            );
            CellQuery::Sequential.apply(xdc);
        }
        placement.apply(xdc);
    }
}

/// Body stages immediately before and after each vertical (SLR) transition.
///
/// Double and Single-H/Double-V routes emit one Body group on each side of a
/// vertical boundary. Guiding both groups lets Vivado choose the eligible
/// forward and backward crossing registers without changing their pblocks.
/// Single routes intentionally retain their existing unconstrained behavior.
fn user_sll_body(route: &PipelineRoute, index: usize) -> bool {
    let regions = &route.reg_regions;
    let y = regions[index].1;
    route.scheme != PipelineScheme::Single
        && ((index > 0 && regions[index - 1].1 != y)
            || regions.get(index + 1).is_some_and(|&(_, next)| y != next))
}

/// Escape text embedded in a Tcl double-quoted diagnostic without changing
/// what Vivado displays. Brackets matter for flattened array names: leaving
/// them bare would invoke Tcl command substitution while reporting the error.
/// Braces must also be escaped because Tcl counts them inside the enclosing
/// braced `if` body, including within quoted text.
fn tcl_double_quote_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '\\' | '"' | '$' | '[' | '{' | '}' => escaped.push('\\'),
            '\n' => {
                escaped.push_str("\\n");
                continue;
            }
            '\r' => {
                escaped.push_str("\\r");
                continue;
            }
            _ => {}
        }
        escaped.push(character);
    }
    escaped
}

/// `CellQuery` anchors each component so `PEG_Xvec_1` cannot capture
/// `PEG_Xvec_10`. Codegen adds `_fifo` only to FIFOs and relay instances.
/// The optional suffix covers ordinary names whose stem has one owner.
fn cell_path(instance: &str) -> String {
    format!(
        "{}(_fifo)?",
        regex_escape(&sanitize_identifier_name(instance))
    )
}

/// Backslash-escape every regex metacharacter so an instance name is matched
/// literally. `[` and `]` matter most — they appear in flattened FIFO indices.
fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if matches!(
            c,
            '.' | '^' | '$' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\'
        ) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn add_slot_ranges(xdc: &mut String, region: &str, coor: Coor, device: &Device) {
    let slots = coor
        .slot_coors()
        .map(|(x, y)| &device.slot(x, y).expect("validated slot").pblock_ranges)
        .collect::<Vec<_>>();
    // A removal must not subtract a neighboring slot. In this case only,
    // build each slot independently before unioning its derived ranges.
    let isolate = slots.len() > 1
        && slots.iter().any(|ranges| {
            ranges
                .iter()
                .any(|range| pblock_operation(range).0 == "-remove")
        });
    for (index, ranges) in slots.into_iter().enumerate() {
        if isolate {
            let slot = format!("TAPA_SLOT_UNION_{region}_{index}");
            line!(xdc, "create_pblock {slot}");
            add_resize_operations(xdc, &slot, ranges);
            transfer_ranges(xdc, &slot, region, "-add", "slot_ranges");
            line!(xdc, "delete_pblock -quiet {slot}");
        } else {
            add_resize_operations(xdc, region, ranges);
        }
    }
}

fn add_resize_operations(xdc: &mut String, pblock: &str, ranges: &[String]) {
    for range in ranges {
        let (operation, payload) = pblock_operation(range);
        // Multiple ranges are still one Tcl list argument.
        if payload.starts_with('{') {
            line!(xdc, "resize_pblock {pblock} {operation} {payload}");
        } else {
            line!(xdc, "resize_pblock {pblock} {operation} {{{payload}}}");
        }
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
    use crate::device::select::select_device;
    use std::collections::BTreeMap as Map;
    use tapa_ir::{
        async_mmap_bridge_instance_name, control_pipeline_instance_name,
        local_controller_instance_name, Area, AxiChannel, AxiEndpoint, ControlChannel, MemoryBank,
        PipelineRoute, PipelineScheme,
    };

    fn cell_name_regex(instance: &str) -> String {
        CellQuery::Pblock("PB")
            .pattern(cell_path(instance))
            .to_string()
    }

    fn pipeline_head_regex(instance: &str) -> String {
        format!("^(.*/)?{instance}/TAPA_HS_HEAD(_GATE)?(/.*)?$")
    }

    fn pipeline_body_regex(instance: &str, index: usize) -> String {
        format!(r"^(.*/)?{instance}/TAPA_HS_BODY\[{index}\].*TAPA_HS_BODY_REG(/.*)?$")
    }

    fn pipeline_tail_regex(instance: &str) -> String {
        format!("^(.*/)?{instance}/TAPA_HS_TAIL(/.*)?$")
    }

    #[test]
    #[allow(
        clippy::literal_string_with_formatting_args,
        reason = "the golden XDC contains literal Tcl braces, not format args"
    )]
    fn golden_xdc_for_a_colocated_design() {
        let result = FloorplanResult {
            device: "u250".to_string(),
            grid: (2, 4),
            regions: Map::from([
                ("A_0".to_string(), Coor::slot(0, 0)),
                ("B_0".to_string(), Coor::slot(0, 0)),
                ("fifo_VecAdd".to_string(), Coor::slot(0, 0)),
            ]),
            routes: Vec::new(),
            slot_usage: Map::from([(
                (0, 0),
                Area {
                    lut: 150,
                    ff: 260,
                    bram_18k: 0,
                    dsp: 0,
                    uram: 0,
                },
            )]),
        };
        // Every shipped table now names a platform pblock to nest under, so
        // clear it here to keep the plain, unparented emission covered.
        // `golden_xdc_for_a_platform_child_pblock` covers the nested form.
        let mut device = select_device("u250").expect("u250");
        device.user_pblock_name = None;

        let expected = "\
create_pblock SLOT_X0Y0_TO_SLOT_X0Y0
set_property EXCLUDE_PLACEMENT 0 [get_pblocks SLOT_X0Y0_TO_SLOT_X0Y0]
set_property CONTAIN_ROUTING 0 [get_pblocks SLOT_X0Y0_TO_SLOT_X0Y0]
set_property IS_SOFT 1 [get_pblocks SLOT_X0Y0_TO_SLOT_X0Y0]
resize_pblock SLOT_X0Y0_TO_SLOT_X0Y0 -add {CLOCKREGION_X0Y0:CLOCKREGION_X3Y3}
set cells [get_cells -quiet -hierarchical -regexp -filter {NAME =~ \"^(.*/)?A_0(_fifo)?(/.*)?$\"}]
if {![llength $cells]} { error \"TAPA floorplan ERROR: expected cell `A_0` was not found\" }
add_cells_to_pblock SLOT_X0Y0_TO_SLOT_X0Y0 $cells
set cells [get_cells -quiet -hierarchical -regexp -filter {NAME =~ \"^(.*/)?B_0(_fifo)?(/.*)?$\"}]
if {![llength $cells]} { error \"TAPA floorplan ERROR: expected cell `B_0` was not found\" }
add_cells_to_pblock SLOT_X0Y0_TO_SLOT_X0Y0 $cells
set cells [get_cells -quiet -hierarchical -regexp -filter {NAME =~ \"^(.*/)?fifo_VecAdd(_fifo)?(/.*)?$\"}]
if {![llength $cells]} { error \"TAPA floorplan ERROR: expected cell `fifo_VecAdd` was not found\" }
add_cells_to_pblock SLOT_X0Y0_TO_SLOT_X0Y0 $cells
set tapa_reset_pins [get_pins -quiet -of_objects [get_cells -quiet -hierarchical __tapa_global_controller] -filter {REF_PIN_NAME == fabric_reset_n}]
set tapa_reset_nets [concat [get_nets -quiet -of_objects $tapa_reset_pins] [get_nets -quiet -hierarchical *peripheral_aresetn*]]
if {[llength $tapa_reset_nets]} {
  set_false_path -quiet -through [get_nets -quiet -top_net_of_hierarchical_group -segments $tapa_reset_nets]
}
";
        assert_eq!(emit_xdc(&result, &device).expect("render"), expected);
    }

    #[test]
    #[allow(
        clippy::literal_string_with_formatting_args,
        reason = "the golden XDC contains literal Tcl braces, not format args"
    )]
    fn golden_xdc_for_a_platform_child_pblock() {
        let result = FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: Map::from([("Worker_0".to_string(), Coor::slot(1, 1))]),
            routes: Vec::new(),
            slot_usage: Map::new(),
        };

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
set cells [get_cells -quiet -hierarchical -regexp -filter {NAME =~ \"^(.*/)?Worker_0(_fifo)?(/.*)?$\"}]
if {![llength $cells]} { error \"TAPA floorplan ERROR: expected cell `Worker_0` was not found\" }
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
        let device = select_device("u280").expect("u280");
        assert_eq!(emit_xdc(&result, &device).expect("render"), expected);
    }

    #[test]
    fn v80_assigns_hierarchies_to_slrs_without_slot_pblocks() {
        let result = FloorplanResult {
            device: "v80_service".to_string(),
            grid: (1, 3),
            regions: Map::from([("Worker_0".to_string(), Coor::slot(0, 2))]),
            routes: Vec::new(),
            slot_usage: Map::new(),
        };
        let device = select_device("v80").expect("v80");

        let xdc = emit_xdc(&result, &device).expect("render V80 constraints");

        assert!(xdc.contains("-filter {IS_PRIMITIVE == 0 && NAME =~ \""));
        assert!(xdc.contains("set_property USER_SLR_ASSIGNMENT SLR2 $cells"));
        let query = xdc
            .lines()
            .find(|line| line.starts_with("set cells "))
            .expect("placement query");
        assert!(query.contains("(_fifo)?$"), "{query}");
        assert!(!query.contains("(/.*)?$"), "{query}");
        assert!(!xdc.contains("create_pblock"));
        assert!(!xdc.contains("resize_pblock"));
        assert!(!xdc.contains("add_cells_to_pblock"));
        assert!(!xdc.contains("pblock_slash"));
    }

    #[test]
    fn v80_crossing_pipeline_stages_keep_slr_and_sll_constraints() {
        let result = FloorplanResult {
            device: "v80_service".to_string(),
            grid: (1, 3),
            regions: Map::new(),
            routes: vec![PipelineRoute {
                channel: RoutedChannel::Stream {
                    fifo: "crossing_fifo".to_string(),
                },
                route: vec![(0, 0), (0, 1), (0, 2)],
                scheme: PipelineScheme::Double,
                reg_regions: vec![(0, 0), (0, 1), (0, 2)],
            }],
            slot_usage: Map::new(),
        };
        let device = select_device("v80").expect("v80");

        let xdc = emit_xdc(&result, &device).expect("render V80 crossing constraints");

        for slr in 0..3 {
            assert!(
                xdc.contains(&format!("set_property USER_SLR_ASSIGNMENT SLR{slr} $cells")),
                "{xdc}"
            );
        }
        assert!(xdc.contains("set_property USER_SLL_REG TRUE $sll_regs"));
        for line in xdc.lines().filter(|line| line.starts_with("set cells ")) {
            assert!(
                line.contains("-filter {IS_PRIMITIVE == 0 && NAME =~ \""),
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
                line.contains("-filter {IS_SEQUENTIAL == 1 && NAME =~ \""),
                "{line}"
            );
            assert!(line.contains("(/.*)?$"), "{line}");
        }
        assert!(!xdc.contains("create_pblock"));
        assert!(!xdc.contains("resize_pblock"));
    }

    #[test]
    fn v80_rejects_a_task_region_that_spans_slrs() {
        let result = FloorplanResult {
            device: "v80_service".to_string(),
            grid: (1, 3),
            regions: Map::from([("Worker_0".to_string(), Coor::span(0, 1, 0, 2))]),
            routes: Vec::new(),
            slot_usage: Map::new(),
        };
        let device = select_device("v80").expect("v80");

        let error = emit_xdc(&result, &device).expect_err("one task cannot span multiple SLRs");

        assert!(error.to_string().contains("one atomic SLR per instance"));
    }

    #[test]
    fn large_pblocks_batch_hierarchy_queries_and_keep_missing_cell_checks() {
        let result = FloorplanResult {
            device: "u250".to_string(),
            grid: (2, 4),
            regions: (0..40)
                .map(|index| (format!("Worker_{index}"), Coor::slot(0, 0)))
                .collect::<Map<_, _>>(),
            routes: Vec::new(),
            slot_usage: Map::new(),
        };
        let device = select_device("u250").expect("u250");

        let xdc = emit_xdc(&result, &device).expect("render");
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
        assert!(query.ends_with("(/.*)?$\"}]"), "{query}");
        assert!(section.contains(&cell_name_regex("Worker_39")));
        assert!(section.contains("set expected_patterns [list "));
        assert!(section.contains("lsearch -regexp $cell_names $pattern"));
        assert!(section.contains("expected cell matching `$pattern` was not found"));
    }

    #[test]
    fn batched_sll_matches_are_marked_after_sequential_cell_validation() {
        let matches = (0..20)
            .map(|index| CellMatch {
                path: format!("fifo_{index}/TAPA_HS_BODY\\[0\\]"),
                description: format!("fifo_{index} Body 0"),
                user_sll_reg: true,
            })
            .collect::<Vec<_>>();
        let mut xdc = String::new();
        add_cell_matches(
            &mut xdc,
            &matches,
            CellQuery::Pblock("SLOT_X0Y1_TO_SLOT_X0Y1"),
        );

        assert_eq!(
            xdc.matches("get_cells -quiet -hierarchical -regexp")
                .count(),
            2
        );
        assert!(!xdc.contains("sll_cells"), "{xdc}");
        let sll_query = xdc
            .lines()
            .find(|line| line.starts_with("set sll_regs [get_cells "))
            .expect("batched SLL query");
        assert!(
            sll_query.contains("-filter {IS_SEQUENTIAL == 1 && NAME =~ \"^(.*/)?("),
            "{sll_query}"
        );
        assert_eq!(sll_query.matches("^(.*/)?").count(), 1, "{sll_query}");
        assert!(sll_query.ends_with("(/.*)?$\"}]"), "{sll_query}");
        assert!(
            xdc.contains("dict set sll_reg_parent_set [regsub {/[^/]*$} $name {}] 1"),
            "{xdc}"
        );
        assert!(
            xdc.contains("set sll_reg_parents [dict keys $sll_reg_parent_set]"),
            "{xdc}"
        );
        assert!(!xdc.contains("lmap "), "{xdc}");
        assert!(xdc.contains("lsearch -regexp $sll_reg_parents $pattern"));
        let validate = xdc
            .find("lsearch -regexp $sll_reg_parents $pattern")
            .expect("sequential matches validated");
        let mark = xdc
            .find("set_property USER_SLL_REG TRUE $sll_regs")
            .expect("SLL cells marked");
        assert!(validate < mark, "{xdc}");

        let mut hierarchy_xdc = String::new();
        add_cell_matches(&mut hierarchy_xdc, &matches, CellQuery::Slr(2));
        let hierarchy_query = hierarchy_xdc
            .lines()
            .find(|line| line.starts_with("set cells [get_cells "))
            .expect("batched SLR query");
        assert!(
            hierarchy_query.contains("-filter {IS_PRIMITIVE == 0 && NAME =~ \"^(.*/)?("),
            "{hierarchy_query}"
        );
        assert_eq!(
            hierarchy_query.matches("^(.*/)?").count(),
            1,
            "{hierarchy_query}"
        );
        assert!(hierarchy_query.ends_with(")$\"}]"), "{hierarchy_query}");
        assert!(!hierarchy_query.contains("(/.*)?$"), "{hierarchy_query}");
    }

    #[test]
    fn every_final_pblock_is_soft_with_ordered_properties() {
        let result = FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: Map::from([
                ("A_0".to_string(), Coor::slot(0, 0)),
                ("B_0".to_string(), Coor::slot(1, 1)),
            ]),
            routes: Vec::new(),
            slot_usage: Map::new(),
        };
        let device = select_device("u280").expect("u280");
        let xdc = emit_xdc(&result, &device).expect("render");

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
        use crate::{plan_with_inputs, render_xdc, render_xdc_with_top, PlanInputs, PlanOptions};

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
            let result = plan_with_inputs(&state, &PlanOptions::default(), &inputs).unwrap();
            let xdc = render_xdc_with_top(&result, &flat.flat.tasks["Top"]).unwrap();
            let cells = |key: &str| pblock_section(&xdc, &result.regions[key].region_name());
            assert_ne!(result.regions[task], result.regions["B_0"]);
            assert!(!xdc.contains("q_0_1_Top(_fifo)?"));
            assert!(cells(task).contains("^(.*/)?q_0_1_Top(/.*)?$"));
            if owner == "A" {
                assert!(cells("B_0").contains("^(.*/)?q_0_1_Top_fifo/TAPA_HS_TAIL(/.*)?$"));
                assert_eq!(
                    xdc,
                    render_xdc(&result).unwrap(),
                    "the route identifies the FIFO"
                );
            } else {
                assert!(cells("B_0").contains("^(.*/)?q_0_1_Top_fifo(/.*)?$"));
            }
        }
    }

    #[test]
    fn cell_regex_disambiguates_prefix_indices_and_matches_fifo_suffix() {
        // `_1` must not swallow `_10`; a bracketed FIFO index sanitizes to the
        // underscore netlist name; and the `_fifo` suffix codegen adds to FIFO
        // and relay instances must match.
        let one = cell_name_regex("PEG_Xvec_1");
        let ten = cell_name_regex("PEG_Xvec_10");
        assert_eq!(one, "^(.*/)?PEG_Xvec_1(_fifo)?(/.*)?$");
        assert_eq!(ten, "^(.*/)?PEG_Xvec_10(_fifo)?(/.*)?$");
        // Under regex semantics `one` cannot match instance 10's hierarchy:
        // after `PEG_Xvec_1` it demands `_fifo`, `/`, or end — 10's next is `0`.
        assert!(
            !regex_matches(&one, "top/PEG_Xvec_10/u0"),
            "PEG_Xvec_1 pattern must not capture PEG_Xvec_10"
        );
        assert!(regex_matches(&one, "top/PEG_Xvec_1/u0"));
        assert!(regex_matches(&ten, "top/PEG_Xvec_10/u0"));

        // A bracketed FIFO name sanitizes to underscores, and its RTL instance
        // (`{sanitized}_fifo`) must match.
        let fifo = cell_name_regex("PE_inst[13]_Serpens");
        assert_eq!(fifo, "^(.*/)?PE_inst_13_Serpens(_fifo)?(/.*)?$");
        assert!(
            regex_matches(
                &fifo,
                "level0_i/ulp/Serpens/inst/PE_inst_13_Serpens_fifo/u0"
            ),
            "the relay/FIFO instance carries a _fifo suffix"
        );
        // And a task with no suffix still matches on its bare name.
        assert!(regex_matches(
            &cell_name_regex("Arbiter_Y_3"),
            "level0_i/ulp/Serpens/inst/Arbiter_Y_3/fsm"
        ));
        assert_eq!(
            cell_name_regex("Module1Func#1"),
            "^(.*/)?Module1Func_1(_fifo)?(/.*)?$",
        );
    }

    /// Mirror what our `^(.*/)?LITERAL(_fifo)?(/.*)?$` patterns mean: `LITERAL`,
    /// optionally with a `_fifo` suffix, is a complete `/`-delimited path
    /// component. Vivado runs the real regex at implementation time; this only
    /// backs the assertions above.
    fn regex_matches(pattern: &str, name: &str) -> bool {
        let literal = pattern
            .strip_prefix("^(.*/)?")
            .and_then(|p| p.strip_suffix("(_fifo)?(/.*)?$"))
            .expect("pattern shape")
            .replace('\\', "");
        let with_fifo = format!("{literal}_fifo");
        name.split('/')
            .any(|component| component == literal || component == with_fifo)
    }

    #[test]
    #[allow(
        clippy::literal_string_with_formatting_args,
        reason = "the expected XDC contains literal Tcl braces, not format args"
    )]
    fn multi_range_operations_emit_one_braced_tcl_argument() {
        let mut lines = String::new();
        add_resize_operations(
            &mut lines,
            "PB",
            &[
                "-add CLOCKREGION_X0Y0:CLOCKREGION_X1Y1 CLOCKREGION_X2Y0:CLOCKREGION_X3Y3"
                    .to_string(),
                "-remove CLOCKREGION_X0Y0:CLOCKREGION_X0Y0".to_string(),
                "-add {CLOCKREGION_X0Y0:CLOCKREGION_X1Y1 CLOCKREGION_X2Y0:CLOCKREGION_X3Y3}"
                    .to_string(),
            ],
        );
        assert_eq!(
            lines.lines().collect::<Vec<_>>(),
            [
                "resize_pblock PB -add {CLOCKREGION_X0Y0:CLOCKREGION_X1Y1 CLOCKREGION_X2Y0:CLOCKREGION_X3Y3}",
                "resize_pblock PB -remove {CLOCKREGION_X0Y0:CLOCKREGION_X0Y0}",
                "resize_pblock PB -add {CLOCKREGION_X0Y0:CLOCKREGION_X1Y1 CLOCKREGION_X2Y0:CLOCKREGION_X3Y3}",
            ],
            "every payload is exactly one Tcl list argument",
        );
    }

    #[test]
    #[allow(
        clippy::literal_string_with_formatting_args,
        reason = "the expected XDC contains literal Tcl braces, not format args"
    )]
    fn multi_slot_region_unions_ranges() {
        let result = FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: Map::from([("T".to_string(), Coor::span(0, 1, 1, 1))]),
            routes: Vec::new(),
            slot_usage: Map::new(),
        };
        let device = select_device("u280").expect("u280");
        let xdc = emit_xdc(&result, &device).expect("render");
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
        let result = FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: Map::from([
                ("producer_0".to_string(), Coor::slot(0, 0)),
                ("consumer_0".to_string(), Coor::slot(1, 1)),
                // This old alias must not pin the whole split pipeline.
                ("fifo_0".to_string(), Coor::slot(1, 1)),
            ]),
            routes: vec![PipelineRoute {
                channel: RoutedChannel::Stream {
                    fifo: "fifo_0".to_string(),
                },
                route: vec![(0, 0), (1, 0), (1, 1)],
                scheme: PipelineScheme::Double,
                reg_regions: vec![(0, 0), (1, 0)],
            }],
            slot_usage: Map::new(),
        };
        let device = select_device("u280").expect("u280");
        let xdc = emit_xdc(&result, &device).expect("render");

        let source = pblock_section(&xdc, "SLOT_X0Y0_TO_SLOT_X0Y0");
        assert!(
            source.contains(&pipeline_head_regex("fifo_0_fifo")),
            "{source}"
        );
        assert!(
            source.contains(&pipeline_body_regex("fifo_0_fifo", 0)),
            "{source}"
        );

        let middle = pblock_section(&xdc, "SLOT_X1Y0_TO_SLOT_X1Y0");
        assert!(
            middle.contains(&pipeline_body_regex("fifo_0_fifo", 1)),
            "{middle}"
        );

        let destination = pblock_section(&xdc, "SLOT_X1Y1_TO_SLOT_X1Y1");
        assert!(
            destination.contains(&pipeline_tail_regex("fifo_0_fifo")),
            "{destination}"
        );
        assert!(destination.contains(&cell_name_regex("consumer_0")));
        assert!(
            !xdc.contains(&cell_name_regex("fifo_0")),
            "the crossing's monolithic parent must not receive a placement constraint:\n{xdc}"
        );
        for description in [
            "fifo_0 Head",
            "fifo_0 Body 0",
            "fifo_0 Body 1",
            "fifo_0 Tail",
        ] {
            assert_missing_cell_is_fatal(&xdc, description);
        }
    }

    #[test]
    fn zero_body_crossing_still_constrains_head_and_tail() {
        let result = FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: Map::from([("fifo_adjacent".to_string(), Coor::slot(0, 1))]),
            routes: vec![PipelineRoute {
                channel: RoutedChannel::Stream {
                    fifo: "fifo_adjacent".to_string(),
                },
                route: vec![(0, 0), (0, 1)],
                scheme: PipelineScheme::Single,
                reg_regions: Vec::new(),
            }],
            slot_usage: Map::new(),
        };
        let xdc = emit_xdc(&result, &select_device("u280").expect("u280")).expect("render");

        assert!(
            xdc.contains(&pipeline_head_regex("fifo_adjacent_fifo")),
            "{xdc}"
        );
        assert!(
            xdc.contains(&pipeline_tail_regex("fifo_adjacent_fifo")),
            "{xdc}"
        );
        assert!(!xdc.contains("TAPA_HS_BODY\\["), "{xdc}");
    }

    #[test]
    fn sll_guidance_marks_both_vertical_body_groups_only() {
        let result = FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: Map::new(),
            routes: vec![
                PipelineRoute {
                    channel: RoutedChannel::Stream {
                        fifo: "double_vertical".to_string(),
                    },
                    route: vec![(0, 0), (0, 1)],
                    scheme: PipelineScheme::Double,
                    reg_regions: vec![(0, 0), (0, 1)],
                },
                PipelineRoute {
                    channel: RoutedChannel::Stream {
                        fifo: "mixed".to_string(),
                    },
                    route: vec![(0, 0), (1, 0), (1, 1)],
                    scheme: PipelineScheme::SingleHDoubleV,
                    reg_regions: vec![(1, 0), (1, 0), (1, 1)],
                },
                PipelineRoute {
                    channel: RoutedChannel::Stream {
                        fifo: "single_vertical".to_string(),
                    },
                    route: vec![(0, 0), (0, 1), (0, 2)],
                    scheme: PipelineScheme::Single,
                    reg_regions: vec![(0, 1)],
                },
            ],
            slot_usage: Map::new(),
        };
        let xdc = emit_xdc(&result, &select_device("u280").expect("u280")).expect("render");

        for (pipeline, body, guided) in [
            ("double_vertical_fifo", 0, true),
            ("double_vertical_fifo", 1, true),
            ("mixed_fifo", 0, false),
            ("mixed_fifo", 1, true),
            ("mixed_fifo", 2, true),
            ("single_vertical_fifo", 0, false),
        ] {
            let pattern = pipeline_body_regex(pipeline, body);
            let section = cell_constraint_section(&xdc, &pattern);
            assert_eq!(
                section.contains("set sll_regs [filter $cells {IS_SEQUENTIAL == 1}]"),
                guided,
                "{section}"
            );
            assert_eq!(
                section.contains("set_property USER_SLL_REG TRUE $sll_regs"),
                guided,
                "{section}"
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
        let endpoint = AxiEndpoint {
            instance: "Reader_0".to_string(),
            port: "mem".to_string(),
            top_port: "data".to_string(),
        };
        let pipeline = axi_pipeline_instance_name(&endpoint, AxiChannel::ReadData);
        let bridge = async_mmap_bridge_instance_name(&endpoint.top_port);
        let description = format!(
            "{}.{} {}",
            endpoint.instance,
            endpoint.port,
            AxiChannel::ReadData.rtl_name(),
        );
        let result = FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: Map::from([
                (endpoint.instance.clone(), Coor::slot(1, 0)),
                (bridge.clone(), Coor::slot(1, 0)),
            ]),
            routes: vec![PipelineRoute {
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
            slot_usage: Map::new(),
        };
        let xdc = emit_xdc(&result, &select_device("u280").expect("u280")).expect("render");

        let bank = pblock_section(&xdc, "SLOT_X0Y0_TO_SLOT_X0Y0");
        assert!(bank.contains(&pipeline_head_regex(&pipeline)), "{bank}");
        assert!(bank.contains(&pipeline_body_regex(&pipeline, 0)), "{bank}");
        let child = pblock_section(&xdc, "SLOT_X1Y0_TO_SLOT_X1Y0");
        assert!(
            child.contains(&pipeline_body_regex(&pipeline, 1)),
            "{child}"
        );
        assert!(child.contains(&pipeline_tail_regex(&pipeline)), "{child}");
        assert!(child.contains(&cell_name_regex(&bridge)), "{child}");
        assert_missing_cell_is_fatal(&xdc, &bridge);

        for stage in ["Head", "Body 0", "Body 1", "Tail"] {
            assert_missing_cell_is_fatal(&xdc, &format!("{description} {stage}"));
        }
    }

    #[test]
    fn distributed_controllers_and_control_stages_are_constrained() {
        let instance = "worker#0";
        let global = global_controller_instance_name().to_string();
        let local = local_controller_instance_name(instance);
        let pipeline = control_pipeline_instance_name(instance, ControlChannel::Launch);
        let result = FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: Map::from([
                (global.clone(), Coor::slot(0, 0)),
                ("control_s_axi_U".to_string(), Coor::slot(0, 0)),
                (instance.to_string(), Coor::slot(0, 2)),
                (local.clone(), Coor::slot(0, 2)),
            ]),
            routes: vec![PipelineRoute {
                channel: RoutedChannel::Control {
                    instance: instance.to_string(),
                    channel: ControlChannel::Launch,
                },
                route: vec![(0, 0), (0, 1), (0, 2)],
                scheme: PipelineScheme::Single,
                reg_regions: vec![(0, 1)],
            }],
            slot_usage: Map::new(),
        };
        let xdc = emit_xdc(&result, &select_device("u280").expect("u280")).expect("render");

        let source = pblock_section(&xdc, "SLOT_X0Y0_TO_SLOT_X0Y0");
        assert!(source.contains(&cell_name_regex(&global)), "{source}");
        assert!(
            source.contains(&cell_name_regex("control_s_axi_U")),
            "{source}"
        );
        assert!(source.contains(&pipeline_head_regex(&pipeline)), "{source}");
        let body = pblock_section(&xdc, "SLOT_X0Y1_TO_SLOT_X0Y1");
        assert!(body.contains(&pipeline_body_regex(&pipeline, 0)), "{body}");
        let destination = pblock_section(&xdc, "SLOT_X0Y2_TO_SLOT_X0Y2");
        assert!(
            destination.contains(&cell_name_regex(&local)),
            "{destination}"
        );
        assert!(
            destination.contains(&pipeline_tail_regex(&pipeline)),
            "{destination}"
        );

        for expected in [
            global.as_str(),
            "control_s_axi_U",
            local.as_str(),
            "worker#0 launch Head",
            "worker#0 launch Body 0",
            "worker#0 launch Tail",
        ] {
            assert_missing_cell_is_fatal(&xdc, expected);
        }
    }

    fn minimal_result(regions: &[(&str, Coor)], routes: Vec<PipelineRoute>) -> FloorplanResult {
        FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: regions
                .iter()
                .map(|(k, v)| ((*k).to_string(), *v))
                .collect(),
            routes,
            slot_usage: Map::new(),
        }
    }

    #[test]
    fn malformed_results_are_rejected_instead_of_emitted() {
        let device = select_device("u280").expect("u280");
        let slot = Coor::slot(0, 0);

        let wrong_device = FloorplanResult {
            device: "u250".to_string(),
            grid: (2, 4),
            regions: Map::new(),
            routes: Vec::new(),
            slot_usage: Map::new(),
        };
        assert!(matches!(
            emit_xdc(&wrong_device, &device),
            Err(XdcError::DeviceMismatch { .. })
        ));

        let wrong_grid = FloorplanResult {
            grid: (1, 3),
            ..minimal_result(&[], Vec::new())
        };
        assert!(matches!(
            emit_xdc(&wrong_grid, &device),
            Err(XdcError::GridMismatch { .. })
        ));

        for bad in [
            Coor::slot(9, 9),
            Coor::span(1, 1, 0, 1),
            Coor::span(0, 0, u32::MAX, 0),
            Coor::span(0, 0, 0, u32::MAX),
        ] {
            let result = minimal_result(&[("T", bad)], Vec::new());
            assert!(
                matches!(
                    emit_xdc(&result, &device),
                    Err(XdcError::InvalidRegion { .. })
                ),
                "{bad} must fail"
            );
        }

        let empty_route = minimal_result(
            &[("fifo_0", slot)],
            vec![PipelineRoute {
                channel: RoutedChannel::Stream {
                    fifo: "fifo_0".to_string(),
                },
                route: Vec::new(),
                scheme: PipelineScheme::Double,
                reg_regions: Vec::new(),
            }],
        );
        assert!(matches!(
            emit_xdc(&empty_route, &device),
            Err(XdcError::EmptyRoute { .. })
        ));

        let mut bad_stage = minimal_result(
            &[("fifo_0", slot)],
            vec![PipelineRoute {
                channel: RoutedChannel::Stream {
                    fifo: "fifo_0".to_string(),
                },
                route: vec![(0, 0), (9, 9)],
                scheme: PipelineScheme::Double,
                reg_regions: Vec::new(),
            }],
        );
        assert!(matches!(
            emit_xdc(&bad_stage, &device),
            Err(XdcError::InvalidRegion { .. })
        ));
        bad_stage.routes[0].route[1] = (0, 1);
        bad_stage.routes[0].reg_regions.push((9, 9));
        assert!(matches!(
            emit_xdc(&bad_stage, &device),
            Err(XdcError::InvalidRegion { .. })
        ));

        let ambiguous = minimal_result(&[("foo", slot), ("foo_fifo", slot)], Vec::new());
        assert!(matches!(
            emit_xdc(&ambiguous, &device),
            Err(XdcError::AmbiguousFifoSuffix { .. })
        ));
    }

    #[test]
    fn missing_cell_diagnostic_escapes_tcl_syntax() {
        let device = select_device("u280").expect("u280");
        // Tcl counts braces inside the braced `if` body even within quotes.
        // Unbalanced braces break the script even when the cell is present;
        // preceding backslashes must retain both their value and that escape.
        for (name, escaped) in [
            ("fifo[0]$quoted\"", "fifo\\[0]\\$quoted\\\""),
            ("worker{", r"worker\{"),
            ("worker}", r"worker\}"),
            (r"worker\}", r"worker\\\}"),
            (r"worker\\{", r"worker\\\\\{"),
        ] {
            let result = minimal_result(&[(name, Coor::slot(0, 0))], Vec::new());
            let xdc = emit_xdc(&result, &device).expect("render");

            assert_missing_cell_is_fatal(&xdc, name);
            assert!(xdc.contains(&format!("expected cell `{escaped}`")), "{xdc}");
        }
    }

    fn assert_missing_cell_is_fatal(xdc: &str, description: &str) {
        let diagnostic = format!(
            "if {{![llength $cells]}} {{ error \"TAPA floorplan ERROR: expected cell `{}` was not found\" }}",
            tcl_double_quote_escape(description),
        );
        assert!(
            xdc.contains(&diagnostic),
            "missing `{diagnostic}` in:\n{xdc}"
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

    fn cell_constraint_section<'a>(xdc: &'a str, pattern: &str) -> &'a str {
        let start = xdc.find(pattern).expect("cell match exists");
        let rest = &xdc[start..];
        let end = rest
            .find("\nadd_cells_to_pblock ")
            .expect("cell match is assigned to its pblock");
        &rest[..end]
    }
}
