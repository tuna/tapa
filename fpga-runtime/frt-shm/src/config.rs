//! Shared wire format for simulation setup and live DPI attachment.

use std::collections::BTreeMap;

use crate::MmapSegment;
use serde::{Deserialize, Serialize, Serializer};

#[derive(Debug, Serialize, Deserialize)]
pub struct BufferEntry<P = String> {
    pub base_addr: u64,
    #[serde(rename = "path")]
    pub segment: P,
}

impl BufferEntry {
    pub fn open(self) -> std::io::Result<BufferEntry<MmapSegment>> {
        Ok(BufferEntry {
            base_addr: self.base_addr,
            segment: MmapSegment::open(&self.segment)?,
        })
    }
}

/// Only the mapping's location crosses the simulator boundary.
impl Serialize for MmapSegment {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.path().to_string_lossy())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEntry<Q = ()> {
    /// Payload bytes including the EoT/TLAST byte.
    pub dpi_width_bytes: usize,
    pub path: String,
    /// A hybrid PLIO may carry one host element in several AXIS beats.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub plio: bool,
    /// The default queue remains live when the host supplies a different path.
    #[serde(skip)]
    pub queue: Q,
}

/// The queues of the host's control-register requests (see
/// [`crate::control`]).
#[derive(Debug, Serialize, Deserialize)]
pub struct ControlEntry {
    pub requests: String,
    pub replies: String,
}

/// Ordered maps and fields preserve the setup writer's JSON ordering.
/// The host serializes its live maps by reference. The simulator
/// reads the same schema into owned paths.
#[derive(Debug, Serialize, Deserialize)]
pub struct DpiConfig<B = BTreeMap<String, BufferEntry>, S = BTreeMap<String, StreamEntry>> {
    pub buffers: B,
    pub streams: S,
    /// A kernel with rings: the host's register requests during the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control: Option<ControlEntry>,
}
