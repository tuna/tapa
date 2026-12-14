//! Plain/gzip vbin metadata reading and in-place clock derating in Rust.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;

use camino::Utf8Path;
use flate2::Compression;
use quick_xml::events::{BytesText, Event};
use serde::Deserialize;

use crate::error::Result;

use super::slash_error;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(super) struct SystemMap {
    shell_type: Option<String>,
    pub platform: String,
    #[serde(rename = "ClockFrequency")]
    pub clock_hz: u64,
}

impl SystemMap {
    pub fn shell_type(&self) -> &str {
        self.shell_type.as_deref().unwrap_or("service")
    }
}

type Vbin = tar::Archive<Box<dyn Read>>;

fn open_vbin(path: &Utf8Path) -> Result<(Vbin, bool)> {
    let mut file = BufReader::new(fs_err::File::open(path)?);
    let gzip = file.fill_buf()?.starts_with(&[0x1f, 0x8b]);
    let reader: Box<dyn Read> = if gzip {
        Box::new(flate2::bufread::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    Ok((tar::Archive::new(reader), gzip))
}

pub(super) fn read_system_map(path: &Utf8Path) -> Result<SystemMap> {
    let (mut archive, _) = open_vbin(path)?;
    let mut xml = None;
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.path()? == Path::new("system_map.xml") {
            if xml.is_some() {
                return Err(slash_error(
                    "vbin contains duplicate system_map.xml members",
                ));
            }
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes)?;
            xml = Some(bytes);
        }
    }
    let xml = xml.ok_or_else(|| slash_error("vbin has no system_map.xml member"))?;
    let parsed: SystemMap = quick_xml::de::from_reader(xml.as_slice())
        .map_err(|error| slash_error(format!("cannot parse vbin system_map.xml: {error}")))?;
    if parsed.clock_hz == 0 {
        return Err(slash_error("vbin ClockFrequency must be positive"));
    }
    Ok(parsed)
}

/// Rewrite only ClockFrequency, preserving every other archive member and
/// whether the outer tar was plain or gzip-compressed.
pub(super) fn rewrite_clock(path: &Utf8Path, recorded_hz: u64) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| slash_error(format!("vbin path `{path}` has no parent")))?;
    let permissions = fs_err::metadata(path)?.permissions();
    let temporary = tempfile::NamedTempFile::new_in(parent)?;
    temporary.as_file().set_permissions(permissions)?;

    let (archive, gzip) = open_vbin(path)?;
    let file = temporary.reopen()?;
    if gzip {
        let encoder = flate2::write::GzEncoder::new(file, Compression::default());
        rewrite_archive(archive, encoder, recorded_hz)?.finish()?
    } else {
        rewrite_archive(archive, file, recorded_hz)?
    }
    .sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn rewrite_archive<W: Write>(mut archive: Vbin, writer: W, recorded_hz: u64) -> Result<W> {
    let mut builder = tar::Builder::new(writer);
    let mut maps = 0_u32;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let mut header = entry.header().clone();
        if entry.path()? == Path::new("system_map.xml") {
            maps += 1;
            let mut xml = Vec::new();
            entry.read_to_end(&mut xml)?;
            let xml = rewrite_system_map(&xml, recorded_hz)?;
            header.set_size(xml.len() as u64);
            header.set_cksum();
            builder.append(&header, xml.as_slice())?;
        } else {
            builder.append(&header, &mut entry)?;
        }
    }
    if maps != 1 {
        return Err(slash_error(format!(
            "expected one vbin system_map.xml while rewriting, found {maps}"
        )));
    }
    Ok(builder.into_inner()?)
}

fn rewrite_system_map(xml: &[u8], recorded_hz: u64) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(xml)
        .map_err(|error| slash_error(format!("vbin system_map.xml is not UTF-8: {error}")))?;
    // Validate before changing the archive so malformed metadata cannot be
    // hidden by the event-level rewrite below.
    let _: SystemMap = quick_xml::de::from_str(text)
        .map_err(|error| slash_error(format!("cannot parse vbin system_map.xml: {error}")))?;

    let mut reader = quick_xml::Reader::from_str(text);
    let mut writer = quick_xml::Writer::new(Vec::new());
    let mut depth = 0_usize;
    let mut in_clock = false;
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Eof => break,
            Event::Start(start) => {
                depth += 1;
                if depth == 2 {
                    in_clock = start.local_name().as_ref() == "ClockFrequency";
                }
            }
            Event::End(_) => {
                if depth == 2 && in_clock {
                    writer.write_event(Event::Text(BytesText::new(&recorded_hz.to_string())))?;
                    in_clock = false;
                }
                depth -= 1;
            }
            // Serde reads all character data in this field as one number.
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) if in_clock => continue,
            _ => {}
        }
        writer.write_event(event)?;
    }
    Ok(writer.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;
    use std::path::PathBuf;

    fn fixture(name: &str) -> Utf8PathBuf {
        Utf8PathBuf::from(format!(
            "{}/testdata/slash/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
    }

    #[test]
    fn accepts_real_plain_and_gzip_vbins() {
        for name in ["vadd-plain.vbin", "vadd-gzip.vbin"] {
            let map = read_system_map(&fixture(name)).expect("read real-shaped vbin");
            assert_eq!(map.platform, "Hardware");
            assert_eq!(map.clock_hz, 300_000_000);
        }
    }

    #[test]
    fn rewrites_only_clock_and_preserves_compression_and_members() {
        for name in ["vadd-plain.vbin", "vadd-gzip.vbin"] {
            let temp = tempfile::tempdir().expect("tempdir");
            let path = crate::util::utf8(temp.path().join(name));
            fs_err::copy(fixture(name), &path).expect("copy vbin fixture");
            let compressed = name == "vadd-gzip.vbin";
            rewrite_clock(&path, 210_526_315).expect("rewrite clock");
            let (mut archive, gzip) = open_vbin(&path).expect("open rewritten archive");
            assert_eq!(gzip, compressed);
            assert_eq!(
                read_system_map(&path).expect("read rewritten map").clock_hz,
                210_526_315,
            );
            let names = archive
                .entries()
                .expect("entries")
                .map(|entry| entry.expect("entry").path().expect("path").into_owned())
                .collect::<Vec<_>>();
            assert!(names.iter().any(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.ends_with("_partial.pdi"))
            }));
            assert!(names.contains(&PathBuf::from("report_utilization_vadd_hw.xml")));
        }
    }

    #[test]
    fn rewrites_only_the_system_clock_as_one_value() {
        let xml = br#"<SystemMap xmlns:s="urn:s"><Platform>Hardware</Platform>
            <s:ClockFrequency>3<!--clock--><![CDATA[0]]>&#48;000000</s:ClockFrequency>
            <Kernel><ClockFrequency>123</ClockFrequency></Kernel></SystemMap>"#;
        let rewritten = rewrite_system_map(xml, 210_526_315).expect("rewrite XML");
        let map: SystemMap = quick_xml::de::from_reader(rewritten.as_slice()).expect("read map");
        assert_eq!(map.clock_hz, 210_526_315);
        let text = String::from_utf8(rewritten).expect("UTF-8");
        assert!(text.contains("<!--clock-->"));
        assert!(text.contains("<Kernel><ClockFrequency>123</ClockFrequency></Kernel>"));
    }

    #[test]
    fn clock_rewrite_does_not_relocate_kernel() {
        let xml = fs_err::read(fixture("vadd-system_map.xml")).expect("read system map");
        let rewritten = rewrite_system_map(&xml, 200_000_000).expect("rewrite XML");
        let text = String::from_utf8(rewritten).expect("UTF-8");
        assert!(text.contains("<BaseAddress>0x20200000000</BaseAddress>"));
        assert!(!text.contains("020200010000"));
        assert!(text.contains("<ClockFrequency>200000000</ClockFrequency>"));
    }
}
