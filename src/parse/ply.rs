//! PLY: an ASCII header of property declarations, then the data three ways.
//!
//! The header is the format. It names elements in order, and for each element
//! the properties in the order they appear in a record — so reading the data
//! means walking the declarations and computing offsets, not knowing a layout
//! in advance. That is the whole reason PLY carries meshes, splats and scans
//! with the same parser.
//!
//! **Only the `vertex` element is read.** A PLY may declare faces, edges,
//! materials; none of them are points, and a list property (which faces use)
//! makes a record variable-length. The vertex element is first in every writer's
//! output, so the data is walked to its end and stopped there.

use super::{widen_8_to_16, ParsedPoints};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Encoding {
    Ascii,
    BinaryLittle,
    BinaryBig,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scalar {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    F32,
    F64,
}

impl Scalar {
    fn parse(name: &str) -> Option<Scalar> {
        Some(match name {
            "char" | "int8" => Scalar::I8,
            "uchar" | "uint8" => Scalar::U8,
            "short" | "int16" => Scalar::I16,
            "ushort" | "uint16" => Scalar::U16,
            "int" | "int32" => Scalar::I32,
            "uint" | "uint32" => Scalar::U32,
            "float" | "float32" => Scalar::F32,
            "double" | "float64" => Scalar::F64,
            _ => return None,
        })
    }

    fn size(self) -> usize {
        match self {
            Scalar::I8 | Scalar::U8 => 1,
            Scalar::I16 | Scalar::U16 => 2,
            Scalar::I32 | Scalar::U32 | Scalar::F32 => 4,
            Scalar::F64 => 8,
        }
    }

    fn read(self, bytes: &[u8], big_endian: bool) -> f64 {
        macro_rules! num {
            ($t:ty, $n:expr) => {{
                let mut buf = [0u8; $n];
                buf.copy_from_slice(&bytes[..$n]);
                if big_endian {
                    <$t>::from_be_bytes(buf) as f64
                } else {
                    <$t>::from_le_bytes(buf) as f64
                }
            }};
        }
        match self {
            Scalar::I8 => bytes[0] as i8 as f64,
            Scalar::U8 => bytes[0] as f64,
            Scalar::I16 => num!(i16, 2),
            Scalar::U16 => num!(u16, 2),
            Scalar::I32 => num!(i32, 4),
            Scalar::U32 => num!(u32, 4),
            Scalar::F32 => num!(f32, 4),
            Scalar::F64 => num!(f64, 8),
        }
    }
}

struct Property {
    name: String,
    scalar: Scalar,
    /// Byte offset within one binary record. Meaningless for ascii.
    offset: usize,
    /// A `property list`, which makes the record variable-length.
    is_list: bool,
}

struct Element {
    name: String,
    count: usize,
    properties: Vec<Property>,
    /// `None` when any property is a list.
    stride: Option<usize>,
}

struct Header {
    encoding: Encoding,
    elements: Vec<Element>,
    data_at: usize,
}

/// Which property carries which meaning.
///
/// The names are the ones the ecosystem settled on: `x`/`y`/`z` always,
/// `red`/`green`/`blue` from the original spec, `r`/`g`/`b` from everything
/// that came after, and `diffuse_red` from the material extension that
/// MeshLab and CloudCompare both emit.
fn role_of(name: &str) -> Option<Role> {
    Some(match name {
        "x" => Role::X,
        "y" => Role::Y,
        "z" => Role::Z,
        "red" | "r" | "diffuse_red" => Role::Red,
        "green" | "g" | "diffuse_green" => Role::Green,
        "blue" | "b" | "diffuse_blue" => Role::Blue,
        "intensity" | "scalar_Intensity" | "scalar_intensity" => Role::Intensity,
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    X,
    Y,
    Z,
    Red,
    Green,
    Blue,
    Intensity,
}

/// Read the header, which is ASCII whatever the data is.
fn parse_header(bytes: &[u8]) -> Option<Header> {
    let end = super::find(bytes, b"end_header")?;
    // Past the token and its line ending, whichever kind.
    let mut data_at = end + b"end_header".len();
    while data_at < bytes.len() && (bytes[data_at] == b'\r' || bytes[data_at] == b'\n') {
        data_at += 1;
        if bytes[data_at - 1] == b'\n' {
            break;
        }
    }
    let text = std::str::from_utf8(&bytes[..end]).ok()?;

    let mut encoding = None;
    let mut elements: Vec<Element> = Vec::new();

    for line in text.lines() {
        let mut words = line.split_whitespace();
        match words.next() {
            Some("format") => {
                encoding = Some(match words.next()? {
                    "ascii" => Encoding::Ascii,
                    "binary_little_endian" => Encoding::BinaryLittle,
                    "binary_big_endian" => Encoding::BinaryBig,
                    _ => return None,
                });
            }
            Some("element") => {
                let name = words.next()?.to_string();
                let count = words.next()?.parse::<usize>().ok()?;
                elements.push(Element {
                    name,
                    count,
                    properties: Vec::new(),
                    stride: Some(0),
                });
            }
            Some("property") => {
                let element = elements.last_mut()?;
                let kind = words.next()?;
                if kind == "list" {
                    // A list property has a count type and an item type, and
                    // its length is per record — so this element has no stride
                    // and cannot be indexed into.
                    let _count_type = words.next()?;
                    let _item_type = words.next()?;
                    let name = words.next()?.to_string();
                    element.stride = None;
                    element.properties.push(Property {
                        name,
                        scalar: Scalar::U8,
                        offset: 0,
                        is_list: true,
                    });
                } else {
                    let scalar = Scalar::parse(kind)?;
                    let name = words.next()?.to_string();
                    let offset = element.stride.unwrap_or(0);
                    if let Some(stride) = element.stride.as_mut() {
                        *stride += scalar.size();
                    }
                    element.properties.push(Property {
                        name,
                        scalar,
                        offset,
                        is_list: false,
                    });
                }
            }
            _ => {}
        }
    }

    Some(Header {
        encoding: encoding?,
        elements,
        data_at,
    })
}

/// Parse a PLY buffer.
pub fn parse(bytes: &[u8]) -> Option<ParsedPoints> {
    let header = parse_header(bytes)?;
    let vertex = header.elements.iter().find(|e| e.name == "vertex")?;
    if vertex.count == 0 {
        return None;
    }
    // Every vertex property must be fixed-width, or a record has no stride and
    // the positions cannot be located. No writer emits a list on `vertex`.
    if vertex.properties.iter().any(|p| p.is_list) {
        return None;
    }

    let mut roles: Vec<(Role, &Property)> = Vec::new();
    for property in &vertex.properties {
        if let Some(role) = role_of(&property.name) {
            roles.push((role, property));
        }
    }
    let get = |role: Role| roles.iter().find(|(r, _)| *r == role).map(|(_, p)| *p);
    let (px, py, pz) = (get(Role::X)?, get(Role::Y)?, get(Role::Z)?);
    let colour = match (get(Role::Red), get(Role::Green), get(Role::Blue)) {
        (Some(r), Some(g), Some(b)) => Some((r, g, b)),
        _ => None,
    };
    let intensity = get(Role::Intensity);

    let mut points = ParsedPoints::with_capacity(vertex.count.min(bytes.len()));
    let mut rgb = Vec::new();
    let mut intensities = Vec::new();
    // 8-bit unless something says otherwise, decided from the DECLARED type
    // rather than from the values: a `uchar` red is 0-255 by definition, and
    // scanning for a maximum would call an all-dark 16-bit cloud 8-bit.
    let eight_bit = colour.is_some_and(|(r, _, _)| r.scalar.size() == 1);

    match header.encoding {
        Encoding::Ascii => {
            let text = std::str::from_utf8(&bytes[header.data_at..]).ok()?;
            // Property ORDER is the column order in ascii, so the index of a
            // property in the declaration is the field to read.
            let index_of = |p: &Property| {
                vertex
                    .properties
                    .iter()
                    .position(|q| std::ptr::eq(q, p))
                    .unwrap_or(0)
            };
            let (ix, iy, iz) = (index_of(px), index_of(py), index_of(pz));
            let ic = colour.map(|(r, g, b)| (index_of(r), index_of(g), index_of(b)));
            let ii = intensity.map(index_of);

            for line in text.lines().take(vertex.count) {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() < vertex.properties.len() {
                    continue;
                }
                let value = |i: usize| fields[i].parse::<f64>().unwrap_or(0.0);
                points.x.push(value(ix));
                points.y.push(value(iy));
                points.z.push(value(iz));
                if let Some((r, g, b)) = ic {
                    rgb.push(channel_triple(value(r), value(g), value(b), eight_bit));
                }
                if let Some(i) = ii {
                    intensities.push(value(i).clamp(0.0, 65535.0) as u16);
                }
            }
        }
        Encoding::BinaryLittle | Encoding::BinaryBig => {
            let big = header.encoding == Encoding::BinaryBig;
            let stride = vertex.stride?;
            if stride == 0 {
                return None;
            }
            let data = &bytes[header.data_at.min(bytes.len())..];
            let available = data.len() / stride;
            // A file that claims more vertices than it holds is truncated;
            // reading what is there beats refusing all of it.
            let count = vertex.count.min(available);

            for i in 0..count {
                let record = &data[i * stride..(i + 1) * stride];
                let read = |p: &Property| p.scalar.read(&record[p.offset..], big);
                points.x.push(read(px));
                points.y.push(read(py));
                points.z.push(read(pz));
                if let Some((r, g, b)) = colour {
                    rgb.push(channel_triple(read(r), read(g), read(b), eight_bit));
                }
                if let Some(p) = intensity {
                    intensities.push(read(p).clamp(0.0, 65535.0) as u16);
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

fn channel_triple(r: f64, g: f64, b: f64, eight_bit: bool) -> [u16; 3] {
    let one = |v: f64| {
        let v = v.clamp(0.0, 65535.0) as u16;
        if eight_bit {
            widen_8_to_16(v.min(255))
        } else {
            v
        }
    };
    [one(r), one(g), one(b)]
}
