// The builder, against real files.
//
// A synthetic fixture would only prove the partition agrees with itself. What
// these check is that the tree it produces is the one the rest of the world
// already agreed on: the same indexing cube and the same root spacing that
// PotreeConverter derived for the same cloud, years before this code existed.

import { existsSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { beforeAll, describe, expect, it } from "vitest";
import {
  BuildSettings,
  buildFromFile,
  buildProgress,
  builtNodes,
  convertFileToCopc,
  initBuilder,
  intoCopc,
  onBuildProgress,
} from "./index.js";

const WASM = new URL("../dist/voxelkloud_wasm_build_bg.wasm", import.meta.url);
const CLOUDS = new URL("../../../demo/potree/pointclouds/", import.meta.url);
const LAS = fileURLToPath(new URL("lion_takanawa_las/data/r.las", CLOUDS));
const LAZ = fileURLToPath(
  new URL("lion_takanawa_ept_laz/ept-data/0-0-0-0.laz", CLOUDS),
);
const COPC = fileURLToPath(new URL("lion_takanawa.copc.laz", CLOUDS));

const HAS_LAS = existsSync(LAS);
const HAS_LAZ = existsSync(LAZ);
const HAS_COPC = existsSync(COPC);
if (!HAS_LAS || !HAS_LAZ || !HAS_COPC) {
  console.warn(
    "@voxelkloud/wasm-build: demo/potree/pointclouds is missing, so the " +
      "builder tests are skipped. Fetch it with demo/data/fetch-large.sh.",
  );
}

const read = (path: string) => new Uint8Array(readFileSync(path));

beforeAll(async () => {
  await initBuilder(readFileSync(fileURLToPath(WASM)));
});

describe.skipIf(!HAS_LAS)("building from an uncompressed LAS", () => {
  it("keeps every point exactly once", () => {
    const cloud = buildFromFile(read(LAS));
    expect(cloud.pointCount).toBe(5202);
    expect(cloud.pointFormat).toBe(2);
    expect(cloud.pointSize).toBe(26);

    const nodes = builtNodes(cloud);
    const sum = nodes.reduce((n, x) => n + x.pointCount, 0);
    // The partition either keeps a point or hands it to exactly one child.
    // Anything else shows up here.
    expect(sum).toBe(5202);
    cloud.free();
  });

  it("is a cube on every axis", () => {
    const cloud = buildFromFile(read(LAS));
    const cube = [...cloud.cubeBounds];
    // The octree halves all three axes, so a box that is not a cube would make
    // the spacing rule `s0 / 2^L` false on two of them.
    expect(cube[3]! - cube[0]!).toBeCloseTo(cube[4]! - cube[1]!, 9);
    expect(cube[4]! - cube[1]!).toBeCloseTo(cube[5]! - cube[2]!, 9);
    cloud.free();
  });

  it("emits a parent before its children", () => {
    // Every consumer of the node stream — a hierarchy page, a chunk table, a
    // streaming viewer — needs the parent to exist when a child refers to it.
    const cloud = buildFromFile(read(COPC));
    const nodes = builtNodes(cloud);
    const seen = new Set<string>();
    for (const node of nodes) {
      if (node.level > 0) {
        const parent = `${node.level - 1}-${node.x >> 1}-${node.y >> 1}-${node.z >> 1}`;
        expect(seen.has(parent), `${node.key} came before ${parent}`).toBe(true);
      }
      seen.add(node.key);
    }
    cloud.free();
  });
});

describe.skipIf(!HAS_LAZ)("building from a compressed LAZ", () => {
  it("decodes and partitions in one call", () => {
    const cloud = buildFromFile(read(LAZ));
    expect(cloud.pointCount).toBe(35_091);
    const sum = builtNodes(cloud).reduce((n, x) => n + x.pointCount, 0);
    expect(sum).toBe(35_091);
    cloud.free();
  });

  it("carries the VLR payloads across for the driver to read", () => {
    // The builder does not interpret the CRS or the extra dimensions — it hands
    // the bytes over so the JS side can use the parsers the other drivers use.
    const cloud = buildFromFile(read(LAZ));
    expect(cloud.extraBytes).toBeDefined();
    expect(cloud.extraBytes!.byteLength % 192).toBe(0);
    cloud.free();
  });
});

describe.skipIf(!HAS_COPC)("against what PotreeConverter derived", () => {
  it("produces the same cube and the same root spacing, exactly", () => {
    // THE CHECK THAT MATTERS, and it is not self-consistency:
    // `brotli.metadata.json` in this repo is this same cloud put through
    // PotreeConverter, and it states a root spacing of 0.044414062500000004
    // over a cube of -4.985 .. 0.700. Two implementations, written years apart,
    // landing on the same double is what makes a tree built in a browser
    // comparable to one built by anything else in the ecosystem.
    const cloud = buildFromFile(read(COPC));
    expect(cloud.pointCount).toBe(341_989);
    // The spacing is bit-identical; the cube is compared per axis because the
    // manifest states it rounded and the double behind it carries the rest.
    expect(cloud.rootSpacing).toBe(0.044414062500000004);
    const cube = [...cloud.cubeBounds];
    for (const [axis, expected] of [
      [0, -4.985],
      [1, 1.039],
      [2, -3.445],
      [3, 0.7],
      [4, 6.724],
      [5, 2.24],
    ] as const) {
      expect(cube[axis]!, `cube[${axis}]`).toBeCloseTo(expected, 9);
    }
    cloud.free();
  });
});

describe.skipIf(!HAS_COPC)("the span knob", () => {
  it("trades points per node for node count, the way round that surprises", () => {
    // A SMALLER span is a coarser grid, so a node keeps FEWER points and more
    // of them fall through — which means more nodes, not fewer. Measured on
    // this cloud: span 32 gives 33 nodes with 2,041 in the root, span 256 gives
    // 16 nodes with 95,158. The intuition runs the other way and is wrong.
    const dense = buildFromFile(read(COPC));
    const settings = new BuildSettings();
    settings.span = 32;
    const coarse = buildFromFile(read(COPC), settings);

    // Four times the spacing, because span went down by four.
    expect(coarse.rootSpacing).toBeCloseTo(dense.rootSpacing * 4, 9);
    expect(coarse.nodeCount).toBeGreaterThan(dense.nodeCount);
    expect(builtNodes(coarse)[0]!.pointCount).toBeLessThan(
      builtNodes(dense)[0]!.pointCount,
    );
    // And both still hold every point.
    expect(builtNodes(coarse).reduce((n, x) => n + x.pointCount, 0)).toBe(
      dense.pointCount,
    );
    dense.free();
    coarse.free();
  });
});

describe("what it refuses", () => {
  it("names the conversion instead of dying on a file too large", () => {
    // A header claiming more points than a tab can hold. The message has to
    // send the reader somewhere, and `voxelkloud convert` is where.
    const bytes = new Uint8Array(400);
    const view = new DataView(bytes.buffer);
    bytes.set(new TextEncoder().encode("LASF"), 0);
    bytes[24] = 1;
    bytes[25] = 2;
    view.setUint16(94, 227, true);
    view.setUint16(105, 26, true);
    view.setUint32(107, 4_000_000_000, true);
    expect(() => buildFromFile(bytes)).toThrow(/voxelkloud convert/);
  });

  it("names every format it tried before giving up", () => {
    // The buffer is text, so the XYZ fallback looked at it too and its first
    // line did not parse as coordinates. Saying which five were tried beats
    // "unsupported".
    expect(() =>
      buildFromFile(new TextEncoder().encode("not a las file, nor anything else")),
    ).toThrow(/LAS, LAZ, E57, PLY, PCD or XYZ/);
  });

  it("refuses a header with a zero-byte record", () => {
    const bytes = new Uint8Array(400);
    const view = new DataView(bytes.buffer);
    bytes.set(new TextEncoder().encode("LASF"), 0);
    bytes[24] = 1;
    bytes[25] = 2;
    view.setUint16(94, 227, true);
    view.setUint16(105, 0, true);
    expect(() => buildFromFile(bytes)).toThrow(/point record length of 0|record length/);
  });
});

describe.skipIf(!HAS_COPC)("watching a build that never yields", () => {
  it("pushes the count from inside the decode loop", () => {
    // The reason this is a callback and not a number to poll: the build is one
    // synchronous call. Nothing on this thread runs while it is inside — no
    // timer, no promise — so a caller polling `buildProgress` would read the
    // same value from start to finish. These numbers arrive DURING the call,
    // which is the only way a worker can post a bar that moves.
    const seen: number[] = [];
    onBuildProgress((points) => seen.push(points));
    const cloud = buildFromFile(read(COPC));
    onBuildProgress(undefined);

    // 341,989 points reported every 100,000, plus the zero at the start.
    expect(seen.length).toBeGreaterThan(3);
    expect(seen[0]).toBe(0);
    expect(seen.at(-1)).toBe(cloud.pointCount);
    for (let i = 1; i < seen.length; i++) {
      expect(seen[i]!).toBeGreaterThanOrEqual(seen[i - 1]!);
    }
    expect(buildProgress()).toBe(cloud.pointCount);
    cloud.free();
  });

  it("stops when told to, and does not fire for the next build", () => {
    onBuildProgress(undefined);
    const seen: number[] = [];
    onBuildProgress((points) => seen.push(points));
    onBuildProgress(undefined);
    const cloud = buildFromFile(read(COPC));
    expect(seen).toEqual([]);
    // The counter still moves; only the push was switched off.
    expect(buildProgress()).toBe(cloud.pointCount);
    cloud.free();
  });
});


describe("writing a COPC out of a browser build", () => {
  // What comes out is checked against the COPC driver in
  // `@voxelkloud/format-single`, which is the package that already has both
  // sides on its dependency graph. Here the checks are the ones that need
  // nothing else: that a file comes out at all, and that the cloud it was
  // written from is gone afterwards.
  it.skipIf(!HAS_COPC)("writes a LAS file with points in it", () => {
    // A COPC is also an ordinary LAZ, so it is read here the way any unindexed
    // file is: decoded whole and rebuilt.
    const written = convertFileToCopc(read(COPC), undefined);
    expect(new TextDecoder().decode(written.subarray(0, 4))).toBe("LASF");
    // The 64-bit point count, at its fixed offset in a 1.4 header.
    const view = new DataView(written.buffer, written.byteOffset, written.byteLength);
    expect(Number(view.getBigUint64(247, true))).toBe(341989);
    // Compressed: bit 7 of the point format byte is what makes a LAS a LAZ.
    expect(view.getUint8(104) & 0x80).toBe(0x80);
    // And smaller than the records it holds, which is the reason to compress.
    expect(written.length).toBeLessThan(341989 * 36);
  });

  it.skipIf(!HAS_LAS)("consumes the cloud it was given", () => {
    const cloud = buildFromFile(read(LAS), undefined);
    const bytes = intoCopc(cloud);
    expect(bytes.length).toBeGreaterThan(0);
    // The handle is gone: wasm-bindgen invalidates a struct taken by value, and
    // that is the contract that keeps the peak at one tree.
    expect(() => cloud.nodeCount).toThrow();
  });
});
