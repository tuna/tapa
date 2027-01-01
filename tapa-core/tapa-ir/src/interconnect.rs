//! FIFO / interconnect definition types.

use serde::{Deserialize, Serialize};

use crate::instance::Arg;

/// Which end of a FIFO a child port drives or drains.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointRole {
    /// The port that reads from the FIFO.
    Consumer,
    /// The port that writes to the FIFO.
    Producer,
}

impl EndpointRole {
    /// Select the binding or physical resource on this end of the stream.
    pub fn select<T>(self, producer: T, consumer: T) -> T {
        match self {
            Self::Producer => producer,
            Self::Consumer => consumer,
        }
    }
}

impl Arg {
    /// A feedback FIFO can bind both sides to the same instance. Include
    /// direction in its identity both when indexing and resolving bindings.
    pub(crate) fn stream_endpoint(&self) -> Option<(&str, EndpointRole)> {
        let role = if self.cat.is_input_stream() {
            EndpointRole::Consumer
        } else if self.cat.is_output_stream() {
            EndpointRole::Producer
        } else {
            return None;
        };
        Some((self.name()?, role))
    }
}

/// Producer or consumer reference: `[task_name, instance_index]`.
///
/// In the JSON this is a two-element array `["TaskName", 0]`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub struct EndpointRef(pub String, pub u32);

impl EndpointRef {
    /// The instance number is local to the child definition.
    #[must_use]
    pub fn matches(&self, child: &str, index: usize) -> bool {
        self.0 == child && self.1 as usize == index
    }

    /// Every zero-based index up to and including `u32::MAX` is usable.
    pub(crate) const MAX_INSTANCES: u64 = u32::MAX as u64 + 1;

    pub(crate) fn checked_index(name: &str, index: impl TryInto<u32>) -> Result<u32, String> {
        index.try_into().map_err(|_| {
            format!("the last instance of task `{name}` exceeds a 32-bit endpoint index")
        })
    }
}

/// A FIFO / stream interconnect definition within an upper task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct InterconnectDefinition {
    /// FIFO depth (present for internal FIFOs).
    #[serde(default)]
    pub depth: Option<u32>,
    /// `[task_name, instance_idx]` of the consumer.
    #[serde(default)]
    pub consumed_by: Option<EndpointRef>,
    /// `[task_name, instance_idx]` of the producer.
    #[serde(default)]
    pub produced_by: Option<EndpointRef>,
}

impl InterconnectDefinition {
    pub(crate) fn endpoint(&self, role: EndpointRole) -> Option<&EndpointRef> {
        role.select(&self.produced_by, &self.consumed_by).as_ref()
    }
}
