//! Borrowed logical connections shared by graph consumers.

use std::collections::BTreeMap;

use crate::task::{Invocation, PortDeclarations};
use crate::{Arg, EndpointRef, FrameChannel, InterconnectDefinition, Port, Task, TaskGraph};

/// A child's bound argument and its declaration, when metadata is available.
#[derive(Debug, Clone, Copy)]
pub struct PortBinding<'a> {
    pub invocation: Invocation<'a>,
    pub port_name: &'a str,
    pub argument: &'a Arg,
    /// Exact channel declarations take precedence over an array's base port.
    pub port: Option<&'a Port>,
    /// The parent declaration of a forwarded argument, when present.
    pub parent_port: Option<&'a Port>,
}

impl PortBinding<'_> {
    /// The frame view reached through this child binding. See [`TaskGraph::view_frame`].
    #[must_use]
    pub fn view_frame(&self, graph: &TaskGraph) -> Option<u32> {
        graph.frame_lookup(false)(self.invocation.0, self.port_name, Some(self.port?))
    }
}

/// A declared FIFO endpoint, which may have incomplete task/port metadata.
/// Keeping the reference distinguishes missing metadata from an external end.
#[derive(Debug, Clone, Copy)]
pub struct FifoEndpoint<'a> {
    pub reference: &'a EndpointRef,
    pub task: Option<&'a Task>,
    pub binding: Option<PortBinding<'a>>,
}

/// One stream's declaration, resolved ends, and physical channel shape.
///
/// Endpoint metadata may be absent even when a child binds a port. Keep
/// the first known width per direction independently of that metadata.
#[derive(Debug, Clone, Copy)]
pub struct FifoBindings<'a> {
    pub definition: &'a InterconnectDefinition,
    /// The corresponding parent port of an external stream, if present.
    pub port: Option<&'a Port>,
    pub producer: Option<FifoEndpoint<'a>>,
    pub consumer: Option<FifoEndpoint<'a>>,
    pub producer_width: Option<u32>,
    pub consumer_width: Option<u32>,
    /// A frame channel if either end moves frames by view.
    pub frame: Option<FrameChannel>,
}

impl FifoBindings<'_> {
    /// An internal stream's element FIFO depth. A split frame channel
    /// sends elements between the banks over a short copy FIFO.
    #[must_use]
    pub fn stream_depth(&self) -> Option<u32> {
        let depth = self.definition.depth?;
        Some(self.frame.map_or(depth, |_| FrameChannel::COPY_DEPTH))
    }
}

impl TaskGraph {
    /// Child bindings in definition, instance, and argument order.
    pub fn bindings<'a>(&'a self, parent: &'a Task) -> impl Iterator<Item = PortBinding<'a>> {
        self.indexed_bindings(parent, parent.indexed_ports())
    }

    fn indexed_bindings<'a>(
        &'a self,
        parent: &'a Task,
        parent_port: impl Fn(&str) -> Option<&'a Port> + 'a,
    ) -> impl Iterator<Item = PortBinding<'a>> {
        let mut declarations = PortDeclarations::default();
        for name in parent.tasks.keys() {
            if let Some(child) = self.tasks.get(name) {
                declarations.add(name, child);
            }
        }
        parent
            .arguments()
            .map(move |(invocation, port_name, argument)| PortBinding {
                invocation,
                port_name,
                argument,
                port: declarations.port(invocation.0, port_name),
                parent_port: argument.name().and_then(&parent_port),
            })
    }

    /// Resolve all FIFOs in declaration order.
    ///
    /// To inspect a single stream, look it up by name in this map. Its
    /// `producer`, `consumer` and `frame` fields describe both ends and any
    /// frame channel, including views that pass through an upper task.
    /// A missing endpoint is external. A declared endpoint stays present
    /// even if its task, instance or argument cannot be resolved.
    #[must_use]
    pub fn fifo_bindings<'a>(&'a self, parent: &'a Task) -> BTreeMap<&'a str, FifoBindings<'a>> {
        let mut fifos = self.logical_fifos(parent);
        let mut lookup = self.frame_lookup(false);
        let mut view = |end: FifoEndpoint<'_>| {
            let b = end.binding?;
            lookup(b.invocation.0, b.port_name, Some(b.port?))
        };
        for fifo in fifos.values_mut() {
            let producer = fifo.producer.and_then(&mut view);
            let consumer = fifo.consumer.and_then(&mut view);
            let Some(frame) = producer.or(consumer).and_then(std::num::NonZeroU32::new) else {
                continue;
            };
            // An external stream the task takes has no depth.
            let depth = fifo.definition.depth.unwrap_or(0);
            fifo.frame = Some(FrameChannel {
                frame: frame.get(),
                banks: (depth / frame).max(2),
                producer_view: producer.is_some(),
                consumer_view: consumer.is_some(),
            });
        }
        fifos
    }

    /// Bind the logical ends before deciding PL storage. AIE consumes the
    /// element type directly, without tracing frame views through descendants.
    pub(crate) fn logical_fifos<'a>(
        &'a self,
        parent: &'a Task,
    ) -> BTreeMap<&'a str, FifoBindings<'a>> {
        if parent.fifos.is_empty() {
            return BTreeMap::new();
        }
        let port = parent.indexed_ports();
        let endpoint = |reference: &'a EndpointRef| FifoEndpoint {
            reference,
            task: self.tasks.get(&reference.0),
            binding: None,
        };
        let mut fifos = BTreeMap::new();
        for (name, fifo) in &parent.fifos {
            fifos.insert(
                name.as_str(),
                FifoBindings {
                    definition: fifo,
                    port: port(name),
                    producer: fifo.produced_by.as_ref().map(endpoint),
                    consumer: fifo.consumed_by.as_ref().map(endpoint),
                    producer_width: None,
                    consumer_width: None,
                    frame: None,
                },
            );
        }
        for binding in self.indexed_bindings(parent, port) {
            let Some((name, role)) = binding.argument.stream_endpoint() else {
                continue;
            };
            let Some(fifo) = fifos.get_mut(name) else {
                continue;
            };
            let (end, width) = role.select(
                (&mut fifo.producer, &mut fifo.producer_width),
                (&mut fifo.consumer, &mut fifo.consumer_width),
            );
            if let Some(port) = binding.port {
                width.get_or_insert(port.width);
            }
            // Feedback can bind both directions of the same instance.
            if let Some(end) = end {
                let (child, index, _) = binding.invocation;
                if end.reference.0 == child && end.reference.1 as usize == index {
                    end.binding.get_or_insert(binding);
                }
            }
        }
        fifos
    }
}
