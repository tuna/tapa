//! Borrowed logical connections shared by graph consumers.

use std::collections::{btree_map::Entry, BTreeMap};

use crate::interconnect::EndpointRole;
use crate::task::{Invocation, PortDeclarations};
use crate::{Arg, FrameChannel, InterconnectDefinition, Port, Task, TaskGraph};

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

/// A FIFO's actual child bindings, including forwarded streams whose
/// declarations omit an endpoint reference. One call can bind both ends.
#[derive(Debug, Clone, Copy)]
pub struct FifoBindings<'a> {
    /// The actual FIFO record, absent for an implicitly forwarded stream.
    pub definition: Option<&'a InterconnectDefinition>,
    /// The corresponding parent port of an external stream, if present.
    pub port: Option<&'a Port>,
    pub producer: Option<PortBinding<'a>>,
    pub consumer: Option<PortBinding<'a>>,
    /// A frame channel if either end moves frames by view.
    pub frame: Option<FrameChannel>,
}

impl FifoBindings<'_> {
    /// An internal stream's element FIFO depth. A split frame channel
    /// sends elements between the banks over a short copy FIFO.
    #[must_use]
    pub fn stream_depth(&self) -> Option<u32> {
        let depth = self.definition?.depth?;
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
    pub fn bindings<'a>(
        &'a self,
        owner: &'a str,
        parent: &'g Task,
    ) -> impl Iterator<Item = PortBinding<'g>> + 'a {
        self.bound_arguments(owner, parent)
            .map(|(binding, _)| binding)
    }

    pub(crate) fn bound_arguments<'a>(
        &'a self,
        owner: &'a str,
        parent: &'g Task,
    ) -> impl Iterator<Item = (PortBinding<'g>, Option<&'g InterconnectDefinition>)> + 'a {
        parent.arguments().map(move |arg| {
            let fifo = arg.2.name().and_then(|name| parent.fifos.get(name));
            (self.bind(owner, arg, fifo), fifo)
        })
    }

    /// Resolve one argument from [`Task::arguments`] after selecting the
    /// connections a pass uses.
    #[must_use]
    pub fn binding(&self, owner: &str, arg: (Invocation<'g>, &'g str, &'g Arg)) -> PortBinding<'g> {
        let fifo = arg
            .2
            .stream_endpoint()
            .and_then(|(name, _)| self.tasks?.get(owner)?.fifos.get(name));
        self.bind(owner, arg, fifo)
    }

    // The physical scope decides whether storage shadows a stream port.
    // A scalar or memory with the same spelling still uses its declaration.
    fn bind(
        &self,
        owner: &str,
        (invocation, port_name, argument): (Invocation<'g>, &'g str, &'g Arg),
        fifo: Option<&InterconnectDefinition>,
    ) -> PortBinding<'g> {
        PortBinding {
            invocation,
            port_name,
            argument,
            port: self.port(invocation.0, port_name),
            parent_port: argument.name().and_then(|name| {
                self.external_port(owner, name, fifo.filter(|_| argument.cat.is_stream()))
            }),
        }
    }

    fn external_port(
        &self,
        owner: &str,
        name: &str,
        fifo: Option<&InterconnectDefinition>,
    ) -> Option<&'g Port> {
        if fifo.is_some_and(|f| f.depth.is_some()) {
            return None;
        }
        self.port(owner, name)
    }

    /// Resolve all FIFOs in name order, including external streams bound
    /// without an entry. Only explicitly listed streams have a definition.
    ///
    /// Actual child arguments determine both ends. Frame views can pass
    /// through upper tasks.
    #[must_use]
    pub fn fifo_bindings(
        &self,
        graph: &'g TaskGraph,
        owner: &str,
        parent: &'g Task,
    ) -> BTreeMap<&'g str, FifoBindings<'g>> {
        let mut lookup = graph.frame_lookup(false);
        self.bound_fifos(owner, parent, |b| {
            lookup(b.invocation.0, b.port_name, Some(b.port?))
        })
    }

    pub(crate) fn bound_fifos(
        &self,
        owner: &str,
        parent: &'g Task,
        mut view: impl FnMut(&mut PortBinding<'g>) -> Option<u32>,
    ) -> BTreeMap<&'g str, FifoBindings<'g>> {
        let mut fifos = self.logical_fifos(owner, parent, &parent.fifos, true);
        for fifo in fifos.values_mut() {
            let producer = fifo.producer.as_mut().and_then(&mut view);
            let consumer = fifo.consumer.as_mut().and_then(&mut view);
            let Some(frame) = producer.or(consumer).and_then(std::num::NonZeroU32::new) else {
                continue;
            };
            // An external stream the task takes has no depth.
            let depth = fifo.definition.and_then(|d| d.depth).unwrap_or(0);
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
    /// element type directly, without tracing frame views through descendants
    /// or adding forwarded ports outside its selected connections.
    pub(crate) fn logical_fifos(
        &self,
        owner: &str,
        parent: &'g Task,
        selected: impl IntoIterator<Item = (&'g String, &'g InterconnectDefinition)>,
        include_external: bool,
    ) -> BTreeMap<&'g str, FifoBindings<'g>> {
        let fifo = |name: &str, definition| FifoBindings {
            definition,
            port: self.external_port(owner, name, definition),
            producer: None,
            consumer: None,
            frame: None,
        };
        let mut fifos: BTreeMap<_, _> = selected
            .into_iter()
            .map(|(name, definition)| (name.as_str(), fifo(name, Some(definition))))
            .collect();
        if !include_external && fifos.is_empty() {
            return fifos;
        }
        for (arg, (name, role)) in parent.stream_arguments() {
            let stream = match fifos.entry(name) {
                Entry::Occupied(e) => e.into_mut(),
                Entry::Vacant(e) if include_external => e.insert(fifo(name, None)),
                Entry::Vacant(_) => continue,
            };
            role.select(&mut stream.producer, &mut stream.consumer)
                .get_or_insert_with(|| self.bind(owner, arg, stream.definition));
        }
        fifos
    }
}
