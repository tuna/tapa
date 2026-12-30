//! Port and category types.

use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::str::FromStr;
use strum::{EnumString, IntoStaticStr};

use crate::error::WireText;

/// Physical FIFO groups for a stream lane in an HLS module.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HlsFifo {
    pub primary: String,
    pub peek: String,
    pub writes: bool,
}

impl HlsFifo {
    /// A repeated input group supplies the primary pins once. An output's
    /// extra input has no suffix, so the same stem still names a distinct pin.
    #[must_use]
    pub fn pin_group(&self, peek: bool) -> Option<&str> {
        if peek {
            (self.writes || self.peek != self.primary).then_some(self.peek.as_str())
        } else {
            Some(&self.primary)
        }
    }
}

/// Per-lane bindings supplied by synthesis. Keys are source names inside
/// the compiler and kernel argument names at the simulation boundary.
pub type HlsFifos = std::collections::BTreeMap<String, HlsFifo>;

/// Input pins reported by HLS for the arguments of one synthesized leaf.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct HlsLeafPorts {
    /// Logical scalar to its physical input.
    pub scalars: std::collections::BTreeMap<String, String>,
    /// Logical direct memory to its physical AXI master and address input.
    pub memories: std::collections::BTreeMap<String, (String, String)>,
    /// Physical async input to its unaliased member name.
    pub async_inputs: std::collections::BTreeMap<String, String>,
}

/// Companion to the top-level Verilog module in an HLS package.
pub const FIFO_BINDINGS_EXTENSION: &str = "tapa-fifos.json";

/// Round up to a power of two within the platform's 32 to 1024-bit
/// master widths. An active HLS interface supplies its own beat width.
#[must_use]
pub fn platform_axi_width(bits: u32) -> u32 {
    bits.clamp(u32::BITS, MAX_AXI_BEAT_BITS).next_power_of_two()
}

// AxSIZE is the base-two logarithm of the byte count in three bits.
pub(crate) const MAX_AXI_BEAT_BITS: u32 = 128 * u8::BITS;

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

/// True for a letter or underscore followed by letters, digits or underscores,
/// all ASCII. Escaped names, Verilog `$` and array indices are separate syntax.
#[must_use]
pub fn is_ascii_identifier(name: &str) -> bool {
    identifier_fragment(name, false)
}

fn identifier_fragment(name: &str, continuation: bool) -> bool {
    (continuation || name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_'))
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The frontend spells an array channel as `identifier[digits]`. RTL
/// projections may add a suffix and preserve the index's original digits.
pub(crate) fn array_channel(name: &str) -> Option<(&str, &str, &str)> {
    channel_fragment(name, false)
}

// A fragment appended to an identifier may start with a digit or a subscript.
fn channel_fragment(name: &str, continuation: bool) -> Option<(&str, &str, &str)> {
    let (base, index, suffix) = array_parts(name)?;
    (identifier_fragment(base, continuation)
        && !index.is_empty()
        && index.bytes().all(|b| b.is_ascii_digit())
        && (suffix.is_empty() || is_ascii_identifier(suffix)))
    .then_some((base, index, suffix))
}

fn array_fragments(name: &str, continuation: bool) -> Option<[&str; 4]> {
    let (base, index, suffix) = channel_fragment(name, continuation)?;
    Some([base, "_", index, suffix])
}

/// Collapse `name[idx]` into `name_idx` at the RTL boundary shared by
/// codegen, packaging and cosimulation. The graph retains the brackets
/// to identify the logical argument of each channel.
#[must_use]
pub fn sanitize_array_name(name: &str) -> String {
    rtl_array_name(name).into_owned()
}

/// The spelling from [`sanitize_array_name`], borrowing every name that
/// does not need a channel subscript rewritten.
#[must_use]
pub fn rtl_array_name(name: &str) -> Cow<'_, str> {
    array_fragments(name, false).map_or(Cow::Borrowed(name), |parts| Cow::Owned(parts.concat()))
}

/// Reuse one buffer for transient storage lookup and suffixed cells.
pub(crate) fn write_array_name(dst: &mut String, name: &str) {
    dst.clear();
    match array_fragments(name, false) {
        Some(parts) => dst.extend(parts),
        None => dst.push_str(name),
    }
}

/// Compare a physical pin with the spelling of a logical stream lane
/// without allocating a temporary string for every lane.
pub(crate) fn matches_array_name(name: &str, pin: &str) -> bool {
    let Some(parts) = array_fragments(name, false) else {
        return name == pin;
    };
    parts.into_iter().try_fold(pin, str::strip_prefix) == Some("")
}

/// Return a private prefix disjoint from every existing name. Each
/// generated name must start with this prefix and have a nonempty suffix.
#[must_use]
pub fn private_prefix(stem: &str, names: impl Iterator<Item = impl AsRef<str>>) -> String {
    private_prefix_with(stem, '_', names).into_owned()
}

/// As [`private_prefix`], with an explicit padding character for languages
/// that reserve double underscores.
#[must_use]
pub fn private_prefix_with(
    stem: &str,
    fill: char,
    names: impl Iterator<Item = impl AsRef<str>>,
) -> Cow<'_, str> {
    let mut padding = 0;
    for name in names {
        if let Some(tail) = name.as_ref().strip_prefix(stem) {
            padding = padding.max(1 + tail.chars().take_while(|&c| c == fill).count());
        }
    }
    let mut prefix = Cow::Borrowed(stem);
    if padding > 0 {
        prefix.to_mut().extend(std::iter::repeat_n(fill, padding));
    }
    prefix
}

/// Convert a frontend name into a plain Verilog identifier.
///
/// Array channels keep their established `foo[3]` to `foo_3` spelling;
/// remaining characters that Verilog identifiers cannot contain become `_`.
#[must_use]
pub fn sanitize_identifier_name(name: &str) -> String {
    rtl_identifier(name).into_owned()
}

/// The same spelling as [`sanitize_identifier_name`], borrowing plain names.
#[must_use]
pub fn rtl_identifier(name: &str) -> Cow<'_, str> {
    if !name.starts_with(|ch: char| ch.is_ascii_digit()) && name.chars().all(identifier_char) {
        return Cow::Borrowed(name);
    }
    let mut out = String::new();
    IdentifierPrefix::default().append(&mut out, name);
    Cow::Owned(out)
}

fn identifier_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '_' | '$')
}

/// End of a sanitized scope. Only `$` in the prefix would prevent a
/// subscript in a later component from naming an RTL array channel.
#[derive(Clone, Copy, Default)]
pub(crate) struct IdentifierPrefix {
    end: usize,
    dollar: bool,
}

impl IdentifierPrefix {
    pub fn append(self, out: &mut String, name: &str) -> Self {
        out.truncate(self.end);
        if !out.is_empty() {
            out.push('_');
        }
        let dollar = self.dollar || name.contains('$');
        out.reserve(name.len());
        if let Some(parts) = array_fragments(name, self.end != 0).filter(|_| !dollar) {
            out.extend(parts);
        } else {
            for ch in name.chars() {
                if out.is_empty() && ch.is_ascii_digit() {
                    out.push('_');
                }
                out.push(if identifier_char(ch) { ch } else { '_' });
            }
        }
        Self {
            end: out.len(),
            dollar,
        }
    }
}

/// Argument / port category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, IntoStaticStr, EnumString, Serialize)]
#[strum(serialize_all = "snake_case")]
#[serde(into = "&'static str")]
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
        self == port || port.stream_element() == Some(self)
    }

    /// Category of a single lane of a stream array.
    pub(crate) const fn stream_element(self) -> Option<Self> {
        use ArgCategory::{
            AsyncMmap, Iframes, Istream, Istreams, Mmap, Oframes, Ostream, Ostreams, Scalar,
        };
        match self {
            Istreams => Some(Istream),
            Ostreams => Some(Ostream),
            Istream | Ostream | Iframes | Oframes | Scalar | Mmap | AsyncMmap => None,
        }
    }

    /// Forwarded streams keep their direction across array and frame views.
    /// An upper memory port can supply a plain or asynchronous view.
    pub(crate) fn matches_parent_port(self, port: Self) -> bool {
        self == port
            || (self.is_input_stream() && port.is_input_stream())
            || (self.is_output_stream() && port.is_output_stream())
            || (self.is_mmap_like() && port.is_mmap_like())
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

    /// An `async_mmap` bridge transfers one element per beat. Check a
    /// declared or inherited element width, independent of the bus that
    /// HLS may choose for a plain `mmap` of the same type.
    pub fn check_async_mmap_width(self, task: &str, port: &str, width: u32) -> Result<(), String> {
        if self != Self::AsyncMmap {
            return Ok(());
        }
        let guidance = if width > MAX_AXI_BEAT_BITS {
            "split the element into smaller values".to_string()
        } else if width < u8::BITS || !width.is_power_of_two() {
            let padded = width.max(u8::BITS).next_power_of_two();
            format!("pad the element type to {padded} bits")
        } else {
            return Ok(());
        };
        Err(format!(
            "async_mmap port `{port}` of task `{task}` has {width}-bit elements. \
             Each element must fill one AXI beat (a power of two from 8 to \
             {MAX_AXI_BEAT_BITS} bits). To fit, {guidance}"
        ))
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
    /// Channel count for hierarchical memories and stream arrays.
    /// Required for `istreams` and `ostreams`, even for one lane.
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
    pub aie_movers: Option<Box<AieMovers>>,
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
    pub reads: Option<Box<str>>,
    /// Serves the port's writes, when the body names `write_addr`,
    /// `write_data` or `write_resp`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writes: Option<Box<str>>,
}

impl AieMovers {
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.reads.iter().chain(&self.writes).map(AsRef::as_ref)
    }
}

impl Port {
    pub(crate) fn check_channels(&self) -> Result<(), (&'static str, String)> {
        use ArgCategory::{Istreams, Mmap, Ostreams};
        let (field, message) = match (self.cat, self.chan_count, self.chan_size) {
            (Mmap, count, size) => match crate::memory::channel_error(count, size) {
                None => return Ok(()),
                Some(error) => error,
            },
            (Istreams | Ostreams, None, _) => {
                return Err((
                    "chan_count",
                    format!(
                        "stream array `{}` requires an explicit `chan_count`",
                        self.name
                    ),
                ))
            }
            (Istreams | Ostreams, _, None) | (_, None, None) => return Ok(()),
            (_, _, Some(_)) => ("chan_size", "only an hmap has a channel size"),
            _ => (
                "chan_count",
                "only a stream array or hmap has a channel count",
            ),
        };
        Err((field, format!("{message} for argument `{}`", self.name)))
    }

    pub(crate) fn stream_channels(&self) -> Option<u32> {
        self.cat.stream_element().and(self.chan_count)
    }

    /// Formal names in the same order as the host binds each stream channel.
    pub fn stream_names(&self) -> impl Iterator<Item = Cow<'_, str>> {
        let count = self.stream_channels();
        (0..count.unwrap_or(1)).map(move |i| match count {
            None => Cow::Borrowed(self.name.as_str()),
            Some(_) => Cow::Owned(self.indexed_stream(i)),
        })
    }

    pub(crate) fn indexed_stream(&self, lane: u32) -> String {
        format!("{}[{lane}]", self.name)
    }

    /// Whether this parameter contributes memory or ring address controls.
    #[must_use]
    pub const fn has_base_address(&self) -> bool {
        self.cat.is_mmap_like() || self.ring.is_some()
    }

    /// Number of user arguments on every target, before ring registers.
    #[must_use]
    pub fn kernel_arg_count(&self) -> u32 {
        self.chan_count.unwrap_or(1)
    }

    /// Yield kernel argument names on demand in declaration order, before RTL overrides.
    ///
    /// Arrays and hmaps contribute one numbered argument per channel.
    /// Single HLS streams bind to `ap_fifo` names ending in `_s`.
    pub fn kernel_arg_names(
        &self,
        target: crate::Target,
    ) -> impl ExactSizeIterator<Item = String> + DoubleEndedIterator {
        static DIRECT: ControlNames = ControlNames {
            declared: BTreeMap::new(),
            aliases: BTreeMap::new(),
            shell_bases: BTreeMap::new(),
        };
        DIRECT.kernel_arg_names(self, target)
    }
}

/// Declarations that occupy a kernel argument, in host binding order.
/// An empty array has no pins, metadata requirements or reserved names.
pub fn kernel_ports(ports: &[Port]) -> impl Iterator<Item = &Port> + Clone {
    ports.iter().filter(|p| p.kernel_arg_count() != 0)
}

/// Upper PL memory interfaces and controls. Mirrors `tapacc`'s `ProjectPorts`.
#[derive(Default)]
pub struct ControlNames<'a> {
    // True when only AXIS names must avoid this base. The HLS shell
    // sees no lifted PLIOs, array bases expanded to AXIS lanes or addresses.
    declared: BTreeMap<Cow<'a, str>, bool>,
    aliases: BTreeMap<&'a str, String>,
    // Final bus to HLS prefix length when a lifted PLIO displaces that alias.
    shell_bases: BTreeMap<String, usize>,
}

impl<'a> ControlNames<'a> {
    /// Names of scalar and stream parameters left in the shell.
    pub fn new(names: impl IntoIterator<Item = &'a str>) -> Self {
        Self {
            declared: names.into_iter().map(|n| (n.into(), false)).collect(),
            ..Self::default()
        }
    }

    /// Preserve numbered lanes. If a direct address would use the same
    /// spelling, escape it past every declared parameter, in either order.
    /// Vitis and SLASH kernels expand stream arrays before allocating
    /// controls. Direct HLS interfaces keep the source array parameter.
    #[must_use]
    pub fn of_ports(ports: &'a [Port], target: crate::Target) -> Self {
        let mut names = Self::default();
        let plio = |p: &Port| target == crate::Target::XilinxVitis && p.aie_plio.is_some();
        // A counted port contributes lanes below its whole declared name.
        let group = |p: &'a Port| match array_channel(&p.name) {
            Some((base, i, "")) if p.chan_count.is_none() => (base, Some(i)),
            _ => (p.name.as_str(), None),
        };
        // Only a direct name ending in _<index> can conflict. Index the
        // declarations on demand, without expanding even a single hmap.
        let declarations = std::cell::LazyCell::new(|| {
            let mut stems = BTreeMap::new();
            let mut lanes = BTreeSet::new();
            for p in kernel_ports(ports) {
                let count = p.chan_count.filter(|_| p.has_base_address()).unwrap_or(0);
                let (stem, lane) = group(p);
                if let Some(i) = lane.filter(|_| p.has_base_address()) {
                    lanes.insert((stem, i));
                }
                if count > 0 || stem.ends_with("_tapa") {
                    let (channels, lifted) = stems.entry(rtl_array_name(stem)).or_insert((0, true));
                    *channels = count.max(*channels);
                    *lifted &= plio(p);
                }
            }
            (stems, lanes)
        });
        let mut axis = false;
        for p in kernel_ports(ports) {
            if !p.has_base_address() {
                let expanded = target != crate::Target::XilinxHls && p.chan_count.is_some();
                let declared = names.declared.entry(rtl_array_name(&p.name));
                *declared.or_insert(true) &= expanded || plio(p);
                axis |= expanded;
                continue;
            }
            if p.chan_count.is_some() {
                continue;
            }
            let name = p.name.as_str();
            let Some((base, i)) = name.rsplit_once('_') else {
                continue;
            };
            let Some(index) = channel_index(i) else {
                continue;
            };
            let (stems, lanes) = &*declarations;
            let base: &str = &rtl_array_name(base);
            if !lanes.contains(&(base, i))
                && index >= stems.get(base).map_or(0, |&(count, _)| count)
            {
                continue;
            }
            let mut alias = format!("{base}_{i}_tapa");
            let mut shell = None;
            while let Some(&(_, lifted)) = stems.get(alias.as_str()) {
                if lifted {
                    shell.get_or_insert(alias.len());
                }
                alias.push_str("_tapa");
            }
            if let Some(base) = shell {
                names.shell_bases.insert(alias.clone(), base);
            }
            names.aliases.insert(name, alias);
        }
        if axis {
            for port in kernel_ports(ports).filter(|p| p.has_base_address()) {
                let (stem, _) = group(port);
                names.declared.entry(rtl_array_name(stem)).or_insert(true);
            }
        }
        names
    }

    /// Keep just the escaped direct addresses when releasing the source graph.
    #[must_use]
    pub fn into_memory_aliases(self) -> BTreeMap<String, String> {
        self.aliases
            .into_iter()
            .map(|(source, alias)| (source.to_owned(), alias))
            .collect()
    }

    /// Physical bus base of one source address, before any platform overrides.
    #[must_use]
    pub fn memory<'p>(&'p self, source: &'p str) -> Cow<'p, str> {
        self.aliases
            .get(source)
            .map_or_else(|| rtl_array_name(source), |s| Cow::Borrowed(s))
    }

    /// Alternate AXIS lane name when a parameter already uses this spelling.
    #[must_use]
    pub fn axis_alias(&self, lane: &str) -> Option<String> {
        self.declared
            .contains_key(lane)
            .then(|| self.resolve(format!("{lane}_tapa"), true))
    }

    /// Kernel names after resolving physical aliases, in host binding order.
    pub fn kernel_arg_names(
        &self,
        port: &Port,
        target: crate::Target,
    ) -> impl ExactSizeIterator<Item = String> + DoubleEndedIterator + '_ {
        let mut base = self.memory(&port.name).into_owned();
        let hls = target == crate::Target::XilinxHls;
        if hls && port.cat.is_single_stream() {
            base.push_str("_s");
        }
        let axis = !hls && !port.has_base_address() && port.stream_channels().is_some();
        let channels = port.chan_count;
        (0..port.kernel_arg_count()).map(move |i| match channels {
            None => std::mem::take(&mut base),
            Some(_) if axis => self.resolve(format!("{base}_{i}"), true),
            Some(_) => format!("{base}_{i}"),
        })
    }

    // No natural control name ends in _tapa. A lookup never needs to
    // enumerate unrelated memory channels, even for a sparse hmap.
    fn resolve(&self, mut name: String, axis: bool) -> String {
        while self
            .declared
            .get(name.as_str())
            .is_some_and(|&expanded| axis || !expanded)
        {
            name.push_str("_tapa");
        }
        name
    }

    fn shell_base<'b>(&'b self, bus: &'b str) -> &'b str {
        self.shell_bases.get(bus).map_or(bus, |&n| &bus[..n])
    }

    /// Address of one memory or ring lane, given its RTL base name.
    #[must_use]
    pub fn offset(&self, base: &str) -> String {
        self.resolve(format!("{}_offset", self.shell_base(base)), false)
    }

    /// Extra registers of an expanded ring lane, in host ABI order.
    #[must_use]
    pub fn ring_registers(&self, port: &str) -> [crate::RingRegister; 3] {
        crate::ring_registers(self.shell_base(&self.memory(port))).map(|mut register| {
            register.name = self.resolve(register.name, false);
            register
        })
    }
}

/// Number of kernel arguments before any synthesized RTL overrides.
/// Check the whole span of every port before expanding a single channel.
/// A Vitis ring's registers follow all user arguments.
///
/// # Errors
/// Each port must declare its channel dimensions. Each argument ID must
/// fit in 32 bits. The count can reach 2^32.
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
        port.check_channels().map_err(|(_, message)| message)?;
        append(&port.name, port.kernel_arg_count())?;
    }
    if target == crate::Target::XilinxVitis {
        for port in ports.iter().filter(|p| p.ring.is_some()) {
            for register in crate::ring_registers(&port.name) {
                append(&register.name, port.kernel_arg_count())?;
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_categories_keep_their_wire_spelling_and_direction() {
        use ArgCategory::{
            AsyncMmap, Iframes, Istream, Istreams, Mmap, Oframes, Ostream, Ostreams, Scalar,
        };

        for (wire, category, family) in [
            ("istream", Istream, Istream),
            ("istreams", Istreams, Istream),
            ("iframes", Iframes, Istream),
            ("ostream", Ostream, Ostream),
            ("ostreams", Ostreams, Ostream),
            ("oframes", Oframes, Ostream),
            ("scalar", Scalar, Scalar),
            ("mmap", Mmap, Mmap),
            ("async_mmap", AsyncMmap, Mmap),
        ] {
            assert_eq!(category.as_str(), wire);
            crate::fixtures::check_label(wire, &category);
            assert_eq!(category.is_input_stream(), family == Istream, "{wire}");
            assert_eq!(category.is_output_stream(), family == Ostream, "{wire}");
            assert_eq!(
                category.is_stream(),
                matches!(family, Istream | Ostream),
                "{wire}"
            );
            assert_eq!(category.is_scalar(), family == Scalar, "{wire}");
            assert_eq!(category.is_mmap_like(), family == Mmap, "{wire}");
            assert_eq!(category.is_frames(), wire.ends_with("frames"), "{wire}");
        }
    }

    #[test]
    fn invalid_category_rejected() {
        let result = serde_json::from_str::<ArgCategory>(r#""nonexistent""#);
        assert!(result.is_err(), "unknown category must be rejected");
    }

    /// Before packaging both fields can be absent. A stamped port
    /// preserves its metadata and field order when packaged for cosimulation.
    #[test]
    fn cosim_fields_round_trip() {
        for (json, (cat, width), (depth, address_width)) in [
            (
                r#"{"cat":"istream","name":"qc","type":"int","width":32}"#,
                (ArgCategory::Istream, 32),
                (None, None),
            ),
            (
                r#"{"cat":"mmap","name":"gmem","type":"int*","width":512}"#,
                (ArgCategory::Mmap, 512),
                (None, None),
            ),
            (
                r#"{"cat":"mmap","name":"gmem","type":"int*","width":512,"mmap_addr_width":64}"#,
                (ArgCategory::Mmap, 512),
                (None, Some(64)),
            ),
            (
                r#"{"cat":"ostream","name":"qc","type":"int","width":32,"stream_depth":16}"#,
                (ArgCategory::Ostream, 32),
                (Some(16), None),
            ),
        ] {
            let port: Port = serde_json::from_str(json).expect("parse port");
            assert_eq!((port.cat, port.width), (cat, width), "{json}");
            assert_eq!(port.stream_depth, depth, "{json}");
            assert_eq!(port.mmap_addr_width, address_width, "{json}");
            assert_eq!(serde_json::to_string(&port).unwrap(), json);
        }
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
