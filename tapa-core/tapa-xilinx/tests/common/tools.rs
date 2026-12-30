//! Synthetic tool responses shared by the Xilinx wrappers and CLI.

use tapa_xilinx::{MockToolRunner, ToolOutput};

/// Queue one successful invocation with empty stdout and stderr.
pub fn successful_tool(program: impl Into<String>) -> MockToolRunner {
    let runner = MockToolRunner::new();
    runner.push_ok(program, ToolOutput::default());
    runner
}

/// Build the ZIP bytes for a tool result or an on-disk input fixture.
#[track_caller]
pub fn zip_bytes<'a>(entries: impl IntoIterator<Item = (&'a str, &'a [u8])>) -> Vec<u8> {
    use std::io::{Cursor, Write as _};

    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, bytes) in entries {
        zip.start_file(name, zip::write::SimpleFileOptions::default())
            .expect("start ZIP entry");
        zip.write_all(bytes).expect("write ZIP entry");
    }
    zip.finish().expect("finish ZIP").into_inner()
}

/// A routed kernel clock at 300 MHz with the supplied slacks in ns.
pub fn timing_report(wns: f64, tns: f64) -> Vec<u8> {
    format!(
        "
| Clock Summary
| -------------

Clock   Waveform(ns)         Period(ns)      Frequency(MHz)
-----   ------------         ----------      --------------
ap_clk  {{0.000 1.667}}        3.333           300.030

| Intra Clock Table
| -----------------

Clock             WNS(ns)      TNS(ns)
-----             -------      -------
ap_clk{wns:>19.3}{tns:>13.3}

"
    )
    .into_bytes()
}
