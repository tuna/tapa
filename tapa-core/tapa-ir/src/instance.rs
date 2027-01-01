//! Task instantiation types.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, value};
use serde::{Deserialize, Serialize};

use crate::port::ArgCategory;
use crate::task::PortDeclarations;
use crate::ControlChannel;

/// A constant's converted bits, sized to the child port's width.
///
/// The frontend reports the width and the value; how they spell out as a
/// Verilog literal is the RTL backend's decision, not the frontend's.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WireValue {
    /// Bit width of the literal.
    pub width: u32,
    /// Raw bits after conversion to the child port type.
    pub value: u64,
}

impl WireValue {
    /// Whether the value fits the width and the width is a real wire: a
    /// `0'd0` or `8'd300` renders invalid Verilog that only the vendor tool
    /// would reject, far from the frontend slip that produced it. Checked at
    /// the parse boundary (`TaskGraph::from_json`).
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.width >= 1 && self.width <= 64 && (self.width == 64 || self.value < (1 << self.width))
    }
}

impl fmt::Display for WireValue {
    /// Render as a sized Verilog decimal literal, e.g. `64'd5`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}'d{}", self.width, self.value)
    }
}

/// What a child port is bound to in the parent's scope.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum ArgSource {
    /// A parent-scope port or FIFO, by name.
    Name(String),
    /// A constant passed by value at the invoke site.
    Literal(WireValue),
}

// A name and a literal have disjoint wire shapes. Dispatch before reading
// the object so serde can report errors at the offending width or value.
impl<'de> Deserialize<'de> for ArgSource {
    fn deserialize<D: de::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Source;
        impl<'de> de::Visitor<'de> for Source {
            type Value = ArgSource;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a parent name or a literal with width and value")
            }

            fn visit_str<E>(self, name: &str) -> Result<Self::Value, E> {
                Ok(ArgSource::Name(name.to_owned()))
            }

            fn visit_string<E>(self, name: String) -> Result<Self::Value, E> {
                Ok(ArgSource::Name(name))
            }

            fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<Self::Value, E> {
                String::deserialize(value::BytesDeserializer::new(bytes)).map(ArgSource::Name)
            }

            fn visit_map<M: de::MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                WireValue::deserialize(value::MapAccessDeserializer::new(map))
                    .map(ArgSource::Literal)
            }

            fn visit_seq<S: de::SeqAccess<'de>>(self, seq: S) -> Result<Self::Value, S::Error> {
                WireValue::deserialize(value::SeqAccessDeserializer::new(seq))
                    .map(ArgSource::Literal)
            }
        }
        de.deserialize_any(Source)
    }
}

impl ArgSource {
    /// The parent-scope name, or `None` for a constant.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Name(name) => Some(name),
            Self::Literal(_) => None,
        }
    }
}

/// A single argument connecting a parent port/FIFO to a child task port.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Arg {
    /// What the child port is bound to.
    pub arg: ArgSource,
    /// Category: matches the port's category wire string.
    pub cat: ArgCategory,
}

impl Arg {
    /// Bind a child port to a parent-scope name.
    pub fn named(name: impl Into<String>, cat: ArgCategory) -> Self {
        Self {
            arg: ArgSource::Name(name.into()),
            cat,
        }
    }

    /// The parent-scope name, or `None` for a constant.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.arg.name()
    }
}

/// A single instantiation of a child task within a parent.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TaskInstance {
    /// Optional instance name emitted by tapacc.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Arguments: maps child-port name → connection info.
    #[serde(deserialize_with = "crate::error::named_map")]
    pub args: BTreeMap<String, Arg>,
    /// Bulk-synchronous step (can be negative for autorun tasks).
    #[serde(default)]
    pub step: i64,
    /// Where the invoke sits in its parent's chain of invokes, counting
    /// each lane of a vectorized invoke: the order a host program makes
    /// them in. An instance a transform creates takes the position of the
    /// invoke it comes from.
    #[serde(default)]
    pub position: u32,
}

impl TaskInstance {
    /// A negative invocation step selects a detached child.
    #[must_use]
    pub const fn is_autorun(&self) -> bool {
        self.step < 0
    }

    /// Launch always carries start. A joined child also receives release.
    #[must_use]
    pub fn launch_header_width(&self) -> u32 {
        1 + u32::from(!self.is_autorun())
    }

    /// Payload in packing order as (child port, argument, bits per lane).
    /// Only a local RTL header can supply a missing scalar width.
    /// Memory addresses have the protocol width regardless of element
    /// size. Leave hmaps grouped until emission validates their geometry.
    pub fn launch_fields<'a>(
        &'a self,
        child: &'a str,
        ports: &'a PortDeclarations<'_>,
    ) -> impl Iterator<Item = (&'a str, &'a Arg, Option<u32>)> {
        self.args.iter().filter_map(move |(name, arg)| {
            let width = if arg.cat.is_scalar() {
                ports
                    .exact(child, name)
                    .filter(|p| p.cat.is_scalar() && p.width > 0)
                    .map(|p| p.width)
            } else if arg.cat.is_mmap_like() {
                Some(tapa_protocol::AXI_ADDR_WIDTH)
            } else {
                return None;
            };
            Some((name.as_str(), arg, width))
        })
    }

    /// Forward channels in placement order, followed by a joined child's return.
    pub fn control_channels(&self) -> impl Iterator<Item = ControlChannel> {
        let joined = !self.is_autorun();
        ControlChannel::ALL
            .into_iter()
            .filter(move |&channel| joined || channel != ControlChannel::Completion)
    }

    // An empty label in a saved graph means unnamed, as for invoke(f, "").
    pub(crate) fn explicit_name(&self) -> Option<&str> {
        self.name.as_deref().filter(|name| !name.is_empty())
    }

    /// Return the nonempty label or the default `{definition_name}_{index}`.
    #[must_use]
    pub fn canonical_name(&self, definition_name: &str, index: usize) -> Cow<'_, str> {
        self.explicit_name().map_or_else(
            || Cow::Owned(format!("{definition_name}_{index}")),
            Cow::Borrowed,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The frontend reports a constant's shape; only the backend spells it
    /// as Verilog. Keeping that split is the point of the typed value.
    #[test]
    fn a_constant_renders_as_a_sized_verilog_literal() {
        assert_eq!(
            WireValue {
                width: 64,
                value: 100
            }
            .to_string(),
            "64'd100"
        );
        assert_eq!(WireValue { width: 1, value: 0 }.to_string(), "1'd0");
    }

    #[test]
    fn a_binding_is_either_a_name_or_a_constant() {
        let named: Arg = serde_json::from_str(r#"{"arg": "q1", "cat": "istream"}"#).expect("parse");
        assert_eq!(named.name(), Some("q1"));

        let constant: Arg =
            serde_json::from_str(r#"{"arg": {"width": 64, "value": 5}, "cat": "scalar"}"#)
                .expect("parse");
        assert_eq!(constant.name(), None);
        assert_eq!(
            constant.arg,
            ArgSource::Literal(WireValue {
                width: 64,
                value: 5
            })
        );
    }

    #[test]
    fn both_bindings_survive_a_json_round_trip() {
        for json in [
            r#"{"arg":"q1","cat":"istream"}"#,
            r#"{"arg":{"width":64,"value":5},"cat":"scalar"}"#,
        ] {
            let arg: Arg = serde_json::from_str(json).expect("parse");
            assert_eq!(serde_json::to_string(&arg).expect("serialize"), json);
        }
    }
}
