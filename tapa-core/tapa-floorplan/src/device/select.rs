//! Selecting a [`Device`] table from a part number.
//!
//! The per-part tables are checked-in JSON, embedded with `include_str!` so
//! selection never depends on the source tree being present at runtime. Adding
//! a device is a new `*.json` plus one [`TABLES`] entry; the V80 file is the
//! exception, holding one table per SLASH shell.

use std::sync::OnceLock;

use crate::device::model::{Device, DeviceValidationError};

/// Every embedded device table, as `(key, json)`.
///
/// Each table's per-slot area is precollected, so selection never shells out to
/// Vivado. u50 is the one characterized device still missing; it needs the same
/// per-clock-region census of its platform's `pblock_dynamic_region` that the
/// others were built from.
const TABLES: &[(&str, &str)] = &[
    ("u250", include_str!("tables/u250.json")),
    ("u280", include_str!("tables/u280.json")),
    ("u55c", include_str!("tables/u55c.json")),
    ("vck190", include_str!("tables/vck190.json")),
    ("v80", include_str!("tables/v80.json")),
];

/// The V80 table file: one device per SLASH shell, keyed `service`/`compute`.
#[derive(serde::Deserialize)]
struct V80Shells {
    service: Device,
    compute: Device,
}

/// Why [`select_device`] could not return a device.
#[derive(Debug, thiserror::Error)]
pub enum SelectError {
    /// A shell was requested for a part that has no such shell table.
    #[error("no floorplan table matches shell `{shell}` and part `{part_num}`")]
    ShellMismatch {
        /// The requested shell.
        shell: String,
        /// The part number or alias the caller asked for.
        part_num: String,
    },
    /// No table's key, part number, or part family matched the query.
    #[error("no floorplan device table matches `{query}` (known: {known})")]
    UnknownPart {
        /// The part number or alias the caller asked for.
        query: String,
        /// The comma-separated keys that are available.
        known: String,
    },
    /// An embedded table failed to parse — a bug in the checked-in JSON.
    #[error("embedded device table `{key}` is malformed: {source}")]
    MalformedTable {
        /// The offending table's key.
        key: String,
        /// The underlying serde error.
        source: serde_json::Error,
    },
    /// An embedded table parsed but violated a device-model invariant.
    #[error("embedded device table `{key}` is invalid: {source}")]
    InvalidTable {
        /// The offending table's key.
        key: String,
        /// The semantic validation error.
        source: DeviceValidationError,
    },
}

/// Publish the embedded catalog only after every table passes validation.
fn all_devices() -> Result<&'static [Device], SelectError> {
    static DEVICES: OnceLock<Vec<Device>> = OnceLock::new();
    if let Some(devices) = DEVICES.get() {
        return Ok(devices);
    }
    let mut devices = Vec::new();
    for (key, json) in TABLES {
        let parsed = if *key == "v80" {
            serde_json::from_str::<V80Shells>(json)
                .map(|shells| vec![shells.service, shells.compute])
        } else {
            serde_json::from_str::<Device>(json).map(|device| vec![device])
        }
        .map_err(|source| SelectError::MalformedTable {
            key: (*key).to_string(),
            source,
        })?;
        for device in parsed {
            device
                .validate()
                .map_err(|source| SelectError::InvalidTable {
                    key: device.key.clone(),
                    source,
                })?;
            devices.push(device);
        }
    }
    Ok(DEVICES.get_or_init(|| devices))
}

fn matches_part(device: &Device, query: &str) -> bool {
    query.eq_ignore_ascii_case(&device.key)
        || part_family(query).eq_ignore_ascii_case(part_family(&device.part_num))
}

/// The leading token of a part string, e.g. `xcu280` from
/// `xcu280-fsvh2892-2L-e`. This is the "part family" aliases match on.
fn part_family(part: &str) -> &str {
    part.split('-').next().unwrap_or(part)
}

/// Resolve a part number (or a short alias like `u280` or `xcu280-…`) to its
/// device table.
///
/// Matching is case-insensitive and accepts the table key (`u280`), the full
/// part number (`xcu280-fsvh2892-2L-e`), or any part string in the same family
/// (`xcu280-…`). `v80` selects the default `v80_service` shell.
pub fn select_device(part_num: &str) -> Result<Device, SelectError> {
    select_device_with_shell(part_num, None)
}

/// Select a device by part, optionally choosing the V80 service or compute shell.
/// Without a shell, selection is identical to [`select_device`].
pub fn select_device_with_shell(
    part_num: &str,
    shell: Option<&str>,
) -> Result<Device, SelectError> {
    let devices = all_devices()?;
    let find = |name: &str| {
        let query = name.trim();
        let query = if query.eq_ignore_ascii_case("v80") {
            "v80_service"
        } else {
            query
        };
        devices
            .iter()
            .find(|d| matches_part(d, query))
            .ok_or_else(|| SelectError::UnknownPart {
                query: name.to_owned(),
                known: devices
                    .iter()
                    .map(|d| d.key.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            })
    };
    let device = find(part_num)?;
    match (device.key.as_str(), shell) {
        (_, None) => Ok(device.clone()),
        ("v80_service" | "v80_compute", Some("service")) => find("v80_service").cloned(),
        ("v80_service" | "v80_compute", Some("compute")) => find("v80_compute").cloned(),
        (_, Some(shell)) => Err(SelectError::ShellMismatch {
            shell: shell.to_owned(),
            part_num: part_num.to_owned(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::device::model::PlacementStyle;

    #[test]
    fn same_v80_part_selects_distinct_shells_and_preserves_result_keys() {
        let part = "xcv80-lsva4737-2MHP-e-S";
        let service = select_device_with_shell(part, Some("service")).expect("service");
        let compute = select_device_with_shell(part, Some("compute")).expect("compute");
        assert_eq!(service.key, "v80_service");
        assert_eq!(
            select_device("v80").expect("default service-shell alias"),
            service
        );
        assert_eq!(
            select_device(&service.key).expect("service result"),
            service
        );
        assert_eq!(
            select_device_with_shell(part, None).expect("default shell"),
            service
        );
        assert_eq!(
            select_device(part).expect("part-only lookup").key,
            service.key
        );
        assert_eq!(compute.key, "v80_compute");
        assert_eq!(
            select_device(&compute.key).expect("result restoration"),
            compute
        );
        assert_eq!(
            select_device_with_shell("v80_compute", Some("service")).expect("explicit shell"),
            service
        );
        assert_eq!(
            select_device_with_shell("v80_compute", None).expect("preserve result key"),
            compute
        );
        assert_eq!(service.slot(0, 0).expect("SLR0").area.lut, 0);
        assert!(compute.slot(0, 0).expect("SLR0").area.lut > 0);
        for index in 0..12 {
            let tag = format!("DDR[{index}]");
            let slots: Vec<_> = compute.slots_with_tag(&tag).collect();
            assert_eq!(slots.len(), 1);
            assert_eq!(slots[0].y, if index < 3 { 2 } else { 1 });
        }
        for (part, shell) in [
            (part, "unknown"),
            ("xcu280", "service"),
            ("xcu280", "compute"),
        ] {
            assert!(matches!(
                select_device_with_shell(part, Some(shell)),
                Err(SelectError::ShellMismatch { .. })
            ));
        }
        assert_eq!(
            select_device_with_shell("xcu280", None).expect("ordinary device"),
            select_device("xcu280").expect("unchanged part lookup")
        );
    }

    #[test]
    fn every_table_parses_and_covers_its_grid() {
        for device in all_devices().expect("all tables must parse") {
            assert_eq!(
                u32::try_from(device.slots.len()).expect("slot count fits u32"),
                device.rows * device.cols,
                "{}: one slot per grid cell",
                device.key,
            );
            // Exactly the full grid, each cell once.
            for y in 0..device.rows {
                for x in 0..device.cols {
                    assert!(
                        device.slot(x, y).is_some(),
                        "{}: missing slot ({x},{y})",
                        device.key,
                    );
                }
            }
        }
    }

    #[test]
    fn centroids_follow_the_unit_grid() {
        use crate::device::model::{UNIT_DIST_X, UNIT_DIST_Y};
        for device in all_devices().expect("parse") {
            for slot in &device.slots {
                assert_eq!(
                    (slot.centroid_x, slot.centroid_y),
                    (
                        UNIT_DIST_X * i64::from(slot.x),
                        UNIT_DIST_Y * i64::from(slot.y)
                    ),
                    "{}: slot ({},{}) centroid off the unit grid",
                    device.key,
                    slot.x,
                    slot.y,
                );
            }
        }
    }

    #[test]
    fn u280_reference_slot_matches_upstream() {
        let device = select_device("u280").expect("u280 resolves");
        // Absent policy fields keep the shared defaults: pblock placement,
        // every resource budgeted, the caller-derived ceiling.
        assert_eq!(device.placement, PlacementStyle::Pblock);
        for resource in tapa_ir::Resource::ALL {
            assert!(device.plans_resource(resource));
        }
        assert_eq!(device.usage_ceiling, None);
        assert_eq!((device.cols, device.rows), (2, 3));
        let slot = device.slot(0, 0).expect("slot (0,0)");
        assert_eq!(slot.area.lut, 220_800);
        assert_eq!(slot.area.ff, 441_600);
        assert_eq!(slot.area.bram_18k, 768);
        assert_eq!(slot.area.dsp, 1440);
        assert_eq!(slot.area.uram, 128);
        assert_eq!(slot.wire_cap.north, 11_520);
        assert_eq!(slot.wire_cap.east, 40_320);
    }

    #[test]
    fn u280_external_interfaces_have_exact_unique_slots() {
        let device = select_device("u280").expect("u280 resolves");
        assert_eq!(
            device.platform_name.as_deref(),
            Some("xilinx_u280_gen3x16_xdma_1_202211_1")
        );
        assert_eq!(
            device.user_pblock_name.as_deref(),
            Some("pblock_dynamic_region")
        );
        for index in 0..32 {
            let tag = format!("HBM[{index}]");
            let slots = device.slots_with_tag(&tag).collect::<Vec<_>>();
            assert_eq!(slots.len(), 1, "{tag} must identify exactly one slot");
            assert_eq!(slots[0].y, 0, "{tag} belongs in the memory-facing row");
            assert_eq!(slots[0].x, u32::from(index >= 16));
        }
        for (tag, expected) in [
            ("DDR[0]", (1, 0)),
            ("DDR[1]", (1, 1)),
            ("CLK_RST", (1, 0)),
            ("S_AXI_CONTROL", (1, 1)),
        ] {
            let slots = device.slots_with_tag(tag).collect::<Vec<_>>();
            assert_eq!(slots.len(), 1, "{tag} must identify exactly one slot");
            assert_eq!((slots[0].x, slots[0].y), expected);
        }
    }

    /// Capacities are from Vivado 2025.1 `report_utilization` on each child
    /// pblock nested in `pblock_slash`; crossing budgets and RM NoC anchor
    /// sites are from the routed DCP. HBM port sites are from the generated
    /// SLASH static NoC configuration. Clock-region ranges keep all site
    /// classes available to the RM while the parent pblock clips the shell
    /// footprint. SLR0 has fabric, but `pblock_slash` does not cover it, so its
    /// available slot capacity is zero.
    ///
    /// Anchor offsets use the center of each site's Vivado `CLOCK_REGION`.
    /// Across the modeled ten CR columns, X offset is `40 * CR_X - 180`
    /// quarter-units. SLR1 rows Y5-Y7 map to -200, 0, and +200; SLR2 rows
    /// Y8-Y11 map to -225, -75, +75, and +225.
    #[test]
    fn v80_models_slash_service_shell_slr_resources() {
        let device = select_device("v80").expect("v80 resolves");
        assert_eq!(device.placement, PlacementStyle::SlrAssignment);
        assert_eq!(device.usage_ceiling, Some(1.0));
        assert_eq!((device.cols, device.rows), (1, 3));
        assert_eq!(device.platform_name.as_deref(), Some("slash_v80_service"));
        assert_eq!(device.user_pblock_name.as_deref(), Some("pblock_slash"));

        let slr0 = device.slot(0, 0).expect("SLR0 slot");
        assert_eq!(slr0.area, tapa_ir::Area::default());
        assert!(slr0.tags.is_empty());
        assert_eq!(slr0.wire_cap.north, 18_870);
        assert_eq!(slr0.pblock_ranges, ["CLOCKREGION_X0Y0:CLOCKREGION_X0Y0"]);

        let slr1 = device.slot(0, 1).expect("SLR1 slot");
        assert_eq!(slr1.area.lut, 129_760);
        assert_eq!(slr1.area.ff, 259_520);
        assert_eq!(slr1.area.dsp, 752);
        assert_eq!(slr1.area.bram_18k, 408);
        // The SLASH RM pblock exposes 96 URAM288 sites in SLR1.
        assert_eq!(slr1.area.uram, 96);
        // BRAM/URAM are physical placement capacities on V80 as well.
        assert!(device.plans_resource(tapa_ir::Resource::Bram18k));
        assert!(device.plans_resource(tapa_ir::Resource::Uram));
        assert!(device.plans_resource(tapa_ir::Resource::Lut));
        assert!(device.plans_resource(tapa_ir::Resource::Ff));
        assert!(device.plans_resource(tapa_ir::Resource::Dsp));
        assert_eq!(slr1.wire_cap.south, 18_870);
        assert_eq!(slr1.wire_cap.north, 18_870);
        assert_eq!(slr1.pblock_ranges, ["CLOCKREGION_X0Y5:CLOCKREGION_X9Y7"]);

        let slr2 = device.slot(0, 2).expect("SLR2 slot");
        assert_eq!(slr2.area.lut, 707_808);
        assert_eq!(slr2.area.ff, 1_415_616);
        assert_eq!(slr2.area.dsp, 3_120);
        assert_eq!(slr2.area.bram_18k, 1_950);
        // The remaining 496 URAM288 sites are in SLR2 (592 total).
        assert_eq!(slr2.area.uram, 496);
        assert_eq!(slr2.wire_cap.south, 18_870);
        assert_eq!(
            slr2.pblock_ranges,
            [
                "CLOCKREGION_X0Y8:CLOCKREGION_X9Y10",
                "CLOCKREGION_X0Y11:CLOCKREGION_X8Y11"
            ]
        );
    }

    #[test]
    fn v80_places_rm_ports_on_their_routed_slrs() {
        let device = select_device("v80").expect("v80 resolves");
        for index in 0..64 {
            let tag = format!("HBM[{index}]");
            let slots = device.slots_with_tag(&tag).collect::<Vec<_>>();
            assert_eq!(slots.len(), 1, "{tag} must identify one SLASH endpoint");
            assert_eq!((slots[0].x, slots[0].y), (0, 2), "{tag}");
        }
        // The routed RM places DDR NoC NMUs on both usable SLRs: DDR[1] is
        // SLR1, while DDR[0], DDR[2], and DDR[3] are SLR2. The control NSU is
        // also in SLR2. These tags must follow the RM-side NoC sites, not the
        // external DDR controllers or an assumed nearest SLR.
        for (tag, expected_y) in [
            ("DDR[0]", 2),
            ("DDR[1]", 1),
            ("DDR[2]", 2),
            ("DDR[3]", 2),
            ("S_AXI_CONTROL", 2),
        ] {
            let slots = device.slots_with_tag(tag).collect::<Vec<_>>();
            assert_eq!(slots.len(), 1, "{tag} must identify one SLASH RM endpoint");
            assert_eq!((slots[0].x, slots[0].y), (0, expected_y), "{tag}");
        }
        assert_eq!(
            device.slots_with_tag("CLK_RST").count(),
            0,
            "SLASH has no unique RM-side SLR anchor for its distributed clock/reset",
        );
    }

    #[test]
    fn v80_models_hbm_physical_anchors() {
        let device = select_device("v80").expect("v80 resolves");
        assert_eq!(device.anchors.len(), 69, "64 HBM, four DDR, and control");
        let hbm_anchors = device
            .anchors
            .iter()
            .filter(|anchor| anchor.tag.starts_with("HBM["))
            .collect::<Vec<_>>();
        assert_eq!(hbm_anchors.len(), 64);
        for anchor in hbm_anchors {
            let site_x = anchor
                .site
                .strip_prefix("NOC_NMU_HBM2E_X")
                .and_then(|site| site.strip_suffix("Y0"))
                .and_then(|x| x.parse::<u32>().ok())
                .unwrap_or_else(|| panic!("invalid HBM site for {}: {}", anchor.tag, anchor.site));
            let clock_region_x = match site_x {
                0..=5 => 0,
                6..=11 => 1,
                12..=19 => 2,
                20..=27 => 3,
                28..=35 => 4,
                36..=43 => 5,
                44..=51 => 6,
                52..=59 => 7,
                60..=63 => 8,
                _ => panic!("HBM site outside V80 NoC columns: {}", anchor.site),
            };
            assert_eq!(
                anchor.x_offset_quarters,
                40 * i64::from(clock_region_x) - 180,
                "{} is placed in CLOCK_REGION_X{clock_region_x}Y11",
                anchor.tag,
            );
            assert_eq!(anchor.y_offset_quarters, 225, "{} is in Y11", anchor.tag);
        }
        assert_eq!(
            device.anchor_position_quarters("HBM[0]"),
            Some((-180, 1425)),
            "HBM[0] uses its configured HBM2E NMU in the top SLR2 clock region",
        );
        assert_eq!(
            device.anchor_position_quarters("HBM[63]"),
            Some((140, 1425)),
            "HBM[63] uses the rightmost configured HBM2E NMU",
        );
    }

    #[test]
    fn v80_models_ddr_and_control_physical_anchors() {
        let device = select_device("v80").expect("v80 resolves");
        for (tag, expected_site, expected_position) in [
            ("DDR[0]", "NOC_NMU512_X3Y15", Some((100, 1125))),
            ("DDR[1]", "NOC_NMU512_X2Y12", Some((20, 800))),
            ("DDR[2]", "NOC_NMU512_X2Y17", Some((20, 1275))),
            ("DDR[3]", "NOC_NMU512_X1Y17", Some((-60, 1275))),
            ("S_AXI_CONTROL", "NOC_NSU512_X1Y15", Some((-60, 1125))),
        ] {
            let anchor = device
                .anchors
                .iter()
                .find(|anchor| anchor.tag == tag)
                .unwrap_or_else(|| panic!("missing anchor {tag}"));
            assert_eq!(anchor.site, expected_site, "{tag}");
            assert_eq!(
                device.anchor_position_quarters(tag),
                expected_position,
                "{tag} uses its routed RM NoC site",
            );
        }
    }

    /// `xcu55c` shares `xcu280`'s die and package, so the grid is the same
    /// 3 SLRs × 2 columns over CR X0-X7 / Y0-Y11, and the 32
    /// `BLI_HBM_AXI_INTF` sites all sit in CR row Y0 — X0-X15 under CR
    /// columns X0-X3 and X16-X31 under X4-X7, which is what splits the banks
    /// across the bottom row's two slots.
    ///
    /// The shell is not the same. The U55C platform hands the ULP one
    /// `BLP_S_AXI_CTRL_USER_*` interface per SLR and every one of them is
    /// placed in the right-hand column, so the control anchor is a choice of
    /// row rather than of column; SLR1 is taken because it is equidistant from
    /// the other two.
    #[test]
    fn u55c_external_interfaces_have_exact_unique_slots() {
        let device = select_device("u55c").expect("u55c resolves");
        assert_eq!(device.part_num, "xcu55c-fsvh2892-2L-e");
        assert_eq!(
            device.platform_name.as_deref(),
            Some("xilinx_u55c_gen3x16_xdma_3_202210_1")
        );
        assert_eq!(
            device.user_pblock_name.as_deref(),
            Some("pblock_dynamic_region")
        );
        for index in 0..32 {
            let tag = format!("HBM[{index}]");
            let slots = device.slots_with_tag(&tag).collect::<Vec<_>>();
            assert_eq!(slots.len(), 1, "{tag} must identify exactly one slot");
            assert_eq!(slots[0].y, 0, "{tag} belongs in the memory-facing row");
            assert_eq!(slots[0].x, u32::from(index >= 16));
        }
        for tag in ["CLK_RST", "S_AXI_CONTROL"] {
            let slots = device.slots_with_tag(tag).collect::<Vec<_>>();
            assert_eq!(slots.len(), 1, "{tag} must identify exactly one slot");
            assert_eq!((slots[0].x, slots[0].y), (1, 1));
        }
        // The U55C carries no DDR, so a `sp=...:DDR[0]` binding must fail to
        // resolve rather than land somewhere plausible.
        assert_eq!(device.slots_with_tag("DDR[0]").count(), 0);
    }

    /// Per-slot areas are a census of the sites the platform's
    /// `pblock_dynamic_region` leaves in each slot, measured on the shell
    /// checkpoint shipped in the platform's `hw.xsa`. Two properties make the
    /// numbers checkable: the shell occupies only the right-hand column, so
    /// every left-column slot must equal the bare device's fabric for that
    /// quarter; and the six slots must tile the dynamic region without
    /// overlapping.
    #[test]
    fn u55c_slots_carry_the_platform_dynamic_region() {
        let device = select_device("u55c").expect("u55c resolves");
        for (x, y, lut, dsp, bram_18k, uram) in [
            // Left column: untouched by the shell, equal to the raw device.
            (0, 0, 220_800, 1440, 768, 128),
            (0, 1, 216_960, 1536, 768, 128),
            (0, 2, 216_960, 1536, 768, 128),
            // Right column: what the static region leaves behind.
            (1, 0, 168_000, 1224, 432, 192),
            (1, 1, 147_840, 1248, 384, 192),
            (1, 2, 178_080, 1392, 432, 192),
        ] {
            let slot = device.slot(x, y).expect("slot");
            assert_eq!(slot.area.lut, lut, "({x},{y}) lut");
            assert_eq!(slot.area.ff, lut * 2, "({x},{y}) ff");
            assert_eq!(slot.area.dsp, dsp, "({x},{y}) dsp");
            assert_eq!(slot.area.bram_18k, bram_18k, "({x},{y}) bram");
            assert_eq!(slot.area.uram, uram, "({x},{y}) uram");
            assert!(!slot.pblock_ranges.is_empty(), "({x},{y}) ranges");
        }
        // SLL budget is 6 registers per LAGUNA site, and the shell takes a
        // quarter of the right column's, so the two columns cross at
        // different capacities.
        assert_eq!(device.slot(0, 0).expect("slot").wire_cap.north, 11_520);
        assert_eq!(device.slot(1, 0).expect("slot").wire_cap.north, 8_640);
        // Every column is cut at the same clock-region boundary in every row,
        // so a vertical hop always joins slots that physically overlap — the
        // invariant `border_capacity` and the SLL pipelining both rest on.
        for slot in &device.slots {
            let (lo, hi) = if slot.x == 0 { (0, 3) } else { (4, 7) };
            for range in &slot.pblock_ranges {
                for column in range.match_indices("CLOCKREGION_X").filter_map(|(at, _)| {
                    range[at + "CLOCKREGION_X".len()..]
                        .split('Y')
                        .next()
                        .and_then(|digits| digits.parse::<u32>().ok())
                }) {
                    assert!(
                        (lo..=hi).contains(&column),
                        "slot ({},{}) reaches CR column X{column}, outside X{lo}-X{hi}: {range}",
                        slot.x,
                        slot.y,
                    );
                }
            }
        }
    }

    /// Every HP I/O bank on `xcu250` lives in clock-region column X4 (banks
    /// 61-74), so every DDR4 controller is in the right-hand slot column, and
    /// `platforminfo` puts DDR segment n on SLR n. The shell — where the
    /// PCIe/XDMA control interface enters — occupies SLR1's right half.
    #[test]
    fn u250_external_interfaces_have_exact_unique_slots() {
        let device = select_device("u250").expect("u250 resolves");
        assert_eq!(
            device.platform_name.as_deref(),
            Some("xilinx_u250_gen3x16_xdma_4_1_202210_1")
        );
        assert_eq!(
            device.user_pblock_name.as_deref(),
            Some("pblock_dynamic_region")
        );
        for (tag, expected) in [
            ("DDR[0]", (1, 0)),
            // SLR1's right half is entirely shell, so the interfaces that
            // enter there anchor to the only slot in SLR1 that has fabric.
            ("DDR[1]", (0, 1)),
            ("DDR[2]", (1, 2)),
            ("DDR[3]", (1, 3)),
            ("CLK_RST", (0, 1)),
            ("S_AXI_CONTROL", (0, 1)),
        ] {
            let slots = device.slots_with_tag(tag).collect::<Vec<_>>();
            assert_eq!(slots.len(), 1, "{tag} must identify exactly one slot");
            assert_eq!((slots[0].x, slots[0].y), expected, "{tag}");
        }
    }

    /// Every SLR is cut at the same column boundary, and each slot's capacity
    /// is the fabric the platform's `pblock_dynamic_region` actually leaves
    /// it, measured per clock region. The four slots the shell does not touch
    /// come out exactly equal to the device-level numbers, which is the
    /// cross-check that the measurement is right.
    ///
    /// SLR1 is the interesting row: the shell owns all four of its right-hand
    /// columns, so slot (1,1) is empty and the interfaces that enter through
    /// it anchor to (0,1) instead. Re-cutting that row to balance it
    /// (`X0-X1` / `X2-X3`, 1.8% apart against 4.7% for the aligned cut) was
    /// tried and rejected: a row-specific cut would put logical column 1 over
    /// physical `X4-X7` in SLR0 and `X2-X3` in SLR1, asserting an SLL border
    /// between pblocks that share no physical column.
    #[test]
    fn u250_slots_carry_the_platform_dynamic_region() {
        let device = select_device("u250").expect("u250 resolves");
        for (x, y, pblock, lut) in [
            (0, 0, "CLOCKREGION_X0Y0:CLOCKREGION_X3Y3", 216_960),
            (1, 0, "CLOCKREGION_X4Y0:CLOCKREGION_X7Y3", 206_880),
            (0, 1, "CLOCKREGION_X0Y4:CLOCKREGION_X3Y7", 213_120),
            // The shell: no user fabric at all, hence no tag either.
            (1, 1, "CLOCKREGION_X4Y4:CLOCKREGION_X7Y7", 0),
            (0, 2, "CLOCKREGION_X0Y8:CLOCKREGION_X3Y11", 216_960),
            (1, 2, "CLOCKREGION_X4Y8:CLOCKREGION_X7Y11", 202_200),
            (0, 3, "CLOCKREGION_X0Y12:CLOCKREGION_X3Y15", 216_960),
            (1, 3, "CLOCKREGION_X4Y12:CLOCKREGION_X7Y15", 215_040),
        ] {
            let slot = device.slot(x, y).expect("slot");
            assert_eq!(slot.pblock_ranges, vec![pblock.to_string()], "({x},{y})");
            assert_eq!(slot.area.lut, lut, "({x},{y})");
            assert_eq!(slot.area.ff, lut * 2, "({x},{y})");
        }
        // Every column is cut at the same place in every row, so a vertical
        // hop always joins slots that physically overlap. `border_capacity`,
        // the pipeline planner's SLR-hop register budget, and the XDC's
        // `USER_SLL_REG` guidance all depend on that.
        for slot in &device.slots {
            let columns: Vec<&str> = slot.pblock_ranges[0]
                .split(':')
                .map(|end| end.split('Y').next().expect("CLOCKREGION_X<n>Y<m>"))
                .collect();
            let expected: [&str; 2] = if slot.x == 0 {
                ["CLOCKREGION_X0", "CLOCKREGION_X3"]
            } else {
                ["CLOCKREGION_X4", "CLOCKREGION_X7"]
            };
            assert_eq!(
                columns.as_slice(),
                expected.as_slice(),
                "slot ({},{}) breaks column alignment",
                slot.x,
                slot.y,
            );
        }
    }

    /// `platforminfo` on `xilinx_vck190_base_202410_1` lists the sp tags
    /// `DDR` and `LPDDR` only (v++ rejects `DDR[0]`). Each is served by 28
    /// NoC slave ports, one per PL `NMU512` site; the platform's NoC solution
    /// places none of them, leaving the NoC compiler to pick each kernel
    /// port's NMU at link. So the memories anchor nowhere.
    ///
    /// `v++ --link` gives every kernel M-AXI port its own `S_AXI` (`CATEGORY
    /// pl`) on `noc_ddr4` or `noc_lpddr4`, and each lands on one `NMU512`; the
    /// PS-side `NMU128` sites in clock region X0Y1 serve the CIPS only. A
    /// Vivado 2025.2 census (`get_sites -of_objects` each slot's pblock,
    /// `-filter {SITE_TYPE =~ NOC_NMU*}`) finds two `NMU512` in each of
    /// clock-region columns 1, 3, 5, 7 per row 1-3 and one in row 4: eight
    /// per lower slot, six per upper.
    #[test]
    fn vck190_reaches_its_memories_through_the_noc() {
        let device = select_device("vck190").expect("vck190 resolves");
        assert_eq!(
            device.platform_name.as_deref(),
            Some("xilinx_vck190_base_202410_1")
        );
        for tag in ["DDR", "LPDDR"] {
            let bank = tag.parse().expect("memory tag");
            assert!(device.reaches_through_noc(bank), "{tag}");
            assert_eq!(device.slots_with_tag(tag).count(), 0, "{tag}");
        }
        assert!(!device.reaches_through_noc("DDR[0]".parse().expect("bank")));
        let nmus: Vec<_> = device
            .slots
            .iter()
            .map(|slot| ((slot.x, slot.y), slot.nmus))
            .collect();
        assert_eq!(
            nmus,
            [((0, 0), 8), ((0, 1), 6), ((1, 0), 8), ((1, 1), 6)],
            "the NMU512 census of each slot",
        );
    }

    /// Kernel control, clock and reset all enter the fabric at the CIPS. In
    /// the `xilinx_vck190_base_202410_1` block design, every `s_axi_control`
    /// hangs off the `icn_ctrl_*` `smartconnect` tree rooted at
    /// `CIPS_0/M_AXI_FPD` (the `cips_noc` master feeds only the AI Engine),
    /// and `clk_wizard_0` and each `psr_*` reset block are driven from
    /// `CIPS_0/pl0_ref_clk` and `pl0_resetn`. VC1902's one `PS9` site sits in
    /// clock region X0Y1, inside slot (0,0)'s X0-X4, Y1-Y2.
    #[test]
    fn vck190_control_and_clock_enter_beside_the_cips() {
        let device = select_device("vck190").expect("vck190 resolves");
        let slot = device.slot(0, 0).expect("slot (0,0)");
        assert_eq!(slot.pblock_ranges, ["CLOCKREGION_X0Y1:CLOCKREGION_X4Y2"]);
        for tag in ["CLK_RST", "S_AXI_CONTROL"] {
            let slots = device.slots_with_tag(tag).collect::<Vec<_>>();
            assert_eq!(slots.len(), 1, "{tag} must identify exactly one slot");
            assert_eq!((slots[0].x, slots[0].y), (0, 0), "{tag}");
        }
    }

    /// Anchoring only works when a tag names one slot, so no table may
    /// repeat an exact bank or interface tag. A copy-paste slip in a
    /// hand-authored table would otherwise surface as a confusing plan-time
    /// error. Family tags like the bare `HBM` are deliberately shared.
    #[test]
    fn no_device_table_repeats_an_exact_tag() {
        for device in all_devices().expect("all shells") {
            let key = &device.key;
            let mut seen = std::collections::BTreeSet::new();
            for slot in &device.slots {
                for tag in &slot.tags {
                    if !tag.ends_with(']') && !matches!(tag.as_str(), "CLK_RST" | "S_AXI_CONTROL") {
                        continue;
                    }
                    assert!(
                        seen.insert(tag.clone()),
                        "{key}: tag {tag} appears on more than one slot"
                    );
                }
            }
        }
    }

    #[test]
    fn u280_platform_slot_capacities_are_precollected() {
        let device = select_device("u280").expect("u280 resolves");
        let expected = [
            ((0, 0), (220_800, 441_600, 768, 1_440, 128)),
            ((0, 1), (220_800, 441_600, 768, 1_536, 128)),
            ((0, 2), (220_800, 441_600, 768, 1_536, 128)),
            ((1, 0), (164_160, 328_320, 432, 1_224, 192)),
            ((1, 1), (142_080, 284_160, 384, 1_248, 192)),
            ((1, 2), (161_760, 323_520, 432, 1_320, 192)),
        ];
        for ((x, y), (lut, ff, bram_18k, dsp, uram)) in expected {
            let slot = device.slot(x, y).expect("precollected slot");
            assert_eq!(
                (
                    slot.area.lut,
                    slot.area.ff,
                    slot.area.bram_18k,
                    slot.area.dsp,
                    slot.area.uram,
                ),
                (lut, ff, bram_18k, dsp, uram),
                "slot ({x},{y})",
            );
        }

        assert_eq!(device.slot(0, 0).expect("slot").wire_cap.north, 11_520);
        assert_eq!(device.slot(0, 1).expect("slot").wire_cap.south, 11_520);
        assert_eq!(device.slot(0, 1).expect("slot").wire_cap.north, 11_520);
        assert_eq!(device.slot(0, 2).expect("slot").wire_cap.south, 11_520);
        assert_eq!(device.slot(1, 0).expect("slot").wire_cap.north, 5_277);
        assert_eq!(device.slot(1, 1).expect("slot").wire_cap.south, 5_277);
        assert_eq!(device.slot(1, 1).expect("slot").wire_cap.north, 7_253);
        assert_eq!(device.slot(1, 2).expect("slot").wire_cap.south, 7_253);
    }

    #[test]
    fn u280_platform_pblock_operations_are_exact() {
        let device = select_device("u280").expect("u280 resolves");
        let row_ranges: [&[&str]; 3] = [
            &[
                "-add {SLICE_X206Y0:SLICE_X232Y59 SLICE_X176Y60:SLICE_X196Y239 SLICE_X117Y180:SLICE_X145Y239}",
                "-add {DSP48E2_X25Y18:DSP48E2_X28Y89 DSP48E2_X16Y66:DSP48E2_X19Y89 DSP48E2_X30Y0:DSP48E2_X31Y17}",
                "-add {LAGUNA_X24Y0:LAGUNA_X27Y119 LAGUNA_X16Y0:LAGUNA_X19Y119}",
                "-add {RAMB18_X11Y24:RAMB18_X11Y95 RAMB18_X8Y72:RAMB18_X9Y95 RAMB18_X12Y0:RAMB18_X13Y23}",
                "-add {RAMB36_X11Y12:RAMB36_X11Y47 RAMB36_X8Y36:RAMB36_X9Y47 RAMB36_X12Y0:RAMB36_X13Y11}",
                "-add {URAM288_X4Y16:URAM288_X4Y63 URAM288_X2Y48:URAM288_X2Y63}",
                "-add {CLOCKREGION_X5Y3:CLOCKREGION_X5Y3 CLOCKREGION_X0Y3:CLOCKREGION_X3Y3 CLOCKREGION_X0Y1:CLOCKREGION_X5Y2 CLOCKREGION_X0Y0:CLOCKREGION_X6Y0}",
            ],
            &[
                "-add {SLICE_X176Y240:SLICE_X196Y479}",
                "-add {DSP48E2_X25Y90:DSP48E2_X28Y185}",
                "-add {LAGUNA_X24Y120:LAGUNA_X27Y359}",
                "-add {RAMB18_X11Y96:RAMB18_X11Y191}",
                "-add {RAMB36_X11Y48:RAMB36_X11Y95}",
                "-add {URAM288_X4Y64:URAM288_X4Y127}",
                "-add {CLOCKREGION_X0Y4:CLOCKREGION_X5Y7}",
            ],
            &[
                "-add {SLICE_X117Y660:SLICE_X145Y719 SLICE_X176Y480:SLICE_X196Y659 SLICE_X220Y540:SLICE_X221Y599}",
                "-add {DSP48E2_X16Y258:DSP48E2_X19Y281 DSP48E2_X25Y186:DSP48E2_X28Y257}",
                "-add {LAGUNA_X16Y480:LAGUNA_X19Y599 LAGUNA_X24Y360:LAGUNA_X27Y479}",
                "-add {RAMB18_X8Y264:RAMB18_X9Y287 RAMB18_X11Y192:RAMB18_X11Y263}",
                "-add {RAMB36_X8Y132:RAMB36_X9Y143 RAMB36_X11Y96:RAMB36_X11Y131}",
                "-add {URAM288_X2Y176:URAM288_X2Y191 URAM288_X4Y128:URAM288_X4Y175}",
                "-add {CLOCKREGION_X5Y11:CLOCKREGION_X7Y11 CLOCKREGION_X0Y11:CLOCKREGION_X3Y11 CLOCKREGION_X0Y8:CLOCKREGION_X5Y10}",
                "-add {CONFIG_SITE_X0Y2:CONFIG_SITE_X0Y2}",
            ],
        ];
        let half_ranges = [
            [
                "CLOCKREGION_X4Y0:CLOCKREGION_X7Y3",
                "CLOCKREGION_X4Y4:CLOCKREGION_X7Y7",
                "CLOCKREGION_X4Y8:CLOCKREGION_X7Y11",
            ],
            [
                "CLOCKREGION_X0Y0:CLOCKREGION_X3Y3",
                "CLOCKREGION_X0Y4:CLOCKREGION_X3Y7",
                "CLOCKREGION_X0Y8:CLOCKREGION_X3Y11",
            ],
        ];

        for x in 0..2 {
            for y in 0..3 {
                let slot = device.slot(x, y).expect("platform slot");
                let mut expected = row_ranges[y as usize]
                    .iter()
                    .map(|range| (*range).to_string())
                    .collect::<Vec<_>>();
                expected.push(format!("-remove {}", half_ranges[x as usize][y as usize]));
                assert_eq!(slot.pblock_ranges, expected, "slot ({x},{y})");
            }
        }
    }

    #[test]
    fn selection_accepts_key_full_part_and_family() {
        for query in [
            "u280",
            "xcu280-fsvh2892-2L-e",
            "xcu280-anything",
            "XCU280-FOO",
        ] {
            assert_eq!(
                select_device(query).expect("resolves").key,
                "u280",
                "`{query}` must resolve to u280",
            );
        }
        assert_eq!(select_device("vck190").expect("resolves").key, "vck190");
        assert_eq!(
            select_device("xcvc1902-vsva2197-2MP-e-S")
                .expect("resolves")
                .key,
            "vck190",
        );
    }

    #[test]
    fn unknown_part_is_a_typed_error() {
        let err = select_device("xcvu9p-nonsense").expect_err("no such device");
        assert!(matches!(err, SelectError::UnknownPart { .. }), "got {err}");
        assert!(
            err.to_string().contains("u280"),
            "error lists known devices",
        );
    }
}
