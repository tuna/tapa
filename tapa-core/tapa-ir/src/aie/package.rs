//! AI Engine arguments exchanged by `tapa compile`, `tapa link` and FRT.
//! The simulator manifest and the xclbin's `USER_METADATA` use the same
//! stream geometry. All sizes count 32-bit words.

use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

use super::{InlinedInstance, MemoryCrossing};

pub const MANIFEST: &str = "manifest.json";
/// Output frame counts for replay, in GMIO declaration order.
pub const GMIO_FRAMES_FILE: &str = "frames.txt";

/// How the simulator exchanges streams with the host's software tasks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AieSimulation {
    /// The host runs the off-graph tasks beside the simulator.
    #[serde(rename = "x86sim")]
    Live,
    /// The host records a software run to replay and check in the simulator.
    #[serde(rename = "aiesim")]
    Replay,
}

/// The kernel argument the host binds to a PLIO or GMIO.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostStream {
    pub index: u32,
    /// Logical stream name, also the simulation filename under `data/`.
    pub name: String,
    /// The host writes the stream and the AI Engine reads it.
    pub input: bool,
    pub element_words: NonZeroU32,
    /// A simulation line carries one PLIO beat or one GMIO frame.
    pub beat_words: NonZeroU32,
    /// A whole number of beats and frames. Partial inputs are zero-padded.
    pub transfer_words: NonZeroU32,
}

/// Arguments of a top on the AI Engine, written to `arguments.json` and
/// linked as `USER_METADATA`. `AIE_METADATA` records the scalar arguments.
#[derive(Debug, Serialize, Deserialize)]
pub struct TopArguments {
    pub top: String,
    pub gmios: Vec<HostStream>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ScalarArg {
    pub index: u32,
    pub name: String,
}

/// The host bindings of the compiled graph under `Work/`.
#[derive(Debug, Serialize, Deserialize)]
pub struct Manifest {
    pub simulator: AieSimulation,
    /// One argument per line of `rtp.txt`, in graph update order.
    pub runtime_parameters: Vec<ScalarArg>,
    /// Host arguments after the top's own.
    pub plios: Vec<HostStream>,
    /// Stream arguments of a PL-less top.
    pub gmios: Vec<HostStream>,
    /// The host runs the inlined bodies to bind their internal streams.
    pub inlined: Vec<InlinedInstance>,
    /// AI Engine `async_mmap` ports served by the host.
    pub memories: Vec<MemoryCrossing>,
}
