//! Borrowed logical connections shared by graph consumers.

use std::collections::BTreeMap;

use crate::interconnect::EndpointRole;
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
    pub(crate) fn matches_end(&self, end: &EndpointRef) -> bool {
        end.0 == self.invocation.0 && end.1 as usize == self.invocation.1
    }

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
/// Depthless ports and unchecked graphs may lack endpoint metadata even
/// when a child binds a port. Keep the first known width per direction.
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

impl Task {
    pub(crate) fn stream_arguments(
        &self,
    ) -> impl Iterator<Item = ((Invocation<'_>, &str, &Arg), (&str, EndpointRole))> {
        self.arguments()
            .filter_map(|arg| Some((arg, arg.2.stream_endpoint()?)))
    }
}

impl<'g> PortDeclarations<'g> {
    /// Child bindings in definition, instance, and argument order.
    /// The owner supplies the shared declarations even in a flattened graph.
    /// Pass the parent from [`TaskGraph::explicit_stream_bindings`] to visit
    /// individual lanes in a whole-array binding.
    pub fn bindings<'a>(
        &'a self,
        owner: &'a str,
        parent: &'g Task,
    ) -> impl Iterator<Item = PortBinding<'g>> + 'a {
        parent.arguments().map(move |arg| self.binding(owner, arg))
    }

    /// Resolve one argument from [`Task::arguments`] after selecting the
    /// connections a pass uses.
    #[must_use]
    pub fn binding(
        &self,
        owner: &str,
        (invocation, port_name, argument): (Invocation<'g>, &'g str, &'g Arg),
    ) -> PortBinding<'g> {
        PortBinding {
            invocation,
            port_name,
            argument,
            port: self.port(invocation.0, port_name),
            parent_port: argument.name().and_then(|name| self.port(owner, name)),
        }
    }

    /// Resolve all FIFOs in declaration order. To borrow individual lanes
    /// of a compact array, use [`TaskGraph::explicit_stream_bindings`] first.
    ///
    /// To inspect a single stream, look it up by name in this map. Its
    /// `producer`, `consumer` and `frame` fields describe both ends and any
    /// frame channel, including views that pass through an upper task.
    /// External ends need no reference. A declared endpoint stays present
    /// even if its task, instance or argument cannot be resolved.
    #[must_use]
    pub fn fifo_bindings(
        &self,
        graph: &'g TaskGraph,
        owner: &str,
        parent: &'g Task,
    ) -> BTreeMap<&'g str, FifoBindings<'g>> {
        let mut lookup = graph.frame_lookup(false);
        self.fifo_bindings_with_views(graph, owner, parent, |b| {
            lookup(b.invocation.0, b.port_name, b.port)
        })
    }

    /// Like [`Self::fifo_bindings`], sharing a frame lookup across parents.
    /// For each declared child port, return [`PortBinding::view_frame`]
    /// using the graph's [`TaskGraph::indexed_view_frames`] lookup.
    #[must_use]
    pub fn fifo_bindings_with_views(
        &self,
        graph: &'g TaskGraph,
        owner: &str,
        parent: &'g Task,
        mut lookup: impl FnMut(PortBinding<'g>) -> Option<u32>,
    ) -> BTreeMap<&'g str, FifoBindings<'g>> {
        let mut fifos = self.logical_fifos(graph, owner, parent, &parent.fifos);
        let mut view = |end: FifoEndpoint<'g>| lookup(end.binding.filter(|b| b.port.is_some())?);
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
    pub(crate) fn logical_fifos(
        &self,
        graph: &'g TaskGraph,
        owner: &str,
        parent: &'g Task,
        selected: impl IntoIterator<Item = (&'g String, &'g InterconnectDefinition)>,
    ) -> BTreeMap<&'g str, FifoBindings<'g>> {
        let endpoint = |reference: &'g EndpointRef| FifoEndpoint {
            reference,
            task: graph.tasks.get(&reference.0),
            binding: None,
        };
        let mut fifos = BTreeMap::new();
        for (name, fifo) in selected {
            fifos.insert(
                name.as_str(),
                FifoBindings {
                    definition: fifo,
                    port: self.port(owner, name),
                    producer: fifo.produced_by.as_ref().map(endpoint),
                    consumer: fifo.consumed_by.as_ref().map(endpoint),
                    producer_width: None,
                    consumer_width: None,
                    frame: None,
                },
            );
        }
        if fifos.is_empty() {
            return fifos;
        }
        for (arg, (name, role)) in parent.stream_arguments() {
            let Some(fifo) = fifos.get_mut(name) else {
                continue;
            };
            let binding = self.binding(owner, arg);
            let (end, width) = role.select(
                (&mut fifo.producer, &mut fifo.producer_width),
                (&mut fifo.consumer, &mut fifo.consumer_width),
            );
            if let Some(port) = binding.port {
                width.get_or_insert(port.width);
            }
            // Feedback can bind both directions of the same instance.
            if let Some(end) = end.as_mut().filter(|e| binding.matches_end(e.reference)) {
                end.binding.get_or_insert(binding);
            }
        }
        fifos
    }
}
