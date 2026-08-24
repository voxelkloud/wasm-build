//! E57, into the same records as everything else in this tier.
//!
//! The decoding is not here. `voxelkloud-io::e57` reads an E57 the same way for
//! the CLI and for a browser tab — the pose, the spherical conversion, the
//! points with no position and the scan a point came from are decided once, in
//! one place, and this file is the part that turns the result into LAS records.
//! A second E57 reader written for the tab is exactly the kind of thing that
//! agrees with the first one until it does not.
//!
//! WHAT THE TAB CANNOT DO is stream it. The converter reads a batch, writes it
//! and forgets it; here the whole cloud has to be resident before the
//! partitioner starts, so an E57 costs its points in f64 plus the records built
//! from them. That is what [`crate::MAX_POINTS`] is for, and the count is
//! checked BEFORE the decode rather than after it — an E57 declares how many
//! points it holds in its XML, so a file that will not fit can be refused for
//! the price of a header read instead of a dead tab.

use std::io::Cursor;

use voxelkloud_io::crs::{Crs, CrsFormat};
use voxelkloud_io::e57::{E57Points, BATCH};

use super::ParsedPoints;

/// Points, plus the one thing an E57 knows that PLY, PCD and XYZ do not.
pub struct ParsedE57 {
    pub points: ParsedPoints,
    /// The file's `coordinateMetadata`, when it turned out to be WKT.
    ///
    /// E57 has no structured field for a projection — this one is free text —
    /// so it is passed on only when it parses as WKT. A writer's freeform note
    /// about the site is not a coordinate system.
    pub wkt: Option<String>,
}

pub fn parse(bytes: &[u8], max_points: u64) -> Result<ParsedE57, String> {
    let mut reader = E57Points::open(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    let info = reader.info().clone();

    if info.point_count > max_points {
        return Err(format!(
            "this E57 declares {} points across {} scan(s), and building an octree in a browser \
             tab tops out around {max_points}. Convert it first — `voxelkloud convert` reads E57 \
             and writes a COPC that streams without any of this.",
            info.point_count,
            info.scans.len()
        ));
    }

    let capacity = info.point_count as usize;
    let mut points = ParsedPoints::with_capacity(capacity);
    if info.has_color {
        points.rgb = Some(Vec::with_capacity(capacity));
    }
    if info.has_intensity {
        points.intensity = Some(Vec::with_capacity(capacity));
    }
    points.source_id = Some(Vec::with_capacity(capacity));

    reader
        .read(BATCH, &mut |batch| {
            points.x.extend_from_slice(&batch.x);
            points.y.extend_from_slice(&batch.y);
            points.z.extend_from_slice(&batch.z);
            if let Some(rgb) = points.rgb.as_mut() {
                rgb.extend_from_slice(&batch.rgb);
            }
            if let Some(intensity) = points.intensity.as_mut() {
                intensity.extend_from_slice(&batch.intensity);
            }
            if let Some(source_id) = points.source_id.as_mut() {
                source_id.extend_from_slice(&batch.source_id);
            }
            Ok(())
        })
        .map_err(|e| e.to_string())?;

    let wkt = info
        .coordinate_metadata
        .as_deref()
        .and_then(Crs::from_string)
        .filter(|crs| crs.format == CrsFormat::Wkt)
        .map(|crs| crs.raw);

    Ok(ParsedE57 { points, wkt })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::e57::{E57Writer, Record, RecordDataType, RecordValue};

    use crate::parse::{sniff, to_las_records, Kind};

    /// Two scans, one with colour, written in memory.
    fn fixture() -> Vec<u8> {
        let mut buffer = std::io::Cursor::new(Vec::new());
        {
            let mut writer = E57Writer::new(&mut buffer, "browser-tier").expect("creates");
            let coloured = vec![
                Record::CARTESIAN_X_F64,
                Record::CARTESIAN_Y_F64,
                Record::CARTESIAN_Z_F64,
                Record {
                    name: ::e57::RecordName::ColorRed,
                    data_type: RecordDataType::U8,
                },
                Record {
                    name: ::e57::RecordName::ColorGreen,
                    data_type: RecordDataType::U8,
                },
                Record {
                    name: ::e57::RecordName::ColorBlue,
                    data_type: RecordDataType::U8,
                },
            ];
            let mut first = writer.add_pointcloud("one", coloured).expect("adds");
            for i in 0..4 {
                first
                    .add_point(vec![
                        RecordValue::Double(f64::from(i)),
                        RecordValue::Double(0.0),
                        RecordValue::Double(0.0),
                        RecordValue::Integer(255),
                        RecordValue::Integer(0),
                        RecordValue::Integer(0),
                    ])
                    .expect("writes");
            }
            first.finalize().expect("finalises");

            let plain = vec![
                Record::CARTESIAN_X_F64,
                Record::CARTESIAN_Y_F64,
                Record::CARTESIAN_Z_F64,
            ];
            let mut second = writer.add_pointcloud("two", plain).expect("adds");
            for i in 0..3 {
                second
                    .add_point(vec![
                        RecordValue::Double(10.0 + f64::from(i)),
                        RecordValue::Double(0.0),
                        RecordValue::Double(0.0),
                    ])
                    .expect("writes");
            }
            second.finalize().expect("finalises");
            writer.finalize().expect("finalises");
        }
        buffer.into_inner()
    }

    #[test]
    fn an_e57_is_recognised_by_its_signature() {
        assert_eq!(sniff(&fixture()), Some(Kind::E57));
        // Eight bytes, all of them: a file that only shares the first seven is
        // something else entirely.
        assert_eq!(sniff(b"ASTM-E5"), None);
    }

    #[test]
    fn every_scan_arrives_and_keeps_its_identity() {
        let parsed = parse(&fixture(), 1_000_000).expect("parses");
        let points = parsed.points;
        assert_eq!(points.len(), 7);
        // Colour is a property of the FILE, not of a scan: the second scan has
        // none, and its points still need a lane to sit in.
        let rgb = points.rgb.expect("the file has colour");
        assert_eq!(rgb[0], [65535, 0, 0]);
        assert_eq!(rgb[6], [65535, 65535, 65535], "white for no colour, not black");
        let source = points.source_id.expect("scans are numbered");
        assert_eq!(source[0], 1);
        assert_eq!(source[6], 2);
    }

    #[test]
    fn the_scan_a_point_came_from_survives_into_the_record() {
        let parsed = parse(&fixture(), 1_000_000).expect("parses");
        let las = to_las_records(&parsed.points);
        // Format 2, because the file has colour; point source id at byte 18,
        // where LAS keeps it in every legacy format.
        assert_eq!(las.point_format, 2);
        let last = &las.records[las.records.len() - las.stride..];
        assert_eq!(u16::from_le_bytes([last[18], last[19]]), 2);
    }

    #[test]
    fn a_file_too_large_for_a_tab_is_refused_before_it_is_decoded() {
        // Two points is over a limit of one, and the message has to say what to
        // do about it rather than just refusing.
        let Err(error) = parse(&fixture(), 1) else {
            panic!("a file over the limit must be refused");
        };
        assert!(error.contains("voxelkloud convert"), "{error}");
    }
}
