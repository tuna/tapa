//! Port types for Verilog module interfaces.

use tapa_protocol::verilog::{declaration_words, packed_width, parameter_value};
use tapa_protocol::{AxiPort, AxiWidth, PortDir, AXI_ADDR_WIDTH};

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
}

/// Resolve packed widths against the defaults of one module.
pub struct Widths<'a>(std::collections::HashMap<&'a str, u32>);

impl<'a> Widths<'a> {
    #[must_use]
    pub fn new(parameters: &'a [Parameter]) -> Self {
        let mut values = std::collections::HashMap::with_capacity(parameters.len());
        for p in parameters {
            if let Some(value) = parameter_value(p.data_type.as_str(), p.default.as_str(), |key| {
                values.get(key).copied()
            }) {
                values.insert(identifier(&p.name), value);
            }
        }
        Self(values)
    }

    // A span of 2^32 is distinct from a symbolic range during mutation.
    pub(crate) fn resolve(&self, width: Option<&Width>) -> Option<u64> {
        let ranges = width.map_or("", Width::as_str);
        packed_width(declaration_words(ranges), |name| self.0.get(name).copied())
    }

    /// Reject unknown storage, truncation, sign changes and spans beyond u32.
    #[must_use]
    pub fn bits(&self, port: &Port) -> Option<u32> {
        self.resolve(port.width.as_ref())?.try_into().ok()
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

    /// An opaque type owns its storage qualifier. A two-state atom,
    /// for example, cannot acquire an explicit wire qualifier.
    pub(crate) fn has_opaque_type(&self) -> bool {
        self.width
            .as_ref()
            .is_some_and(|w| !w.as_str().starts_with('['))
    }

    /// Check a compact master pin against a TAPA interface. Data,
    /// strobes and IDs are checked together by [`tapa_protocol::AxiWidths`].
    pub fn check_axi(&self, pin: &AxiPort, bits: Option<u32>) -> Result<(), String> {
        let name = identifier(&self.name);
        let dir = self.direction;
        let expected = Direction::from(pin.direction);
        if dir != expected {
            return Err(format!(
                "port `{name}` has direction {dir:?}, expected {expected:?}"
            ));
        }
        let width = match pin.width_rule() {
            AxiWidth::Fixed(n) => n,
            AxiWidth::Address => AXI_ADDR_WIDTH,
            AxiWidth::Data | AxiWidth::Strobe | AxiWidth::Id { .. } => return Ok(()),
        };
        if let Some(n) = bits.filter(|&n| n != width) {
            return Err(format!("port `{name}` has width {n}, expected {width}"));
        }
        Ok(())
    }

    /// The product of packed bit-vector widths, or one bit without a range.
    /// Opaque types, symbolic ranges and spans beyond `u32` return `None`.
    #[must_use]
    pub fn bit_width(&self) -> Option<u32> {
        Widths::new(&[]).bits(self)
    }
}
