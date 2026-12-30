//! SLASH system map shared by the linker and VRT.

use serde::{de::Error as _, Deserialize, Deserializer, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use strum::{AsRefStr, EnumString};

/// One SLASH kernel and its validated control-register layout.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SystemMap {
    #[serde(deserialize_with = "platform")]
    pub platform: Platform,
    #[serde(default, rename = "ShellType")]
    pub shell: ShellType,
    #[serde(rename = "ClockFrequency", deserialize_with = "clock")]
    pub clock_hz: u64,
    pub kernel: Kernel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, EnumString, strum::Display)]
pub enum Platform {
    Hardware,
    Simulation,
    Emulation,
}

/// A built-in V80 shell, its VBIN identity and its required-shell byte in vrtd.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq, AsRefStr, EnumString,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[repr(u8)]
pub enum ShellType {
    #[default]
    Service = 1,
    Compute = 2,
}

impl ShellType {
    pub const ALL: [Self; 2] = [Self::Service, Self::Compute];
    pub const PART_NUM: &'static str = "xcv80-lsva4737-2MHP-e-S";
    pub const HBM_PORTS: u32 = 64;
    /// 300 MHz, measured with `VecAdd` on V80 in Vivado 2025.2.
    pub const DEFAULT_CLOCK_PERIOD: crate::ClockPeriod = crate::ClockPeriod::from_picoseconds(3330);

    /// The built-in synthesis platform for this shell.
    pub const fn platform_name(self) -> &'static str {
        match self {
            Self::Service => "slash_v80_service",
            Self::Compute => "slash_v80_compute",
        }
    }

    #[must_use]
    pub fn from_platform(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|s| s.platform_name() == name)
    }

    pub const fn ddr_ports(self) -> u32 {
        match self {
            Self::Service => 4,
            Self::Compute => 12,
        }
    }
}

fn platform<'de, D: Deserializer<'de>>(de: D) -> Result<Platform, D::Error> {
    let value = Cow::<'de, str>::deserialize(de)?;
    let name = value.trim();
    name.parse()
        .map_err(|_| D::Error::custom(format!("unknown VBIN platform `{name}`")))
}

/// Unsigned system-map values can be decimal or hexadecimal.
fn number(text: &str, field: &str) -> Result<u64, String> {
    let text = text.trim();
    text.strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .map_or_else(|| text.parse(), |hex| u64::from_str_radix(hex, 16))
        .map_err(|error| format!("invalid {field} value `{text}`: {error}"))
}

fn clock<'de, D: Deserializer<'de>>(de: D) -> Result<u64, D::Error> {
    let raw = Cow::<'de, str>::deserialize(de)?;
    match number(&raw, "ClockFrequency").map_err(D::Error::custom)? {
        0 => Err(D::Error::custom("ClockFrequency must be positive")),
        hz => Ok(hz),
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum ArgKind {
    /// Register value once the host has bound the scalar.
    Scalar(Option<u64>),
    /// Resolved memory destination and binding slot, in argument ID order.
    Buffer(MemoryTarget, usize),
    /// Unresolved AXI port, possibly absent. Fail only if the host binds it.
    UnconnectedBuffer(String),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MemoryTarget {
    Ddr,
    Hbm(u8),
    /// SLASH's allocator-selected HBM target (`HBM`, `HBM_VNOC`, or `MEM`).
    HbmVnoc,
}

#[derive(Debug, Eq, PartialEq)]
pub struct Arg {
    pub index: u32,
    pub name: String,
    pub kind: ArgKind,
    /// Absolute address of the first 32-bit word.
    pub address: u64,
    pub bits: u32,
    pub writable: bool,
}

/// Arguments are ordered by index. Buffer slots follow that order,
/// skipping scalar arguments and disconnected AXI ports.
#[derive(Debug, Deserialize)]
#[serde(try_from = "RawKernel<'de>")]
pub struct Kernel {
    pub name: String,
    pub base_address: u64,
    pub args: Box<[Arg]>,
    pub buffer_count: usize,
}

impl Kernel {
    /// START and every writable argument word must be distinct, both in
    /// the system map and after the board maps addresses into BAR0.
    pub fn validate_registers<T: Ord>(
        &self,
        locate: impl Fn(u64) -> Result<T, String>,
    ) -> Result<(), String> {
        let mut used = BTreeSet::from([locate(self.base_address)?]);
        for arg in self.args.iter().filter(|arg| arg.writable) {
            for word in 0..arg.bits.div_ceil(32) {
                let address = arg
                    .address
                    .checked_add(u64::from(word) * 4)
                    .ok_or("kernel register address overflow")?;
                if !used.insert(locate(address)?) {
                    return Err(format!(
                        "argument {} (`{}`) overlaps another writable register at {address:#x}",
                        arg.index, arg.name
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Borrow temporary XML values. Keep argument names and ports for binding.
#[derive(Deserialize)]
struct RawKernel<'a> {
    #[serde(rename = "Name", borrow)]
    name: Cow<'a, str>,
    #[serde(rename = "BaseAddress", borrow)]
    base_address: Cow<'a, str>,
    #[serde(rename = "functional_args", default, borrow)]
    args: RawArgs<'a>,
    #[serde(rename = "connection", default, borrow)]
    connections: Vec<RawConnection<'a>>,
}

#[derive(Default, Deserialize)]
struct RawArgs<'a> {
    #[serde(rename = "arg", default, borrow)]
    entries: Vec<RawArg<'a>>,
}

#[derive(Deserialize)]
struct RawArg<'a> {
    #[serde(rename = "@idx", borrow)]
    index: Cow<'a, str>,
    #[serde(rename = "@name")]
    name: String,
    #[serde(rename = "@type", borrow)]
    kind: Cow<'a, str>,
    #[serde(rename = "@offset", borrow)]
    offset: Cow<'a, str>,
    #[serde(rename = "@range", default, borrow)]
    range: Cow<'a, str>,
    #[serde(rename = "@w", default, borrow)]
    writable: Cow<'a, str>,
    #[serde(rename = "@port", default, borrow)]
    port: Cow<'a, str>,
}

#[derive(Deserialize)]
struct RawConnection<'a> {
    #[serde(rename = "@port", borrow)]
    port: Cow<'a, str>,
    #[serde(rename = "@target", borrow)]
    target: Cow<'a, str>,
}

impl TryFrom<RawKernel<'_>> for Kernel {
    type Error = String;
    fn try_from(raw_kernel: RawKernel<'_>) -> Result<Self, String> {
        let name = raw_kernel.name.trim().to_owned();
        if name.is_empty() {
            return Err("system_map.xml has an empty kernel name".to_owned());
        }
        let base_address = number(&raw_kernel.base_address, "Kernel BaseAddress")?;
        if !base_address.is_multiple_of(4) {
            return Err(format!(
                "kernel `{name}` base address {base_address:#x} is not 32-bit aligned"
            ));
        }
        let mut args = raw_kernel
            .args
            .entries
            .into_iter()
            .map(|arg| parse_arg(arg, base_address))
            .collect::<Result<Box<[_]>, String>>()?;
        args.sort_unstable_by_key(|arg| arg.index);
        if let Some([a, _]) = args.array_windows().find(|[a, b]| a.index == b.index) {
            return Err(format!(
                "kernel `{name}` has duplicate argument index {}",
                a.index
            ));
        }
        let mut connections = BTreeMap::new();
        for RawConnection { port, target } in &raw_kernel.connections {
            let target = parse_memory_target(target)?;
            if connections.insert(port.as_ref(), target).is_some() {
                return Err(format!(
                    "kernel `{name}` has duplicate connection for port `{port}`"
                ));
            }
        }
        let mut buffer_count = 0;
        for arg in &mut args {
            if let ArgKind::UnconnectedBuffer(port) = &arg.kind {
                if let Some(&target) = connections.get(port.as_str()).filter(|_| !port.is_empty()) {
                    arg.kind = ArgKind::Buffer(target, buffer_count);
                    buffer_count += 1;
                }
            }
        }
        let kernel = Self {
            name,
            base_address,
            args,
            buffer_count,
        };
        kernel.validate_registers(Ok)?;
        Ok(kernel)
    }
}

fn parse_arg(raw: RawArg<'_>, base: u64) -> Result<Arg, String> {
    let index = parse_u32(&raw.index, "argument idx")?;
    let kind = match raw.kind.trim() {
        "scalar" => ArgKind::Scalar(None),
        "buffer" => ArgKind::UnconnectedBuffer(raw.port.trim().to_owned()),
        other => {
            return Err(format!("argument {index} has unsupported type `{other}`"));
        }
    };
    let offset = parse_u32(&raw.offset, "argument offset")?;
    if !offset.is_multiple_of(4) {
        return Err(format!(
            "argument {index} offset {offset:#x} is not 32-bit aligned"
        ));
    }
    let bits = match parse_u32_or_zero(&raw.range, "argument range")? {
        0 => 32,
        bits @ 1..=64 => bits,
        bits => {
            return Err(format!(
                "argument {index} is {bits} bits wide; VRT supports at most 64"
            ))
        }
    };
    // Both the relative offset and the last absolute word have to fit
    // before either backend can start issuing register writes.
    let last = offset
        .checked_add(if bits > 32 { 4 } else { 0 })
        .ok_or("register offset overflow")?;
    base.checked_add(u64::from(last))
        .ok_or("kernel register address overflow")?;
    Ok(Arg {
        index,
        name: raw.name,
        kind,
        address: base + u64::from(offset),
        bits,
        writable: parse_u32_or_zero(&raw.writable, "argument w")? != 0,
    })
}

fn parse_memory_target(target: &str) -> Result<MemoryTarget, String> {
    let target = target.trim();
    if matches!(target, "MEM" | "HBM" | "HBM_VNOC") {
        return Ok(MemoryTarget::HbmVnoc);
    }
    if let Some(bank) = target.strip_prefix("HBM") {
        return bank
            .parse::<u8>()
            .ok()
            .filter(|bank| *bank <= 63)
            .map(MemoryTarget::Hbm)
            .ok_or_else(|| format!("invalid HBM memory target `{target}`"));
    }
    if target.strip_prefix("DDR").is_some_and(|bank| {
        bank.bytes().all(|digit| digit.is_ascii_digit()) && bank.parse::<u32>().is_ok()
    }) {
        return Ok(MemoryTarget::Ddr);
    }
    Err(format!("unsupported memory target `{target}`"))
}

fn parse_u32(text: &str, field: &str) -> Result<u32, String> {
    let value = number(text, field)?;
    u32::try_from(value).map_err(|error| format!("invalid {field} value `{text}`: {error}"))
}

fn parse_u32_or_zero(text: &str, field: &str) -> Result<u32, String> {
    if text.trim().is_empty() {
        return Ok(0);
    }
    parse_u32(text, field)
}

#[cfg(test)]
mod tests {
    use super::{parse_memory_target, MemoryTarget};

    #[test]
    fn ddr_targets_need_a_decimal_bank() {
        for target in ["DDR0", "DDR10", "DDR11"] {
            assert_eq!(
                parse_memory_target(target).expect(target),
                MemoryTarget::Ddr
            );
        }
        for target in ["DDR", "DDRx", "DDR1x"] {
            assert!(parse_memory_target(target).is_err(), "{target}");
        }
    }
}
