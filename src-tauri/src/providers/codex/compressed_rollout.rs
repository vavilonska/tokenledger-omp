use std::{fs::File, io::Read};

use zstd::stream::read::Decoder;

use crate::providers::log_usage::{guarded_fingerprint, LogFileFingerprint};

const MAX_COMPRESSED_BYTES: u64 = 256 * 1024 * 1024;
const MAX_DECOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
const MAX_WINDOW_LOG: u32 = 23; // 8 MiB of history, independent of the output limit.

pub(super) fn read(file: &File, fingerprint: LogFileFingerprint) -> Option<String> {
    let text = decode(file, fingerprint.size, MAX_DECOMPRESSED_BYTES)?;
    (guarded_fingerprint(file) == Some(fingerprint)).then_some(text)
}

fn decode(source: impl Read, size: u64, output_limit: u64) -> Option<String> {
    if size > MAX_COMPRESSED_BYTES {
        return None;
    }

    // Bound reads below the decoder's buffer. Exactly one byte of allowance must
    // remain at EOF, even if a growing file appended another valid frame.
    let mut input = source.take(size + 1);
    let mut decoder = Decoder::new(&mut input).ok()?;
    decoder.window_log_max(MAX_WINDOW_LOG).ok()?;
    let mut text = String::new();
    decoder
        .by_ref()
        .take(output_limit)
        .read_to_string(&mut text)
        .ok()?;

    // At the limit, still require a clean end of the entire frame sequence
    // (including checksums) without growing the output allocation for a probe.
    if decoder.read(&mut [0]).ok()? != 0 || input.limit() != 1 {
        return None;
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use zstd::stream::write::Encoder;

    use super::*;

    fn frame(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = Encoder::new(Vec::new(), 1).unwrap();
        encoder.include_checksum(true).unwrap();
        encoder.write_all(bytes).unwrap();
        encoder.finish().unwrap()
    }

    fn unpack(data: &[u8], limit: u64) -> Option<String> {
        decode(data, data.len() as u64, limit)
    }

    #[test]
    fn reads_concatenated_frames_with_one_utf8_and_output_budget() {
        let text = "{\"key\":\"值\"}\n{}\n";
        let (first, second) = text.as_bytes().split_at(9);
        let data = [frame(first), frame(second)].concat();
        let size = text.len() as u64;
        assert_eq!(unpack(&data, size).as_deref(), Some(text));
        assert!(unpack(&data, size - 1).is_none());
        assert!(unpack(&frame(&[b'a'; 8192]), 128).is_none());
    }

    #[test]
    fn rejects_missing_or_truncated_frames_and_bad_checksums() {
        let mut data = frame(b"{}\n");
        for end in 0..data.len() {
            assert!(unpack(&data[..end], 3).is_none());
        }
        *data.last_mut().unwrap() ^= 1;
        assert!(unpack(&data, 3).is_none());
    }

    #[test]
    fn rejects_junk_partial_frames_and_invalid_utf8_after_valid_data() {
        let mut partial = frame(b"next\n");
        partial.pop();
        for suffix in [b"garbage".to_vec(), partial, frame(b"\xff")] {
            let data = [frame(b"{}\n"), suffix].concat();
            assert!(unpack(&data, MAX_DECOMPRESSED_BYTES).is_none());
        }
    }

    #[test]
    fn rejects_growth_short_reads_and_oversized_compressed_input() {
        let data = frame(b"{}\n");
        let size = data.len() as u64;
        let mut source = data.as_slice();
        assert!(decode(&mut source, MAX_COMPRESSED_BYTES + 1, 3).is_none());
        assert_eq!(source, data.as_slice());
        assert!(decode(source, size + 1, 3).is_none());
        let grown = [data, frame(b"")].concat();
        assert!(decode(grown.as_slice(), size, 3).is_none());
    }

    #[test]
    fn rejects_an_excessive_window_even_on_a_later_frame() {
        let mut encoder = Encoder::new(Vec::new(), 1).unwrap();
        encoder.window_log(MAX_WINDOW_LOG + 1).unwrap();
        encoder.include_contentsize(false).unwrap();
        encoder.write_all(b"{}\n").unwrap();
        let data = [frame(b"{}\n"), encoder.finish().unwrap()].concat();
        assert!(unpack(&data, MAX_DECOMPRESSED_BYTES).is_none());
    }
}
