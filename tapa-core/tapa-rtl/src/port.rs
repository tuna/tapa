//! Port types for Verilog module interfaces.

use tapa_protocol::PortDir;

use crate::expression::{expression_as_u32, Expression};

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
        let Some(width) = &self.width else {
            return Some(1);
        };
        let msb = expression_as_u32(&width.msb)?;
        let lsb = expression_as_u32(&width.lsb)?;
        msb.abs_diff(lsb).checked_add(1)
    }
}
