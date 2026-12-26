//! File I/O for the single work-directory state file, `<work_dir>/tapa.json`.
//!
//! `analyze` writes it, `synth` annotates it in place, and `pack` consumes
//! it for the package's embedded state, where `frt-cosim` reads it back. It is
//! the **only schema-bearing state file**: the unified
//! [`tapa_ir::TaskGraph`] plus the small typed [`FlowSettings`] block, behind a
//! [`VERSION`] stamp so a work dir written by a different tapa fails with a
//! clear message instead of a field-level serde diagnostic. Pipeline steps may
//! also consume fixed-name generated artifacts such as floorplan constraints.
//!
//! The types are [`tapa_ir::work_state`]'s — they are schema, shared with
//! `frt-cosim` across the workspace boundary. This module owns only the
//! work-directory side: where the file lives, how it is written, and how a
//! foreign version is reported.
//!
//! `analyze` also drops the verbatim `tapacc` stdout at
//! `<work_dir>/tapacc.json` for provenance, but nothing reads it back — it
//! is a debug artifact, not state, so there is exactly one schema-bearing
//! file in the work directory.

use std::path::{Path, PathBuf};

pub use tapa_ir::work_state::{FlowSettings, WorkState, FILE_NAME, VERSION};

use crate::error::{CliError, Result};
use crate::state::json::write_bytes_atomic;

/// Path of the state file inside `work_dir`.
pub fn path_in(work_dir: &Path) -> PathBuf {
    work_dir.join(FILE_NAME)
}

/// A standalone step reads the same checkpoint its predecessor returned.
pub(crate) fn resume(work_dir: &Path, published: Option<WorkState>) -> Result<WorkState> {
    published.map_or_else(|| load(work_dir), |state| Ok(state.into_checkpoint()))
}

/// Load `<work_dir>/tapa.json`.
///
/// A missing file surfaces as [`CliError::MissingState`] and a foreign schema
/// version as [`CliError::StaleWorkState`] — both checked before serde gets a
/// chance to report whichever field it happens to trip over first.
pub fn load(work_dir: &Path) -> Result<WorkState> {
    let path = path_in(work_dir);
    if !path.exists() {
        return Err(CliError::MissingState {
            name: FILE_NAME.to_string(),
            path,
        });
    }
    let text = fs_err::read_to_string(&path)?;
    let state = WorkState::from_json(&text);
    if let Err(tapa_ir::ParseError::WorkStateVersion { found, supported }) = state {
        return Err(CliError::StaleWorkState {
            path,
            found: found.map_or_else(|| "unversioned".to_string(), |v| format!("v{v}")),
            expected: supported,
        });
    }
    Ok(state?)
}

/// Serialize `state` to the exact bytes [`store`] writes.
///
/// Package snapshots use the same serializer and pretty JSON format.
pub fn to_bytes(state: &WorkState) -> Result<Vec<u8>> {
    super::json::pretty_bytes(state)
}

/// Persist `state` to `<work_dir>/tapa.json`.
///
/// Pretty-printed (work dirs are meant to be read and diffed by humans) and
/// swapped in atomically, so a reader never observes a half-written file.
pub fn store(work_dir: &Path, state: &WorkState) -> Result<()> {
    write_bytes_atomic(work_dir, FILE_NAME, &to_bytes(state)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{state_with_top, top_task};
    use tapa_ir::{ClockPeriod, Target, TaskLevel};

    fn sample_state() -> WorkState {
        state_with_top(Target::XilinxHls, top_task(TaskLevel::Lower))
    }

    #[test]
    fn round_trip_via_disk() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = sample_state();
        state.flow.part_num = Some("xcvu37p".to_string());
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));
        state.flow.synthed = true;
        store(dir.path(), &state).expect("store");
        let loaded = load(dir.path()).expect("load");
        assert_eq!(loaded, state);
    }

    #[test]
    fn missing_state_is_typed_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = load(dir.path()).expect_err("must fail");
        assert!(
            matches!(err, CliError::MissingState { ref name, .. } if name == FILE_NAME),
            "missing tapa.json must surface as MissingState; got {err}",
        );
    }

    #[test]
    fn stored_state_is_pretty_and_omits_absent_flow_settings() {
        let dir = tempfile::tempdir().expect("tempdir");
        store(dir.path(), &sample_state()).expect("store");
        let raw = fs_err::read_to_string(path_in(dir.path())).expect("read");
        assert!(
            raw.starts_with(&format!("{{\n  \"version\": {VERSION},\n")),
            "state file must be pretty-printed for human diffing; got {raw}",
        );
        assert!(raw.ends_with("}\n"), "state file must end with a newline");
        assert!(
            raw.contains("\"flow\": {\n    \"synthed\": false\n  }"),
            "unresolved flow settings must be omitted, got {raw}",
        );
    }

    #[test]
    fn published_bytes_and_chained_state_match_the_disk_checkpoint() {
        // Store and pack share this serialization of the state schema.
        let dir = tempfile::tempdir().expect("tempdir");
        let mut state = sample_state();
        let top = state.graph.tasks.get_mut("Top").unwrap();
        top.self_area = Some(tapa_ir::Area::default());
        top.total_area = Some(tapa_ir::Area::from_amounts(|_| 1));
        store(dir.path(), &state).expect("store");
        let on_disk = fs_err::read(path_in(dir.path())).expect("read");
        assert_eq!(
            on_disk,
            to_bytes(&state).expect("to_bytes"),
            "serialization must match the stored bytes",
        );

        let loaded = load(dir.path()).expect("reload");
        assert_eq!(loaded.graph.tasks["Top"].self_area, None);
        assert_eq!(loaded.graph.tasks["Top"].total_area.unwrap().lut, 1);
        fs_err::remove_file(path_in(dir.path())).unwrap();
        assert_eq!(resume(dir.path(), Some(state)).unwrap(), loaded);
    }

    #[test]
    fn stale_stamps_take_precedence_over_incompatible_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let future = VERSION + 1;
        let newer = format!(r#"{{"version": {future}, "graph": {{"whatever": true}}}}"#);
        for (json, stamp) in [
            (newer.as_str(), format!("v{future}")),
            (r#"{"graph": {}, "flow": {}}"#, "unversioned".into()),
        ] {
            fs_err::write(path_in(dir.path()), json).expect("write");
            let err = load(dir.path()).expect_err("foreign version must fail");
            assert!(
                matches!(&err, CliError::StaleWorkState {found, expected: VERSION, ..} if *found == stamp),
                "expected stale version {stamp}, got {err}",
            );
            assert!(
                err.to_string().contains("tapa analyze"),
                "missing recovery hint in {err}"
            );
        }
    }

    #[test]
    fn syntax_and_unknown_fields_remain_schema_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        store(dir.path(), &sample_state()).expect("store");
        let path = path_in(dir.path());
        let text = fs_err::read_to_string(&path).expect("read");
        let stamp = format!("\"version\": {VERSION},");
        let unknown = text.replace(&stamp, &format!("{stamp}\n  \"bogus\": 1,"));
        for json in ["not json at all", &unknown] {
            fs_err::write(&path, json).expect("write");
            let err = load(dir.path()).expect_err("malformed state must fail");
            assert!(
                matches!(err, CliError::Schema(..)),
                "expected schema error for {json}, got {err}"
            );
        }
    }
}
