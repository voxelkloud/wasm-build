// The JS side of the browser octree builder.
//
// Thin on purpose: everything that decides the shape of the tree is in the
// Rust, and it is the same Rust `voxelkloud convert` runs. What is here is the
// loading contract and one convenience for walking the result.

import init, {
  initSync,
  BuildSettings,
  BuiltCloud,
  buildFromFile,
  buildProgress,
  convertFileToCopc,
  intoCopc,
  onBuildProgress as onBuildProgressRaw,
} from "./generated/voxelkloud_wasm_build.js";

export {
  BuildSettings,
  BuiltCloud,
  buildFromFile,
  buildProgress,
  /**
   * Build a file and write it out as a COPC, in one call.
   *
   * Bytes in, bytes out, nothing kept — a `.laz`, `.ply`, `.pcd` or `.xyz`
   * becomes a `.copc.laz` that streams, on a machine that never sent the scan
   * anywhere. Save it with an anchor and a blob URL, or hand it to the File
   * System Access API.
   *
   * The same memory ceiling as `buildFromFile` applies, because it is that call
   * followed by the write: the tree exists in full before a byte of output is
   * produced.
   */
  convertFileToCopc,
  /**
   * Write an already-built cloud out as a COPC.
   *
   * CONSUMES the cloud — the JS handle is invalid afterwards. That is the point
   * rather than an inconvenience: each node is freed as it is compressed, so
   * the peak stays at one tree instead of two.
   */
  intoCopc,
};

/**
 * Be told how far a build has got, from inside it.
 *
 * Called with the points decoded so far, roughly every 100,000 points, ON THE
 * THREAD RUNNING THE BUILD. That is not a limitation to work around, it is the
 * only place it could be: a build is one synchronous call, so nothing else on
 * that thread runs until it returns and a timer polling {@link buildProgress}
 * would read the same number throughout.
 *
 * In a worker this is exactly what is wanted — `postMessage` from the callback
 * and the main thread paints. Pass `undefined` to stop; the callback outlives
 * one build.
 */
export function onBuildProgress(
  callback: ((points: number) => void) | undefined,
): void {
  onBuildProgressRaw(callback ?? null);
}

/** Where the `.wasm` sits next to this module. */
export const wasmUrl = new URL(
  "./voxelkloud_wasm_build_bg.wasm",
  import.meta.url,
);

let ready: Promise<void> | undefined;

/**
 * Compile and instantiate the builder. Call once before anything else.
 *
 * Building is SYNCHRONOUS and can take seconds on a large file: the partition
 * is a tight loop over every point and nothing yields. Run it in a worker, and
 * use {@link onBuildProgress} if you want a bar.
 */
export function initBuilder(
  source?: BufferSource | WebAssembly.Module | Response | URL | string,
): Promise<void> {
  ready ??= instantiate(source ?? wasmUrl).catch((error: unknown) => {
    ready = undefined;
    throw error;
  });
  return ready;
}

async function instantiate(
  source: BufferSource | WebAssembly.Module | Response | URL | string,
): Promise<void> {
  if (source instanceof WebAssembly.Module || isBufferSource(source)) {
    initSync({ module: source });
    return;
  }
  const bytes = await readFileUrl(source);
  if (bytes !== undefined) {
    initSync({ module: bytes });
    return;
  }
  await init({ module_or_path: source });
}

function isBufferSource(value: unknown): value is BufferSource {
  return value instanceof ArrayBuffer || ArrayBuffer.isView(value);
}

/** Read a `file:` URL through Node; see the same function in wasm-codecs. */
async function readFileUrl(
  source: Response | URL | string,
): Promise<Uint8Array | undefined> {
  if (source instanceof Response) return undefined;
  const href = source instanceof URL ? source.href : source;
  if (!href.startsWith("file:")) return undefined;
  try {
    const specifier = "node:fs/promises";
    const fs = (await import(/* @vite-ignore */ specifier)) as {
      readFile(path: URL): Promise<Uint8Array>;
    };
    return await fs.readFile(new URL(href));
  } catch {
    return undefined;
  }
}

/** One node of a built tree, as the JS side sees it. */
export interface BuiltNodeInfo {
  /** Index into the built cloud; the handle for `nodeRecords`. */
  readonly index: number;
  /** `"3-1-0-2"` — level and cell. */
  readonly key: string;
  readonly level: number;
  readonly x: number;
  readonly y: number;
  readonly z: number;
  /** Points in this node's own layer. */
  readonly pointCount: number;
}

/**
 * Every node of a built cloud, parsed out of its key strings.
 *
 * One pass, done once: a driver needs the whole set to seed a tree, and asking
 * wasm for a key per node per frame would cross the boundary thousands of times
 * for numbers that never change.
 */
export function builtNodes(cloud: BuiltCloud): BuiltNodeInfo[] {
  const out: BuiltNodeInfo[] = [];
  for (let index = 0; index < cloud.nodeCount; index++) {
    const key = cloud.nodeKey(index);
    const parts = key.split("-");
    out.push({
      index,
      key,
      level: Number(parts[0]),
      x: Number(parts[1]),
      y: Number(parts[2]),
      z: Number(parts[3]),
      pointCount: cloud.nodePointCount(index),
    });
  }
  return out;
}
