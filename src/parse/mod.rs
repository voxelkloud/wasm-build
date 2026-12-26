//! The formats that are not LAS.
//!
//! PLY, PCD, XYZ and E57 have nothing structurally in common with each other or
//! with LAS — one is a header of property declarations, one a header of
//! parallel field arrays, one is numbers separated by spaces, and one is an XML
//! section at the end of the file over bitpacked binary sections. What they
//! share is that nobody indexed them, which is the whole reason this tier
//! exists.
//!
//! **They all become LAS records.** Not because LAS is special, but because the
//! rest of the pipeline already speaks it: the partitioner reads a position at
//! byte 0, `@voxelkloud/format-las` turns records into attributes for three
//! other drivers, and the renderer is written against what that produces. A
//! parser that invented its own record would need its own decoder, its own
//! attribute mapping and its own tests, all to describe the same points.
//!
//! So each parser fills a [`ParsedPoints`] and [`to_las_records`] writes the
//! LAS point format that fits: 2 when there is colour, 0 when there is not.

pub mod e57;
pub mod pcd;
pub mod ply;
pub mod xyz;

/// What every parser produces, before it becomes a record.
///
/// Positions in f64 because that is what the source formats carry — PLY and PCD
/// store floats, XYZ stores decimal text, and quantising is this module's job
/// rather than each parser's.
pub struct ParsedPoints {
    pub x: Vec<f64>,
    pub y: Vec<f64>,
    pub z: Vec<f64>,
    /// 16-bit per channel, already widened from 8-bit if that is what was read.
    pub rgb: Option<Vec<[u16; 3]>>,
    pub intensity: Option<Vec<u16>>,
    /// Which part of the source a point came from, for a format that holds more
    /// than one. Only E57 does: its scans become LAS point source ids, so a
    /// merged cloud can still be told apart by where it was measured.
    pub source_id: Option<Vec<u16>>,
}

impl ParsedPoints {
    pub fn with_capacity(n: usize) -> Self {
        Self {
            x: Vec::with_capacity(n),
            y: Vec::with_capacity(n),
            z: Vec::with_capacity(n),
            rgb: None,
            intensity: None,
            source_id: None,
        }
    }

    pub fn len(&self) -> usize {
        self.x.len()
    }

    pub fn is_empty(&self) -> bool {
        self.x.is_empty()
    }
}

/// A LAS record buffer plus the header facts the builder and the driver need.
pub struct LasRecords {
    pub records: Vec<u8>,
    pub point_format: u8,
    pub stride: usize,
    pub scale: [f64; 3],
    pub offset: [f64; 3],
    pub min: [f64; 3],
    pub max: [f64; 3],
}

/// Bytes of a LAS point format 0 record, and of format 2 with its colour.
const FORMAT_0_SIZE: usize = 20;
const FORMAT_2_SIZE: usize = 26;

/// Turn parsed points into LAS records.
///
/// The quantisation is the only decision here, and it is made from the data:
/// the offset is the extent's minimum, so every stored integer is non-negative,
/// and the scale is the coarsest power of ten that still resolves the extent
/// into an `i32` — floored at a millimetre, because no scanner in this tier
/// measures finer and a smaller scale would only buy overflow.
pub fn to_las_records(points: &ParsedPoints) -> LasRecords {
    let finite = |i: usize| {
        points.x[i].is_finite() && points.y[i].is_finite() && points.z[i].is_finite()
    };
    // A depth camera marks a pixel it could not measure with NaN, and an
    // organised PCD keeps every one of them. They are not points: quantised,
    // they would all land on the same corner of the cloud.
    let kept = (0..points.len()).filter(|&i| finite(i)).count();
    let (min, max) = extent(points, finite);

    let mut scale = [0.001f64; 3];
    for axis in 0..3 {
        let range = max[axis] - min[axis];
        // i32 spans ±2.1e9; leave a decade of headroom so a point exactly on
        // the maximum cannot round past it.
        let needed = range / 2.0e9;
        let mut s = 0.001f64;
        while s < needed {
            s *= 10.0;
        }
        scale[axis] = s;
    }
    let offset = min;

    let has_color = points.rgb.is_some();
    let point_format = if has_color { 2 } else { 0 };
    let stride = if has_color { FORMAT_2_SIZE } else { FORMAT_0_SIZE };

    let mut records = vec![0u8; kept * stride];
    let sources = (0..points.len()).filter(|&i| finite(i));
    for (record, i) in records.chunks_exact_mut(stride).zip(sources) {
        for (axis, value) in [points.x[i], points.y[i], points.z[i]].iter().enumerate() {
            let q = ((value - offset[axis]) / scale[axis]).round();
            let q = q.clamp(i32::MIN as f64, i32::MAX as f64) as i32;
            record[axis * 4..axis * 4 + 4].copy_from_slice(&q.to_le_bytes());
        }
        if let Some(intensity) = &points.intensity {
            record[12..14].copy_from_slice(&intensity[i].to_le_bytes());
        }
        // Point source id, which formats 0 and 2 keep at byte 18. Zero — what
        // the field means when nothing filled it — for every format that has
        // no notion of a source.
        if let Some(source_id) = &points.source_id {
            record[18..20].copy_from_slice(&source_id[i].to_le_bytes());
        }
        // Byte 14 is the return-number bit field. A synthesised record claims
        // one return of one, which is what every reader assumes of a format
        // that does not carry returns at all.
        record[14] = 0b0000_1001;
        if let Some(rgb) = &points.rgb {
            for channel in 0..3 {
                let at = 20 + channel * 2;
                record[at..at + 2].copy_from_slice(&rgb[i][channel].to_le_bytes());
            }
        }
    }

    LasRecords {
        records,
        point_format,
        stride,
        scale,
        offset,
        min,
        max,
    }
}

fn extent(points: &ParsedPoints, keep: impl Fn(usize) -> bool) -> ([f64; 3], [f64; 3]) {
    let mut min = [f64::INFINITY; 3];
    let mut max = [f64::NEG_INFINITY; 3];
    for i in (0..points.len()).filter(|&i| keep(i)) {
        for (axis, value) in [points.x[i], points.y[i], points.z[i]].iter().enumerate() {
            if *value < min[axis] {
                min[axis] = *value;
            }
            if *value > max[axis] {
                max[axis] = *value;
            }
        }
    }
    if min[0] > max[0] {
        return ([0.0; 3], [0.0; 3]);
    }
    (min, max)
}

/// Widen a colour channel that turned out to be 8-bit.
///
/// `v * 257` rather than `v << 8`, so 255 maps to 65535 exactly instead of
/// 65280 — a full-white point that came back one part in 256 dark is the kind
/// of error nobody sees and everybody inherits.
pub fn widen_8_to_16(value: u16) -> u16 {
    value * 257
}

/// Which parser a buffer belongs to, decided from its first bytes.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Kind {
    Las,
    Ply,
    Pcd,
    Xyz,
    E57,
}

/// Sniff the format.
///
/// Magic first, because PLY and PCD both declare themselves and LAS carries
/// `LASF`. XYZ is the fallback and has no magic at all — it is text with
/// numbers in it, so it is what a buffer is when it is nothing else and the
/// first line parses as coordinates.
pub fn sniff(bytes: &[u8]) -> Option<Kind> {
    if bytes.len() >= 4 && &bytes[0..4] == b"LASF" {
        return Some(Kind::Las);
    }
    if voxelkloud_io::e57::is_e57(bytes) {
        return Some(Kind::E57);
    }
    if bytes.len() >= 3 && &bytes[0..3] == b"ply" {
        return Some(Kind::Ply);
    }
    // PCD opens with a `#` comment line before VERSION in every writer's output,
    // so the token is searched for in the first block rather than at byte 0.
    let head = &bytes[..bytes.len().min(512)];
    if find(head, b"VERSION").is_some() && find(head, b"FIELDS").is_some() {
        return Some(Kind::Pcd);
    }
    if xyz::looks_like_xyz(head) {
        return Some(Kind::Xyz);
    }
    None
}

/// First occurrence of `needle` in `haystack`.
pub fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}
