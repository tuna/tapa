//! Constrained Verilog interface parser and code generator for TAPA RTL.
//!
//! Parses module declarations to extract ports, parameters, and signals.
//!
//! The `builder` module provides AST types for programmatic Verilog
//! construction. The `emit` module implements `Display` for all types,
//! enabling Verilog text generation via `to_string()` / `format!`.

pub mod builder;
mod emit;
pub mod expression;
pub mod module;
pub mod mutation;
pub mod param;
pub mod port;
pub mod signal;

mod error;
mod parser;

pub use emit::port_declarations;
pub use error::{BuilderError, ParseError};
pub use module::VerilogModule;
