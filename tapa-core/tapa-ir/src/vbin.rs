//! SLASH system map shared by the linker and VRT.

use serde::{de::Error as _, Deserialize, Deserializer};
use std::borrow::Cow;

/// A SLASH system map describes one kernel. VRT decodes its registers
/// and memory connections. The linker needs only the top-level fields.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub struct SystemMap<K> {
    #[serde(deserialize_with = "platform")]
    pub platform: Platform,
    #[serde(default, rename = "ShellType")]
    pub shell: ShellType,
    #[serde(rename = "ClockFrequency", deserialize_with = "clock")]
    pub clock_hz: u64,
    pub kernel: K,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, strum::EnumString, strum::Display)]
pub enum Platform {
    Hardware,
    Simulation,
    Emulation,
}

/// Shell identity in the VBIN and the required-shell wire value in vrtd.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, strum::AsRefStr)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[repr(u8)]
pub enum ShellType {
    #[default]
    Service = 1,
    Compute = 2,
}

fn platform<'de, D: Deserializer<'de>>(de: D) -> Result<Platform, D::Error> {
    let value = Cow::<'de, str>::deserialize(de)?;
    let name = value.trim();
    name.parse()
        .map_err(|_| D::Error::custom(format!("unknown VBIN platform `{name}`")))
}

/// Unsigned system-map values can be decimal or hexadecimal.
pub fn number(text: &str, field: &str) -> Result<u64, String> {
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
