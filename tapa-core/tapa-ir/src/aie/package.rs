//! AI Engine arguments exchanged by `tapa compile`, `tapa link` and FRT.
//! The simulator manifest and the xclbin's `USER_METADATA` use the same
//! stream geometry. All sizes count 32-bit words.

use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

use super::{AieError, HostTask};

pub const MANIFEST: &str = "manifest.json";
/// Output frame counts for replay, in GMIO declaration order.
pub const GMIO_FRAMES_FILE: &str = "frames.txt";

/// The compiler and XRT use the graph instance name to distinguish
/// graphs that need an explicit stop from graphs that finish on their own.
#[must_use]
pub const fn graph_instance(run_forever: bool) -> &'static str {
    if run_forever {
        "tapa_aie_forever"
    } else {
        "tapa_aie"
    }
}

/// An AI Engine core tile in the compiler report and xclbin metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AieTile {
    pub column: u32,
    pub row: u32,
}

/// The tile word in the PL controller's table and the host command buffer.
pub fn tile_key(tile: AieTile) -> Result<u32, AieError> {
    if u16::try_from(tile.column).is_err() || u16::try_from(tile.row).is_err() {
        return Err(AieError(format!(
            "tile ({}, {}) exceeds the 16-bit coordinates of a tile key",
            tile.column, tile.row
        )));
    }
    Ok((tile.column << 16) | tile.row)
}

/// Last tile-local address encodable by `send_control` in `pl_control.cpp`.
pub const MAX_CONTROL_ADDRESS: u32 = (1 << 18) - 1;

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

/// PLIO transfers comprise complete simulator beats. A width converter
/// can put an element boundary inside a beat, so the two sizes are independent.
fn read_plios<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Vec<HostStream>, D::Error> {
    let streams = Vec::<HostStream>::deserialize(input)?;
    let beats = super::PLIO_WIDTHS.map(|bits| bits / u32::BITS);
    for stream in &streams {
        let beat = stream.beat_words.get();
        if !beats.contains(&beat) || !stream.transfer_words.get().is_multiple_of(beat) {
            return Err(serde::de::Error::custom(format!(
                "PLIO `{}` cannot transfer {} words in {beat}-word beats",
                stream.name, stream.transfer_words
            )));
        }
    }
    Ok(streams)
}

/// The simulator and XRT move one complete frame per GMIO transfer.
fn read_gmios<'de, D: serde::Deserializer<'de>>(input: D) -> Result<Vec<HostStream>, D::Error> {
    let streams = Vec::<HostStream>::deserialize(input)?;
    for stream in &streams {
        let words = stream.transfer_words;
        if words != stream.beat_words || !words.get().is_multiple_of(stream.element_words.get()) {
            return Err(serde::de::Error::custom(format!(
                "GMIO `{}` requires one frame of whole elements per transfer",
                stream.name
            )));
        }
    }
    Ok(streams)
}

/// Arguments of a top on the AI Engine, written to `arguments.json` and
/// linked as `USER_METADATA`. `AIE_METADATA` records the scalar arguments.
#[derive(Debug, Serialize, Deserialize)]
pub struct TopArguments {
    pub top: String,
    #[serde(deserialize_with = "read_gmios")]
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
    #[serde(deserialize_with = "crate::error::label")]
    pub simulator: AieSimulation,
    /// One argument per line of `rtp.txt`, in graph update order.
    pub runtime_parameters: Vec<ScalarArg>,
    /// Host arguments after the top's own.
    #[serde(deserialize_with = "read_plios")]
    pub plios: Vec<HostStream>,
    /// Stream arguments of a PL-less top.
    #[serde(deserialize_with = "read_gmios")]
    pub gmios: Vec<HostStream>,
    /// The top body followed by its source-order calls in preorder.
    pub host_tasks: Vec<HostTask>,
}
