//! Generated SLASH pre-synthesis and placement hooks.

use std::collections::BTreeSet;

use super::SlashLinkMode;
use crate::tools::{remove_stale_output, stage_file};
use camino::{Utf8Path, Utf8PathBuf};

pub(super) const HBM_SLICES: &str = "hbm-slices.tsv";
pub(super) const CONTROL_COVERAGE: &str = "control-coverage.tsv";
pub(super) const HOOK_NAME: &str = "tapa_pre_synth.tcl";
pub(super) const PLACE_HOOK_NAME: &str = "tapa_pre_place.tcl";
pub(super) const FLOORPLAN_XDC_NAME: &str = "floorplan.xdc";

const CONTROL_REPLICATION: &str = include_str!("control_replication.tcl");

#[derive(askama::Template)]
#[template(path = "slash_hooks.tcl.j2", blocks = ["pre_synth", "pre_place"], escape = "none")]
struct Hooks {
    hbm_indices: BTreeSet<u32>,
    has_floorplan: bool,
}

pub(super) fn stage(
    work: &Utf8Path,
    bindings: &tapa_ir::MemoryBindings,
    has_floorplan: bool,
    mode: SlashLinkMode,
) -> std::io::Result<[Utf8PathBuf; 2]> {
    let hooks = Hooks {
        hbm_indices: bindings
            .iter()
            .filter_map(|binding| match binding.bank {
                tapa_ir::MemoryBank::Hbm { index } => Some(index),
                _ => None,
            })
            .collect(),
        has_floorplan,
    };
    // Vivado opens these files for writing. Detach stale links first.
    if mode == SlashLinkMode::Hardware {
        remove_stale_output(work.join(CONTROL_COVERAGE))?;
        if !hooks.hbm_indices.is_empty() {
            remove_stale_output(work.join(HBM_SLICES))?;
        }
    }
    let synth = hooks.as_pre_synth().to_string();
    let place = hooks.as_pre_place().to_string();
    Ok([
        stage_file(work.join(HOOK_NAME), synth.as_bytes())?,
        stage_file(work.join(PLACE_HOOK_NAME), place.as_bytes())?,
    ])
}

#[test]
fn unconnected_hooks_omit_hbm_slices_and_floorplan() {
    let plain = Hooks {
        hbm_indices: BTreeSet::new(),
        has_floorplan: false,
    };
    let synth = plain.as_pre_synth().to_string();
    assert!(!synth.contains("set selected [list"));
    assert!(!synth.contains("tapa_hbm_slice"));
    assert!(!plain.as_pre_place().to_string().contains("floorplan.xdc"));
}
