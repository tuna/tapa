//! Validated geometry of an mmap after parent and child metadata are merged.

use crate::{ArgCategory, Port, PortBinding};

/// Memory geometry in host elements, independent of AXI transfer widths.
///
/// A plain mmap has no channel shape. An hmap has a nonzero channel count
/// and a power-of-two byte size per channel, including single-channel hmaps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryGeometry {
    data_width: u32,
    channels: Option<(u32, u32)>,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct MemoryGeometryError(String);

/// Both dimensions belong to one declaration. Byte layout is a separate
/// synthesis check, after the element width is known.
pub(crate) fn channel_error(
    count: Option<u32>,
    size: Option<u32>,
) -> Option<(&'static str, &'static str)> {
    let pair = "hmap must specify both chan_count and chan_size";
    match (count, size) {
        (Some(0), _) => Some(("chan_count", "hmap channel count is 0")),
        (None, Some(_)) => Some(("chan_count", pair)),
        (Some(_), None) => Some(("chan_size", pair)),
        (_, Some(0)) => Some(("chan_size", "hmap channel size must be greater than zero")),
        _ => None,
    }
}

impl<'g> PortBinding<'g> {
    /// A routable memory connection joins one leaf port to a plain mmap
    /// of the same element width. The caller checks sharing and topology
    /// and supplies the canonical instance name for diagnostics.
    ///
    /// # Errors
    /// Returns the reason this binding cannot carry a direct M-AXI route.
    pub fn direct_mmap(self, instance: &str) -> Result<&'g Port, String> {
        let name = self.port_name;
        let category = self.argument.cat;
        let top = self.argument.name().ok_or_else(|| {
            format!("child endpoint `{instance}.{name}` binds a constant, not a top-level mmap")
        })?;
        let port = self
            .port
            .filter(|p| p.name == name)
            .ok_or_else(|| format!("child endpoint `{instance}.{name}` has no port metadata"))?;
        let parent = self
            .parent_port
            .filter(|p| p.name == top)
            .ok_or("top-level mmap port metadata is missing")?;
        if !category.is_mmap_like() || port.cat != category || parent.cat != ArgCategory::Mmap {
            return Err(format!(
                "child binding category `{}` must match child metadata `{}` and connect to a plain top mmap",
                category.as_str(), port.cat.as_str()
            ));
        }
        category.check_async_mmap_width(instance, name, port.width)?;
        if [port, parent]
            .iter()
            .any(|p| p.chan_count.is_some() || p.chan_size.is_some())
        {
            return Err("port is an hmap; channelized memory interfaces are not supported".into());
        }
        if parent.width != port.width {
            return Err(format!(
                "child endpoint `{instance}.{name}` has {}-bit elements, but `{top}` has {}-bit elements",
                port.width,
                parent.width
            ));
        }
        MemoryGeometry::new(port.width, None, None).map_err(|error| error.to_string())?;
        Ok(parent)
    }
}

impl MemoryGeometry {
    /// Validate merged metadata without changing the serialized port schema.
    pub fn new(
        data_width: u32,
        chan_count: Option<u32>,
        chan_size: Option<u32>,
    ) -> Result<Self, MemoryGeometryError> {
        if let Some((_, message)) = channel_error(chan_count, chan_size) {
            return Err(MemoryGeometryError(message.into()));
        }
        let channels = chan_count.zip(chan_size);
        if data_width == 0 || !data_width.is_multiple_of(8) {
            return Err(MemoryGeometryError(format!(
                "mmap element width must be a nonzero multiple of 8 bits, got {data_width}"
            )));
        }
        if let Some((_, size)) = channels {
            let bytes = u64::from(size) * u64::from(data_width / 8);
            if !bytes.is_power_of_two() {
                return Err(MemoryGeometryError(format!(
                    "hmap channel byte size must be a power of two: \
                     chan_size={size} * data_width={data_width} / 8 = {bytes} bytes"
                )));
            }
        }
        Ok(Self {
            data_width,
            channels,
        })
    }

    /// Bits in one element of the backing buffer.
    #[must_use]
    pub const fn data_width(self) -> u32 {
        self.data_width
    }

    /// Channel count and size in elements; absent only for a plain mmap.
    #[must_use]
    pub const fn channels(self) -> Option<(u32, u32)> {
        self.channels
    }

    #[must_use]
    pub const fn is_hmap(self) -> bool {
        self.channels.is_some()
    }

    /// A plain mmap behaves as one channel without becoming an hmap.
    #[must_use]
    pub fn channel_count(self) -> u32 {
        self.channels.map_or(1, |(count, _)| count)
    }

    /// Address bits within an hmap channel. Plain mmaps use the backend's
    /// address-bus width instead; a one-byte hmap channel needs zero bits.
    #[must_use]
    pub fn channel_addr_width(self) -> Option<u32> {
        self.channels
            .map(|(_, size)| (u64::from(size) * u64::from(self.data_width / 8)).ilog2())
    }
}

#[cfg(test)]
mod tests {
    use super::MemoryGeometry;

    #[test]
    fn rejects_invalid_channel_geometry() {
        for (width, count, size, message) in [
            (0, None, None, "nonzero multiple of 8"),
            (7, None, None, "nonzero multiple of 8"),
            (32, Some(2), None, "both chan_count and chan_size"),
            (32, None, Some(1024), "both chan_count and chan_size"),
            (32, Some(0), Some(1024), "channel count is 0"),
            (32, Some(1), Some(0), "greater than zero"),
            (32, Some(1), Some(3), "power of two"),
        ] {
            let err = MemoryGeometry::new(width, count, size).unwrap_err();
            assert!(err.to_string().contains(message), "{err}");
        }
    }
}
