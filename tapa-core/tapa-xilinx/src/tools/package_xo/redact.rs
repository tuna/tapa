//! `.xo` archive redaction for reproducible builds.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Seek, Write};

use camino::{Utf8Path, Utf8PathBuf};

use quick_xml::events::BytesStart;
use zip::write::SimpleFileOptions;

use crate::error::{Result, XilinxError};

fn redact_rpt(text: &str) -> String {
    redact_cpp_paths(&crate::tools::hls::report::normalize_hls_report_text(text))
}

fn redact_xml_payload(text: &str) -> String {
    match redact_xml_event_based(text) {
        Ok(out) => out,
        Err(_) => redact_cpp_paths(text),
    }
}

/// Redact one buffered text node and emit it, re-escaping on the way out.
fn flush_text(
    pending: &mut Option<String>,
    stack: &[String],
    writer: &mut quick_xml::Writer<Vec<u8>>,
) -> std::result::Result<(), quick_xml::Error> {
    use quick_xml::events::{BytesText, Event};

    let Some(raw) = pending.take() else {
        return Ok(());
    };
    let text_content = quick_xml::escape::unescape(&raw)?;
    let redacted = if matches!(
        stack.last().map(String::as_str),
        Some("xilinx:coreCreationDateTime" | "coreCreationDateTime")
    ) {
        "1980-01-01T00:00:00Z".to_string()
    } else {
        redact_cpp_paths(&text_content)
    };
    writer.write_event(Event::Text(BytesText::new(&redacted)))?;
    Ok(())
}

fn redact_xml_event_based(text: &str) -> std::result::Result<String, quick_xml::Error> {
    use quick_xml::events::Event;
    use quick_xml::{Reader, Writer};

    let mut reader = Reader::from_str(text);
    reader.config_mut().trim_text(false);

    let mut writer = Writer::new(Vec::new());
    let mut buf = Vec::new();
    let mut stack: Vec<String> = Vec::new();

    // quick-xml reports each `&ref;` as its own `GeneralRef` event, so one
    // text node arrives as an alternating run of `Text` and `GeneralRef`.
    // Redacting each piece separately would let a path containing an entity
    // escape rewriting, so the run is reassembled in its original escaped
    // form and only redacted once the node ends.
    let mut pending: Option<String> = None;

    loop {
        let event = reader.read_event_into(&mut buf);
        // Keep accumulating while the text node continues.
        match &event {
            Ok(Event::Text(t)) => {
                pending
                    .get_or_insert_with(String::new)
                    .push_str(&t.xml10_content());
                buf.clear();
                continue;
            }
            Ok(Event::GeneralRef(r)) => {
                let entity: &str = r;
                let pending = pending.get_or_insert_with(String::new);
                pending.push('&');
                pending.push_str(entity);
                pending.push(';');
                buf.clear();
                continue;
            }
            _ => {}
        }
        flush_text(&mut pending, &stack, &mut writer)?;

        match event {
            Ok(Event::Eof) => break,
            Ok(Event::Start(mut e)) => {
                redact_element_attrs(&mut e);
                let name = e.name().as_ref().to_owned();
                stack.push(name);
                writer.write_event(Event::Start(e))?;
            }
            Ok(Event::Empty(mut e)) => {
                redact_element_attrs(&mut e);
                writer.write_event(Event::Empty(e))?;
            }
            Ok(Event::End(e)) => {
                stack.pop();
                writer.write_event(Event::End(e))?;
            }
            Ok(event) => {
                writer.write_event(event)?;
            }
            Err(e) => return Err(e),
        }
        buf.clear();
    }

    Ok(String::from_utf8(writer.into_inner()).unwrap_or_default())
}

fn redact_element_attrs(elem: &mut BytesStart<'_>) {
    let attrs: Vec<(String, String)> = elem
        .attributes()
        .filter_map(|a| a.ok())
        .map(|attr| {
            let key = attr.key.as_ref().to_string();
            let value = attr
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .unwrap_or_else(|_| attr.value.clone())
                .into_owned();
            (key, value)
        })
        .collect();
    elem.clear_attributes();
    for (key, value) in attrs {
        let new_value = if key == "ProjectID" || key.ends_with(":ProjectID") {
            String::from("0123456789abcdef0123456789abcdef")
        } else {
            redact_source_location(&value)
        };
        elem.push_attribute((key.as_str(), new_value.as_str()));
    }
}

fn redact_source_location(text: &str) -> String {
    for marker in ["rootfscpp/", "cpp/"] {
        if let Some(idx) = text.rfind(marker) {
            return text[idx..].to_string();
        }
    }
    text.to_string()
}

fn redact_cpp_paths(text: &str) -> String {
    use std::sync::OnceLock;
    static RE_CPP_PATH: OnceLock<regex::Regex> = OnceLock::new();
    let re_cpp_path = RE_CPP_PATH.get_or_init(|| {
        regex::Regex::new(r#"(?:\.\./|/)?(?:[^\s<>"|]*/)+((?:cpp|rootfscpp)/)"#)
            .expect("static regex compiles")
    });
    re_cpp_path.replace_all(text, "$1").into_owned()
}

/// Rewrite a `.xo` ZIP in place so two invocations on the same inputs
/// produce semantically-equal outputs.
///
///   - ZIP timestamps are zeroed to the MS-DOS epoch.
///   - `*.rpt` `Date:` lines are rewritten to the epoch.
///   - `*.xml` entries have `xilinx:coreCreationDateTime`,
///     `SourceLocation` absolute paths, and `ProjectID` redacted.
///
/// Idempotent.
pub fn redact_xo(path: &Utf8Path) -> Result<()> {
    rewrite_xo(path, &[])
}

/// Normalize the final inventory in name order. Stage the new archive beside
/// the original so a bad member or report leaves the Vivado output intact.
pub(super) fn rewrite_xo(path: &Utf8Path, reports: &[(Utf8PathBuf, String)]) -> Result<()> {
    enum Source<'a> {
        Member(usize),
        Report(&'a Utf8Path),
    }

    // Standalone redaction writes through a symlink, as File::create would.
    let target = if reports.is_empty() {
        path.canonicalize()?
    } else {
        path.as_std_path().to_owned()
    };
    let file = File::open(&target)?;
    let permissions = file.metadata()?.permissions();
    let mut archive = zip::ZipArchive::new(BufReader::new(file)).map_err(|e| {
        XilinxError::XoRedaction(format!("cannot open `{path}` as a zip archive: {e}"))
    })?;
    let mut entries = BTreeMap::new();
    for (index, name) in archive.file_names().enumerate() {
        let name = name.map_err(|e| {
            XilinxError::XoRedaction(format!(
                "cannot read the name of entry {index} in `{path}`: {e}"
            ))
        })?;
        // ZIP names can decode from a legacy code page. Look up the source
        // by index so re-encoding its name as UTF-8 cannot select another file.
        if entries.contains_key(name.as_ref()) {
            return Err(XilinxError::XoRedaction(format!(
                "duplicate entry `{name}` in `{path}`"
            )));
        }
        entries.insert(name.into_owned(), Source::Member(index));
    }
    // Report destinations replace existing members. Missing optional reports
    // remain absent and two supplied reports may not occupy the same path.
    for (_, name) in reports {
        entries.remove(name);
    }
    for (report, name) in reports.iter().filter(|(file, _)| file.is_file()) {
        if entries
            .insert(name.clone(), Source::Report(report))
            .is_some()
        {
            return Err(XilinxError::XoRedaction(format!(
                "cannot add report `{name}` to the bundled .xo: duplicate filename"
            )));
        }
    }

    let parent = target.parent().unwrap_or_else(|| std::path::Path::new("."));
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    let mut writer = zip::ZipWriter::new(BufWriter::new(tmp.as_file_mut()));
    for (name, source) in entries {
        match source {
            Source::Report(report) => write_entry(&mut writer, &name, File::open(report)?, 0o644),
            Source::Member(index) => {
                let entry = archive.by_index(index).map_err(|e| {
                    XilinxError::XoRedaction(format!("cannot read entry `{name}`: {e}"))
                })?;
                let mode = entry.unix_mode().unwrap_or(0o644) & 0o777;
                write_entry(&mut writer, &name, entry, mode)
            }
        }
        .map_err(|error| {
            XilinxError::XoRedaction(format!(
                "cannot rewrite entry `{name}` in `{path}`: {error}"
            ))
        })?;
    }
    writer
        .finish()
        .map_err(|e| {
            XilinxError::XoRedaction(format!("cannot finish writing the redacted .xo: {e}"))
        })?
        .flush()?;
    drop(archive);

    // Report bundles are shared build outputs. Standalone redaction keeps
    // the original mode instead of inheriting NamedTempFile's private mode.
    #[cfg(unix)]
    let permissions = if reports.is_empty() {
        permissions
    } else {
        use std::os::unix::fs::PermissionsExt;
        std::fs::Permissions::from_mode(0o644)
    };
    tmp.as_file().set_permissions(permissions)?;
    tmp.persist(target).map_err(|e| {
        XilinxError::XoRedaction(format!(
            "cannot replace `{path}` with the redacted archive: {e}"
        ))
    })?;
    Ok(())
}

/// Write each payload in one call. The DEFLATE output depends on write
/// boundaries, so forwarding arbitrary read chunks breaks byte idempotence.
fn write_entry(
    writer: &mut zip::ZipWriter<impl Write + Seek>,
    name: &str,
    mut source: impl Read,
    mode: u32,
) -> Result<()> {
    let opts = SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated)
        .last_modified_time(zip::DateTime::default());
    if name.ends_with('/') {
        writer.add_directory(name, opts.unix_permissions(0o755))?;
        return Ok(());
    }
    let mut bytes = Vec::new();
    source.read_to_end(&mut bytes)?;
    let text = || std::str::from_utf8(&bytes).ok();
    let normalized = match name.rsplit_once('.') {
        Some((_, "rpt")) => text().map(redact_rpt),
        Some((_, "xml")) => text().map(redact_xml_payload),
        _ => None,
    };
    writer.start_file(name, opts.unix_permissions(mode))?;
    writer.write_all(normalized.as_ref().map_or(&bytes, String::as_bytes))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_sandbox_cpp_paths_from_reports() {
        let left =
            "../home/.cache/bazel/_bazel_1000/sandbox/processwrapper-sandbox/62/execroot/_main/\
             bazel-out/k8-fastbuild/bin/tests/functional/reproducibility/vadd-xo.tapa/cpp/VecAdd.cpp:31";
        let right =
            "../home/.cache/bazel/_bazel_1000/sandbox/processwrapper-sandbox/54/execroot/_main/\
             bazel-out/k8-fastbuild/bin/tests/apps/vadd/vadd-xo.tapa/cpp/VecAdd.cpp:31";

        assert_eq!(
            redact_rpt(&format!("| interface | s_axilite | {left} in vecadd |")),
            redact_rpt(&format!("| interface | s_axilite | {right} in vecadd |")),
        );
        let xml = redact_xml_payload(&format!(r#"<Pragma location="{left}" SOURCE="{left}"/>"#));
        assert!(xml.contains(r#"location="cpp/VecAdd.cpp:31""#));
        assert!(xml.contains(r#"SOURCE="cpp/VecAdd.cpp:31""#));
    }

    #[test]
    fn redact_xo_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("k.xo")).unwrap();
        // Cross enough DEFLATE blocks for chunk-dependent encoding to
        // become visible after decompressing and rewriting the archive.
        let rtl = "wire signal_a = signal_b;\n".repeat(80_000);
        crate::util::write_xo(&path, &[("src.v", &rtl)]);
        redact_xo(&path).unwrap();
        let first = std::fs::read(&path).unwrap();
        redact_xo(&path).unwrap();
        let second = std::fs::read(&path).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn unreadable_member_does_not_silently_disappear() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("k.xo")).unwrap();
        crate::util::write_xo(&path, &[("bad.v", "bad"), ("other.v", "other")]);
        let mut damaged = std::fs::read(&path).unwrap();
        // Damage only the first local header. Both names remain in the ZIP directory.
        damaged[0] ^= 1;
        std::fs::write(&path, &damaged).unwrap();
        assert!(redact_xo(&path).unwrap_err().to_string().contains("bad.v"));
        assert_eq!(std::fs::read(path).unwrap(), damaged);
    }

    #[test]
    fn redact_xml_rewrites_timestamp_sourceloc_projectid() {
        let input = r#"<root>
  <xilinx:coreCreationDateTime>2024-05-17T09:15:30Z</xilinx:coreCreationDateTime>
  <SourceLocation>/work/alice/build/cpp/foo.cc</SourceLocation>
  <meta ProjectID="deadbeefcafebabe0123456789abcdef"/>
</root>"#;
        let out = redact_xml_payload(input);
        assert!(out.contains("<xilinx:coreCreationDateTime>1980-01-01T00:00:00Z"));
        assert!(out.contains("<SourceLocation>cpp/foo.cc</SourceLocation>"));
        assert!(out.contains(r#"ProjectID="0123456789abcdef0123456789abcdef""#));
    }

    /// Redaction decodes text and attributes on the way in and re-escapes on
    /// the way out, so an entity that survives the trip must come back out
    /// exactly once-escaped. Reading text without expanding entities still
    /// round-trips every other case, and turns this one into `&amp;amp;`.
    #[test]
    fn redact_xml_preserves_entities_exactly_once() {
        let input = r#"<root>
  <SourceLocation>/work/a&amp;b/cpp/foo.cc</SourceLocation>
  <meta note="x &lt; y &amp;&amp; y &gt; z"/>
</root>"#;
        let out = redact_xml_payload(input);
        assert!(
            out.contains("<SourceLocation>cpp/foo.cc</SourceLocation>"),
            "path still redacted with entities present: {out}"
        );
        assert!(
            !out.contains("&amp;amp;") && !out.contains("&amp;lt;"),
            "entities double-escaped: {out}"
        );
        assert!(
            out.contains(r#"note="x &lt; y &amp;&amp; y &gt; z""#),
            "attribute entities not preserved: {out}"
        );
    }

    #[test]
    fn redaction_rewrites_remote_rootfscpp_paths() {
        let input = "\
<SourceLocation>/tmp/tapa-remote/tapa-1-2-0/rootfscpp/Add.cpp:15</SourceLocation>\n\
| /tmp/tapa-remote/tapa-1-2-0/rootfscpp/Mmap2Stream.cpp:27:20 |\n";
        let xml = redact_xml_payload(input);
        assert!(xml.contains("<SourceLocation>rootfscpp/Add.cpp:15</SourceLocation>"));
        assert!(xml.contains("| rootfscpp/Mmap2Stream.cpp:27:20 |"));
    }

    #[test]
    fn redact_rpt_rewrites_date_line() {
        let input = "\
Copyright ...\n\
Date:           Fri Mar 14 10:20:30 2025\n\
--+--\n";
        let out = redact_rpt(input);
        assert!(out.contains("Date:           Tue Jan 01 00:00:00 1980"));
    }

    #[test]
    fn redact_xo_applies_payload_redaction() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("k.xo")).unwrap();
        crate::util::write_xo(
            &path,
            &[(
                "ip/meta.xml",
                "<xilinx:coreCreationDateTime>2024-05-17T09:15:30Z</xilinx:coreCreationDateTime>",
            )],
        );
        redact_xo(&path).unwrap();
        let mut z =
            zip::ZipArchive::new(std::io::Cursor::new(std::fs::read(&path).unwrap())).unwrap();
        let mut body = String::new();
        z.by_name("ip/meta.xml")
            .unwrap()
            .read_to_string(&mut body)
            .unwrap();
        assert!(body.contains("1980-01-01T00:00:00Z"));
    }

    #[test]
    fn redact_xo_preserves_directory_entry_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = Utf8PathBuf::from_path_buf(tmp.path().join("k.xo")).unwrap();
        let f = std::fs::File::create(&path).unwrap();
        let mut zw = zip::ZipWriter::new(f);
        zw.add_directory(
            "ip_repo/tapa_xrtl_Cannon_1_0/src/",
            SimpleFileOptions::default().unix_permissions(0o755),
        )
        .unwrap();
        zw.start_file(
            "ip_repo/tapa_xrtl_Cannon_1_0/src/Cannon.v",
            SimpleFileOptions::default().unix_permissions(0o644),
        )
        .unwrap();
        zw.write_all(b"module Cannon; endmodule\n").unwrap();
        zw.finish().unwrap();

        redact_xo(&path).unwrap();

        let mut z =
            zip::ZipArchive::new(std::io::Cursor::new(std::fs::read(&path).unwrap())).unwrap();
        let dir = z.by_name("ip_repo/tapa_xrtl_Cannon_1_0/src/").unwrap();
        let mode = dir.unix_mode().unwrap_or_default();
        assert_ne!(
            mode & 0o170_000,
            0o100_000,
            "directory entry was rewritten as a regular file: {mode:o}",
        );
        assert_eq!(mode & 0o777, 0o755);
    }
}
