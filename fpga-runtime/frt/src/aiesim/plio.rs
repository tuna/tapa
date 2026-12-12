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

use std::io::{self, Write};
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

/// Parses output text as it is appended.
#[derive(Default)]
pub struct LineParser {
    partial: Vec<u8>,
    /// The time of each beat in nanoseconds; only `aiesimulator` stamps them.
    pub beat_times_ns: Vec<f64>,
}

impl LineParser {
    /// Appends the words of every line `bytes` completes to `words`.
    pub fn feed(&mut self, bytes: &[u8], words: &mut Vec<u32>) {
        self.partial.extend_from_slice(bytes);
        let Some(last_newline) = self.partial.iter().rposition(|&b| b == b'\n') else {
            return;
        };
        let complete: Vec<u8> = self.partial.drain(..=last_newline).collect();
        for line in String::from_utf8_lossy(&complete).lines() {
            self.line(line, words);
        }
    }

    fn line(&mut self, line: &str, words: &mut Vec<u32>) {
        let mut fields = line.split_whitespace();
        match fields.next() {
            Some("T") => {
                let value: f64 = fields.next().and_then(|v| v.parse().ok()).unwrap_or(0.0);
                let scale = match fields.next() {
                    Some("ps") => 1e-3,
                    Some("us") => 1e3,
                    _ => 1.0,
                };
                self.beat_times_ns.push(value * scale);
            }
            Some("TLAST") | None => {}
            Some(first) => {
                for word in std::iter::once(first).chain(fields) {
                    let value = word
                        .parse::<i32>()
                        .map(i32::cast_unsigned)
                        .or_else(|_| word.parse::<u32>());
                    if let Ok(value) = value {
                        words.push(value);
                    }
                }
            }
        }
    }
}

/// Where a replayed output first departs from what software simulation
/// pushed on it: the same words, then only the zero padding that rounds
/// the last transfer up, are a match.
pub fn first_mismatch(got: &[u32], want: &[u32], transfer_words: usize) -> Option<usize> {
    let padded = want.len().next_multiple_of(transfer_words.max(1));
    let expected = want.iter().chain(std::iter::repeat(&0)).take(padded);
    if let Some(index) = got.iter().zip(expected).position(|(got, want)| got != want) {
        return Some(index);
    }
    if got.len() < want.len() {
        Some(got.len())
    } else {
        (got.len() > padded).then_some(padded)
    }
}

/// `, beats at <first>..<last> ns (<mean> ns apart)`, or nothing when no
/// beat was timed.
pub fn timing(beat_times_ns: &[f64]) -> String {
    let (Some(first), Some(last)) = (beat_times_ns.first(), beat_times_ns.last()) else {
        return String::new();
    };
    // A lone beat has no interval to average.
    let gaps = u32::try_from(beat_times_ns.len() - 1).unwrap_or(u32::MAX);
    let spacing = if gaps > 0 {
        format!(" ({:.2} ns apart)", (last - first) / f64::from(gaps))
    } else {
        String::new()
    };
    format!(", beats at {first:.1}..{last:.1} ns{spacing}")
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

        let mut parser = LineParser::default();
        let mut words = Vec::new();
        parser.feed(b"T 6956800 ps\n0 1 2", &mut words);
        assert_eq!(words, [] as [u32; 0], "a partial line waits");
        parser.feed(b" 3\nT 6960 ns\nTLAST\n-1 5 6 7\n", &mut words);
        assert_eq!(words, [0, 1, 2, 3, 0xffff_ffff, 5, 6, 7]);
        assert_eq!(parser.beat_times_ns, [6956.8, 6960.0]);
    }

    #[test]
    fn a_replayed_output_matches_up_to_zero_padding_of_its_last_transfer() {
        assert_eq!(first_mismatch(&[1, 2], &[1, 2], 1), None);
        assert_eq!(first_mismatch(&[1], &[1, 2], 1), Some(1), "short");
        assert_eq!(
            first_mismatch(&[1, 2, 1, 2], &[1, 2], 1),
            Some(2),
            "surplus"
        );
        assert_eq!(first_mismatch(&[9], &[], 1), Some(0));
        assert_eq!(first_mismatch(&[1, 2, 3, 0], &[1, 2, 3], 4), None);
        assert_eq!(
            first_mismatch(&[1, 2, 3, 4], &[1, 2, 3], 4),
            Some(3),
            "padding is zero"
        );
        assert_eq!(
            first_mismatch(&[1, 2, 0, 0, 0], &[1, 2], 4),
            Some(4),
            "one transfer only"
        );
        assert_eq!(
            first_mismatch(&[1, 2, 9, 0, 0], &[1, 2], 4),
            Some(2),
            "nonzero padding precedes the surplus transfer"
        );
        let padded = [1, 2, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            first_mismatch(&padded, &[1, 2], 12),
            None,
            "a partial last beat"
        );
        let mut nonzero = padded;
        nonzero[3] = 9;
        assert_eq!(first_mismatch(&nonzero, &[1, 2], 12), Some(3));
        assert_eq!(first_mismatch(&[1, 3], &[1, 2], 1), Some(1), "differs");
    }
}
