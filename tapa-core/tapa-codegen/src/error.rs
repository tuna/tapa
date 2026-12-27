//! Error types for tapa-codegen.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CodegenError {
    #[error(transparent)]
    Graph(#[from] tapa_ir::ParseError),

    #[error("task `{0}` not found in the topology")]
    TaskNotFound(String),

    #[error("a module is already attached to task `{0}`")]
    ModuleAlreadyAttached(String),

    #[error("different RTL artifacts would be written to `{0}`")]
    ConflictingArtifact(String),

    #[error("invalid mmap connection: {0}")]
    InvalidMmapConnection(String),

    #[error("invalid child instance names: {0}")]
    InvalidChildInstanceNames(String),

    #[error("invalid floorplan: {0}")]
    InvalidFloorplan(String),

    #[error(
        "cannot resolve the width of FIFO `{0}`: no producer stream port found in \
         the attached RTL or the topology"
    )]
    FifoWidthUnresolved(String),

    #[error("the wire width for stream `{name}` with {width}-bit elements exceeds u32")]
    StreamWidthOverflow { name: String, width: u32 },

    #[error("the AXIS stream adapter requires the missing port `{0}`")]
    MissingAxisPin(String),

    #[error("cannot build the frame channel `{fifo}`: {problem}")]
    FrameChannel { fifo: String, problem: String },

    #[error("RTL parse error: {0}")]
    RtlParse(#[from] tapa_rtl::ParseError),

    #[error("RTL builder error: {0}")]
    RtlBuilder(#[from] tapa_rtl::BuilderError),
}
