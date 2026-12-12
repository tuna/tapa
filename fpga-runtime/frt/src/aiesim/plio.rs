//! The PLIO text files the AI Engine simulators read and write.
//!
//! Every TAPA PLIO carries 32-bit words, so a file holds one beat per line
//! as decimal 32-bit integers. A `TLAST` line marks the beat on the line
//! after it, in the files the simulators write as in those they read: an
//! output file interleaves `T <time> <unit>` timestamp lines and `TLAST`
//! markers with the data lines, and every input beat follows a `TLAST`
//! line, as every beat into the AI Engine carries TLAST on hardware (the
//! interface holds a lone 32-bit word without it). A live input beat must
//! be visible before the simulator can produce a response.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::Path;

use super::POLL;
use std::num::NonZeroU32;

/// Send each complete beat immediately. At end of stream, pad the final
/// transfer to a whole number of beats and frames.
pub fn write_beats(
    mut out: impl Write,
    beat: NonZeroU32,
    transfer: NonZeroU32,
    words: impl IntoIterator<Item = u32>,
) -> io::Result<()> {
    let (beat, transfer) = (beat.get(), transfer.get());
    if !transfer.is_multiple_of(beat) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a {transfer}-word transfer cannot hold whole {beat}-word beats"),
        ));
    }
    let mut words = words.into_iter().fuse().peekable();
    let mut line = Vec::new();
    while words.peek().is_some() {
        for _ in 0..transfer / beat {
            line.clear();
            line.extend_from_slice(b"TLAST\n");
            for i in 0..beat {
                if i != 0 {
                    line.push(b' ');
                }
                write!(line, "{}", words.next().unwrap_or(0).cast_signed())?;
            }
            line.push(b'\n');
            out.write_all(&line)?;
        }
    }
    out.flush()
}

/// Read appended beats until the simulator exits or the consumer stops.
/// Only replay times its beats. The report needs the endpoints and gap count.
pub fn read_output(
    path: &Path,
    finished: impl Fn() -> bool,
    mut emit: impl FnMut(u32) -> bool,
) -> io::Result<String> {
    let (mut count, mut first, mut last) = (0u32, 0., 0.);
    let mut reader = None;
    let mut line = Vec::new();
    loop {
        // Check completion before reading, so we see the final write.
        let done = finished();
        if reader.is_none() {
            match File::open(path) {
                Ok(file) => reader = Some(BufReader::new(file)),
                // No file is created for an output the graph never writes.
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        if let Some(input) = &mut reader {
            input.read_until(b'\n', &mut line)?;
        }
        if !done && !line.ends_with(b"\n") {
            // The next append can finish this line, even mid-word.
            std::thread::sleep(POLL);
            continue;
        }
        if line.is_empty() {
            break;
        }
        let text = String::from_utf8_lossy(&line);
        let mut fields = text.split_whitespace();
        match fields.next() {
            Some("T") => {
                let value: f64 = fields.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
                let scale = match fields.next() {
                    Some("ps") => 1e-3,
                    Some("us") => 1e3,
                    _ => 1.0,
                };
                last = value * scale;
                if count == 0 {
                    first = last;
                }
                count = count.saturating_add(1);
            }
            Some("TLAST") | None => {}
            Some(word) => {
                for word in std::iter::once(word).chain(fields) {
                    let value = word
                        .parse::<i32>()
                        .map(i32::cast_unsigned)
                        .or_else(|_| word.parse::<u32>());
                    if value.is_ok_and(|word| !emit(word)) {
                        return Ok(String::new());
                    }
                }
            }
        }
        line.clear();
    }
    Ok(match count {
        0 => String::new(),
        1 => format!(", beats at {first:.1}..{last:.1} ns"),
        _ => {
            let mean = (last - first) / f64::from(count - 1);
            format!(", beats at {first:.1}..{last:.1} ns ({mean:.2} ns apart)")
        }
    })
}

/// Compare replay as the file is read. Any padding up to the end of the
/// final transfer is optional, but every padding word must be zero.
pub fn compare_output(
    path: &Path,
    want: &[u32],
    transfer_words: NonZeroU32,
) -> io::Result<(String, Option<usize>)> {
    let padded = want.len().next_multiple_of(transfer_words.get() as usize);

    let mut mismatch = None;
    let mut count = 0;
    let compare = |word| {
        if mismatch.is_none() && (count >= padded || word != want.get(count).copied().unwrap_or(0))
        {
            mismatch = Some((count, word));
        }
        count += 1;
        true
    };
    let timing = read_output(path, || true, compare)?;
    let mut line = format!("{count} of {} words{timing}", want.len());
    let index = mismatch
        .map(|(i, _)| i)
        .or_else(|| (count < want.len()).then_some(count));
    if let Some(i) = index {
        if let Some((_, got)) = mismatch.filter(|_| i < want.len()) {
            let _ = write!(
                line,
                ", first mismatch at word {i}: got {got}, expected {}",
                want[i]
            );
        } else {
            let _ = write!(line, ", unexpected data at word {i}");
        }
    }
    Ok((line, index))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_beats_pad_to_a_whole_transfer_and_output_timestamps_scale() {
        let beats = |beat: u32, transfer: u32, words: &[u32]| {
            let mut text = Vec::new();
            write_beats(
                &mut text,
                beat.try_into().unwrap(),
                transfer.try_into().unwrap(),
                words.iter().copied(),
            )
            .unwrap();
            String::from_utf8(text).unwrap()
        };
        assert_eq!(
            beats(4, 4, &[1, 2, 3, 0xffff_ffff, 5]),
            "TLAST\n1 2 3 -1\nTLAST\n5 0 0 0\n"
        );
        assert_eq!(
            beats(2, 4, &[1, 2]),
            "TLAST\n1 2\nTLAST\n0 0\n",
            "a partial frame is padded"
        );
        // aiesimulator applies a `TLAST` line to the beat after it: a lone
        // word with its `TLAST` after it waited forever in the interface.
        assert_eq!(beats(1, 1, &[63]), "TLAST\n63\n");

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("out");
        std::fs::write(&file, b"T 6956800 ps\n0 1 2 3\nT 6960 ns\nTLAST\n-1 5 6 7").unwrap();
        let want = [0, 1, 2, 3, 0xffff_ffff, 5, 6, 7];
        let (line, mismatch) = compare_output(&file, &want, NonZeroU32::new(4).unwrap()).unwrap();
        assert_eq!(mismatch, None);
        assert_eq!(
            line,
            "8 of 8 words, beats at 6956.8..6960.0 ns (3.20 ns apart)"
        );
        read_output(dir.path(), || true, |_| true).expect_err("an unreadable output is not empty");
    }

    #[test]
    fn a_replayed_output_matches_up_to_zero_padding_of_its_last_transfer() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("out");
        let check = |got: &[u32], want: &[u32], transfer: u32, mismatch| {
            let words = got.iter().map(u32::to_string).collect::<Vec<_>>().join(" ");
            std::fs::write(&file, words).unwrap();
            let (line, index) = compare_output(&file, want, transfer.try_into().unwrap()).unwrap();
            assert_eq!(index, mismatch, "{line}");
        };
        let pair = &[1, 2];
        check(pair, pair, 1, None);
        check(&[1], pair, 1, Some(1));
        check(&[1, 3], pair, 1, Some(1));
        check(&[1, 2, 1, 2], pair, 1, Some(2));
        check(&[9], &[], 1, Some(0));
        check(&[1, 2, 3, 0], &[1, 2, 3], 4, None);
        check(&[1, 2, 3, 4], &[1, 2, 3], 4, Some(3));
        // Nonzero padding precedes the surplus transfer.
        check(&[1, 2, 0, 0, 0], pair, 4, Some(4));
        check(&[1, 2, 9, 0, 0], pair, 4, Some(2));
        // Only part of the final transfer reached the last beat.
        check(&[1, 2, 0, 0, 0, 0, 0, 0], pair, 12, None);
        check(&[1, 2, 0, 9, 0, 0, 0, 0], pair, 12, Some(3));
    }
}
