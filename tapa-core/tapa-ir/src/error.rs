//! Error types for task-graph parsing.

use std::collections::{btree_map::Entry, BTreeMap};
use std::fmt;

use serde::de::{self, DeserializeOwned};
use serde::{Deserialize, Deserializer};

/// Errors produced when parsing a task-graph payload.
#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("JSON parse error at {path}: {message}")]
    Schema { path: String, message: String },

    #[error(
        "work state version {found:?} does not match supported version {supported}; \
         re-run tapa analyze with this installation"
    )]
    WorkStateVersion { found: Option<u32>, supported: u32 },

    #[error("JSON syntax error: {0}")]
    Json(#[from] serde_json::Error),

    #[error(
        "task graph schema version {found} is newer than the supported \
         version {supported}; regenerate with a matching tapa, or upgrade \
         this tapa installation"
    )]
    UnsupportedSchemaVersion { found: u32, supported: u32 },

    #[error(
        "task graph schema version {found} is older than the supported \
         version {supported}, whose fields it would misread; regenerate the \
         task graph with this tapa"
    )]
    OutdatedSchemaVersion { found: u32, supported: u32 },

    #[error(
        "stream `{stream}` of task `{task}` has depth {depth}, but `{port}` moves \
         frames of {frame} elements; give it a depth of at least {frame}"
    )]
    FrameDepth {
        task: String,
        stream: String,
        depth: u32,
        port: String,
        frame: u32,
    },

    #[error("stream `{stream}` of task `{task}` cannot be a frame channel: {problem}")]
    FrameChannel {
        task: String,
        stream: String,
        problem: String,
    },
}

/// Deserialize one complete JSON document with field-path error
/// diagnostics, rejecting content trailing the document.
pub fn parse_json<T: DeserializeOwned>(json: &str) -> Result<T, ParseError> {
    let mut de = serde_json::Deserializer::from_str(json);
    let value = serde_path_to_error::deserialize(&mut de).map_err(|e| ParseError::Schema {
        path: e.path().to_string(),
        message: e.inner().to_string(),
    })?;
    de.end()?;
    Ok(value)
}

/// Borrow short wire labels from the input. Readers and escaped strings
/// can supply owned text instead.
#[derive(Deserialize)]
#[serde(transparent)]
pub struct WireText<'a>(#[serde(borrow)] pub std::borrow::Cow<'a, str>);

/// A unit enum also accepts objects such as `{"hls": null}` by default.
/// Graph, placement and simulator labels are strings.
pub fn label<'de, D: Deserializer<'de>, T: DeserializeOwned>(de: D) -> Result<T, D::Error> {
    let WireText(text) = WireText::deserialize(de)?;
    T::deserialize(de::value::StrDeserializer::new(&text))
}

/// Detect duplicate keys while reading the original object. Both a JSON
/// value and serde's default map would have kept only the last occurrence.
pub struct UniqueMap<W, K, V> {
    pub expected: &'static str,
    pub entries: BTreeMap<K, V>,
    pub key: fn(W) -> Result<K, String>,
    pub duplicate: fn(&K) -> String,
}

impl<'de, W: Deserialize<'de>, K: Ord, V: Deserialize<'de>> de::Visitor<'de>
    for UniqueMap<W, K, V>
{
    type Value = BTreeMap<K, V>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.expected)
    }

    fn visit_map<M: de::MapAccess<'de>>(mut self, mut map: M) -> Result<Self::Value, M::Error> {
        while let Some(raw) = map.next_key()? {
            let key = (self.key)(raw).map_err(de::Error::custom)?;
            match self.entries.entry(key) {
                Entry::Occupied(entry) => {
                    return Err(de::Error::custom((self.duplicate)(entry.key())))
                }
                Entry::Vacant(entry) => {
                    entry.insert(map.next_value()?);
                }
            }
        }
        Ok(self.entries)
    }
}

/// Deserialize a string-keyed map and reject duplicate entries before
/// one declaration can silently replace another.
pub fn named_map<'de, D: Deserializer<'de>, V: Deserialize<'de>>(
    de: D,
) -> Result<BTreeMap<String, V>, D::Error> {
    de.deserialize_map(UniqueMap {
        expected: "a map with unique names",
        entries: BTreeMap::new(),
        key: Ok,
        duplicate: |name| format!("duplicate key `{name}`"),
    })
}
