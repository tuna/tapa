//! Error types for Verilog parsing.

use thiserror::Error;

/// Errors from parsing Verilog module headers.
#[derive(Debug, Error)]
pub enum ParseError {
    #[error("cannot parse Verilog: the input is empty")]
    EmptyInput,

    #[error("no module declaration found in the input")]
    NoModuleFound,

    #[error("parse error in module `{module}`: {message}")]
    ParseFailed { module: String, message: String },
}

/// Errors from builder validation.
#[derive(Debug, Error)]
pub enum BuilderError {
    #[error("a module, instance, port, parameter, or signal name must not be empty")]
    EmptyName,

    #[error("duplicate port name: `{0}`")]
    DuplicatePort(String),

    #[error("duplicate parameter name: `{0}`")]
    DuplicateParameter(String),

    #[error("module `{module}` has no matching port for `{name}`")]
    MissingPort { module: String, name: String },

    #[error("duplicate signal name: `{0}`")]
    DuplicateSignal(String),

    #[error("module `{module}` already declares the instance name `{name}`")]
    ConflictingInstance { module: String, name: String },

    #[error("module `{module}` declares `{existing}`, but wiring requires `{required}`")]
    ConflictingDeclaration {
        module: String,
        existing: String,
        required: String,
    },

    /// Only the leading declarations leave the preserved body, but every
    /// module-scope port, parameter, and wire/reg is parsed into the
    /// interface, so emitting one declared later would declare it twice.
    #[error(
        "module `{module}` declares `{name}` after a statement, a `localparam`, or \
         inside `ifdef`; emitting it would declare `{name}` twice"
    )]
    DeclaredInBody { module: String, name: String },
}
