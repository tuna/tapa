//! Per-task synthesis policy.

use serde::{Deserialize, Serialize};
use strum::EnumString;

/// Per-task synthesis policy.
///
/// How the pipeline builds a task: synthesize it with Vitis HLS (`Hls`),
/// skip it (`Ignore`), or compile it for the AI Engine array (`Aie`).
/// Serializes as the wire strings `"hls"` / `"ignore"` / `"aie"`; any other
/// value is a hard deserialize error. Distinct from the flow-level
/// [`crate::Target`] (`"xilinx-vitis"` / `"xilinx-hls"`), which lives once
/// at the graph root.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, EnumString)]
#[strum(serialize_all = "lowercase")]
#[serde(rename_all = "lowercase")]
pub enum SynthTarget {
    /// `"hls"` — synthesize with Vitis HLS.
    Hls,
    /// `"ignore"` — skip synthesis (custom-RTL / passthrough tasks).
    Ignore,
    /// `"aie"` — an AI Engine kernel; never seen by HLS.
    Aie,
}

impl SynthTarget {
    /// The spelling accepted by `tapacc -task-target` and the graph schema.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hls => "hls",
            Self::Ignore => "ignore",
            Self::Aie => "aie",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_forms_round_trip() {
        for (policy, wire) in [
            (SynthTarget::Hls, "hls"),
            (SynthTarget::Ignore, "ignore"),
            (SynthTarget::Aie, "aie"),
        ] {
            assert_eq!(policy.as_str(), wire);
            assert_eq!(wire.parse::<SynthTarget>().expect("parse"), policy);
            let json = serde_json::to_string(&policy).expect("serialize");
            assert_eq!(json, format!("\"{wire}\""));
            assert_eq!(
                serde_json::from_str::<SynthTarget>(&json).expect("deserialize"),
                policy,
            );
        }
    }

    #[test]
    fn unknown_value_rejected() {
        // The old flow-derived task target (e.g. `"xilinx_vitis"`) is no
        // longer a valid per-task synth policy: it must be rejected, not
        // preserved. tapacc emits `"hls"` / `"ignore"` / `"aie"` only.
        assert!(
            serde_json::from_str::<SynthTarget>(r#""xilinx_vitis""#).is_err(),
            "unknown synth policy must be rejected",
        );
    }
}
