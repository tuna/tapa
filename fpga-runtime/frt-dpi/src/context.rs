use frt_shm::config::DpiConfig;
use frt_shm::{MmapSegment, SharedMemoryQueue};
use std::collections::HashMap;
use std::sync::Mutex;

pub struct DpiStream {
    pub inner: Mutex<DpiStreamInner>,
    pub dpi_width_bytes: usize,
}

pub struct DpiStreamInner {
    pub queue: SharedMemoryQueue,
    /// Scratch space for one full token during PLIO assembly, splitting
    /// and padded writes. Direct transfers bypass this buffer.
    pub bytes: Vec<u8>,
    /// Next payload byte on a PLIO, including one-beat elements.
    pub plio_offset: Option<usize>,
    pub last_istream_valid: bool,
}

pub struct DpiContext {
    pub buffers: HashMap<String, (MmapSegment, u64)>,
    pub streams: HashMap<String, DpiStream>,
    /// The host's control-register requests and the replies to them.
    pub control: Option<(SharedMemoryQueue, SharedMemoryQueue)>,
}

#[derive(Debug, thiserror::Error)]
pub enum DpiError {
    #[error(
        "TAPA_DPI_CONFIG is not set; the DPI library must be loaded by a TAPA \
         simulation runner, which sets it"
    )]
    EnvMissing,
    #[error("TAPA_DPI_CONFIG parse error: {0}")]
    ParseError(#[from] serde_json::Error),
    #[error("cannot open the shared-memory segment: {0}")]
    Io(#[from] std::io::Error),
    #[error("PLIO `{name}` cannot transfer a {element}-byte element in {beat}-byte beats")]
    PlioWidth {
        name: String,
        element: usize,
        beat: usize,
    },
}

impl DpiContext {
    pub fn from_env() -> Result<Self, DpiError> {
        let raw =
            std::env::var(frt_shm::env::TAPA_DPI_CONFIG).map_err(|_e| DpiError::EnvMissing)?;
        Self::from_config(serde_json::from_str(&raw)?)
    }

    pub(crate) fn from_config(cfg: DpiConfig) -> Result<Self, DpiError> {
        let mut buffers = HashMap::new();
        for (name, entry) in cfg.buffers {
            let seg = MmapSegment::open(&entry.path)?;
            buffers.insert(name, (seg, entry.base_addr));
        }

        let mut streams = HashMap::new();
        for (name, entry) in cfg.streams {
            let q = SharedMemoryQueue::open(&entry.path)?;
            // Every PLIO maps TLAST to a beat boundary, even when a
            // whole element fits in one beat. Ordinary streams carry EoT.
            if entry.plio {
                let element = q.width() - 1;
                let beat = entry.dpi_width_bytes.saturating_sub(1);
                if beat == 0 || element == 0 || !element.is_multiple_of(beat) {
                    return Err(DpiError::PlioWidth {
                        name,
                        element,
                        beat,
                    });
                }
            }
            if crate::stream::stream_debug_enabled() {
                eprintln!(
                    "frt-dpi: stream '{name}' path={} depth={} width={} dpi_width={}",
                    entry.path,
                    q.depth(),
                    q.width(),
                    entry.dpi_width_bytes,
                );
            }
            streams.insert(
                name,
                DpiStream {
                    inner: Mutex::new(DpiStreamInner {
                        bytes: vec![0; q.width()],
                        plio_offset: entry.plio.then_some(0),
                        queue: q,
                        last_istream_valid: false,
                    }),
                    dpi_width_bytes: entry.dpi_width_bytes,
                },
            );
        }

        let control = cfg
            .control
            .map(|entry| -> Result<_, DpiError> {
                Ok((
                    SharedMemoryQueue::open(&entry.requests)?,
                    SharedMemoryQueue::open(&entry.replies)?,
                ))
            })
            .transpose()?;
        Ok(Self {
            buffers,
            streams,
            control,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_valid_config() {
        let json = r#"{
          "buffers": { "a": { "path": "/tmp/buf_a", "base_addr": 268435456 } },
          "streams": {
            "s": { "path": "/tmp/stream_s", "dpi_width_bytes": 5 }
          }
        }"#;
        let cfg: DpiConfig = serde_json::from_str(json).expect("json");
        assert_eq!(cfg.buffers["a"].path, "/tmp/buf_a");
        assert_eq!(cfg.buffers["a"].base_addr, 0x1000_0000);
        assert_eq!(cfg.streams["s"].path, "/tmp/stream_s");
        assert_eq!(cfg.streams["s"].dpi_width_bytes, 5);
    }

    #[test]
    fn from_env_missing_var() {
        std::env::remove_var(frt_shm::env::TAPA_DPI_CONFIG);
        assert!(DpiContext::from_env().is_err());
    }

    #[test]
    fn from_env_malformed_json() {
        std::env::set_var(frt_shm::env::TAPA_DPI_CONFIG, "not-json");
        assert!(DpiContext::from_env().is_err());
        std::env::remove_var(frt_shm::env::TAPA_DPI_CONFIG);
    }
}
