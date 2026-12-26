//! PCD: the Point Cloud Library's format, three encodings deep.
//!
//! An ASCII header of parallel declarations — `FIELDS x y z rgb`, then a `SIZE`,
//! a `TYPE` and a `COUNT` for each — and then the data as text, as packed
//! binary, or as `binary_compressed`, which is the interesting one: PCL stores
//! it STRUCT OF ARRAYS and squeezes it with LZF, so the bytes have to be
//! inflated and then transposed before a record exists.
//!
//! **Colour is a float that is not a number.** PCL packs RGB into the 32 bits of
//! a `float` field, so reading it as one and rounding gives nonsense. It is read
//! back through its bit pattern, which is what every PCL reader does and what
//! the format's own documentation says to do.

use super::{widen_8_to_16, ParsedPoints};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Ascii,
    Binary,
    BinaryCompressed,
}

struct Field {
    name: String,
    size: usize,
    kind: char,
    count: usize,
    /// Byte offset within one packed record.
    offset: usize,
}

struct Header {
    fields: Vec<Field>,
    points: usize,
    encoding: Encoding,
    stride: usize,
    data_at: usize,
}

fn parse_header(bytes: &[u8]) -> Option<Header> {
    let head_end = super::find(bytes, b"DATA")?;
    // The DATA line runs to its newline; the payload starts after it.
    let mut data_at = head_end;
    while data_at < bytes.len() && bytes[data_at] != b'\n' {
        data_at += 1;
    }
    let data_line = std::str::from_utf8(&bytes[head_end..data_at]).ok()?;
    data_at += 1;

    let encoding = match data_line.split_whitespace().nth(1)? {
        "ascii" => Encoding::Ascii,
        "binary" => Encoding::Binary,
        "binary_compressed" => Encoding::BinaryCompressed,
        _ => return None,
    };

    let text = std::str::from_utf8(&bytes[..head_end]).ok()?;
    let mut names: Vec<String> = Vec::new();
    let mut sizes: Vec<usize> = Vec::new();
    let mut kinds: Vec<char> = Vec::new();
    let mut counts: Vec<usize> = Vec::new();
    let mut points = 0usize;
    let mut width = 0usize;
    let mut height = 1usize;

    for line in text.lines() {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("FIELDS") => names = words.map(|w| w.to_string()).collect(),
            Some("SIZE") => sizes = words.filter_map(|w| w.parse().ok()).collect(),
            Some("TYPE") => kinds = words.filter_map(|w| w.chars().next()).collect(),
            Some("COUNT") => counts = words.filter_map(|w| w.parse().ok()).collect(),
            Some("POINTS") => points = words.next()?.parse().ok()?,
            Some("WIDTH") => width = words.next()?.parse().ok()?,
            Some("HEIGHT") => height = words.next()?.parse().ok()?,
            _ => {}
        }
    }

    if names.is_empty() || sizes.len() != names.len() || kinds.len() != names.len() {
        return None;
    }
    // COUNT is optional and defaults to one per field.
    if counts.len() != names.len() {
        counts = vec![1; names.len()];
    }
    // POINTS is optional too; WIDTH * HEIGHT is the fallback the spec gives.
    if points == 0 {
        points = width.checked_mul(height)?;
    }
    if points == 0 {
        return None;
    }

    let mut fields = Vec::with_capacity(names.len());
    let mut offset = 0usize;
    for i in 0..names.len() {
        fields.push(Field {
            name: names[i].clone(),
            size: sizes[i],
            kind: kinds[i],
            count: counts[i],
            offset,
        });
        offset = sizes[i].checked_mul(counts[i])?.checked_add(offset)?;
    }

    if offset == 0 {
        return None;
    }

    Some(Header {
        fields,
        points,
        encoding,
        stride: offset,
        data_at,
    })
}

fn read_scalar(bytes: &[u8], size: usize, kind: char) -> f64 {
    match (kind, size) {
        ('F', 4) => f32::from_le_bytes(bytes[..4].try_into().unwrap()) as f64,
        ('F', 8) => f64::from_le_bytes(bytes[..8].try_into().unwrap()),
        ('U', 1) => bytes[0] as f64,
        ('U', 2) => u16::from_le_bytes(bytes[..2].try_into().unwrap()) as f64,
        ('U', 4) => u32::from_le_bytes(bytes[..4].try_into().unwrap()) as f64,
        ('I', 1) => bytes[0] as i8 as f64,
        ('I', 2) => i16::from_le_bytes(bytes[..2].try_into().unwrap()) as f64,
        ('I', 4) => i32::from_le_bytes(bytes[..4].try_into().unwrap()) as f64,
        _ => 0.0,
    }
}

/// The 32 bits of a packed `rgb`/`rgba` field, as bytes.
fn packed_rgb(bytes: &[u8]) -> [u16; 3] {
    let bits = u32::from_le_bytes(bytes[..4].try_into().unwrap());
    [
        widen_8_to_16(((bits >> 16) & 0xff) as u16),
        widen_8_to_16(((bits >> 8) & 0xff) as u16),
        widen_8_to_16((bits & 0xff) as u16),
    ]
}

/// Parse a PCD buffer.
pub fn parse(bytes: &[u8]) -> Option<ParsedPoints> {
    let header = parse_header(bytes)?;
    let index = |name: &str| header.fields.iter().position(|f| f.name == name);
    let (fx, fy, fz) = (index("x")?, index("y")?, index("z")?);
    // Four packed bytes or nothing: a narrower field is not this convention.
    let frgb = index("rgb")
        .or_else(|| index("rgba"))
        .filter(|&i| header.fields[i].size == 4 && header.fields[i].count > 0);
    let fi = index("intensity");

    let mut points = ParsedPoints::with_capacity(header.points.min(bytes.len()));
    let mut rgb = Vec::new();
    let mut intensities = Vec::new();

    match header.encoding {
        Encoding::Ascii => {
            let text = std::str::from_utf8(&bytes[header.data_at.min(bytes.len())..]).ok()?;
            // A field with COUNT n takes n columns, so a field's index is not
            // its column.
            let mut columns = Vec::with_capacity(header.fields.len());
            let mut width = 0usize;
            for field in &header.fields {
                columns.push(width);
                width = width.checked_add(field.count)?;
            }
            for line in text.lines().take(header.points) {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() < width {
                    continue;
                }
                let value = |i: usize| {
                    let field = fields.get(columns[i]);
                    field.and_then(|f| f.parse::<f64>().ok()).unwrap_or(0.0)
                };
                points.x.push(value(fx));
                points.y.push(value(fy));
                points.z.push(value(fz));
                if let Some(i) = frgb {
                    // In ascii the packed colour is written as the DECIMAL of
                    // its bit pattern, not as three numbers.
                    let bits = value(i) as u32;
                    rgb.push(packed_rgb(&bits.to_le_bytes()));
                }
                if let Some(i) = fi {
                    intensities.push(value(i).clamp(0.0, 65535.0) as u16);
                }
            }
        }
        Encoding::Binary | Encoding::BinaryCompressed => {
            let data = &bytes[header.data_at.min(bytes.len())..];
            let packed: Vec<u8> = if header.encoding == Encoding::Binary {
                data.to_vec()
            } else {
                decompress_soa(data, &header)?
            };
            let available = packed.len() / header.stride.max(1);
            let count = header.points.min(available);

            for i in 0..count {
                let record = &packed[i * header.stride..(i + 1) * header.stride];
                let read = |f: &Field| read_scalar(&record[f.offset..], f.size, f.kind);
                points.x.push(read(&header.fields[fx]));
                points.y.push(read(&header.fields[fy]));
                points.z.push(read(&header.fields[fz]));
                if let Some(i) = frgb {
                    rgb.push(packed_rgb(&record[header.fields[i].offset..]));
                }
                if let Some(i) = fi {
                    intensities.push(read(&header.fields[i]).clamp(0.0, 65535.0) as u16);
                }
            }
        }
    }

    if points.is_empty() {
        return None;
    }
    if !rgb.is_empty() {
        points.rgb = Some(rgb);
    }
    if !intensities.is_empty() {
        points.intensity = Some(intensities);
    }
    Some(points)
}

/// Inflate `binary_compressed` and transpose it back into records.
///
/// Two things at once, because PCL does two things: the payload is LZF-packed,
/// and what it packs is STRUCT OF ARRAYS — every point's `x`, then every
/// point's `y`, and so on. Inflating alone gives a buffer where no record is
/// contiguous.
fn decompress_soa(data: &[u8], header: &Header) -> Option<Vec<u8>> {
    if data.len() < 8 {
        return None;
    }
    let compressed = u32::from_le_bytes(data[0..4].try_into().ok()?) as usize;
    let uncompressed = u32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
    if compressed == 0 || uncompressed == 0 || data.len() < 8 + compressed {
        return None;
    }
    let soa = lzf_decompress(&data[8..8 + compressed], uncompressed)?;

    let stride = header.stride;
    let points = uncompressed / stride.max(1);
    let mut out = vec![0u8; points * stride];
    let mut read_at = 0usize;
    for field in &header.fields {
        let width = field.size * field.count;
        for point in 0..points {
            if read_at + width > soa.len() {
                return None;
            }
            let to = point * stride + field.offset;
            out[to..to + width].copy_from_slice(&soa[read_at..read_at + width]);
            read_at += width;
        }
    }
    Some(out)
}

/// LZF, the variant PCL writes.
///
/// Forty lines and no dependency. The alternative is a crate for a format used
/// by exactly one encoding of one input, and the algorithm is a back-reference
/// copy with a two-length encoding — small enough to read in one sitting, which
/// is the bar for vendoring anything.
fn lzf_decompress(input: &[u8], expected: usize) -> Option<Vec<u8>> {
    // `expected` is a number in the file. LZF cannot expand further than 264
    // bytes out of 3, so a claim past that is not worth allocating for.
    let mut out = Vec::with_capacity(expected.min(input.len().saturating_mul(88)));
    let mut at = 0usize;

    while at < input.len() {
        let control = input[at] as usize;
        at += 1;

        if control < 32 {
            // A literal run: `control + 1` bytes follow verbatim.
            let run = control + 1;
            if at + run > input.len() {
                return None;
            }
            out.extend_from_slice(&input[at..at + run]);
            at += run;
        } else {
            // A back reference. The top three bits are the length; 7 means the
            // length did not fit and a whole extra byte carries the rest.
            let mut length = control >> 5;
            if length == 7 {
                if at >= input.len() {
                    return None;
                }
                length += input[at] as usize;
                at += 1;
            }
            if at >= input.len() {
                return None;
            }
            let distance = ((control & 0x1f) << 8) | input[at] as usize;
            at += 1;

            let mut from = out.len().checked_sub(distance + 1)?;
            // Byte at a time, on purpose: the reference may overlap the output
            // it is producing, which is how LZF encodes a run.
            for _ in 0..length + 2 {
                let byte = *out.get(from)?;
                out.push(byte);
                from += 1;
            }
        }
    }

    if out.len() < expected {
        return None;
    }
    out.truncate(expected);
    Some(out)
}
