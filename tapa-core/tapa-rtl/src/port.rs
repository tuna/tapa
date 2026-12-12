//! Port types for Verilog module interfaces.

use tapa_protocol::PortDir;

use crate::expression::{expression_as_u32, expression_source, Expression};
use crate::param::Parameter;

/// Direction of a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Input,
    Output,
    Inout,
}

impl From<PortDir> for Direction {
    fn from(direction: PortDir) -> Self {
        match direction {
            PortDir::Input => Self::Input,
            PortDir::Output => Self::Output,
        }
    }
}

/// Width of a port or signal, represented as `[msb:lsb]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Width {
    /// Most-significant bit expression.
    pub msb: Expression,
    /// Least-significant bit expression.
    pub lsb: Expression,
}

/// A port extracted from a Verilog module declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub name: String,
    pub direction: Direction,
    /// Optional width `[msb:lsb]`; `None` means 1-bit.
    pub width: Option<Width>,
}

impl Port {
    /// The inclusive bit span, or one bit when no range is declared.
    /// Symbolic ranges and spans beyond `u32` return `None`.
    #[must_use]
    pub fn bit_width(&self) -> Option<u32> {
        self.bit_width_with_parameters(&[])
    }

    /// Resolve a range using literal parameter defaults. Along with plain
    /// integers, accept `PARAM` and `PARAM - 1` at either end of the range.
    /// Other symbolic expressions and unrepresentable spans return `None`.
    #[must_use]
    pub fn bit_width_with_parameters(&self, parameters: &[Parameter]) -> Option<u32> {
        let Some(width) = &self.width else {
            return Some(1);
        };
        let endpoint = |expr: &Expression| {
            if let Some(value) = expression_as_u32(expr) {
                return Some(value);
            }
            let source = expression_source(expr).replace(' ', "");
            let (name, offset) = source
                .strip_suffix("-1")
                .map_or((source.as_str(), 0), |name| (name, 1));
            let parameter = parameters.iter().find(|p| p.name == name)?;
            expression_as_u32(&parameter.default)?.checked_sub(offset)
        };
        let msb = endpoint(&width.msb)?;
        let lsb = endpoint(&width.lsb)?;
        msb.abs_diff(lsb).checked_add(1)
    }
}
