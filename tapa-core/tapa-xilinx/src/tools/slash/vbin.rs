//! Plain/gzip vbin metadata reading and in-place clock derating in Rust.

use std::io::{BufRead, BufReader, Read, Write};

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
    visit_archive(open_vbin(path)?.0, |_, _| Ok(()))
}

// Select the same unique regular file by basename as the VRT loader. Both
// validation and rewriting must agree even for PAX paths and subdirectories.
fn visit_archive(
    mut archive: Vbin,
    mut visit: impl FnMut(&mut tar::Entry<'_, Box<dyn Read>>, Option<&str>) -> Result<()>,
) -> Result<SystemMap> {
    let mut map = None;
    for entry in archive.entries()? {
        let mut entry = entry?;
        if entry.header().entry_type().is_file()
            && entry.path()?.file_name() == Some("system_map.xml".as_ref())
        {
            if map.is_some() {
                return Err(slash_error(
                    "vbin contains duplicate system_map.xml members",
                ));
            }
            let mut xml = String::new();
            entry.read_to_string(&mut xml)?;
            let parsed: SystemMap = quick_xml::de::from_str(&xml).map_err(|error| {
                slash_error(format!("cannot parse vbin system_map.xml: {error}"))
            })?;
            if parsed.clock_hz == 0 {
                return Err(slash_error("vbin ClockFrequency must be positive"));
            }
            map = Some(parsed);
            visit(&mut entry, Some(&xml))?;
        } else {
            visit(&mut entry, None)?;
        }
    }
    map.ok_or_else(|| slash_error("vbin has no system_map.xml member"))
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

fn rewrite_archive<W: Write>(archive: Vbin, writer: W, recorded_hz: u64) -> Result<W> {
    let mut builder = tar::Builder::new(writer);
    visit_archive(archive, |entry, map| {
        let mut header = copy_extensions(&mut builder, entry, map.is_some())?;
        if let Some(xml) = map {
            let xml = rewrite_system_map(xml, recorded_hz)?;
            header.set_size(xml.len() as u64);
            header.set_cksum();
            builder.append(&header, xml.as_slice())?;
        } else {
            builder.append(&header, entry)?;
        }
        Ok(())
    })?;
    Ok(builder.into_inner()?)
}

// The tar reader resolves GNU long names and local PAX records into the
// entry. Copying just its fixed-width header loses those names and links.
fn copy_extensions(
    builder: &mut tar::Builder<impl Write>,
    entry: &mut tar::Entry<'_, impl Read>,
    is_map: bool,
) -> Result<tar::Header> {
    let mut header = entry.header().clone();
    let kind = header.entry_type();
    if kind.is_pax_global_extensions() || kind.is_pax_local_extensions() {
        return Ok(header); // Standalone extension records are copied as data.
    }

    let mut attributes = Vec::new();
    let path = entry.path_bytes();
    if path != header.path_bytes() {
        attributes.push(("path", path.into_owned()));
    }
    if let Some(link) = entry.link_name_bytes() {
        if Some(&link) != header.link_name_bytes().as_ref() {
            attributes.push(("linkpath", link.into_owned()));
        }
    }
    if let Some(pax) = entry.pax_extensions()? {
        // The reader may already have applied uid and gid to the header.
        header.set_cksum();
        // Keep readable fields. The tar reader skips malformed records too.
        for field in pax.flatten() {
            let Ok(key) = field.key() else { continue };
            // Preserve the reader's resolved names and the new XML size.
            if matches!(key, "path" | "linkpath") || (is_map && key == "size") {
                continue;
            }
            attributes.push((key, field.value_bytes().to_vec()));
        }
    }
    builder.append_pax_extensions(
        attributes
            .iter()
            .map(|(key, value)| (*key, value.as_slice())),
    )?;
    Ok(header)
}

fn rewrite_system_map(text: &str, recorded_hz: u64) -> Result<Vec<u8>> {
    let mut reader = quick_xml::Reader::from_str(text);
    let mut writer = quick_xml::Writer::new(Vec::with_capacity(text.len()));
    if text.starts_with('\u{feff}') {
        writer.write_bom()?;
    }
    let mut depth = 0_usize;
    let mut in_clock = false;
    loop {
        let event = reader.read_event()?;
        match &event {
            Event::Eof => return Err(slash_error("vbin has no system ClockFrequency to rewrite")),
            Event::Start(start) => {
                depth += 1;
                if depth == 2 {
                    in_clock = start.local_name().as_ref() == "ClockFrequency";
                }
            }
            Event::End(_) => {
                if depth == 2 && in_clock {
                    writer.write_event(Event::Text(BytesText::new(&recorded_hz.to_string())))?;
                    writer.write_event(event)?;
                    writer.get_mut().extend_from_slice(reader.get_ref());
                    return Ok(writer.into_inner());
                }
                depth -= 1;
            }
            // Serde reads all character data in this field as one number.
            Event::Text(_) | Event::CData(_) | Event::GeneralRef(_) if in_clock => continue,
            _ => {}
        }
        writer.write_event(event)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use camino::Utf8PathBuf;
    use std::path::{Path, PathBuf};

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
    fn clock_rewrite_keeps_extended_member_names_and_updates_map_size() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = crate::util::utf8(temp.path().join("long.vbin"));
        let mut archive = tar::Builder::new(fs_err::File::create(&path)?);
        let mut header = tar::Header::new_gnu();
        let pdi = format!("{}_partial.pdi", "a".repeat(100));
        header.set_size(3);
        archive.append_data(&mut header, &pdi, b"PDI".as_slice())?;

        let xml = fs_err::read(fixture("vadd-system_map.xml"))?;
        let size = xml.len().to_string();
        archive.append_pax_extensions([
            ("path", b"bundle/system_map.xml".as_slice()),
            ("size", size.as_bytes()),
        ])?;
        header.set_size(xml.len() as u64);
        archive.append_data(&mut header, "placeholder", xml.as_slice())?;
        archive.into_inner()?;

        rewrite_clock(&path, 1)?;
        assert_eq!(read_system_map(&path)?.clock_hz, 1);
        let (mut archive, _) = open_vbin(&path)?;
        let mut entries = archive.entries()?;
        let image = entries.next().expect("PDI")?;
        assert_eq!(image.path()?, Path::new(&pdi));
        let map = entries.next().expect("map")?;
        assert_eq!(map.path()?, Path::new("bundle/system_map.xml"));
        assert_eq!(map.size(), map.header().entry_size()?);
        Ok(())
    }

    #[test]
    fn duplicate_system_maps_leave_the_archive_intact() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = crate::util::utf8(temp.path().join("ambiguous.vbin"));
        let mut archive = tar::Builder::new(Vec::new());
        for name in ["system_map.xml", "subdir/system_map.xml"] {
            archive.append_path_with_name(fixture("vadd-system_map.xml"), name)?;
        }
        let bytes = archive.into_inner()?;
        fs_err::write(&path, &bytes)?;
        for error in [
            read_system_map(&path).expect_err("ambiguous map"),
            rewrite_clock(&path, 1).expect_err("ambiguous rewrite"),
        ] {
            assert!(error.to_string().contains("duplicate system_map.xml"));
        }
        assert_eq!(fs_err::read(&path)?, bytes);
        Ok(())
    }

    #[test]
    fn rewrites_only_the_system_clock_as_one_value() {
        let xml = r#"<SystemMap xmlns:s="urn:s"><Platform>Hardware</Platform>
            <s:ClockFrequency>3<!--clock--><![CDATA[0]]>&#48;000000</s:ClockFrequency>
            <Kernel><ClockFrequency>123</ClockFrequency></Kernel></SystemMap>"#;
        let rewritten =
            rewrite_system_map(&format!("\u{feff}{xml}"), 210_526_315).expect("rewrite XML");
        assert!(rewritten.starts_with(b"\xef\xbb\xbf"));
        let map: SystemMap = quick_xml::de::from_reader(rewritten.as_slice()).expect("read map");
        assert_eq!(map.clock_hz, 210_526_315);
        let text = String::from_utf8(rewritten).expect("UTF-8");
        assert!(text.contains("<!--clock-->"));
        assert!(text.contains("<Kernel><ClockFrequency>123</ClockFrequency></Kernel>"));
    }

    #[test]
    fn clock_rewrite_does_not_relocate_kernel() {
        let xml = fs_err::read_to_string(fixture("vadd-system_map.xml")).expect("read system map");
        let rewritten = rewrite_system_map(&xml, 200_000_000).expect("rewrite XML");
        let text = String::from_utf8(rewritten).expect("UTF-8");
        assert!(text.contains("<BaseAddress>0x20200000000</BaseAddress>"));
        assert!(!text.contains("020200010000"));
        assert!(text.contains("<ClockFrequency>200000000</ClockFrequency>"));
    }
}
