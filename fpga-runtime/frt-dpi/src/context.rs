use frt_shm::config::{BufferEntry, DpiConfig, StreamDir, StreamRoles};
use frt_shm::{MmapSegment, SharedMemoryQueue};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

pub struct DpiStream {
    pub name: String,
    dir: StreamDir,
    pub dpi_width_bytes: usize,
    pub queue: SharedMemoryQueue,
    /// One host token during PLIO assembly or splitting.
    pub bytes: Box<[u8]>,
    /// Next payload byte on a PLIO, including one-beat elements.
    pub plio_offset: Option<usize>,
}

pub struct DpiContext {
    pub buffers: HashMap<String, BufferEntry<MmapSegment>>,
    /// Ordered by logical port name. Drivers resolve their keys once.
    pub streams: Vec<Mutex<DpiStream>>,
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
    #[error("cannot read TAPA_DPI_CONFIG file `{0}`: {1}")]
    ConfigRead(PathBuf, #[source] std::io::Error),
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

fn parse_config(raw: Option<&OsStr>) -> Result<DpiConfig, DpiError> {
    let raw = raw.ok_or(DpiError::EnvMissing)?;
    // A JSON object cannot start with an absolute path separator.
    let path = Path::new(raw);
    if path.is_absolute() {
        let bytes = std::fs::read(path).map_err(|e| DpiError::ConfigRead(path.into(), e))?;
        return Ok(serde_json::from_slice(&bytes)?);
    }
    let json = raw.to_str().ok_or(DpiError::EnvMissing)?;
    Ok(serde_json::from_str(json)?)
}

impl DpiContext {
    /// Check the driver's frame before any callback copies a byte.
    pub(crate) fn bind_stream(&self, name: &str, bytes: u32, input: bool) -> Result<i32, String> {
        let i = self
            .streams
            .binary_search_by(|s| s.lock().unwrap().name.as_str().cmp(name))
            .map_err(|_insertion| format!("unknown port '{name}'"))?;
        let stream = self.streams[i].lock().unwrap();
        let dir = if input { StreamDir::In } else { StreamDir::Out };
        if dir != stream.dir || bytes as usize != stream.dpi_width_bytes {
            return Err(format!("stream '{name}' expects {dir:?} with {bytes} bytes, configuration has {:?} with {} bytes", stream.dir, stream.dpi_width_bytes));
        }
        i32::try_from(i).map_err(|e| format!("stream index {i} exceeds the DPI range: {e}"))
    }

    pub(crate) fn stream(&self, id: u32) -> MutexGuard<'_, DpiStream> {
        self.streams[id as usize].lock().unwrap()
    }

    pub fn from_env() -> Result<Self, DpiError> {
        let raw = std::env::var_os(frt_shm::env::TAPA_DPI_CONFIG);
        Self::from_config(parse_config(raw.as_deref())?)
    }

    pub(crate) fn from_config(cfg: DpiConfig) -> Result<Self, DpiError> {
        let mut buffers = HashMap::new();
        for (name, entry) in cfg.buffers {
            buffers.insert(name, entry.open()?);
        }

        let mut streams = Vec::with_capacity(cfg.streams.len());
        let mut roles = StreamRoles::default();
        for (name, entry) in &cfg.streams {
            let (q, _) = roles.open(name, entry.dir, &entry.path)?;
            // Every PLIO maps TLAST to a beat boundary, even when a
            // whole element fits in one beat. Ordinary streams carry EoT.
            let bytes = if entry.plio {
                let element = q.width() - 1;
                let beat = entry.dpi_width_bytes.saturating_sub(1);
                if beat == 0 || element == 0 || !element.is_multiple_of(beat) {
                    return Err(DpiError::PlioWidth {
                        name: name.clone(),
                        element,
                        beat,
                    });
                }
                vec![0; q.width()].into_boxed_slice()
            } else {
                Box::default()
            };
            if *crate::stream::DEBUG {
                eprintln!(
                    "frt-dpi: stream '{name}' path={} depth={} width={} dpi_width={}",
                    entry.path,
                    q.depth(),
                    q.width(),
                    entry.dpi_width_bytes,
                );
            }
            streams.push(Mutex::new(DpiStream {
                name: name.clone(),
                dir: entry.dir,
                bytes,
                plio_offset: entry.plio.then_some(0),
                queue: q,
                dpi_width_bytes: entry.dpi_width_bytes,
            }));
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
    fn attachment_checks_rebound_queues() {
        let q = SharedMemoryQueue::create(2, 5).unwrap();
        let alias = q.path().with_extension("link");
        let config = serde_json::from_value(serde_json::json!({
            "buffers": {},
            "streams": {
                "a": {"path": q.path(), "dpi_width_bytes": 5, "dir": "out"},
                "b": {"path": alias, "dpi_width_bytes": 5, "dir": "out"}
            }
        }))
        .unwrap();

        std::fs::hard_link(q.path(), &alias).unwrap();
        let result = DpiContext::from_config(config);
        std::fs::remove_file(alias).unwrap();
        assert!(matches!(result, Err(DpiError::Io(e)) if
            e.kind() == std::io::ErrorKind::InvalidInput && e.to_string().contains("writers")));
    }

    #[test]
    fn decode_runner_config() {
        assert!(matches!(parse_config(None), Err(DpiError::EnvMissing)));
        assert!(matches!(
            parse_config(Some(OsStr::new("not-json"))),
            Err(DpiError::ParseError(_))
        ));
        let json = r#"{
          "buffers": { "a": { "path": "/tmp/buf_a", "base_addr": 268435456 } },
          "streams": {
            "s": { "dir": "in", "path": "/tmp/stream_s", "dpi_width_bytes": 5 }
          }
        }"#;
        let cfg = parse_config(Some(OsStr::new(json))).expect("json");
        assert_eq!(cfg.buffers["a"].segment, "/tmp/buf_a");
        assert_eq!(cfg.buffers["a"].base_addr, 0x1000_0000);
        assert_eq!(cfg.streams["s"].path, "/tmp/stream_s");
        assert_eq!(cfg.streams["s"].dpi_width_bytes, 5);
    }
}
