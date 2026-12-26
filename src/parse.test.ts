// The formats that are not LAS.
//
// One real file and one differential. The real file is the Stanford bunny that
// ships inside `demo/potree` — a binary PLY with a `face` element carrying a
// list property after the vertices, which is the structure a naive reader walks
// straight into. The differential writes the SAME points as PLY, PCD and XYZ
// and parses all three back: a bug in one parser shows up as a disagreement
// with the other two, which no single-format test can catch.

import { existsSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { beforeAll, describe, expect, it } from "vitest";
import { buildFromFile, builtNodes, initBuilder } from "./index.js";

const WASM = new URL("../dist/voxelkloud_wasm_build_bg.wasm", import.meta.url);
const BUNNY = fileURLToPath(
  new URL(
    "../../../demo/potree/resources/models/stanford_bunny_reduced.ply",
    import.meta.url,
  ),
);
const HAS_BUNNY = existsSync(BUNNY);

beforeAll(async () => {
  await initBuilder(readFileSync(fileURLToPath(WASM)));
});

/** Deterministic points with colour, so every writer below has the same input. */
const POINTS = Array.from({ length: 400 }, (_, i) => ({
  x: -3 + i * 0.017,
  y: 10 + Math.sin(i / 9) * 2,
  z: 100 + (i % 23) * 0.25,
  r: i % 256,
  g: (i * 3) % 256,
  b: (i * 7) % 256,
}));

function asXyz(): Uint8Array {
  const lines = ["# a comment the parser must skip", ""];
  for (const p of POINTS) {
    lines.push(`${p.x} ${p.y} ${p.z} ${p.r} ${p.g} ${p.b}`);
  }
  return new TextEncoder().encode(lines.join("\n"));
}

function asPlyBinary(): Uint8Array {
  const header = new TextEncoder().encode(
    [
      "ply",
      "format binary_little_endian 1.0",
      `element vertex ${POINTS.length}`,
      "property float x",
      "property float y",
      "property float z",
      "property uchar red",
      "property uchar green",
      "property uchar blue",
      "end_header",
      "",
    ].join("\n"),
  );
  const stride = 4 * 3 + 3;
  const body = new Uint8Array(POINTS.length * stride);
  const view = new DataView(body.buffer);
  POINTS.forEach((p, i) => {
    const at = i * stride;
    view.setFloat32(at, p.x, true);
    view.setFloat32(at + 4, p.y, true);
    view.setFloat32(at + 8, p.z, true);
    body[at + 12] = p.r;
    body[at + 13] = p.g;
    body[at + 14] = p.b;
  });
  const out = new Uint8Array(header.length + body.length);
  out.set(header);
  out.set(body, header.length);
  return out;
}

function asPcdBinary(): Uint8Array {
  const header = new TextEncoder().encode(
    [
      "# .PCD v0.7 - Point Cloud Data file format",
      "VERSION 0.7",
      "FIELDS x y z rgb",
      "SIZE 4 4 4 4",
      "TYPE F F F F",
      "COUNT 1 1 1 1",
      `WIDTH ${POINTS.length}`,
      "HEIGHT 1",
      "VIEWPOINT 0 0 0 1 0 0 0",
      `POINTS ${POINTS.length}`,
      "DATA binary",
      "",
    ].join("\n"),
  );
  const stride = 16;
  const body = new Uint8Array(POINTS.length * stride);
  const view = new DataView(body.buffer);
  POINTS.forEach((p, i) => {
    const at = i * stride;
    view.setFloat32(at, p.x, true);
    view.setFloat32(at + 4, p.y, true);
    view.setFloat32(at + 8, p.z, true);
    // PCL packs the three channels into the 32 bits of a float field.
    view.setUint32(at + 12, (p.r << 16) | (p.g << 8) | p.b, true);
  });
  const out = new Uint8Array(header.length + body.length);
  out.set(header);
  out.set(body, header.length);
  return out;
}

function asPcdAscii(): Uint8Array {
  const rows = POINTS.map(
    (p) => `${p.x} ${p.y} ${p.z} ${(p.r << 16) | (p.g << 8) | p.b}`,
  );
  return new TextEncoder().encode(
    [
      "VERSION 0.7",
      "FIELDS x y z rgb",
      "SIZE 4 4 4 4",
      "TYPE F F F F",
      "COUNT 1 1 1 1",
      `WIDTH ${POINTS.length}`,
      "HEIGHT 1",
      `POINTS ${POINTS.length}`,
      "DATA ascii",
      ...rows,
      "",
    ].join("\n"),
  );
}

/** Absolute positions of every point a build produced, sorted. */
function positionsOf(bytes: Uint8Array): string[] {
  const cloud = buildFromFile(bytes);
  const scale = [...cloud.scale];
  const offset = [...cloud.offset];
  const stride = cloud.pointSize;
  const out: string[] = [];
  for (const node of builtNodes(cloud)) {
    const records = cloud.nodeRecords(node.index);
    const view = new DataView(
      records.buffer,
      records.byteOffset,
      records.byteLength,
    );
    for (let i = 0; i < node.pointCount; i++) {
      const at = i * stride;
      const p = [0, 1, 2].map(
        (a) => view.getInt32(at + a * 4, true) * scale[a]! + offset[a]!,
      );
      // Rounded to the millimetre the quantisation resolves anyway, so a
      // difference here is a real difference and not a float32 tail.
      out.push(p.map((v) => v.toFixed(3)).join(","));
    }
  }
  cloud.free();
  return out.sort();
}

/** Colours, in the same order as `positionsOf`. */
function coloursOf(bytes: Uint8Array): string[] {
  const cloud = buildFromFile(bytes);
  const stride = cloud.pointSize;
  const out: string[] = [];
  for (const node of builtNodes(cloud)) {
    const records = cloud.nodeRecords(node.index);
    const view = new DataView(
      records.buffer,
      records.byteOffset,
      records.byteLength,
    );
    for (let i = 0; i < node.pointCount; i++) {
      const at = i * stride + 20;
      out.push(
        `${view.getUint16(at, true)},${view.getUint16(at + 2, true)},${view.getUint16(at + 4, true)}`,
      );
    }
  }
  cloud.free();
  return out.sort();
}

describe.skipIf(!HAS_BUNNY)("a real binary PLY", () => {
  it("reads the vertex element and steps over the faces", () => {
    // The bunny declares 3511 vertices and then 6945 faces, each a `property
    // list uchar int` — variable length, so an element with no stride. A reader
    // that did not stop at the vertex element would read face indices as
    // coordinates and produce a cloud shaped like nothing.
    const cloud = buildFromFile(new Uint8Array(readFileSync(BUNNY)));
    expect(cloud.pointCount).toBe(3511);
    // No colour in this file, so LAS point format 0.
    expect(cloud.pointFormat).toBe(0);
    expect(cloud.pointSize).toBe(20);

    // The Stanford bunny's published extent, to the centimetre.
    const extent = [...cloud.extentBounds];
    expect(extent[0]).toBeCloseTo(-0.0948, 3);
    expect(extent[4]).toBeCloseTo(0.1874, 3);

    expect(builtNodes(cloud).reduce((n, x) => n + x.pointCount, 0)).toBe(3511);
    cloud.free();
  });

  it("carries no CRS, and says so rather than inventing one", () => {
    // PLY has nowhere to put a projection. A driver that saw a default here
    // would place the cloud somewhere specific and wrong.
    const cloud = buildFromFile(new Uint8Array(readFileSync(BUNNY)));
    expect(cloud.wkt).toBeUndefined();
    expect(cloud.geoKeyDirectory).toBeUndefined();
    cloud.free();
  });
});

describe("the three parsers agree", () => {
  it("produces the same points from PLY, PCD and XYZ", () => {
    // The differential. Same 400 points written three ways; a bug in one
    // parser's offsets, endianness or column order shows up as a disagreement
    // with the other two.
    const ply = positionsOf(asPlyBinary());
    const pcd = positionsOf(asPcdBinary());
    const xyz = positionsOf(asXyz());

    expect(ply).toHaveLength(400);
    expect(pcd).toEqual(ply);
    expect(xyz).toEqual(ply);
  });

  it("agrees on colour too, through three different packings", () => {
    // PLY stores three bytes, PCD packs them into the bits of a float, and XYZ
    // writes them as three decimal columns. All three must widen 8-bit to
    // 16-bit the same way — 255 to 65535, not 65280.
    const ply = coloursOf(asPlyBinary());
    const pcd = coloursOf(asPcdBinary());
    const xyz = coloursOf(asXyz());
    expect(pcd).toEqual(ply);
    expect(xyz).toEqual(ply);
    // A concrete value, so "all three agree" cannot be satisfied by all three
    // returning nothing: point 255 is (255, 253, 249) as bytes, widened by 257
    // rather than shifted by 8 — 255 has to reach 65535 exactly, not 65280.
    expect(ply).toContain("65535,65021,63993");
    // 256 distinct, not 400: the triple has period 256 in the index and the
    // fixture has 400 points. What matters is that it is not 1.
    expect(new Set(ply).size).toBe(256);
  });

  it("reads PCD ascii the same as PCD binary", () => {
    expect(positionsOf(asPcdAscii())).toEqual(positionsOf(asPcdBinary()));
    expect(coloursOf(asPcdAscii())).toEqual(coloursOf(asPcdBinary()));
  });
});

describe("XYZ column conventions", () => {
  const rows = (cols: string) =>
    new TextEncoder().encode(
      Array.from({ length: 40 }, (_, i) => cols.replace(/N/g, String(i))).join("\n"),
    );

  it("reads three columns as bare coordinates", () => {
    const cloud = buildFromFile(rows("N 1.5 2.5"));
    expect(cloud.pointCount).toBe(40);
    expect(cloud.pointFormat).toBe(0);
    cloud.free();
  });

  it("reads six columns as coordinates and colour", () => {
    const cloud = buildFromFile(rows("N 1.5 2.5 10 20 30"));
    expect(cloud.pointFormat).toBe(2);
    cloud.free();
  });

  it("accepts commas as readily as spaces", () => {
    // A CSV export is the same data with a different separator, not a
    // different format.
    const csv = new TextEncoder().encode(
      Array.from({ length: 40 }, (_, i) => `${i},1.5,2.5`).join("\r\n"),
    );
    const cloud = buildFromFile(csv);
    expect(cloud.pointCount).toBe(40);
    cloud.free();
  });

  it("refuses text that is not coordinates", () => {
    const prose = new TextEncoder().encode(
      "This is a readme.\nIt has words in it.\nNot numbers.",
    );
    expect(() => buildFromFile(prose)).toThrow(/LAS, LAZ, E57, PLY, PCD or XYZ/);
  });
});

describe("files as instruments write them", () => {
  const text = (...lines: string[]) => new TextEncoder().encode(lines.join("\n"));
  const PCD = [
    "VERSION .7",
    "FIELDS normal x y z",
    "SIZE 4 4 4 4",
    "TYPE F F F F",
    "COUNT 3 1 1 1",
    "WIDTH 3",
    "HEIGHT 1",
  ];

  it("drops the points a depth camera could not measure", () => {
    const cloud = buildFromFile(text("1 2 3", "nan nan nan", "4 5 6", "7 inf 9"));
    expect(cloud.pointCount).toBe(2);
    expect([...cloud.extentBounds]).toEqual([1, 2, 3, 4, 5, 6]);
    cloud.free();
  });

  it("says so when none was measured", () => {
    expect(() => buildFromFile(text(...PCD, "DATA ascii", "0 0 1 nan nan nan"))).toThrow(
      /not a number/,
    );
  });

  it("reads a Leica .pts, which opens with its point count", () => {
    const cloud = buildFromFile(text("2", "1 2 3 -100 10 20 30", "4 5 6 -90 40 50 60"));
    expect(cloud.pointCount).toBe(2);
    expect(cloud.pointFormat).toBe(2);
    cloud.free();
  });

  it("counts a PCD field's columns, not its fields", () => {
    const cloud = buildFromFile(
      text(...PCD, "DATA ascii", "0 0 1 10 20 30", "0 0 1 11 21 31", "0 0 1 12 22 32"),
    );
    expect([...cloud.extentBounds]).toEqual([10, 20, 30, 12, 22, 32]);
    cloud.free();
  });

  it("refuses a point count the file cannot hold, rather than trapping", () => {
    const header = PCD.map((l) => (l === "WIDTH 3" ? "WIDTH 4000000000" : l));
    const cloud = buildFromFile(text(...header, "DATA ascii", "0 0 1 1 2 3"));
    expect(cloud.pointCount).toBe(1);
    cloud.free();
  });
});
