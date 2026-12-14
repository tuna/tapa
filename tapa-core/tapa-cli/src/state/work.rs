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
    WorkState::from_json(&text).map_err(|error| match error {
        tapa_ir::ParseError::WorkStateVersion { found, supported } => CliError::StaleWorkState {
            path,
            found: found.map_or_else(|| "unversioned".to_string(), |v| format!("v{v}")),
            expected: supported,
        },
        other @ (tapa_ir::ParseError::Schema { .. }
        | tapa_ir::ParseError::Json(_)
        | tapa_ir::ParseError::UnsupportedSchemaVersion { .. }
        | tapa_ir::ParseError::OutdatedSchemaVersion { .. }
        | tapa_ir::ParseError::FrameDepth { .. }
        | tapa_ir::ParseError::FrameChannel { .. }) => other.into(),
    })
}

/// Serialize `state` to the exact bytes [`store`] writes.
///
/// Packaging uses this one serializer for both unchanged state snapshots and
/// snapshots annotated with cosim port metadata.
pub fn to_bytes(state: &WorkState) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec_pretty(state)?;
    bytes.push(b'\n');
    Ok(bytes)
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
    use std::collections::BTreeMap;
    use tapa_ir::ClockPeriod;

    use tapa_ir::{Target, Task, TaskGraph};

    fn sample_state() -> WorkState {
        let mut tasks = BTreeMap::new();
        tasks.insert(
            "Top".to_string(),
            Task {
                readable_name: "Top".to_string(),
                ..crate::testutil::task("Top")
            },
        );
        WorkState::new(TaskGraph {
            schema_version: tapa_ir::graph::SCHEMA_VERSION,
            top: "Top".to_string(),
            target: Target::XilinxHls,
            tasks,
            cflags: Vec::new(),
        })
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
    fn stored_state_is_pretty_printed() {
        let dir = tempfile::tempdir().expect("tempdir");
        store(dir.path(), &sample_state()).expect("store");
        let raw = fs_err::read_to_string(path_in(dir.path())).expect("read");
        assert!(
            raw.starts_with(&format!("{{\n  \"version\": {VERSION},\n")),
            "state file must be pretty-printed for human diffing; got {raw}",
        );
        assert!(raw.ends_with("}\n"), "state file must end with a newline");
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
    fn foreign_version_is_typed_error_not_serde_noise() {
        let dir = tempfile::tempdir().expect("tempdir");
        store(dir.path(), &sample_state()).expect("store");
        // Restamp with a future version and drop the graph the way a
        // schema change would, so a plain parse would fail on a field
        // long before it noticed the version.
        let future = VERSION + 1;
        fs_err::write(
            path_in(dir.path()),
            format!(r#"{{"version": {future}, "graph": {{"whatever": true}}}}"#),
        )
        .expect("write a future-version state");
        let err = load(dir.path()).expect_err("foreign version must fail");
        let CliError::StaleWorkState {
            found, expected, ..
        } = &err
        else {
            panic!("expected StaleWorkState, got {err}");
        };
        assert_eq!(found, &format!("v{future}"), "reported version");
        assert_eq!(*expected, VERSION, "expected version");
        assert!(
            err.to_string().contains("tapa analyze"),
            "error must tell the user how to recover; got {err}",
        );
    }

    #[test]
    fn unversioned_state_is_rejected() {
        // Pre-`version` work dirs (and hand-written files that forget the
        // stamp) must get the same clear message, not `missing field`.
        let dir = tempfile::tempdir().expect("tempdir");
        fs_err::write(path_in(dir.path()), br#"{"graph": {}, "flow": {}}"#).expect("write");
        let err = load(dir.path()).expect_err("unversioned state must fail");
        assert!(
            matches!(err, CliError::StaleWorkState { ref found, .. } if found == "unversioned"),
            "got {err}",
        );
    }

    #[test]
    fn malformed_json_reports_the_syntax_error() {
        // The version probe must not swallow a real syntax error.
        let dir = tempfile::tempdir().expect("tempdir");
        fs_err::write(path_in(dir.path()), b"not json at all").expect("write");
        let err = load(dir.path()).expect_err("malformed state must fail");
        assert!(
            matches!(err, CliError::Schema(..)),
            "malformed JSON must surface as a schema error; got {err}",
        );
    }

    #[test]
    fn unknown_field_is_rejected() {
        // `deny_unknown_fields` is what keeps the state schema honest; pin it.
        let dir = tempfile::tempdir().expect("tempdir");
        store(dir.path(), &sample_state()).expect("store");
        let text = fs_err::read_to_string(path_in(dir.path())).expect("read");
        let stamp = format!("\"version\": {VERSION},");
        let patched = text.replace(&stamp, &format!("{stamp}\n  \"bogus\": 1,"));
        fs_err::write(path_in(dir.path()), patched).expect("write");
        let err = load(dir.path()).expect_err("unknown field must fail");
        assert!(
            matches!(err, CliError::Schema(..)),
            "unknown state field must be rejected; got {err}",
        );
    }

    #[test]
    fn flow_settings_omit_absent_values() {
        // Absent optional settings must not materialize as `null`s that a
        // reader could mistake for "resolved to nothing".
        let dir = tempfile::tempdir().expect("tempdir");
        store(dir.path(), &sample_state()).expect("store");
        let raw = fs_err::read_to_string(path_in(dir.path())).expect("read");
        assert!(
            raw.contains("\"flow\": {\n    \"synthed\": false\n  }"),
            "unresolved flow settings must be omitted, not null; got {raw}",
        );
    }
}
