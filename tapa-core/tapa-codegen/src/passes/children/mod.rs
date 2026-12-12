//! Child task instantiation with FSM/port wiring: per-instance FSM
//! generation, argument pipelines, handshake wiring, and portarg
//! assembly.

mod fsm;
mod instance;
mod signals;

pub(super) use signals::ChildWiring;
