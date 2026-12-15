use std::path::Path;

pub fn write_archive(path: &Path, entries: &[(&str, &str)]) {
    use std::io::Write as _;

    let mut archive = zip::ZipWriter::new(std::fs::File::create(path).expect("create archive"));
    let options = zip::write::SimpleFileOptions::default();
    for &(name, contents) in entries {
        archive.start_file(name, options).expect("start entry");
        archive.write_all(contents.as_bytes()).expect("write entry");
    }
    archive.finish().expect("finish archive");
}
