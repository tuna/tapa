//! The persisted pipeline state: [`WorkState`], the root of `tapa.json`.
//!
//! This is the *schema* half of the work-directory state file; the file I/O
//! (atomic write, path helpers, the stale-work-dir error) belongs to
//! `tapa-cli`, which owns the work directory. The types live here because
//! `tapa.json` has two readers in two Cargo workspaces:
//!
//! * `tapa-cli` writes `<work_dir>/tapa.json` (`analyze`), annotates it in
//!   place (`synth`), and reads it back (`pack`); and
//! * `frt-cosim` reads the `tapa.json` entry in a packaged `.zip` to recover
//!   the kernel's argument list, including cosimulation port metadata.
//!
//! Both parse *these* types, so a field rename is a compile error on both
//! sides of the workspace boundary rather than a runtime surprise in cosim.

use serde::{de, Deserialize, Deserializer, Serialize};

use crate::clock::ClockPeriod;
use crate::error::ParseError;
use crate::floorplan::FloorplanResult;
use crate::graph::TaskGraph;

/// Name of the single state file: `<work_dir>/tapa.json`, copied under the
/// same name to the root of the `.zip` archive `tapa pack` emits.
pub const FILE_NAME: &str = "tapa.json";

/// Schema version stamped into every [`WorkState`] this tapa writes.
///
/// Bump on any backward-incompatible change to the state shape — including
/// the nested [`TaskGraph`] wire form. Work dirs outlive tool versions, so a
/// mismatch must surface as a clear "re-run analyze" error, not as a
/// confusing field-level parse failure. Purely *additive* fields carried with
/// `#[serde(default, skip_serializing_if = "Option::is_none")]` are
/// backward-compatible and do not require a bump.
pub const VERSION: u32 = 5;

/// Everything the pipeline persists between steps.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkState {
    /// Schema version; always [`VERSION`] for state this tapa writes.
    pub version: u32,
    /// The unified task graph: the structure `analyze` derives from
    /// `tapacc`, plus the post-synthesis annotations `synth` writes in
    /// place.
    pub graph: TaskGraph,
    /// Flow-level settings resolved by the pipeline steps.
    pub flow: FlowSettings,
    /// Execution ownership for hybrid cosimulation, compiled from the
    /// original hierarchy before projecting either fabric.
    #[serde(default)]
    pub host_tasks: Vec<crate::HostTask>,
    /// The floorplan the `floorplan` step computed, when it has run. Its
    /// presence switches codegen and pack into the floorplanned path; absent,
    /// the flow is byte-for-byte as before.
    #[serde(default)]
    pub floorplan: Option<FloorplanResult>,
}

impl Serialize for WorkState {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.snapshot(self.floorplan.as_ref()).serialize(serializer)
    }
}

/// An incompatible payload may fail typed decoding before its version is
/// read. Ignore every other field, including positional fields a future
/// writer might append, without keeping a second list of state fields.
fn recover_version(json: &str) -> serde_json::Result<Option<u32>> {
    struct Version;
    impl<'de> de::Visitor<'de> for Version {
        type Value = Option<u32>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a work state with a version stamp")
        }

        fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
            #[derive(Deserialize)]
            struct Stamp {
                version: Option<u32>,
            }
            let stamp = Stamp::deserialize(de::value::MapAccessDeserializer::new(map))?;
            Ok(stamp.version)
        }

        fn visit_seq<S: de::SeqAccess<'de>>(self, mut fields: S) -> Result<Self::Value, S::Error> {
            let version = fields
                .next_element()?
                .ok_or_else(|| de::Error::invalid_length(0, &self))?;
            while fields.next_element::<de::IgnoredAny>()?.is_some() {}
            Ok(version)
        }
    }
    let mut de = serde_json::Deserializer::from_str(json);
    let version = de.deserialize_any(Version)?;
    de.end()?;
    Ok(version)
}

impl WorkState {
    /// Borrow this checkpoint with a chosen placement for serialization.
    /// The supplied plan replaces any saved one. Pass `None` to omit it.
    #[must_use]
    pub fn snapshot<'a>(&'a self, floorplan: Option<&'a FloorplanResult>) -> impl Serialize + 'a {
        #[derive(Serialize)]
        #[serde(rename = "WorkState")]
        struct Snapshot<'a> {
            version: u32,
            graph: &'a TaskGraph,
            flow: &'a FlowSettings,
            #[serde(skip_serializing_if = "<[crate::HostTask]>::is_empty")]
            host_tasks: &'a [crate::HostTask],
            #[serde(skip_serializing_if = "Option::is_none")]
            floorplan: Option<&'a FloorplanResult>,
        }
        let Self {
            version,
            graph,
            flow,
            host_tasks,
            floorplan: _,
        } = self;
        Snapshot {
            version: *version,
            graph,
            flow,
            host_tasks,
            floorplan,
        }
    }

    /// Wrap `graph` with the current [`VERSION`] and pre-synth (default)
    /// flow settings.
    #[must_use]
    pub fn new(graph: TaskGraph) -> Self {
        Self {
            version: VERSION,
            graph,
            flow: FlowSettings::default(),
            host_tasks: Vec::new(),
            floorplan: None,
        }
    }

    /// Pass an already validated state to the next step with the same
    /// area annotations it would get by reading the published checkpoint.
    #[must_use]
    pub fn into_checkpoint(mut self) -> Self {
        for task in self.graph.tasks.values_mut() {
            task.self_area = crate::task::measured_area(task.self_area);
            task.total_area = crate::task::measured_area(task.total_area);
        }
        self
    }

    /// Parse one JSON state document with field-path error diagnostics.
    ///
    /// Strict: [`deny_unknown_fields`](WorkState) applies all the way down,
    /// so any key the model does not know is an error rather than something
    /// silently carried along.
    pub fn from_json(json: &str) -> Result<Self, ParseError> {
        let parsed = crate::error::parse_json::<Self>(json);
        let found = if let Ok(state) = &parsed {
            Some(state.version)
        } else if let Ok(version) = recover_version(json) {
            version
        } else {
            return parsed;
        };
        if found != Some(VERSION) {
            return Err(ParseError::WorkStateVersion {
                found,
                supported: VERSION,
            });
        }
        let state = parsed?;
        state.graph.validate().map_err(|mut error| {
            if let ParseError::Schema { path, .. } = &mut error {
                *path = format!("graph.{path}");
            }
            error
        })?;
        Ok(state)
    }
}

/// Flow-level settings shared across pipeline steps.
///
/// The compilation flow target is deliberately **absent**: [`TaskGraph::target`]
/// is its single home, so there is nothing to reconcile between two copies.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct FlowSettings {
    /// Emit a flat data graph while preserving original controller ownership.
    /// The semantic graph remains hierarchical regardless of this RTL choice.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub flatten_hierarchy: bool,
    /// Target part number resolved by `synth` from `--part-num` or
    /// `--platform`. `pack` reads it back to build the `.xo`, and `frt-cosim`
    /// reads it out of the packed archive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub part_num: Option<String>,
    /// Vitis platform `synth --platform` ran against, when given. Read by
    /// `tapa link` to run `v++ --link` against the packaged `.xo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    /// The **requested** target clock period.
    ///
    /// Distinct from [`crate::Task::clock_period`], which is the per-task
    /// *achieved* estimate HLS reports back: one is an input to synthesis,
    /// the other a result of it. Both are kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clock_period: Option<ClockPeriod>,
    /// Build only the PL half for hybrid cosimulation, without compiling the
    /// AI Engine graph. Persisted so `pack` can distinguish an intentional
    /// skip from a missing full-build graph. Additive, so old state files
    /// keep their full-build meaning.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_aie: bool,
    /// Set once `synth` has completed the PL half for this work dir.
    /// AIE-only synthesis preserves this only while the PL inputs remain valid.
    #[serde(default)]
    pub synthed: bool,
    /// Whether the Vitis platform declares the Versal architecture.
    /// With older checkpoints the linker checks the local installation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub versal: Option<bool>,
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::BTreeMap;

    use serde_json::{json, Value};

    fn sample_state() -> WorkState {
        let graph = crate::fixtures::hls("Top", json!({"Top": {"level": "lower"}}));
        WorkState::new(serde_json::from_value(graph).expect("top task"))
    }

    fn reject_field(change: impl FnOnce(&mut Value), detail: &str) {
        let mut state = serde_json::to_value(sample_state()).expect("serialize");
        change(&mut state);
        let error = WorkState::from_json(&state.to_string()).expect_err("invalid field");
        assert!(error.to_string().contains(detail), "{error}");
    }

    #[test]
    fn new_stamps_the_current_version() {
        assert_eq!(
            sample_state().version,
            VERSION,
            "`new` must stamp the version readers check",
        );
    }

    #[test]
    fn round_trips_through_json() {
        let mut state = sample_state();
        state.flow.part_num = Some("xcvu37p".to_string());
        state.flow.platform = Some("xilinx_u250_gen3x16_xdma_4_1_202210_1".to_string());
        state.flow.clock_period = Some(ClockPeriod::from_picoseconds(3330));
        state.flow.versal = Some(false);
        state.flow.synthed = true;
        state.flow.flatten_hierarchy = true;
        let json = serde_json::to_string(&state).expect("serialize");
        let back = WorkState::from_json(&json).expect("parse");
        assert_eq!(back, state, "state must survive a JSON round trip");
    }

    #[test]
    fn floorplan_is_absent_by_default_and_omitted_from_json() {
        let state = sample_state();
        assert!(
            state.floorplan.is_none(),
            "a fresh state is not floorplanned"
        );
        let json = serde_json::to_string(&state).expect("serialize");
        assert!(
            !json.contains("floorplan"),
            "an absent floorplan must not materialize a key; got {json}",
        );
    }

    #[test]
    fn floorplan_round_trips_when_present() {
        use crate::floorplan::{Area, FloorplanResult};

        let mut state = sample_state();
        state.floorplan = Some(FloorplanResult {
            device: "u280".to_string(),
            grid: (2, 3),
            regions: BTreeMap::from([("Top".to_string(), crate::Coor::slot(0, 0))]),
            routes: Vec::new(),
            slot_usage: BTreeMap::from([(
                (0, 0),
                Area {
                    lut: 1,
                    ff: 2,
                    ..Area::default()
                },
            )]),
        });
        let json = serde_json::to_string(&state).expect("serialize");
        let back = WorkState::from_json(&json).expect("parse");
        assert_eq!(
            back, state,
            "a floorplanned state must survive a round trip"
        );
        let mut other = sample_state();
        assert_eq!(
            serde_json::to_string(&state.snapshot(None)).unwrap(),
            serde_json::to_string(&other).unwrap()
        );
        other.floorplan = state.floorplan.clone();
        other.floorplan.as_mut().unwrap().grid = (4, 3);
        assert_eq!(
            serde_json::to_string(&other.snapshot(state.floorplan.as_ref())).unwrap(),
            json
        );
    }

    #[test]
    fn unknown_state_field_is_rejected() {
        reject_field(|state| state["bogus"] = json!(1), "bogus");
    }

    /// Trailing data used to disable the version probe, after which the
    /// state parser accepted an incompatible version from the valid prefix.
    #[test]
    fn trailing_data_cannot_bypass_state_version_validation() {
        let mut state = sample_state();
        let json = serde_json::to_string(&state).expect("serialize");
        assert_eq!(
            WorkState::from_json(&format!("{json}\n\t\r ")).expect("trailing whitespace is valid"),
            state,
            "JSON whitespace must not change the state",
        );

        for version in [VERSION - 1, VERSION, VERSION + 1] {
            state.version = version;
            let json = serde_json::to_string(&state).expect("serialize");
            for suffix in [" {}", "\nnot-json"] {
                WorkState::from_json(&format!("{json}{suffix}")).expect_err(&format!(
                    "trailing data must not admit state version {version}"
                ));
            }
        }
    }

    #[test]
    fn positional_states_check_the_stamp_even_with_incompatible_fields() {
        let state = sample_state();
        let positional = |version| {
            serde_json::to_string(&(version, &state.graph, &state.flow)).expect("positional state")
        };
        assert_eq!(
            WorkState::from_json(&positional(VERSION)).expect("current state"),
            state
        );
        for version in [VERSION - 1, VERSION + 1] {
            for json in [
                positional(version),
                format!("[{version},null,null,null]"),
                format!("[{version},null,null,null,null]"),
                format!("[{version},null,null,null,null,null]"),
                format!(r#"{{"graph":null,"version":{version}}}"#),
            ] {
                let err = WorkState::from_json(&json).expect_err("unsupported state version");
                assert!(
                    matches!(err, ParseError::WorkStateVersion { found: Some(n), .. } if n == version),
                    "{err}"
                );
            }
        }
    }

    #[test]
    fn unknown_flow_field_is_rejected() {
        reject_field(|state| state["flow"]["bogus"] = json!(1), "bogus");
    }

    #[test]
    fn parse_error_carries_the_field_path() {
        reject_field(
            |state| state["graph"]["target"] = json!("cpu-sim"),
            "graph.target",
        );
    }

    #[test]
    fn unresolved_flow_settings_are_omitted_not_null() {
        // Absent optional settings must not materialize as `null`s that a
        // reader could mistake for "resolved to nothing".
        let json = serde_json::to_string(&sample_state().flow).expect("serialize");
        assert_eq!(
            json, r#"{"synthed":false}"#,
            "unresolved flow settings must be omitted entirely",
        );
    }

    #[test]
    fn flow_settings_default_to_pre_synth() {
        let flow = FlowSettings::default();
        assert!(!flow.synthed, "a fresh work dir has not been synthesized");
        assert!(flow.part_num.is_none(), "part number is resolved by synth");
    }
}
