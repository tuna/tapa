//! Implementation XDC emission: turn a [`FloorplanResult`] plus its [`Device`]
//! into the placement and timing constraints Vivado applies during implementation.
//!
//! Cells are matched with hierarchical wildcards so they still resolve once
//! `v++` places the kernel below a platform prefix and synthesis flattens names.

use std::collections::{BTreeMap, BTreeSet};

use tapa_ir::port::{sanitize_array_name, sanitize_identifier_name};
use tapa_ir::{
    axi_pipeline_instance_name, control_pipeline_instance_name, FloorplanResult, PipelineRoute,
    PipelineScheme, RoutedChannel,
};

use crate::device::model::{Coor, Device, PlacementStyle};

const BATCHED_CELL_MATCH_THRESHOLD: usize = 16;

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

/// Render the floorplan as XDC constraints, terminated by a newline.
///
/// The result is validated first: it must belong to `device`, every region
/// and route stage must be a valid in-device rectangle, every route must have
/// slots, and no two region keys may collide under the optional `_fifo`
/// cell-pattern suffix. Malformed persisted results are a hard error rather
/// than silently wrong or injectable Tcl.
pub fn emit_xdc(result: &FloorplanResult, device: &Device) -> Result<String, XdcError> {
    validate_result(result, device)?;

    // A crossing FIFO is split into independently constrained Head/Body/Tail
    // hierarchy below. Constraining its monolithic parent as well would force
    // every stage back into the FIFO vertex's old placement region.
    let routed_streams: BTreeSet<&str> = result
        .routes
        .iter()
        .filter_map(|route| match &route.channel {
            RoutedChannel::Stream { fifo } => Some(fifo.as_str()),
            RoutedChannel::Axi { .. } | RoutedChannel::Control { .. } => None,
        })
        .collect();

    // Group cell matches by physical region so each placement constraint is emitted once.
    let mut by_region: BTreeMap<String, Vec<CellMatch>> = BTreeMap::new();
    let mut add_cell = |region: &str, pattern: String, description: String, user_sll_reg: bool| {
        by_region
            .entry(canonical_pblock_name(region))
            .or_default()
            .push(CellMatch {
                pattern,
                description,
                user_sll_reg,
            });
    };
    for (instance, region) in &result.regions {
        if routed_streams.contains(instance.as_str()) {
            continue;
        }
        add_cell(region, cell_name_regex(instance), instance.clone(), false);
    }

    for route in &result.routes {
        let user_sll_body_indices = user_sll_body_indices(route);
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
        let (head_region, tail_region) = route
            .route
            .first()
            .zip(route.route.last())
            .expect("validate_result rejects a route with no slots");

        add_cell(
            head_region,
            pipeline_head_regex(&pipeline_instance),
            format!("{description} Head"),
            false,
        );
        for (index, region) in route.reg_regions.iter().enumerate() {
            add_cell(
                region,
                pipeline_body_regex(&pipeline_instance, index),
                format!("{description} Body {index}"),
                user_sll_body_indices.contains(&index),
            );
        }
        add_cell(
            tail_region,
            pipeline_tail_regex(&pipeline_instance),
            format!("{description} Tail"),
            false,
        );
    }

    let mut lines: Vec<String> = Vec::new();
    let nests_in_platform =
        device.placement == PlacementStyle::Pblock && device.user_pblock_name.is_some();
    if nests_in_platform {
        lines.extend(record_platform_pblock_parents());
    }
    for (region, matches) in &by_region {
        match device.placement {
            PlacementStyle::SlrAssignment => {
                add_region_slr_assignment(&mut lines, region, matches);
            }
            PlacementStyle::Pblock => add_region_pblock(&mut lines, region, matches, device),
        }
    }
    if nests_in_platform {
        lines.extend(restore_platform_pblock_parents());
    }

    // Reset-distribution timing cuts. The active-high reset net fans out from
    // the platform's `proc_sys_reset` synchronizer (upstream of TAPA's
    // `ap_rst`) across every SLR, and its deassertion-recovery time is not a
    // per-cycle setup concern. Cut it out of setup timing so Vivado does not
    // burn routing effort chasing a structural false wall. Both constraints are
    // guarded so they are no-ops when the named net/pins are absent (e.g. a
    // platform that does not expose `peripheral_aresetn`).
    lines.extend(reset_timing_constraints());

    let mut text = lines.join("\n");
    text.push('\n');
    Ok(text)
}

/// Validate the persisted contract before emitting any Tcl.
fn validate_result(result: &FloorplanResult, device: &Device) -> Result<(), XdcError> {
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
    for region in result.regions.values() {
        validate_region_rectangle(device, region)?;
        if device.placement == PlacementStyle::SlrAssignment {
            let coor = Coor::from_region_or_slot_name(region).expect("validated region");
            if coor.width() != 1 || coor.height() != 1 {
                return Err(XdcError::InvalidRegion {
                    region: region.clone(),
                    detail: "SLR-only placement requires one atomic SLR per instance".to_string(),
                });
            }
        }
    }
    for route in &result.routes {
        if route.route.is_empty() {
            return Err(XdcError::EmptyRoute {
                channel: format!("{:?}", route.channel),
            });
        }
        for stage in route.route.iter().chain(&route.reg_regions) {
            let coor =
                Coor::from_atomic_region_name(stage).ok_or_else(|| XdcError::InvalidRegion {
                    region: stage.clone(),
                    detail: "route stages must be atomic slots".to_string(),
                })?;
            if device.slot(coor.dl_x, coor.dl_y).is_none() {
                return Err(XdcError::InvalidRegion {
                    region: stage.clone(),
                    detail: format!("slot is outside device `{}`", device.key),
                });
            }
        }
    }
    // `cell_name_regex` matches `{name}` and `{name}_fifo`; two keys related
    // by that suffix would both claim the second key's RTL hierarchy.
    let sanitized: BTreeMap<String, &String> = result
        .regions
        .keys()
        .map(|key| (sanitize_identifier_name(key), key))
        .collect();
    for (name, first) in &sanitized {
        if let Some(second) = sanitized.get(&format!("{name}_fifo")) {
            return Err(XdcError::AmbiguousFifoSuffix {
                first: (*first).clone(),
                second: (*second).clone(),
            });
        }
    }
    Ok(())
}

/// A placement region must parse and cover only slots that exist.
fn validate_region_rectangle(device: &Device, region: &str) -> Result<(), XdcError> {
    let coor = Coor::from_region_or_slot_name(region).ok_or_else(|| XdcError::InvalidRegion {
        region: region.to_string(),
        detail: "not a region or slot tag".to_string(),
    })?;
    if coor.ur_x >= device.cols || coor.ur_y >= device.rows {
        return Err(XdcError::InvalidRegion {
            region: region.to_string(),
            detail: format!(
                "slot ({}, {}) is outside device `{}`",
                coor.ur_x, coor.ur_y, device.key,
            ),
        });
    }
    for (x, y) in coor.all_slot_coors() {
        if device.slot(x, y).is_none() {
            return Err(XdcError::InvalidRegion {
                region: region.to_string(),
                detail: format!("slot ({x}, {y}) is outside device `{}`", device.key),
            });
        }
    }
    Ok(())
}

/// Vivado nests an existing pblock under any pblock whose ranges grow to
/// cover it. A slot spans whole clock regions before it is clipped to the
/// platform's dynamic region, so on the U250 shell it adopted the shell's own
/// `pblock_dynamic_SLR1` and `pblock_ii_level1_pipe_SLR1`, which the clip then
/// left outside their new parent (DRC HDPR-23). Record every platform pblock's
/// parent before the slots exist, and put it back after.
fn record_platform_pblock_parents() -> [String; 4] {
    [
        "set tapa_platform_pblocks [dict create]".to_string(),
        "foreach pblock [get_pblocks -quiet] {".to_string(),
        "  dict set tapa_platform_pblocks $pblock [get_property PARENT $pblock]".to_string(),
        "}".to_string(),
    ]
}

/// Put back every parent [`record_platform_pblock_parents`] recorded.
fn restore_platform_pblock_parents() -> [String; 5] {
    [
        "dict for {pblock parent} $tapa_platform_pblocks {".to_string(),
        "  if {[get_property PARENT [get_pblocks $pblock]] ne $parent} {".to_string(),
        "    set_property PARENT $parent [get_pblocks $pblock]".to_string(),
        "  }".to_string(),
        "}".to_string(),
    ]
}

/// XDC lines that relax reset-distribution out of setup timing.
///
/// These are emitted verbatim after the placement constraints. They are plain Tcl
/// (no design-specific interpolation) so they are easy to audit and disable.
fn reset_timing_constraints() -> [String; 4] {
    [
        // Match TAPA's own fabric-reset net and any Vitis-shell reset
        // synchronizer net that feeds it, then resolve each hierarchical group
        // to its unique top net so Vivado records one `-through` exception per
        // reset tree instead of one per submodule alias.
        "set tapa_reset_nets [get_nets -quiet -hierarchical {*__tapa_control_fabric_reset_n* *peripheral_aresetn*}]"
            .to_string(),
        "if {[llength $tapa_reset_nets]} {".to_string(),
        "  set_false_path -quiet -through [get_nets -quiet -top_net_of_hierarchical_group -segments $tapa_reset_nets]"
            .to_string(),
        "}".to_string(),
    ]
}

struct CellMatch {
    pattern: String,
    description: String,
    user_sll_reg: bool,
}

#[derive(Clone, Copy)]
enum CellPlacement<'a> {
    Pblock(&'a str),
    Slr(u32),
}

impl CellPlacement<'_> {
    fn pattern(self, pattern: &str) -> String {
        match self {
            Self::Pblock(_) => pattern.to_string(),
            // A hierarchy assignment already covers its descendants. Select
            // only the root so nested RAM hierarchies are not constrained and
            // accounted for a second time.
            Self::Slr(_) => format!(
                "{}$",
                pattern
                    .strip_suffix("(/.*)?$")
                    .expect("cell patterns include descendants")
            ),
        }
    }

    fn hierarchical_cells_only(self) -> bool {
        matches!(self, Self::Slr(_))
    }

    fn emit(self, lines: &mut Vec<String>) {
        match self {
            Self::Pblock(name) => lines.push(format!("add_cells_to_pblock {name} $cells")),
            Self::Slr(slr) => {
                lines.push(format!("set_property USER_SLR_ASSIGNMENT SLR{slr} $cells"));
            }
        }
    }
}

fn add_region_pblock(
    lines: &mut Vec<String>,
    region: &str,
    matches: &[CellMatch],
    device: &Device,
) {
    let slot_ranges = region_slot_pblock_ranges(device, region);
    lines.push(format!("create_pblock {region}"));
    lines.extend([
        format!("set_property EXCLUDE_PLACEMENT 0 [get_pblocks {region}]"),
        format!("set_property CONTAIN_ROUTING 0 [get_pblocks {region}]"),
        // IS_SOFT must follow EXCLUDE_PLACEMENT, which can reset it.
        format!("set_property IS_SOFT 1 [get_pblocks {region}]"),
    ]);
    if let Some(parent) = &device.user_pblock_name {
        lines.push(format!(
            "set_property PARENT {parent} [get_pblocks {region}]"
        ));
    }
    add_slot_ranges(lines, region, &slot_ranges);
    add_cell_matches(lines, matches, CellPlacement::Pblock(region));
    if let Some(parent) = &device.user_pblock_name {
        add_parent_clip(lines, region, parent);
    }
}

/// Assign V80 task and pipeline hierarchies to an SLR without creating a
/// slot `PBlock`, which would restrict the RM's usable resource capacity.
fn add_region_slr_assignment(lines: &mut Vec<String>, region: &str, matches: &[CellMatch]) {
    let coor = Coor::from_region_or_slot_name(region).expect("validated region");
    debug_assert_eq!(coor.width(), 1, "V80 placement regions cover one SLR");
    debug_assert_eq!(coor.height(), 1, "V80 placement regions cover one SLR");
    add_cell_matches(lines, matches, CellPlacement::Slr(coor.dl_y));
}

fn add_cell_matches(lines: &mut Vec<String>, matches: &[CellMatch], placement: CellPlacement<'_>) {
    if matches.len() >= BATCHED_CELL_MATCH_THRESHOLD {
        add_batched_cell_matches(lines, matches, placement);
        return;
    }

    for cell_match in matches {
        // PBlocks include descendants; SLR assignments belong on roots only.
        // Put the cheap boolean property before `NAME =~` so Vivado's
        // left-to-right `-filter` short-circuits primitive cells first.
        let hierarchy_filter = if placement.hierarchical_cells_only() {
            "IS_PRIMITIVE == 0 && "
        } else {
            ""
        };
        lines.push(format!(
            "set cells [get_cells -quiet -hierarchical -regexp -filter {{{hierarchy_filter}NAME =~ \"{}\"}}]",
            placement.pattern(&cell_match.pattern)
        ));
        lines.push(format!(
            "if {{![llength $cells]}} {{ error \"TAPA floorplan ERROR: expected cell `{}` was not found\" }}",
            tcl_double_quote_escape(&cell_match.description),
        ));
        if cell_match.user_sll_reg {
            if placement.hierarchical_cells_only() {
                add_single_sll_register_match(lines, cell_match);
            } else {
                add_sll_register_mark(lines, "cells", &cell_match.description);
            }
        }
        placement.emit(lines);
    }
}

fn add_single_sll_register_match(lines: &mut Vec<String>, cell_match: &CellMatch) {
    lines.push(format!(
        "set sll_regs [get_cells -quiet -hierarchical -regexp -filter {{IS_SEQUENTIAL == 1 && NAME =~ \"{}\"}}]",
        cell_match.pattern
    ));
    lines.push(format!(
        "if {{![llength $sll_regs]}} {{ error \"TAPA floorplan ERROR: expected sequential cells in `{}` were not found\" }}",
        tcl_double_quote_escape(&cell_match.description),
    ));
    lines.push("set_property USER_SLL_REG TRUE $sll_regs".to_string());
}

/// Mark the sequential cells in `source_variable` as SLL crossing registers,
/// failing the Tcl run when the filter finds none.
fn add_sll_register_mark(lines: &mut Vec<String>, source_variable: &str, description: &str) {
    lines.push(format!(
        "set sll_regs [filter ${source_variable} {{IS_SEQUENTIAL == 1}}]"
    ));
    lines.push(format!(
        "if {{![llength $sll_regs]}} {{ error \"TAPA floorplan ERROR: expected sequential cells in `{}` were not found\" }}",
        tcl_double_quote_escape(description),
    ));
    lines.push("set_property USER_SLL_REG TRUE $sll_regs".to_string());
}

/// Search a large slot's hierarchy once, then validate each expected pattern
/// against the returned cell names. Vivado's hierarchical cell query is
/// expensive on a large Versal shell; repeating it hundreds of times can keep
/// placement in the Tcl hook for an hour.
fn add_batched_cell_matches(
    lines: &mut Vec<String>,
    matches: &[CellMatch],
    placement: CellPlacement<'_>,
) {
    let patterns = matches
        .iter()
        .map(|cell_match| placement.pattern(&cell_match.pattern))
        .collect::<Vec<_>>();
    let patterns = patterns.iter().map(String::as_str).collect::<Vec<_>>();
    append_batched_cell_query(
        lines,
        "cells",
        &patterns,
        placement
            .hierarchical_cells_only()
            .then_some("IS_PRIMITIVE == 0"),
    );
    lines.push(
        "if {![llength $cells]} { error \"TAPA floorplan ERROR: no expected cells were found\" }"
            .to_string(),
    );
    lines.push("set cell_names [get_property NAME $cells]".to_string());
    lines.push(format!(
        "set expected_patterns [list {}]",
        tcl_pattern_list(&patterns)
    ));
    lines.extend([
        "foreach pattern $expected_patterns {".to_string(),
        "  if {[lsearch -regexp $cell_names $pattern] < 0} {".to_string(),
        "    error \"TAPA floorplan ERROR: expected cell matching `$pattern` was not found\""
            .to_string(),
        "  }".to_string(),
        "}".to_string(),
    ]);
    placement.emit(lines);

    let sll_patterns = matches
        .iter()
        .filter(|cell_match| cell_match.user_sll_reg)
        .map(|cell_match| cell_match.pattern.as_str())
        .collect::<Vec<_>>();
    if sll_patterns.is_empty() {
        return;
    }

    append_batched_cell_query(lines, "sll_regs", &sll_patterns, Some("IS_SEQUENTIAL == 1"));
    lines.push("if {![llength $sll_regs]} { error \"TAPA floorplan ERROR: expected sequential pipeline cells were not found\" }".to_string());
    lines.extend([
        "set sll_reg_parent_set [dict create]".to_string(),
        "foreach name [get_property NAME $sll_regs] {".to_string(),
        "  dict set sll_reg_parent_set [regsub {/[^/]*$} $name {}] 1".to_string(),
        "}".to_string(),
        "set sll_reg_parents [dict keys $sll_reg_parent_set]".to_string(),
    ]);
    lines.push(format!(
        "set expected_sll_patterns [list {}]",
        tcl_pattern_list(&sll_patterns)
    ));
    lines.extend([
        "foreach pattern $expected_sll_patterns {".to_string(),
        "  if {[lsearch -regexp $sll_reg_parents $pattern] < 0} {".to_string(),
        "    error \"TAPA floorplan ERROR: expected sequential cells matching `$pattern` were not found\""
            .to_string(),
        "  }".to_string(),
        "}".to_string(),
        "set_property USER_SLL_REG TRUE $sll_regs".to_string(),
    ]);
}

fn append_batched_cell_query(
    lines: &mut Vec<String>,
    variable: &str,
    patterns: &[&str],
    pre_filter: Option<&str>,
) {
    let prefix = pre_filter.map_or_else(String::new, |clause| format!("{clause} && "));
    let combined = combine_cell_regexes(patterns);
    lines.push(format!(
        "set {variable} [get_cells -quiet -hierarchical -regexp -filter {{{prefix}NAME =~ \"{combined}\"}}]"
    ));
}

/// Factor common `^(.*/)?` prefix and `(/.*)?$` or `$` suffix across `patterns`
/// so Vivado's backtracking regex engine scans each path prefix once instead of
/// backtracking separately per alternation branch.
fn combine_cell_regexes(patterns: &[&str]) -> String {
    const PREFIX: &str = "^(.*/)?";
    const DESCENDANT_SUFFIX: &str = "(/.*)?$";
    const ROOT_SUFFIX: &str = "$";

    for suffix in [DESCENDANT_SUFFIX, ROOT_SUFFIX] {
        if let Some(bodies) = patterns
            .iter()
            .map(|pattern| {
                pattern
                    .strip_prefix(PREFIX)
                    .and_then(|rest| rest.strip_suffix(suffix))
            })
            .collect::<Option<Vec<_>>>()
        {
            return format!("{PREFIX}({}){suffix}", bodies.join("|"));
        }
    }
    if let Some(bodies) = patterns
        .iter()
        .map(|pattern| pattern.strip_prefix(PREFIX))
        .collect::<Option<Vec<_>>>()
    {
        return format!("{PREFIX}({})", bodies.join("|"));
    }
    format!("({})", patterns.join("|"))
}

fn tcl_pattern_list(patterns: &[&str]) -> String {
    patterns
        .iter()
        .map(|pattern| braced(pattern))
        .collect::<Vec<_>>()
        .join(" ")
}

/// Body stages immediately before and after each vertical (SLR) transition.
///
/// Double and Single-H/Double-V routes emit one Body group on each side of a
/// vertical boundary. Guiding both groups lets Vivado choose the eligible
/// forward and backward crossing registers without changing their pblocks.
/// Single routes intentionally retain their existing unconstrained behavior.
fn user_sll_body_indices(route: &PipelineRoute) -> BTreeSet<usize> {
    if route.scheme == PipelineScheme::Single {
        return BTreeSet::new();
    }

    route
        .reg_regions
        .windows(2)
        .enumerate()
        .filter_map(|(index, regions)| {
            let source = Coor::from_region_or_slot_name(&regions[0])?;
            let destination = Coor::from_region_or_slot_name(&regions[1])?;
            (source.dl_y != destination.dl_y).then_some([index, index + 1])
        })
        .flatten()
        .collect()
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

/// A Vivado `-regexp` `NAME` pattern matching `instance`'s RTL cell as a
/// *complete* hierarchy path component: preceded by the netlist root or a `/`,
/// and followed by the end of the name or a `/` (its descendant cells).
///
/// Two transforms bridge the graph name to the netlist name codegen emits:
///   * `sanitize_identifier_name` applies codegen's Verilog identifier rules;
///   * an optional `_fifo` suffix matches FIFO and handshake-pipeline instances,
///     which codegen names `{sanitize_array_name(name)}_fifo`, while leaf tasks
///     carry no suffix.
///
/// The two sanitizers can disagree in general, but not on a name that reaches
/// here: `occupied_rtl_names` rejects a stream whose emitted instance would not
/// be a legal Verilog identifier, which is exactly the case where they differ.
///
/// Anchoring keeps `PEG_Xvec_1` from also capturing `PEG_Xvec_10..19`.
fn cell_name_regex(instance: &str) -> String {
    format!(
        "^(.*/)?{}(_fifo)?(/.*)?$",
        regex_escape(&sanitize_identifier_name(instance))
    )
}

/// Match the two source-slot Head cells below a generated stream pipeline.
/// The gate is combinational, while `TAPA_HS_HEAD` owns the actual ready,
/// valid, and data registers. Keeping both in one match also survives Vivado
/// retaining the gate as a separate hierarchy cell.
fn pipeline_head_regex(instance: &str) -> String {
    format!(
        "^(.*/)?{}/TAPA_HS_HEAD(_GATE)?(/.*)?$",
        regex_escape(instance)
    )
}

/// Match one generated Body register and all of its descendants.
///
/// Vivado may render a named generate scope separator as either `/` or `.`, so
/// the middle `.*` deliberately accepts both while the escaped index and
/// complete child name keep the match exact.
fn pipeline_body_regex(instance: &str, index: usize) -> String {
    format!(
        "^(.*/)?{}/TAPA_HS_BODY\\[{index}\\].*TAPA_HS_BODY_REG(/.*)?$",
        regex_escape(instance)
    )
}

/// Match the destination-slot Tail FIFO and every cell below it.
fn pipeline_tail_regex(instance: &str) -> String {
    format!("^(.*/)?{}/TAPA_HS_TAIL(/.*)?$", regex_escape(instance))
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

/// The pblock operations for every atomic slot a region covers.
fn region_slot_pblock_ranges<'a>(device: &'a Device, region: &str) -> Vec<&'a [String]> {
    let coor = Coor::from_region_or_slot_name(region).expect("validated region");
    coor.all_slot_coors()
        .into_iter()
        .map(|(x, y)| {
            device
                .slot(x, y)
                .expect("validated slot")
                .pblock_ranges
                .as_slice()
        })
        .collect()
}

fn add_slot_ranges(lines: &mut Vec<String>, region: &str, slots: &[&[String]]) {
    if let [ranges] = slots {
        add_resize_operations(lines, region, ranges);
        return;
    }
    if slots
        .iter()
        .all(|ranges| ranges.iter().all(|range| !range.starts_with("-remove ")))
    {
        for ranges in slots {
            add_resize_operations(lines, region, ranges);
        }
        return;
    }

    // Build each atomic slot independently before unioning its derived ranges.
    // This keeps a slot's `-remove` clauses from subtracting a neighboring slot.
    for (index, ranges) in slots.iter().enumerate() {
        let temporary = format!("TAPA_SLOT_UNION_{region}_{index}");
        lines.push(format!("create_pblock {temporary}"));
        add_resize_operations(lines, &temporary, ranges);
        lines.push(format!(
            "set slot_ranges [get_property DERIVED_RANGES [get_pblocks {temporary}]]"
        ));
        lines.push("if {$slot_ranges ne \"\"} {".to_string());
        lines.push(format!("  resize_pblock {region} -add $slot_ranges"));
        lines.push('}'.to_string());
        lines.push(format!("delete_pblock -quiet {temporary}"));
    }
}

fn add_resize_operations(lines: &mut Vec<String>, pblock: &str, ranges: &[String]) {
    for range in ranges {
        // Brace every payload so a multi-range list stays one Tcl argument:
        // `-add {R1 R2}`, never `-add R1 R2` (three argv words).
        if let Some(payload) = range.strip_prefix("-add ") {
            lines.push(format!("resize_pblock {pblock} -add {}", braced(payload)));
        } else if let Some(payload) = range.strip_prefix("-remove ") {
            lines.push(format!(
                "resize_pblock {pblock} -remove {}",
                braced(payload)
            ));
        } else {
            lines.push(format!("resize_pblock {pblock} -add {}", braced(range)));
        }
    }
}

/// Wrap a range payload in Tcl list braces unless it already carries them.
fn braced(payload: &str) -> String {
    if payload.starts_with('{') {
        payload.to_string()
    } else {
        format!("{{{payload}}}")
    }
}

/// Remove every derived range of `region` that falls outside `parent`.
fn add_parent_clip(lines: &mut Vec<String>, region: &str, parent: &str) {
    let temporary = format!("TAPA_PARENT_CLIP_{region}");
    lines.push(format!("create_pblock {temporary}"));
    clip_step(lines, region, &temporary, "-add");
    clip_step(lines, parent, &temporary, "-remove");
    clip_step(lines, &temporary, region, "-remove");
    lines.push(format!("delete_pblock -quiet {temporary}"));
}

/// One guarded clip step: copy `source`'s derived ranges onto `target` with
/// `operation` (`-add` / `-remove`), skipping the resize when `source` has no
/// derived ranges.
fn clip_step(lines: &mut Vec<String>, source: &str, target: &str, operation: &str) {
    lines.push(format!(
        "set derived_ranges [get_property DERIVED_RANGES [get_pblocks {source}]]"
    ));
    lines.push("if {$derived_ranges ne \"\"} {".to_string());
    lines.push(format!(
        "  resize_pblock {target} {operation} $derived_ranges"
    ));
    lines.push('}'.to_string());
}

/// Pipeline routes use compact `SLOT_XxYy` tags while placement uses rectangle
/// tags. Canonicalizing both to the rectangle spelling prevents duplicate,
/// overlapping pblocks for the same atomic slot.
fn canonical_pblock_name(region: &str) -> String {
    Coor::from_region_or_slot_name(region)
        .expect("validated region")
        .region_name()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::select::select_device;
    use std::collections::BTreeMap as Map;
    use tapa_ir::{
        async_mmap_bridge_instance_name, control_pipeline_instance_name,
        global_controller_instance_name, local_controller_instance_name, Area, AxiChannel,
        AxiEndpoint, ControlChannel, MemoryBank, MemoryKind, PipelineRoute, PipelineScheme,
    };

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
                ("A_0".to_string(), "SLOT_X0Y0_TO_SLOT_X0Y0".to_string()),
                ("B_0".to_string(), "SLOT_X0Y0_TO_SLOT_X0Y0".to_string()),
                (
                    "fifo_VecAdd".to_string(),
                    "SLOT_X0Y0_TO_SLOT_X0Y0".to_string(),
                ),
            ]),
            routes: Vec::new(),
            slot_usage: Map::from([(
                "SLOT_X0Y0_TO_SLOT_X0Y0".to_string(),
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
set tapa_reset_nets [get_nets -quiet -hierarchical {*__tapa_control_fabric_reset_n* *peripheral_aresetn*}]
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
            regions: Map::from([("Worker_0".to_string(), "SLOT_X1Y1_TO_SLOT_X1Y1".to_string())]),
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
set tapa_reset_nets [get_nets -quiet -hierarchical {*__tapa_control_fabric_reset_n* *peripheral_aresetn*}]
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
            regions: Map::from([("Worker_0".to_string(), "SLOT_X0Y2_TO_SLOT_X0Y2".to_string())]),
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
                route: vec![
                    "SLOT_X0Y0".to_string(),
                    "SLOT_X0Y1".to_string(),
                    "SLOT_X0Y2".to_string(),
                ],
                scheme: PipelineScheme::Double,
                reg_regions: vec![
                    "SLOT_X0Y0".to_string(),
                    "SLOT_X0Y1".to_string(),
                    "SLOT_X0Y2".to_string(),
                ],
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
            regions: Map::from([("Worker_0".to_string(), "SLOT_X0Y1_TO_SLOT_X0Y2".to_string())]),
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
                .map(|index| {
                    (
                        format!("Worker_{index}"),
                        "SLOT_X0Y0_TO_SLOT_X0Y0".to_string(),
                    )
                })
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
                pattern: format!("^(.*/)?fifo_{index}/TAPA_HS_BODY\\[0\\](/.*)?$"),
                description: format!("fifo_{index} Body 0"),
                user_sll_reg: true,
            })
            .collect::<Vec<_>>();
        let mut lines = Vec::new();

        add_batched_cell_matches(
            &mut lines,
            &matches,
            CellPlacement::Pblock("SLOT_X0Y1_TO_SLOT_X0Y1"),
        );

        let xdc = lines.join("\n");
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

        let mut hierarchy_lines = Vec::new();
        add_batched_cell_matches(&mut hierarchy_lines, &matches, CellPlacement::Slr(2));
        let hierarchy_xdc = hierarchy_lines.join("\n");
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
                ("A_0".to_string(), "SLOT_X0Y0_TO_SLOT_X0Y0".to_string()),
                ("B_0".to_string(), "SLOT_X1Y1_TO_SLOT_X1Y1".to_string()),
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
        let mut lines = Vec::new();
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
            lines,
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
            regions: Map::from([("T".to_string(), "SLOT_X0Y1_TO_SLOT_X1Y1".to_string())]),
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
                (
                    "producer_0".to_string(),
                    "SLOT_X0Y0_TO_SLOT_X0Y0".to_string(),
                ),
                (
                    "consumer_0".to_string(),
                    "SLOT_X1Y1_TO_SLOT_X1Y1".to_string(),
                ),
                // This old alias must not pin the whole split pipeline.
                ("fifo_0".to_string(), "SLOT_X1Y1_TO_SLOT_X1Y1".to_string()),
            ]),
            routes: vec![PipelineRoute {
                channel: RoutedChannel::Stream {
                    fifo: "fifo_0".to_string(),
                },
                route: vec![
                    "SLOT_X0Y0".to_string(),
                    "SLOT_X1Y0".to_string(),
                    "SLOT_X1Y1".to_string(),
                ],
                scheme: PipelineScheme::Double,
                reg_regions: vec!["SLOT_X0Y0".to_string(), "SLOT_X1Y0".to_string()],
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
            regions: Map::from([(
                "fifo_adjacent".to_string(),
                "SLOT_X0Y1_TO_SLOT_X0Y1".to_string(),
            )]),
            routes: vec![PipelineRoute {
                channel: RoutedChannel::Stream {
                    fifo: "fifo_adjacent".to_string(),
                },
                route: vec!["SLOT_X0Y0".to_string(), "SLOT_X0Y1".to_string()],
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
                    route: vec!["SLOT_X0Y0".to_string(), "SLOT_X0Y1".to_string()],
                    scheme: PipelineScheme::Double,
                    reg_regions: vec!["SLOT_X0Y0".to_string(), "SLOT_X0Y1".to_string()],
                },
                PipelineRoute {
                    channel: RoutedChannel::Stream {
                        fifo: "mixed".to_string(),
                    },
                    route: vec![
                        "SLOT_X0Y0".to_string(),
                        "SLOT_X1Y0".to_string(),
                        "SLOT_X1Y1".to_string(),
                    ],
                    scheme: PipelineScheme::SingleHDoubleV,
                    reg_regions: vec![
                        "SLOT_X1Y0".to_string(),
                        "SLOT_X1Y0".to_string(),
                        "SLOT_X1Y1".to_string(),
                    ],
                },
                PipelineRoute {
                    channel: RoutedChannel::Stream {
                        fifo: "single_vertical".to_string(),
                    },
                    route: vec![
                        "SLOT_X0Y0".to_string(),
                        "SLOT_X0Y1".to_string(),
                        "SLOT_X0Y2".to_string(),
                    ],
                    scheme: PipelineScheme::Single,
                    reg_regions: vec!["SLOT_X0Y1".to_string()],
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
                (
                    endpoint.instance.clone(),
                    "SLOT_X1Y0_TO_SLOT_X1Y0".to_string(),
                ),
                (bridge.clone(), "SLOT_X1Y0_TO_SLOT_X1Y0".to_string()),
            ]),
            routes: vec![PipelineRoute {
                channel: RoutedChannel::Axi {
                    endpoint,
                    bank: MemoryBank {
                        kind: MemoryKind::Hbm,
                        index: Some(0),
                    },
                    channel: AxiChannel::ReadData,
                },
                // Read data runs from the bank to the child.
                route: vec!["SLOT_X0Y0".to_string(), "SLOT_X1Y0".to_string()],
                scheme: PipelineScheme::Double,
                reg_regions: vec!["SLOT_X0Y0".to_string(), "SLOT_X1Y0".to_string()],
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
                (global.clone(), "SLOT_X0Y0_TO_SLOT_X0Y0".to_string()),
                (
                    "control_s_axi_U".to_string(),
                    "SLOT_X0Y0_TO_SLOT_X0Y0".to_string(),
                ),
                (instance.to_string(), "SLOT_X0Y2_TO_SLOT_X0Y2".to_string()),
                (local.clone(), "SLOT_X0Y2_TO_SLOT_X0Y2".to_string()),
            ]),
            routes: vec![PipelineRoute {
                channel: RoutedChannel::Control {
                    instance: instance.to_string(),
                    channel: ControlChannel::Launch,
                },
                route: vec![
                    "SLOT_X0Y0".to_string(),
                    "SLOT_X0Y1".to_string(),
                    "SLOT_X0Y2".to_string(),
                ],
                scheme: PipelineScheme::Single,
                reg_regions: vec!["SLOT_X0Y1".to_string()],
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

    fn minimal_result(regions: &[(&str, &str)], routes: Vec<PipelineRoute>) -> FloorplanResult {
        FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: regions
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            routes,
            slot_usage: Map::new(),
        }
    }

    #[test]
    fn malformed_results_are_rejected_instead_of_emitted() {
        let device = select_device("u280").expect("u280");
        let slot = "SLOT_X0Y0_TO_SLOT_X0Y0";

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
            "NOT_A_REGION",
            "SLOT_X9Y9_TO_SLOT_X9Y9",          // outside the 2x3 grid
            "SLOT_X1Y1_TO_SLOT_X0Y1",          // reversed rectangle
            "SLOT_X0Y0_TO_SLOT_X4294967295Y0", // width overflows a u32
            "SLOT_X0Y0_TO_SLOT_X0Y4294967295", // height overflows a u32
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
                route: vec![
                    "SLOT_X0Y0".to_string(),
                    "SLOT_X1Y0_TO_SLOT_X1Y1".to_string(),
                ],
                scheme: PipelineScheme::Double,
                reg_regions: Vec::new(),
            }],
        );
        for stage in [
            "SLOT_X1Y0_TO_SLOT_X1Y1",
            "SLOT_X0Y0_TO_SLOT_X4294967295Y0",
            "SLOT_X0Y0_TO_SLOT_X0Y4294967295",
        ] {
            bad_stage.routes[0].route[1] = stage.to_string();
            assert!(
                matches!(
                    emit_xdc(&bad_stage, &device),
                    Err(XdcError::InvalidRegion { .. })
                ),
                "a multi-slot route stage must fail: {stage}",
            );
        }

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
            let result = minimal_result(&[(name, "SLOT_X0Y0")], Vec::new());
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
