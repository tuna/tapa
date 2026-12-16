//! Compilation flow target.

use std::str::FromStr;

use serde::{Deserialize, Serialize};
use strum::{EnumString, IntoStaticStr};

use crate::error::WireText;

/// Compilation flow stored only in [`crate::TaskGraph::target`].
///
/// Parsing, serialization and [`Self::as_str`] use the same kebab-case names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, IntoStaticStr, EnumString, Serialize)]
#[strum(serialize_all = "kebab-case", const_into_str)]
#[serde(into = "&'static str")]
pub enum Target {
    XilinxVitis,
    XilinxSlash,
    XilinxHls,
}

impl Target {
    /// Canonical wire string (`"xilinx-vitis"` / `"xilinx-slash"` / `"xilinx-hls"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.into_str()
    }
}

impl<'de> Deserialize<'de> for Target {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let WireText(s) = WireText::deserialize(deserializer)?;
        Self::from_str(&s).map_err(|_| {
            // The flow target has exactly one home (`TaskGraph::target`), so
            // this parse is the only place an unsupported flow can be caught
            // — it owes the user the list of flows that do work.
            serde::de::Error::custom(format!(
                "unsupported target `{s}`; \
                 supported flows are `xilinx-vitis`, `xilinx-slash`, and `xilinx-hls`"
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_forms_round_trip() {
        for (target, wire) in [
            (Target::XilinxVitis, "xilinx-vitis"),
            (Target::XilinxSlash, "xilinx-slash"),
            (Target::XilinxHls, "xilinx-hls"),
        ] {
            assert_eq!(target.as_str(), wire);
            crate::fixtures::check_label(wire, &target);
        }
    }

    #[test]
    fn unknown_value_rejected() {
        assert!(
            serde_json::from_str::<Target>(r#""cpu-sim""#).is_err(),
            "unknown target must be rejected",
        );
        assert!(
            Target::from_str("cpu-sim").is_err(),
            "unknown target must be rejected by FromStr",
        );
    }
}
