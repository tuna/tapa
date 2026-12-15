//! Port types for Verilog module interfaces.

use tapa_protocol::PortDir;

use crate::expression::{tokenize_expression, Expression};
use crate::module::identifier;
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

impl Width {
    /// An explicit Verilog range, including symbolic bounds or `[0:0]`.
    pub fn new(msb: &str, lsb: &str) -> Self {
        Self {
            msb: tokenize_expression(msb),
            lsb: tokenize_expression(lsb),
        }
    }

    /// A numeric bit count. Single-bit declarations are scalar.
    pub fn bits(width: u32) -> Option<Self> {
        (width > 1).then(|| Self {
            msb: vec![(width - 1).to_string()],
            lsb: vec!["0".to_owned()],
        })
    }

    // Two u32 endpoints can describe 2^32 bits. Keep that known span
    // distinct from an opaque bound when checking declaration conflicts.
    pub(crate) fn resolve(width: Option<&Self>, parameters: &[Parameter]) -> Option<u64> {
        fn bound(expr: &Expression, parameter: impl FnOnce(&str) -> Option<u32>) -> Option<u32> {
            let mut words = expr
                .iter()
                .map(String::as_str)
                .filter(|w| {
                    !w.starts_with([' ', '\n']) && !w.starts_with("/*") && !w.starts_with("//")
                })
                .peekable();
            let value = tapa_protocol::verilog::port_bound(&mut words, parameter)?;
            words.next().is_none().then_some(u32::try_from(value).ok()?)
        }
        let Some(width) = width else {
            return Some(1);
        };
        let parameter = |name: &str| {
            let param = parameters.iter().find(|p| identifier(&p.name) == name)?;
            bound(&param.default, |_| None)
        };
        let msb = bound(&width.msb, parameter)?;
        let lsb = bound(&width.lsb, parameter)?;
        Some(u64::from(msb.abs_diff(lsb)) + 1)
    }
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
    pub fn new(name: impl Into<String>, direction: Direction, width: Option<Width>) -> Self {
        Self {
            name: name.into(),
            direction,
            width,
        }
    }

    /// The inclusive bit span, or one bit when no range is declared.
    /// Symbolic ranges and spans beyond `u32` return `None`.
    #[must_use]
    pub fn bit_width(&self) -> Option<u32> {
        self.bit_width_with_parameters(&[])
    }

    /// Resolve decimal literals and literal parameter defaults at either
    /// end of the range. Both allow a trailing `- 1`.
    /// Other symbolic expressions and unrepresentable spans return `None`.
    #[must_use]
    pub fn bit_width_with_parameters(&self, parameters: &[Parameter]) -> Option<u32> {
        u32::try_from(Width::resolve(self.width.as_ref(), parameters)?).ok()
    }
}
