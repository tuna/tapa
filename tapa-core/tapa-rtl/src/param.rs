//! Parameter types for Verilog module declarations.

use crate::expression::Expression;

/// A parameter extracted from a Verilog module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parameter {
    pub name: String,
    /// Default value as Verilog source.
    pub default: Expression,
    /// Shared type including signedness and packed dimensions, empty if implicit.
    pub data_type: Expression,
}
