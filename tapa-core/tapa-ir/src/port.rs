//! Port and category types.

use serde::{Deserialize, Serialize};
use std::str::FromStr;
use strum::{EnumString, IntoStaticStr};

use crate::error::WireText;

/// Split a binding at its first bracketed index into base, index and tail.
/// This preserves the spelling of all three pieces, even for expressions
/// that are not identifiers.
#[must_use]
pub fn array_parts(name: &str) -> Option<(&str, &str, &str)> {
    let (base, rest) = name.split_once('[')?;
    let (index, suffix) = rest.split_once(']')?;
    Some((base, index, suffix))
}

/// Parse an index as emitted by the frontend and RTL ports. Each
/// channel has a single decimal spelling, with no sign or leading zeros.
#[must_use]
pub fn channel_index(digits: &str) -> Option<u32> {
    match digits.as_bytes() {
        b"0" => Some(0),
        [b'1'..=b'9', ..] => digits.parse().ok(),
        _ => None,
    }
}

/// The frontend spells an array channel as `identifier[digits]`. RTL
/// projections may add a suffix and preserve the index's original digits.
pub(crate) fn array_channel(name: &str) -> Option<(&str, &str, &str)> {
    let (base, index, suffix) = array_parts(name)?;
    let identifier = |s: &str| {
        s.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    };
    (identifier(base)
        && !index.is_empty()
        && index.bytes().all(|b| b.is_ascii_digit())
        && (suffix.is_empty() || identifier(suffix)))
    .then_some((base, index, suffix))
}

fn rtl_array_name(name: &str) -> Option<String> {
    let (base, index, suffix) = array_channel(name)?;
    Some(format!("{base}_{index}{suffix}"))
}

/// Collapse `name[idx]` into `name_{idx}`.
///
/// The frontend spells the channels of an array interface (`mmaps`,
/// `streams`) `name[i]`, and the brackets are load-bearing in the graph --
/// they let consumers recover which logical argument a channel belongs to.
/// Every projection to an RTL identifier collapses them, so this lives here,
/// on the schema, rather than in any one consumer: `tapa-codegen`,
/// `tapa pack` and `frt-cosim` must all agree on the name a port binds to.
#[must_use]
pub fn sanitize_array_name(name: &str) -> String {
    rtl_array_name(name).unwrap_or_else(|| name.to_owned())
}

/// Convert a frontend name into a plain Verilog identifier.
///
/// Array channels keep their established `foo[3]` to `foo_3` spelling;
/// remaining characters that Verilog identifiers cannot contain become `_`.
#[must_use]
pub fn sanitize_identifier_name(name: &str) -> String {
    let mut out = String::new();
    append_identifier_name(&mut out, name);
    out
}

/// Append to an already sanitized identifier. Only an array subscript
/// needs the whole prefix to decide whether it denotes a channel.
pub(crate) fn append_identifier_name(out: &mut String, name: &str) {
    if name.contains('[') {
        let full = (!out.is_empty()).then(|| format!("{out}{name}"));
        if let Some(rtl) = rtl_array_name(full.as_deref().unwrap_or(name)) {
            *out = rtl;
            return;
        }
    }
    out.reserve(name.len());
    for character in name.chars() {
        let valid = character.is_ascii_alphanumeric() || matches!(character, '_' | '$');
        if out.is_empty() && character.is_ascii_digit() {
            out.push('_');
        }
        out.push(if valid { character } else { '_' });
    }
}

/// Argument / port category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, IntoStaticStr, EnumString)]
#[strum(serialize_all = "snake_case")]
pub enum ArgCategory {
    Istream,
    Ostream,
    Istreams,
    Ostreams,
    /// A stream read as whole frames through views (`tapa::iframes<T, N>`).
    Iframes,
    /// A stream written as whole frames through views (`tapa::oframes<T, N>`).
    Oframes,
    Scalar,
    Mmap,
    AsyncMmap,
}

impl Serialize for ArgCategory {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ArgCategory {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let WireText(s) = WireText::deserialize(deserializer)?;
        Self::from_str(&s)
            .map_err(|_| serde::de::Error::custom(format!("unknown port category `{s}`")))
    }
}

impl ArgCategory {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    /// An invocation can bind one channel of a plural stream parameter.
    pub(crate) fn matches_child_port(self, port: Self) -> bool {
        self == port
            || matches!(
                (self, port),
                (Self::Istream, Self::Istreams) | (Self::Ostream, Self::Ostreams)
            )
    }

    /// Forwarded streams keep their direction across array and frame views.
    /// A parent `mmap` can supply an `async_mmap` through the PL bridge.
    pub(crate) fn matches_parent_port(self, port: Self) -> bool {
        self == port
            || (self.is_input_stream() && port.is_input_stream())
            || (self.is_output_stream() && port.is_output_stream())
            || (self == Self::AsyncMmap && port == Self::Mmap)
    }

    /// Whether this is an input (consumer) stream port.
    #[must_use]
    pub const fn is_input_stream(self) -> bool {
        matches!(self, Self::Istream | Self::Istreams | Self::Iframes)
    }

    /// Whether this is an output (producer) stream port.
    #[must_use]
    pub const fn is_output_stream(self) -> bool {
        matches!(self, Self::Ostream | Self::Ostreams | Self::Oframes)
    }

    /// A single `istream` or `ostream` parameter.
    pub(crate) const fn is_single_stream(self) -> bool {
        matches!(self, Self::Istream | Self::Ostream)
    }

    /// Whether this is a frame port, whose stream is a channel of banks the
    /// task acquires and releases.
    #[must_use]
    pub const fn is_frames(self) -> bool {
        matches!(self, Self::Iframes | Self::Oframes)
    }

    /// Whether this is any stream port (input or output).
    #[must_use]
    pub const fn is_stream(self) -> bool {
        self.is_input_stream() || self.is_output_stream()
    }

    /// Whether this is a scalar port.
    #[must_use]
    pub const fn is_scalar(self) -> bool {
        matches!(self, Self::Scalar)
    }

    /// Whether this is a memory-mapped port (`mmap` or `async_mmap`).
    #[must_use]
    pub const fn is_mmap_like(self) -> bool {
        matches!(self, Self::Mmap | Self::AsyncMmap)
    }
}

/// An external port of a task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Port {
    /// Port category.
    pub cat: ArgCategory,
    /// Port name.
    pub name: String,
    /// C++ type (e.g. `"float"`, `"const float*"`, `"uint64_t"`).
    #[serde(rename = "type")]
    pub ctype: String,
    /// Bit width.
    pub width: u32,
    /// Channel count for hierarchical memory ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chan_count: Option<u32>,
    /// Channel size for hierarchical memory ports.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chan_size: Option<u32>,
    /// Elements per frame on a leaf's `iframes`, `oframes` or
    /// `[[tapa::frame(N)]]` stream parameter. A PL projection also records
    /// the reached frame size on the top port of a synthesized ring.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<u32>,
    /// `tapa analyze --aie-plio`: the PLIO width (32, 64 or 128 bits) of an
    /// AI Engine boundary stream, including through forwarding ports.
    /// On a top port of the PL projection (`AiePartition::pl_projection`)
    /// it marks the AXIS port wired to that PLIO. [`Self::plio_axis_width`]
    /// gives the width of a beat, while `width` still describes one element.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aie_plio: Option<u32>,
    /// Cosimulation buffer depth in elements. HLS and SLASH ZIPs require
    /// this on top-level stream ports. `tapa pack` fills missing values
    /// in the archive only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_depth: Option<u32>,
    /// AXI address width in bits. HLS and SLASH ZIPs require this on
    /// top-level `mmap` and `async_mmap` ports. `tapa pack` fills missing
    /// values in the archive only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mmap_addr_width: Option<u32>,
    /// An AI Engine task's `async_mmap` port: the PL tasks that serve it,
    /// one per direction its body uses. tapacc stamps them; the AI Engine
    /// partition instantiates them in the PL kernel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aie_movers: Option<AieMovers>,
    /// A stream argument of a Vitis top that reaches a frame port: the
    /// frame slots of the device-memory ring that carries it on XRT
    /// (`[[tapa::ring(S)]]`, default 4). The ring replaces the argument's
    /// AXIS port; see [`crate::Ring`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ring: Option<u32>,
}

/// The PL movers of an AI Engine task's `async_mmap` port, by task name:
/// specializations of `tapa::internal::serve_reads<T>` and `serve_writes<T>`
/// (tapa/base/mover.h).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AieMovers {
    /// Serves the port's reads, when the body names `read_addr` or
    /// `read_data`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reads: Option<String>,
    /// Serves the port's writes, when the body names `write_addr`,
    /// `write_data` or `write_resp`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writes: Option<String>,
}

impl AieMovers {
    pub(crate) fn names(&self) -> impl Iterator<Item = &String> {
        self.reads.iter().chain(&self.writes)
    }
}

impl Port {
    /// Number of indexed stream channels. Archives without a channel count
    /// describe one indexed channel for a plural stream port.
    pub(crate) fn stream_channels(&self) -> Option<u32> {
        matches!(self.cat, ArgCategory::Istreams | ArgCategory::Ostreams)
            .then_some(self.chan_count.unwrap_or(1))
    }

    /// Formal names in the same order as the host binds each stream channel.
    pub(crate) fn stream_names(&self) -> impl Iterator<Item = std::borrow::Cow<'_, str>> {
        let count = self.stream_channels();
        (0..count.unwrap_or(1)).map(move |i| match count {
            None => std::borrow::Cow::Borrowed(self.name.as_str()),
            Some(_) => std::borrow::Cow::Owned(format!("{}[{i}]", self.name)),
        })
    }

    /// A numbered argument per channel, or a single unnumbered argument.
    fn kernel_channels(&self, target: crate::Target) -> Option<u32> {
        use crate::Target::{XilinxHls, XilinxSlash, XilinxVitis};
        match target {
            XilinxHls if self.cat.is_mmap_like() => self.chan_count,
            XilinxHls => self.stream_channels(),
            XilinxVitis | XilinxSlash => self.chan_count.filter(|count| *count > 0),
        }
    }

    /// Number of arguments in [`Self::kernel_arg_names`] without allocating names.
    #[must_use]
    pub fn kernel_arg_count(&self, target: crate::Target) -> u32 {
        self.kernel_channels(target).unwrap_or(1)
    }

    /// Yield kernel argument names on demand in declaration order, before RTL overrides.
    ///
    /// HLS single streams bind to `ap_fifo` names ending in `_s`; plural streams
    /// and hmaps expand into channels, including a one-channel hmap. Vitis
    /// keeps the boundary name unless a nonzero channel count requests fan-out.
    pub fn kernel_arg_names(
        &self,
        target: crate::Target,
    ) -> impl ExactSizeIterator<Item = String> + DoubleEndedIterator {
        let mut base = sanitize_array_name(&self.name);
        let channels = self.kernel_channels(target);
        if target == crate::Target::XilinxHls && self.cat.is_single_stream() {
            base.push_str("_s");
        }
        (0..channels.unwrap_or(1)).map(move |i| match channels {
            Some(_) => format!("{base}_{i}"),
            None => std::mem::take(&mut base),
        })
    }
}

/// Unchanged parameters that can collide with an upper PL task's
/// generated control names. Mirrors `tapacc`'s `ProjectPorts`.
#[derive(Default)]
pub struct ControlNames<'a>(std::collections::BTreeSet<&'a str>);

impl<'a> ControlNames<'a> {
    /// Names of scalar and stream parameters left in the shell.
    pub fn new(names: impl IntoIterator<Item = &'a str>) -> Self {
        Self(names.into_iter().collect())
    }

    /// Memory and ring declarations are replaced by their controls.
    #[must_use]
    pub fn of_ports(ports: &'a [Port]) -> Self {
        Self::new(
            ports.iter().filter_map(|p| {
                (!p.cat.is_mmap_like() && p.ring.is_none()).then_some(p.name.as_str())
            }),
        )
    }

    /// Release a name provisionally reserved while reading kernel.xml.
    /// A generated register is absent from the original signature.
    pub fn remove(&mut self, name: &str) {
        self.0.remove(name);
    }

    // No natural control name ends in _tapa. A lookup never needs to
    // enumerate unrelated memory channels, even for a sparse hmap.
    fn resolve(&self, mut name: String) -> String {
        while self.0.contains(name.as_str()) {
            name.push_str("_tapa");
        }
        name
    }

    /// Address of one memory or ring lane, given its RTL base name.
    #[must_use]
    pub fn offset(&self, base: &str) -> String {
        self.resolve(format!("{base}_offset"))
    }

    /// Extra registers of an expanded ring lane, in host ABI order.
    #[must_use]
    pub fn ring_registers(&self, port: &str) -> [crate::RingRegister; 3] {
        crate::ring_registers(port).map(|mut register| {
            register.name = self.resolve(register.name);
            register
        })
    }
}

/// Number of kernel arguments before any synthesized RTL overrides.
/// Check the whole span of every port before expanding a single channel.
/// A Vitis ring's registers follow all user arguments.
///
/// # Errors
/// A kernel argument ID must fit in 32 bits. The count can reach 2^32.
pub fn checked_kernel_arg_count(ports: &[Port], target: crate::Target) -> Result<u64, String> {
    const LIMIT: u64 = u32::MAX as u64 + 1;
    let mut total = 0_u64;
    let mut append = |name: &str, count: u32| {
        total += u64::from(count);
        if total > LIMIT {
            return Err(format!(
                "kernel argument index {LIMIT} for `{name}` exceeds 32 bits"
            ));
        }
        Ok(())
    };
    for port in ports {
        append(&port.name, port.kernel_arg_count(target))?;
    }
    if target == crate::Target::XilinxVitis {
        for port in ports.iter().filter(|p| p.ring.is_some()) {
            for register in crate::ring_registers(&port.name) {
                append(&register.name, port.kernel_arg_count(target))?;
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mmap_round_trips_as_mmap() {
        let cat = ArgCategory::Mmap;
        let json = serde_json::to_string(&cat).expect("serialize");
        assert_eq!(json, r#""mmap""#, "Mmap serializes as mmap");
    }

    #[test]
    fn all_categories_deserialize() {
        let cases = [
            ("istream", ArgCategory::Istream),
            ("ostream", ArgCategory::Ostream),
            ("istreams", ArgCategory::Istreams),
            ("ostreams", ArgCategory::Ostreams),
            ("iframes", ArgCategory::Iframes),
            ("oframes", ArgCategory::Oframes),
            ("scalar", ArgCategory::Scalar),
            ("mmap", ArgCategory::Mmap),
            ("async_mmap", ArgCategory::AsyncMmap),
        ];
        for (s, expected) in cases {
            let json = format!(r#""{s}""#);
            let cat: ArgCategory =
                serde_json::from_str(&json).unwrap_or_else(|e| panic!("failed to parse {s}: {e}"));
            assert_eq!(cat, expected, "category {s}");
        }
    }

    #[test]
    fn is_input_stream_predicate() {
        assert!(ArgCategory::Istream.is_input_stream());
        assert!(ArgCategory::Istreams.is_input_stream());
        assert!(!ArgCategory::Ostream.is_input_stream());
        assert!(!ArgCategory::Scalar.is_input_stream());
        assert!(!ArgCategory::Mmap.is_input_stream());
    }

    #[test]
    fn is_output_stream_predicate() {
        assert!(ArgCategory::Ostream.is_output_stream());
        assert!(ArgCategory::Ostreams.is_output_stream());
        assert!(!ArgCategory::Istream.is_output_stream());
        assert!(!ArgCategory::Scalar.is_output_stream());
    }

    #[test]
    fn is_stream_predicate() {
        assert!(ArgCategory::Istream.is_stream());
        assert!(ArgCategory::Istreams.is_stream());
        assert!(ArgCategory::Ostream.is_stream());
        assert!(ArgCategory::Ostreams.is_stream());
        assert!(!ArgCategory::Scalar.is_stream());
        assert!(!ArgCategory::Mmap.is_stream());
        assert!(!ArgCategory::AsyncMmap.is_stream());
    }

    #[test]
    fn is_scalar_predicate() {
        assert!(ArgCategory::Scalar.is_scalar());
        assert!(!ArgCategory::Istream.is_scalar());
        assert!(!ArgCategory::Mmap.is_scalar());
    }

    #[test]
    fn is_mmap_like_predicate() {
        assert!(ArgCategory::Mmap.is_mmap_like());
        assert!(ArgCategory::AsyncMmap.is_mmap_like());
        assert!(!ArgCategory::Scalar.is_mmap_like());
        assert!(!ArgCategory::Istream.is_mmap_like());
        assert!(!ArgCategory::Ostreams.is_mmap_like());
    }

    #[test]
    fn invalid_category_rejected() {
        let result = serde_json::from_str::<ArgCategory>(r#""nonexistent""#);
        assert!(result.is_err(), "unknown category must be rejected");
    }

    /// Archives and work dirs written before the cosim port fields existed
    /// carry none of them; the schema must parse those ports with the fields
    /// defaulted to `None` (readers then apply their documented fallbacks).
    #[test]
    fn port_without_cosim_fields_deserializes_to_none() {
        let json = r#"{"cat": "istream", "name": "qc", "type": "int", "width": 32}"#;
        let port: Port = serde_json::from_str(json).expect("parse legacy port");
        assert_eq!(port.stream_depth, None);
        assert_eq!(port.mmap_addr_width, None);
        assert_eq!(port.cat, ArgCategory::Istream);
        assert_eq!(port.width, 32);
    }

    /// A port serialized with `None` cosim fields must not grow the keys on
    /// the wire: flows that never stamp them (analyze, synth) keep writing
    /// byte-identical state files.
    #[test]
    fn none_cosim_fields_stay_off_the_wire() {
        let port: Port = serde_json::from_str(
            r#"{"cat": "mmap", "name": "gmem", "type": "int*", "width": 512}"#,
        )
        .expect("parse legacy port");
        let json = serde_json::to_string(&port).expect("serialize");
        assert!(!json.contains("stream_depth"), "got {json}");
        assert!(!json.contains("mmap_addr_width"), "got {json}");
    }

    /// Ports stamped with cosim metadata survive a full JSON round trip, in
    /// field order, so the archive copy `tapa pack` writes re-reads exactly.
    #[test]
    fn cosim_fields_round_trip() {
        let json = r#"{"cat": "mmap", "name": "gmem", "type": "int*", "width": 512, "mmap_addr_width": 64}"#;
        let port: Port = serde_json::from_str(json).expect("parse stamped port");
        assert_eq!(port.mmap_addr_width, Some(64));
        assert_eq!(port.stream_depth, None);
        let written = serde_json::to_string(&port).expect("serialize");
        let compact: serde_json::Value = serde_json::from_str(json).expect("compact form");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&written).expect("reparse written"),
            compact,
            "stamped port must round-trip verbatim",
        );

        let json =
            r#"{"cat": "ostream", "name": "qc", "type": "int", "width": 32, "stream_depth": 16}"#;
        let port: Port = serde_json::from_str(json).expect("parse stamped port");
        assert_eq!(port.stream_depth, Some(16));
        let written = serde_json::to_string(&port).expect("serialize");
        let compact: serde_json::Value = serde_json::from_str(json).expect("compact form");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&written).expect("reparse written"),
            compact,
            "stamped port must round-trip verbatim",
        );
    }

    #[test]
    fn sanitize_array_name_collapses_brackets() {
        assert_eq!(sanitize_array_name("foo[3]"), "foo_3");
        assert_eq!(sanitize_array_name("foo[3]_bar"), "foo_3_bar");
        assert_eq!(sanitize_array_name("foo"), "foo");
    }

    /// Only a well-formed `name[idx]` collapses; anything else is passed
    /// through untouched rather than mangled.
    #[test]
    fn sanitize_array_name_passes_through_non_arrays() {
        for name in ["foo[bar]", "foo[]", "[0]", "foo[0", "foo[0][1]"] {
            assert_eq!(
                sanitize_array_name(name),
                name,
                "{name} is not a well-formed array name",
            );
        }
    }

    #[test]
    fn sanitize_identifier_name_replaces_invalid_characters() {
        assert_eq!(sanitize_identifier_name("Module1Func#1"), "Module1Func_1");
        assert_eq!(sanitize_identifier_name("foo[3]"), "foo_3");
        assert_eq!(sanitize_identifier_name("1foo"), "_1foo");
    }

    /// One half of the cross-language naming contract: tapacc spells the
    /// C++ names (checked by `tapacc/codegen/conventions_test.cpp`
    /// against this very fixture), and this crate owns their projection
    /// to RTL identifiers. Neither spelling can drift without editing
    /// the shared file, and a production either side does not recognize
    /// fails that side's test.
    #[test]
    fn naming_fixture_projection_agrees() {
        let fixture = include_str!("../testdata/naming_conventions.tsv");
        let mut productions = 0;
        for line in fixture.lines() {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let fields: Vec<&str> = line.split('\t').collect();
            productions += 1;
            match fields[0] {
                "offset_name" => {
                    let [_, base, expected] = fields[..] else {
                        panic!("malformed offset_name line: {line}");
                    };
                    assert_eq!(format!("{base}_offset"), expected, "line: {line}");
                }
                "array_channel" => {
                    let [_, base, index, cpp, rtl, elem_offset] = fields[..] else {
                        panic!("malformed array_channel line: {line}");
                    };
                    assert_eq!(format!("{base}[{index}]"), cpp, "line: {line}");
                    assert_eq!(sanitize_array_name(cpp), rtl, "line: {line}");
                    assert_eq!(sanitize_identifier_name(cpp), rtl, "line: {line}");
                    assert_eq!(format!("{rtl}_offset"), elem_offset, "line: {line}");
                }
                // C++-side spellings with no projection in this crate,
                // and the RTL probe order, which `tapa-codegen`'s
                // child-instance tests and `frt-cosim`'s testbench
                // tests pin against this same fixture.
                "fifo_var" | "peek_var" | "mangled_prefix" | "direct_offset_port" => {}
                other => panic!("unknown production {other:?} in fixture: {line}"),
            }
        }
        assert!(productions >= 8, "fixture lost productions: {productions}");
    }
}
