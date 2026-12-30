//! Shared wire format for simulation setup and live DPI attachment.

use std::collections::{BTreeMap, HashMap};
use std::fs::Metadata;
use std::io::{self, Error, ErrorKind};
use std::os::unix::fs::MetadataExt;

use crate::{MmapSegment, SharedMemoryQueue};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamDir {
    In,
    Out,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamEntry<Q = ()> {
    pub dir: StreamDir,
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

/// File identity survives queue renames and unlinks.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct QueueId(u64, u64);

impl From<&Metadata> for QueueId {
    fn from(file: &Metadata) -> Self {
        Self(file.dev(), file.ino())
    }
}

/// One reader and one writer per queue, even through different paths.
#[derive(Default)]
pub struct StreamRoles<'a>(HashMap<(QueueId, StreamDir), &'a str>);

impl<'a> StreamRoles<'a> {
    pub fn check(&mut self, name: &'a str, dir: StreamDir, file: QueueId) -> io::Result<()> {
        if let Some(first) = self.0.insert((file, dir), name) {
            let role = if dir == StreamDir::In {
                "readers"
            } else {
                "writers"
            };
            let msg = format!("streams `{first}` and `{name}` are both {role} of one queue");
            return Err(Error::new(ErrorKind::InvalidInput, msg));
        }
        Ok(())
    }

    /// Check the mapped file. A persistent pump retains its identity even
    /// after the path starts naming a different queue.
    pub fn open(
        &mut self,
        name: &'a str,
        dir: StreamDir,
        path: &str,
    ) -> io::Result<(SharedMemoryQueue, QueueId)> {
        let (segment, file) = MmapSegment::open_file(path)?;
        let id = QueueId::from(&file.metadata()?);
        self.check(name, dir, id)?;
        Ok((SharedMemoryQueue::from_segment(segment)?, id))
    }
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
