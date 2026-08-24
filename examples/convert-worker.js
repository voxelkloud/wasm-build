// The build, off the main thread.
//
// Not an optimisation. A build is ONE SYNCHRONOUS CALL into wasm: while it
// runs, nothing else on its thread happens — no timer fires, no promise
// resumes, no frame paints. On the main thread that is a tab frozen solid for
// as long as the file takes, with no spinner and no way to cancel, because the
// code that would draw the spinner is the code that is not running.
//
// So the worker is what makes progress possible at all, and it is why
// `onBuildProgress` PUSHES from inside the loop instead of being polled: a
// timer on this thread could not fire either, but a `postMessage` from inside
// the loop can.
//
// It is also where the memory goes. A 20M-point build peaks around 1.7 GB, and
// terminating the worker when the result is out takes that with it, rather than
// leaving it resident in the page for as long as the tab is open.

import { buildFromFile, initBuilder, intoCopc, onBuildProgress } from "../dist/index.js";

/**
 * What a viewer reads to draw this file's first points.
 *
 * Parsed out of the COPC that was just written, because the claim is only worth
 * making about the actual bytes. A driver opens one with a ranged read of the
 * first 8 KiB — the header and every VLR live there by spec — then the root
 * hierarchy page, then the root node's own chunk.
 *
 * Computed here rather than by whoever displays it: the worker is the file both
 * the example page and the site load, so a number worked out here cannot drift
 * between them.
 */
function firstFrame(copc) {
  const view = new DataView(copc.buffer, copc.byteOffset, copc.byteLength);
  const PROBE = 8192;
  // The copc VLR is the first one, immediately after the 375-byte header and
  // its own 54-byte record header.
  const info = 375 + 54;
  const rootOffset = Number(view.getBigUint64(info + 40, true));
  const rootSize = Number(view.getBigUint64(info + 48, true));

  // Entries are 32 bytes: level, x, y, z, offset, size, point count.
  let rootChunk = 0;
  for (let at = rootOffset; at + 32 <= rootOffset + rootSize; at += 32) {
    if (view.getInt32(at, true) === 0) rootChunk = view.getInt32(at + 24, true);
  }
  return { probe: PROBE, hierarchy: rootSize, rootChunk, total: PROBE + rootSize + rootChunk };
}

const ready = initBuilder();

self.onmessage = async (event) => {
  const { bytes } = event.data;
  await ready;

  onBuildProgress((points) => self.postMessage({ kind: "progress", points }));

  try {
    const cloud = buildFromFile(new Uint8Array(bytes), undefined);
    // Read before writing: `intoCopc` consumes the cloud, which is what frees
    // each node as it is compressed instead of holding two copies.
    const stats = {
      points: cloud.pointCount,
      nodes: cloud.nodeCount,
      depth: cloud.maxLevel,
      spacing: cloud.rootSpacing,
    };
    const copc = intoCopc(cloud);
    stats.bytes = copc.length;
    stats.open = firstFrame(copc);
    // Transferred, not copied: on a large file this is a hundred megabytes, and
    // a structured clone of it would double the peak at the last moment.
    self.postMessage({ kind: "done", stats, copc }, [copc.buffer]);
  } catch (error) {
    self.postMessage({ kind: "error", message: String(error?.message ?? error) });
  } finally {
    onBuildProgress(undefined);
  }
};
