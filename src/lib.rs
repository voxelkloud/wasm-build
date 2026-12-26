//! Build an octree in the browser.
//!
//! The single-file tier: a `.las` or `.laz` with no index, dropped on a page or
//! fetched from a URL, turned into the same streamable tree the converter
//! writes. No server, no upload, no conversion step the user has to know about.
//!
//! WHAT MAKES THIS DEFENSIBLE is that it is not a second implementation.
//! `voxelkloud-io::build` is the function `voxelkloud convert` calls, compiled
//! to a different target — so a cloud built here and the same cloud built on a
//! workstation are the same tree, node for node. A browser-only octree builder
//! would be a third spelling of a rule that already has two consumers, and the
//! two would agree right up until they did not.
//!
//! WHAT IT COSTS, measured on a real 20M-point tile: 31 seconds and 1.7 GB of
//! peak memory. The whole cloud is decoded into wasm memory and partitioned
//! there, so the peak is the records plus one partition of them, and the CLI
//! only avoids it by spilling to disk — a thing a browser tab cannot do.
//! [`MAX_POINTS`] refuses what will not fit rather than letting the tab die
//! without saying why.
//!
//! Those 31 seconds are SYNCHRONOUS. Nothing on the JS side runs during a
//! build — no timer fires, no promise resumes — so anything above a few million
//! points belongs in a worker. Progress is therefore PUSHED, not polled:
//! [`on_build_progress`] hands a callback that the decode loop calls from
//! inside itself, which in a worker means a `postMessage` while the main thread
//! is free to paint.

mod parse;

use std::cell::RefCell;

use laz::{LasZipDecompressor, LazVlr};
use voxelkloud_io::bounds::Bounds;
use voxelkloud_io::build::{build_subtree, indexing_cube, BuildOptions, BuiltNode, NodeSink};
use voxelkloud_io::las::{LasHeader, Vlr};
use voxelkloud_io::octree::OctreeKey;
use parse::{sniff, to_las_records, Kind};
use wasm_bindgen::prelude::*;

/// The most points this tier will build.
///
/// MEASURED, not guessed. A 20M-point LAS 1.2 tile — 28-byte records, 134 MB
/// compressed — peaks at 1.7 GB of resident memory and takes 31 seconds, of
/// which the partition is a small part and the laszip decode is most. Doubling
/// the points doubles both. A browser tab that asks for 3.5 GB is a tab that
/// gets killed, so the line goes here rather than at the 30M the address space
/// would technically allow.
///
/// Past this the honest answer is "convert it first", which is what the message
/// says — and `voxelkloud convert` exists precisely so that answer costs one
/// command.
pub const MAX_POINTS: u64 = 20_000_000;

fn err(e: impl std::fmt::Display) -> JsError {
    JsError::new(&e.to_string())
}

fn find_vlr<'a>(vlrs: &'a [Vlr], user_id: &str, record_id: u16) -> Option<&'a Vlr> {
    vlrs.iter()
        .find(|v| v.record_id == record_id && v.user_id == user_id)
}

/// One node of the built tree, as it sits in wasm memory.
struct Node {
    key: OctreeKey,
    records: Vec<u8>,
}

/// Collects finished nodes. The whole point of `NodeSink` is that a writer does
/// not have to; here the "writer" is a JS renderer that will ask for them one
/// at a time, so they stay put until it does.
struct Collect {
    nodes: Vec<Node>,
    max_level: u32,
}

impl NodeSink for Collect {
    fn node(&mut self, node: BuiltNode) -> voxelkloud_io::error::Result<()> {
        if node.key.level > self.max_level {
            self.max_level = node.key.level;
        }
        self.nodes.push(Node {
            key: node.key,
            records: node.records,
        });
        Ok(())
    }
}

/// A built cloud: its header, and its octree, held in wasm memory.
///
/// Nodes are pulled out ONE AT A TIME by [`BuiltCloud::node_records`], not
/// handed over in bulk. A 30M-point cloud is most of a gigabyte; copying all of
/// it into JS to draw the few thousand points a first frame needs would double
/// the peak for nothing.
#[wasm_bindgen]
pub struct BuiltCloud {
    nodes: Vec<Node>,
    stride: usize,
    point_format: u8,
    point_count: u64,
    scale: [f64; 3],
    offset: [f64; 3],
    cube: Bounds,
    extent: Bounds,
    span: u32,
    max_level: u32,
    /// The `LASF_Projection` and Extra Bytes payloads, kept so the JS side can
    /// read the CRS and the custom dimensions with the code it already has.
    wkt: Option<String>,
    geo_key_directory: Option<Vec<u8>>,
    geo_ascii: Option<Vec<u8>>,
    extra_bytes: Option<Vec<u8>>,
}

#[wasm_bindgen]
impl BuiltCloud {
    /// Nodes in the tree, in the order the builder emitted them — a parent
    /// always before its children.
    #[wasm_bindgen(getter, js_name = nodeCount)]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// `"3-1-0-2"` — the level and cell of node `index`, the spelling COPC and
    /// EPT both use and the one `createPagedOctree` keys on.
    #[wasm_bindgen(js_name = nodeKey)]
    pub fn node_key(&self, index: usize) -> Result<String, JsError> {
        let node = self.node_at(index)?;
        Ok(format!(
            "{}-{}-{}-{}",
            node.key.level, node.key.x, node.key.y, node.key.z
        ))
    }

    /// Points in node `index`'s own layer.
    #[wasm_bindgen(js_name = nodePointCount)]
    pub fn node_point_count(&self, index: usize) -> Result<u32, JsError> {
        let node = self.node_at(index)?;
        Ok((node.records.len() / self.stride) as u32)
    }

    /// The raw LAS point records of node `index`.
    ///
    /// Copies out of wasm memory, so take it once. They are records in the
    /// input file's own point format, which is exactly what
    /// `@voxelkloud/format-las` decodes for the COPC and EPT drivers — this
    /// tier reuses that decoder rather than growing a second one.
    #[wasm_bindgen(js_name = nodeRecords)]
    pub fn node_records(&self, index: usize) -> Result<Vec<u8>, JsError> {
        Ok(self.node_at(index)?.records.clone())
    }

    /// Bytes per record, extra bytes included.
    #[wasm_bindgen(getter, js_name = pointSize)]
    pub fn point_size(&self) -> u32 {
        self.stride as u32
    }

    #[wasm_bindgen(getter, js_name = pointFormat)]
    pub fn point_format(&self) -> u8 {
        self.point_format
    }

    #[wasm_bindgen(getter, js_name = pointCount)]
    pub fn point_count(&self) -> f64 {
        self.point_count as f64
    }

    #[wasm_bindgen(getter)]
    pub fn scale(&self) -> Vec<f64> {
        self.scale.to_vec()
    }

    #[wasm_bindgen(getter)]
    pub fn offset(&self) -> Vec<f64> {
        self.offset.to_vec()
    }

    /// The CUBE the octree subdivides: `[minX, minY, minZ, maxX, maxY, maxZ]`.
    #[wasm_bindgen(getter, js_name = cubeBounds)]
    pub fn cube_bounds(&self) -> Vec<f64> {
        bounds_array(&self.cube)
    }

    /// The tight data extent, from the file's own header.
    #[wasm_bindgen(getter, js_name = extentBounds)]
    pub fn extent_bounds(&self) -> Vec<f64> {
        bounds_array(&self.extent)
    }

    /// Distance between neighbouring points at the root, in CRS units.
    #[wasm_bindgen(getter, js_name = rootSpacing)]
    pub fn root_spacing(&self) -> f64 {
        self.cube.longest_edge() / f64::from(self.span)
    }

    #[wasm_bindgen(getter, js_name = maxLevel)]
    pub fn max_level(&self) -> u32 {
        self.max_level
    }

    /// The OGC WKT from `LASF_Projection` record 2112, when the file had one.
    #[wasm_bindgen(getter)]
    pub fn wkt(&self) -> Option<String> {
        self.wkt.clone()
    }

    /// The GeoTIFF key directory, for a LAS 1.2 file that declares its CRS the
    /// older way.
    #[wasm_bindgen(getter, js_name = geoKeyDirectory)]
    pub fn geo_key_directory(&self) -> Option<Vec<u8>> {
        self.geo_key_directory.clone()
    }

    #[wasm_bindgen(getter, js_name = geoAscii)]
    pub fn geo_ascii(&self) -> Option<Vec<u8>> {
        self.geo_ascii.clone()
    }

    /// The Extra Bytes VLR payload, when the record carries custom dimensions.
    #[wasm_bindgen(getter, js_name = extraBytes)]
    pub fn extra_bytes(&self) -> Option<Vec<u8>> {
        self.extra_bytes.clone()
    }

    fn node_at(&self, index: usize) -> Result<&Node, JsError> {
        self.nodes.get(index).ok_or_else(|| {
            JsError::new(&format!(
                "node {index} does not exist; this cloud has {}",
                self.nodes.len()
            ))
        })
    }
}

fn bounds_array(b: &Bounds) -> Vec<f64> {
    vec![b.min[0], b.min[1], b.min[2], b.max[0], b.max[1], b.max[2]]
}

/// How the tree is shaped. Every field has a default that matches the CLI's.
#[wasm_bindgen]
pub struct BuildSettings {
    span: u32,
    leaf_points: usize,
    max_depth: u32,
}

#[wasm_bindgen]
impl BuildSettings {
    #[wasm_bindgen(constructor)]
    pub fn new() -> BuildSettings {
        let defaults = BuildOptions::new(
            Bounds {
                min: [0.0; 3],
                max: [1.0; 3],
            },
            [1.0; 3],
            [0.0; 3],
        );
        BuildSettings {
            span: defaults.span,
            leaf_points: defaults.leaf_points,
            max_depth: defaults.max_depth,
        }
    }

    /// Points across a node's edge. The density knob, and the only one.
    #[wasm_bindgen(setter)]
    pub fn set_span(&mut self, span: u32) {
        self.span = span;
    }

    #[wasm_bindgen(setter, js_name = leafPoints)]
    pub fn set_leaf_points(&mut self, points: usize) {
        self.leaf_points = points;
    }

    #[wasm_bindgen(setter, js_name = maxDepth)]
    pub fn set_max_depth(&mut self, depth: u32) {
        self.max_depth = depth;
    }
}

impl Default for BuildSettings {
    fn default() -> Self {
        Self::new()
    }
}

thread_local! {
    /// The last count reported. See [`build_progress`].
    static PROGRESS: RefCell<u64> = const { RefCell::new(0) };
    /// Where to push progress, when somebody asked to be told.
    static PROGRESS_CALLBACK: RefCell<Option<js_sys::Function>> = const { RefCell::new(None) };
}

/// Points decoded so far, as of the last report.
///
/// Nearly useless on its own, and worth saying why: **a build never yields**.
/// It is one synchronous call, so no timer fires and no `await` resumes while
/// it runs — a JS caller polling this would read the same number until the
/// whole thing finished. It is here for a caller that drives the build itself,
/// and for reading the final count. To watch a build, use
/// [`on_build_progress`], which is pushed from inside the loop.
#[wasm_bindgen(js_name = buildProgress)]
pub fn build_progress() -> f64 {
    PROGRESS.with(|p| *p.borrow() as f64)
}

/// Be told how far a build has got, from inside it.
///
/// The callback is invoked with the point count roughly every 100,000 points,
/// ON THE THREAD RUNNING THE BUILD — which is the only place it can be, since
/// nothing else runs until the build returns. In a worker that is exactly what
/// is wanted: `postMessage` from the callback and the main thread paints.
///
/// Pass `undefined` to stop. The callback outlives one build, so a worker that
/// builds twice should clear it in between.
#[wasm_bindgen(js_name = onBuildProgress)]
pub fn on_build_progress(callback: Option<js_sys::Function>) {
    PROGRESS_CALLBACK.with(|slot| *slot.borrow_mut() = callback);
}

/// Record progress, and push it if anyone is listening.
fn report_progress(points: u64) {
    PROGRESS.with(|p| *p.borrow_mut() = points);
    // Cloned out of the cell before the call: a callback that re-enters wasm —
    // by clearing itself, say — would otherwise panic on a double borrow.
    let callback = PROGRESS_CALLBACK.with(|slot| slot.borrow().clone());
    if let Some(callback) = callback {
        let _ = callback.call1(&JsValue::NULL, &JsValue::from_f64(points as f64));
    }
}

/// Read a whole `.las` or `.laz` and build its octree.
///
/// The input is the entire file: this tier exists for clouds with no index, and
/// there is nothing to range-request against. Everything after that is the same
/// code path `voxelkloud convert` runs.
///
/// @throws when the file is not LAS, declares more points than [`MAX_POINTS`],
///   or its records do not add up.
#[wasm_bindgen(js_name = buildFromFile)]
pub fn build_from_file(
    bytes: &[u8],
    settings: Option<BuildSettings>,
) -> Result<BuiltCloud, JsError> {
    report_progress(0);

    // LAS is one of four inputs now. The others have no index either, and the
    // only thing that differs is how their points are spelled before they
    // become records.
    match sniff(bytes) {
        Some(Kind::Las) => {}
        Some(kind) => return build_from_parsed(bytes, kind, settings),
        None => {
            return Err(JsError::new(
                "this does not look like a LAS, LAZ, E57, PLY, PCD or XYZ file. \
                 The first bytes match none of their signatures, and XYZ's \
                 first line did not parse as coordinates.",
            ))
        }
    }

    let header = LasHeader::read(bytes).map_err(err)?;
    if header.point_count > MAX_POINTS {
        return Err(JsError::new(&format!(
            "this file has {} points, and building an octree in a browser tab \
             tops out around {MAX_POINTS}. Convert it first — `voxelkloud \
             convert` writes a COPC that streams without any of this.",
            header.point_count
        )));
    }
    let stride = header.point_size as usize;
    if stride == 0 {
        return Err(JsError::new(
            "the LAS header declares a point record length of 0, so a point count means nothing",
        ));
    }

    let records = decode_records(bytes, &header, stride)?;

    // The extent comes from the header rather than from the points: it is what
    // the writer measured, and a cube derived from it is the same cube the CLI
    // would derive.
    let extent = Bounds {
        min: header.min,
        max: header.max,
    };
    let cube = indexing_cube(&extent);

    let settings = settings.unwrap_or_default();
    let mut options = BuildOptions::new(cube, header.scale, header.offset);
    options.span = settings.span;
    options.leaf_points = settings.leaf_points;
    options.max_depth = settings.max_depth;

    let mut sink = Collect {
        nodes: Vec::new(),
        max_level: 0,
    };
    build_subtree(records, OctreeKey::ROOT, stride, &options, &mut sink).map_err(err)?;

    let vlrs = &header.vlrs;
    Ok(BuiltCloud {
        nodes: sink.nodes,
        stride,
        point_format: header.point_format,
        point_count: header.point_count,
        scale: header.scale,
        offset: header.offset,
        cube,
        extent,
        span: options.span,
        max_level: sink.max_level,
        wkt: find_vlr(vlrs, "LASF_Projection", 2112)
            .map(|v| String::from_utf8_lossy(&v.data).trim_end_matches('\0').to_string()),
        geo_key_directory: find_vlr(vlrs, "LASF_Projection", 34735).map(|v| v.data.clone()),
        geo_ascii: find_vlr(vlrs, "LASF_Projection", 34737).map(|v| v.data.clone()),
        extra_bytes: find_vlr(vlrs, "LASF_Spec", 4).map(|v| v.data.clone()),
    })
}

/// Turn a built cloud into a COPC file, in memory.
///
/// **This is the whole of "convert without uploading".** A file goes in, an
/// octree is built here, and one `.copc.laz` comes back — a standard other
/// tools read, produced on a machine that never sent the scan anywhere. In AEC
/// that is not a convenience: a client's survey often cannot leave the
/// building, and every hosted converter is therefore unusable regardless of
/// what it costs.
///
/// It CONSUMES the cloud, and the reason is memory. The tree is already most of
/// a gigabyte for a large file; compressing it while still holding it would
/// double that. Taking `self` lets each node be dropped as it is written, so
/// the peak is the tree plus one node plus the output, and the JS handle is
/// invalidated — which is exactly what a caller doing `save(cloud.intoCopc())`
/// means anyway.
///
/// The records are rewritten on the way through: a browser can be handed a LAS
/// 1.2 file in point format 1, and COPC is defined on formats 6, 7 and 8. That
/// widening is the same [`voxelkloud_io::record::RecordConverter`] the CLI
/// runs, so the file this produces and the file `voxelkloud convert` produces
/// from the same input differ in nothing that a reader looks at.
#[wasm_bindgen(js_name = intoCopc)]
pub fn into_copc(cloud: BuiltCloud) -> Result<Vec<u8>, JsError> {
    use std::io::Cursor;
    use voxelkloud_io::las::point_format::{
        las_base_size, las_format_has_color, las_format_has_gps_time,
    };
    use voxelkloud_io::record::{output_format, RecordConverter, RecordLayout};
    use voxelkloud_io::write::copc::CopcWriter;
    use voxelkloud_io::write::WriteOptions;

    let source_format = cloud.point_format;
    let base = las_base_size(source_format).map_err(err)?;
    let extra = cloud.stride.saturating_sub(base);
    let out_format = output_format(
        las_format_has_color(source_format),
        matches!(source_format, 8 | 10),
    );

    let extra_vlr = cloud.extra_bytes.clone().unwrap_or_default();
    let extra_fields = if extra_vlr.is_empty() {
        Vec::new()
    } else {
        voxelkloud_io::las::extra_bytes::parse_extra_bytes(
            &extra_vlr,
            las_base_size(out_format).map_err(err)?,
        )
    };
    let layout = RecordLayout::new(out_format, extra, extra_vlr, extra_fields).map_err(err)?;
    let stride_out = layout.stride();

    // Same quantum, same origin: this is a re-encode of points that are already
    // on a grid, and re-quantizing them would round every one of them for
    // nothing.
    let converter = RecordConverter::from_parts(
        source_format,
        cloud.stride,
        cloud.scale,
        cloud.offset,
        layout.clone(),
        cloud.scale,
        cloud.offset,
    )
    .map_err(err)?;

    // The projection records, carried through untouched — the same rule the CLI
    // follows, and for the same reason: this crate cannot turn an EPSG code
    // into WKT, so the only lossless thing to do is copy what the file had.
    let mut projection_vlrs: Vec<(u16, Vec<u8>)> = Vec::new();
    if let Some(wkt) = &cloud.wkt {
        if !wkt.is_empty() {
            let mut data = wkt.clone().into_bytes();
            data.push(0);
            projection_vlrs.push((2112, data));
        }
    }
    if let Some(directory) = &cloud.geo_key_directory {
        projection_vlrs.push((34735, directory.clone()));
    }
    if let Some(ascii) = &cloud.geo_ascii {
        projection_vlrs.push((34737, ascii.clone()));
    }

    let options = WriteOptions {
        layout,
        cube: cloud.cube,
        extent: cloud.extent,
        scale: cloud.scale,
        offset: cloud.offset,
        spacing: cloud.cube.longest_edge() / f64::from(cloud.span.max(1)),
        span: cloud.span,
        has_gps_time: las_format_has_gps_time(source_format),
        legacy_fields: source_format <= 5,
        crs: None,
        projection_vlrs,
        generator: format!("voxelkloud {} (browser)", voxelkloud_io::VERSION),
        // The browser HAS a clock; `std::time` on wasm32-unknown-unknown does
        // not — `SystemTime::now()` traps. So the date comes from `Date`, which
        // is also the reason `WriteOptions` takes one rather than reading it.
        creation: creation_now(),
    };

    let mut writer =
        CopcWriter::new(Cursor::new(Vec::new()), options, "memory".to_string()).map_err(err)?;

    let mut cloud = cloud;
    let mut converted: Vec<u8> = Vec::new();
    let total = cloud.point_count;
    let mut done = 0u64;
    // Drained rather than iterated: each node's records are freed as soon as
    // they are compressed, which is what keeps the peak at one tree and not two.
    for node in cloud.nodes.drain(..) {
        let count = (node.records.len() / cloud.stride) as u64;
        converted.clear();
        converter.convert_many(&node.records, &mut converted);
        drop(node.records);
        writer
            .write_node(&BuiltNode {
                key: node.key,
                records: std::mem::take(&mut converted),
            })
            .map_err(err)?;
        // `write_node` took the buffer; take it back, empty, for the next node.
        converted = Vec::with_capacity(stride_out * 1024);
        done += count;
        report_progress(done.min(total));
    }

    let (_report, sink) = writer.finish().map_err(err)?;
    Ok(sink.into_inner())
}

/// Today, from the JS `Date`, as LAS spells it.
fn creation_now() -> (u16, u16) {
    let millis = js_sys::Date::now();
    if !millis.is_finite() || millis < 0.0 {
        return (1, 1970);
    }
    voxelkloud_io::write::las_write::creation_from_unix_seconds((millis / 1000.0) as u64)
}

/// Build a file into a COPC in one call.
///
/// What a drop zone wants: bytes in, bytes out, nothing kept. Equivalent to
/// [`build_from_file`] followed by [`into_copc`], and the same memory ceiling
/// applies — the tree exists in full before a byte of the output is written.
#[wasm_bindgen(js_name = convertFileToCopc)]
pub fn convert_file_to_copc(
    bytes: &[u8],
    settings: Option<BuildSettings>,
) -> Result<Vec<u8>, JsError> {
    into_copc(build_from_file(bytes, settings)?)
}

/// Decode every point record, compressed or not.
fn decode_records(
    bytes: &[u8],
    header: &LasHeader,
    stride: usize,
) -> Result<Vec<u8>, JsError> {
    let start = header.offset_to_point_data as usize;
    if start > bytes.len() {
        return Err(JsError::new(&format!(
            "the LAS header points at byte {start} for its point data, past the {} bytes given",
            bytes.len()
        )));
    }
    let need = header.point_count as usize * stride;

    if !header.compressed {
        let end = start.saturating_add(need);
        if end > bytes.len() {
            return Err(JsError::new(&format!(
                "the file declares {} points of {stride} bytes but holds only {} after its header",
                header.point_count,
                bytes.len() - start
            )));
        }
        report_progress(header.point_count);
        return Ok(bytes[start..end].to_vec());
    }

    let record = header.laszip_record().ok_or_else(|| {
        JsError::new("the file is laszip-compressed but carries no `laszip encoded` VLR")
    })?;
    let vlr = LazVlr::from_buffer(record).map_err(err)?;
    if vlr.items_size() as usize != stride {
        return Err(JsError::new(&format!(
            "the laszip VLR describes a {}-byte record but the header declares {stride}",
            vlr.items_size()
        )));
    }

    let mut out = vec![0u8; need];
    if need > 0 {
        let mut cursor = std::io::Cursor::new(bytes);
        cursor.set_position(start as u64);
        let mut decompressor = LasZipDecompressor::new(cursor, vlr).map_err(err)?;
        // In chunks, so `buildProgress` moves during the decode rather than
        // jumping from 0 to everything. A worker polling it is the only way a
        // page shows progress for a synchronous build.
        const REPORT_EVERY: usize = 100_000;
        let mut done = 0usize;
        while done < header.point_count as usize {
            let batch = REPORT_EVERY.min(header.point_count as usize - done);
            let from = done * stride;
            let to = from + batch * stride;
            decompressor
                .decompress_many(&mut out[from..to])
                .map_err(|e| {
                    JsError::new(&format!(
                        "failed to decode point {done} of {}: {e}",
                        header.point_count
                    ))
                })?;
            done += batch;
            report_progress(done as u64);
        }
    }
    Ok(out)
}

/// Build from one of the formats that is not LAS.
///
/// The parser produces LAS records — see `parse` for why — so everything after
/// this point is the same code the LAS path runs. What the parsed formats do
/// NOT have is a header: no declared extent, no scale, no CRS, no VLRs. The
/// extent is measured from the points because there is nowhere else to get it.
fn build_from_parsed(
    bytes: &[u8],
    kind: Kind,
    settings: Option<BuildSettings>,
) -> Result<BuiltCloud, JsError> {
    let name = match kind {
        Kind::Ply => "PLY",
        Kind::Pcd => "PCD",
        Kind::Xyz => "XYZ",
        Kind::E57 => "E57",
        Kind::Las => unreachable!("the LAS path handles this"),
    };

    // The only one of these that can fail with something worth reading: PLY,
    // PCD and XYZ either produce points or do not, while an E57 can be a
    // perfectly good file this decoder still has something specific to say
    // about — a bad CRC, an extension it cannot read, more points than a tab
    // can hold.
    let mut wkt = None;
    let parsed = match kind {
        Kind::Ply => parse::ply::parse(bytes),
        Kind::Pcd => parse::pcd::parse(bytes),
        Kind::Xyz => parse::xyz::parse(bytes),
        Kind::E57 => {
            let read = parse::e57::parse(bytes, MAX_POINTS).map_err(|e| JsError::new(&e))?;
            wkt = read.wkt;
            Some(read.points)
        }
        Kind::Las => None,
    }
    .ok_or_else(|| {
        JsError::new(&format!(
            "this looks like a {name} file but no points came out of it. Either \
             it declares no x/y/z, or the encoding is one this reader does not \
             handle."
        ))
    })?;

    if parsed.len() as u64 > MAX_POINTS {
        return Err(JsError::new(&format!(
            "this {name} file has {} points, and building an octree in a browser \
             tab tops out around {MAX_POINTS}. Convert it first — `voxelkloud \
             convert` writes a COPC that streams without any of this.",
            parsed.len()
        )));
    }
    report_progress(parsed.len() as u64);

    let las = to_las_records(&parsed);
    drop(parsed);
    let point_count = (las.records.len() / las.stride) as u64;
    if point_count == 0 {
        return Err(JsError::new(&format!(
            "every point in this {name} file has a coordinate that is not a number"
        )));
    }

    let extent = Bounds {
        min: las.min,
        max: las.max,
    };
    let cube = indexing_cube(&extent);

    let settings = settings.unwrap_or_default();
    let mut options = BuildOptions::new(cube, las.scale, las.offset);
    options.span = settings.span;
    options.leaf_points = settings.leaf_points;
    options.max_depth = settings.max_depth;

    let mut sink = Collect {
        nodes: Vec::new(),
        max_level: 0,
    };
    build_subtree(
        las.records,
        OctreeKey::ROOT,
        las.stride,
        &options,
        &mut sink,
    )
    .map_err(err)?;

    Ok(BuiltCloud {
        nodes: sink.nodes,
        stride: las.stride,
        point_format: las.point_format,
        point_count,
        scale: las.scale,
        offset: las.offset,
        cube,
        extent,
        span: options.span,
        max_level: sink.max_level,
        // PLY, PCD and XYZ carry no CRS at all. E57 has one free-text field
        // that sometimes holds WKT, and it is passed on when it does — saying
        // `None` for the rest beats inventing one.
        wkt,
        geo_key_directory: None,
        geo_ascii: None,
        extra_bytes: None,
    })
}
