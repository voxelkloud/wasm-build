//! XYZ: numbers separated by whitespace, and nothing else.
//!
//! No header, no magic, no declared column meaning — which makes it the format
//! with the most guessing per byte. The guessing is bounded by convention: the
//! column count decides, because every writer in the wild uses one of four
//! shapes and none of them are ambiguous with each other.

use super::{widen_8_to_16, ParsedPoints};

/// What a row's column count means.
///
/// | columns | meaning |
/// | --- | --- |
/// | 3 | X Y Z |
/// | 4 | X Y Z intensity |
/// | 6 | X Y Z R G B |
/// | 7 | X Y Z intensity R G B |
///
/// Anything else keeps the first three and drops the rest, because a row this
/// cannot name is still a point and refusing the file over its fourth column
/// would be worse than ignoring it.
fn columns_of(count: usize) -> (bool, bool) {
    match count {
        4 => (true, false),
        6 => (false, true),
        7 => (true, true),
        _ => (false, false),
    }
}

/// Whether a buffer looks like XYZ.
///
/// The test is deliberately strict — this is the fallback every unrecognised
/// buffer falls into, so it has to reject a stray text file rather than parse
/// half of one. Two things must hold: the bytes are plausible text, and the
/// first line that is not a comment parses as at least three numbers.
pub fn looks_like_xyz(head: &[u8]) -> bool {
    if head.is_empty() {
        return false;
    }
    // A NUL in the first block means binary, whatever else is in there.
    if head.contains(&0) {
        return false;
    }
    let mut counted = false;
    for line in head.split(|b| *b == b'\n') {
        let text = match std::str::from_utf8(line) {
            Ok(t) => t.trim(),
            Err(_) => return false,
        };
        if text.is_empty() || text.starts_with('#') || text.starts_with("//") {
            continue;
        }
        // A Leica `.pts` opens with its point count, alone on a line. `parse`
        // drops it with every other row too short to be a point.
        if !counted && text.bytes().all(|b| b.is_ascii_digit()) {
            counted = true;
            continue;
        }
        let fields: Vec<&str> = split_row(text).collect();
        if fields.len() < 3 {
            return false;
        }
        return fields[..3].iter().all(|f| f.parse::<f64>().is_ok());
    }
    false
}

/// Split a row on whitespace, commas or semicolons.
///
/// All three appear in files called `.xyz`, and a CSV export is the same data
/// with a different separator rather than a different format.
fn split_row(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || c == ',' || c == ';')
        .filter(|f| !f.is_empty())
}

/// Parse an XYZ buffer.
///
/// @returns the points, or `None` when no row parsed — an empty result and a
///   file of headers are the same thing to a caller, and neither is a cloud.
pub fn parse(bytes: &[u8]) -> Option<ParsedPoints> {
    let text = std::str::from_utf8(bytes).ok()?;

    // Sized from the first rows: a whole-file scan to count lines would read
    // every byte twice for a number the allocator only needs approximately.
    let estimate = estimate_rows(text);
    let mut points = ParsedPoints::with_capacity(estimate);
    let mut rgb: Vec<[u16; 3]> = Vec::new();
    let mut intensity: Vec<u16> = Vec::new();
    let mut shape: Option<(bool, bool)> = None;
    let mut max_channel = 0f64;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with("//") {
            continue;
        }
        let fields: Vec<&str> = split_row(trimmed).collect();
        if fields.len() < 3 {
            continue;
        }
        let (x, y, z) = match (
            fields[0].parse::<f64>(),
            fields[1].parse::<f64>(),
            fields[2].parse::<f64>(),
        ) {
            (Ok(x), Ok(y), Ok(z)) => (x, y, z),
            // A header row that survived the comment check, or a truncated last
            // line. Skipping beats aborting a million-point file over one row.
            _ => continue,
        };

        // The shape is decided by the FIRST data row and then held, so a
        // truncated final line cannot change how the file is read.
        let (has_intensity, has_rgb) = *shape.get_or_insert_with(|| columns_of(fields.len()));

        points.x.push(x);
        points.y.push(y);
        points.z.push(z);

        if has_intensity {
            intensity.push(parse_channel(fields.get(3)).unwrap_or(0.0) as u16);
        }
        if has_rgb {
            let base = if has_intensity { 4 } else { 3 };
            let mut channels = [0u16; 3];
            for c in 0..3 {
                let value = parse_channel(fields.get(base + c)).unwrap_or(0.0);
                if value > max_channel {
                    max_channel = value;
                }
                channels[c] = value.clamp(0.0, 65535.0) as u16;
            }
            rgb.push(channels);
        }
    }

    if points.is_empty() {
        return None;
    }

    if !rgb.is_empty() {
        // 8-bit unless something exceeded it. Deciding once from the whole file
        // rather than per value is the same rule the LAS colour decoder uses,
        // and for the same reason: a per-value guess destroys the hue of any
        // genuinely 16-bit channel that happens to land below 255.
        if max_channel <= 255.0 {
            for channels in &mut rgb {
                for c in channels.iter_mut() {
                    *c = widen_8_to_16(*c);
                }
            }
        }
        points.rgb = Some(rgb);
    }
    if !intensity.is_empty() {
        points.intensity = Some(intensity);
    }
    Some(points)
}

fn parse_channel(field: Option<&&str>) -> Option<f64> {
    field.and_then(|f| f.parse::<f64>().ok())
}

/// Rows the file probably has, from the average length of its first few.
fn estimate_rows(text: &str) -> usize {
    let sample: Vec<&str> = text.lines().take(16).collect();
    if sample.is_empty() {
        return 0;
    }
    let average = sample.iter().map(|l| l.len() + 1).sum::<usize>() / sample.len();
    if average == 0 {
        0
    } else {
        text.len() / average
    }
}
