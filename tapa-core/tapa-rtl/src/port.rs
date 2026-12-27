//! Port types for Verilog module interfaces.

use tapa_protocol::verilog::{declaration_words, packed_width, ParameterDefault};
use tapa_protocol::PortDir;

use crate::expression::Expression;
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

/// Packed ranges of a bit vector, or the entire type for an opaque element.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Width {
    ranges: Box<str>,
    first_end: usize,
}

impl Width {
    /// An explicit Verilog range, including symbolic bounds or `[0:0]`.
    pub fn new(msb: &str, lsb: &str) -> Self {
        // Terminate any escaped names and line comments before the delimiters.
        Self::packed(format!("[{msb}\n:{lsb}\n]").as_str().into(), "")
    }

    pub(crate) fn packed(first: Expression, rest: &str) -> Self {
        let mut ranges = first.0.into_string();
        let first_end = ranges.len();
        ranges.push_str(rest);
        Self {
            ranges: ranges.into(),
            first_end,
        }
    }

    /// A numeric bit count. Single-bit declarations are scalar.
    pub fn bits(width: u32) -> Option<Self> {
        (width > 1).then(|| Self::packed(Expression(format!("[{}:0]", width - 1).into()), ""))
    }

    /// Verilog spelling including every packed range and any opaque type.
    pub fn as_str(&self) -> &str {
        &self.ranges
    }

    // A whole-module edit retains the original source after the first range.
    pub(crate) fn first(&self) -> &str {
        &self.ranges[..self.first_end]
    }

    // Two u32 endpoints can describe 2^32 bits. Keep that known span
    // distinct from an opaque bound when checking declaration conflicts.
    pub(crate) fn resolve(width: Option<&Self>, parameters: &[Parameter]) -> Option<u64> {
        let ranges = width.map_or("", Self::as_str);
        let parameter = |name: &str| {
            let param = parameters.iter().find(|p| identifier(&p.name) == name)?;
            ParameterDefault::parse(param.data_type.as_str(), param.default.as_str())?.checked()
        };
        packed_width(declaration_words(ranges), parameter)
    }
}

/// A port extracted from a Verilog module declaration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Port {
    pub name: String,
    pub direction: Direction,
    /// Packed declaration in source order. `None` means one bit.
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

    /// The product of packed bit-vector widths, or one bit without a range.
    /// Opaque types, symbolic ranges and spans beyond `u32` return `None`.
    #[must_use]
    pub fn bit_width(&self) -> Option<u32> {
        self.bit_width_with_parameters(&[])
    }

    /// Resolve decimal literals and literal parameter defaults at either
    /// end of each range. Both allow a trailing `- 1`.
    /// Unknown storage, truncation, sign changes, other symbolic expressions
    /// and unrepresentable spans return `None`.
    #[must_use]
    pub fn bit_width_with_parameters(&self, parameters: &[Parameter]) -> Option<u32> {
        u32::try_from(Width::resolve(self.width.as_ref(), parameters)?).ok()
    }
}
