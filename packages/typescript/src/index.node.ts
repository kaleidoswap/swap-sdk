// Node entry point — selected automatically by the `"node"` condition in this
// package's `exports` map. Browsers and bundlers keep resolving `./index.js`,
// which never references `node:` builtins.
//
// wasm-bindgen's browser loader resolves the .wasm relative to `import.meta.url`
// and `fetch`es it. Node cannot do that: its `fetch` refuses `file:` URLs. Rather
// than pushing that difference onto callers — which previously meant every Node
// consumer hand-wiring `init(await readFile(wasmUrl))` — this entry reads the
// packaged binary itself so `await init()` is correct in both runtimes.

import { randomUUID } from "node:crypto";
import {
  link,
  mkdir,
  readFile,
  readdir,
  rename,
  unlink,
  writeFile,
} from "node:fs/promises";

import {
  init as initWithSource,
  makeCreateKaleidoSwap,
  mnemonicSigner,
  swapError,
  toJson,
  wasmKaleidoSwapClass,
  wasmUrl,
  type SwapRecord,
  type SwapStore,
  type WasmSource,
} from "./index.js";

export * from "./index.js";

/** The high-level entry, bound to this entry's `init` so the wasm is read from disk. */
export const createKaleidoSwap = makeCreateKaleidoSwap({
  init: () => init(),
  KaleidoSwap: wasmKaleidoSwapClass,
  mnemonicSigner: (mnemonic, network) => mnemonicSigner(mnemonic, network),
  fileStore: (dir) => new FileStore(dir),
});

/**
 * A {@link SwapStore} over a directory: one JSON file per swap plus `index`
 * for the BIP85 counter, and a `taken-<n>` marker per index handed out.
 * A new record links a complete staged file only if its name is absent;
 * updates go through a rename so a crash mid-write leaves the previous file,
 * never a torn one. An index is handed out by creating its marker exclusively,
 * so instances and processes sharing the directory never get the same one.
 */
export class FileStore implements SwapStore {
  private readonly dir: URL;
  private indexLock: Promise<unknown> = Promise.resolve();

  constructor(dir: URL | string) {
    const url =
      typeof dir === "string" ? new URL(dir, `file://${process.cwd()}/`) : dir;
    this.dir = new URL(url.href.endsWith("/") ? url.href : `${url.href}/`);
  }

  /**
   * Ids come from the maker's response, so a name is checked before it
   * touches the filesystem: a swap id can never name a path outside the
   * directory.
   */
  private file(name: string): URL {
    if (!/^[A-Za-z0-9_.-]{1,160}$/.test(name) || name.startsWith("."))
      throw swapError("STORE_FAILED", `refusing to use ${name} as a file name`);
    return new URL(name, this.dir);
  }

  private async write(name: string, body: string): Promise<void> {
    // Records carry swapAuth: owner-only, directory and files alike.
    await mkdir(this.dir, { recursive: true, mode: 0o700 });
    // Unique per call and created exclusively: two writes of one record can
    // never share a temporary file and interleave into a torn one.
    const tmp = this.file(`${name}.${randomUUID()}.tmp`);
    await writeFile(tmp, body, { mode: 0o600, flag: "wx" });
    await rename(tmp, this.file(name));
  }

  /** Links a complete staged file into place only when `name` is absent. */
  private async writeNew(name: string, body: string): Promise<boolean> {
    await mkdir(this.dir, { recursive: true, mode: 0o700 });
    const tmp = this.file(`${name}.${randomUUID()}.tmp`);
    await writeFile(tmp, body, { mode: 0o600, flag: "wx" });
    try {
      await link(tmp, this.file(name));
      return true;
    } catch (error) {
      if ((error as { code?: string }).code === "EEXIST") return false;
      throw error;
    } finally {
      await unlink(tmp).catch(() => {});
    }
  }

  async get(id: string): Promise<SwapRecord | undefined> {
    try {
      return JSON.parse(
        await readFile(this.file(`${id}.json`), "utf8"),
      ) as SwapRecord;
    } catch (error) {
      if ((error as { code?: string }).code === "ENOENT") return undefined;
      throw error;
    }
  }

  async put(record: SwapRecord): Promise<void> {
    await this.write(`${record.id}.json`, toJson(record, 2));
  }

  async create(record: SwapRecord): Promise<boolean> {
    return this.writeNew(`${record.id}.json`, toJson(record, 2));
  }

  async list(): Promise<SwapRecord[]> {
    let names: string[];
    try {
      names = await readdir(this.dir);
    } catch (error) {
      if ((error as { code?: string }).code === "ENOENT") return [];
      throw error;
    }
    const records: SwapRecord[] = [];
    for (const name of names) {
      if (!name.endsWith(".json")) continue;
      records.push(
        JSON.parse(await readFile(this.file(name), "utf8")) as SwapRecord,
      );
    }
    return records;
  }

  /** Creates the marker for `index` exclusively: `false` when it exists. */
  private async take(index: bigint): Promise<boolean> {
    try {
      await writeFile(this.file(`taken-${index}`), "", {
        mode: 0o600,
        flag: "wx",
      });
      return true;
    } catch (error) {
      if ((error as { code?: string }).code === "EEXIST") return false;
      throw error;
    }
  }

  async nextIndex(): Promise<bigint> {
    const next = this.indexLock.then(async () => {
      let current = 0n;
      try {
        current = BigInt((await readFile(this.file("index"), "utf8")).trim());
      } catch (error) {
        if ((error as { code?: string }).code !== "ENOENT") throw error;
      }
      // An index is taken by creating its marker exclusively, which only one
      // caller can do, whichever instance or process it runs in. The counter
      // is only where the search starts.
      await mkdir(this.dir, { recursive: true, mode: 0o700 });
      while (!(await this.take(current))) current += 1n;
      await this.write("index", (current + 1n).toString());
      return current;
    });
    this.indexLock = next.catch(() => {});
    return next;
  }
}

/** Whether a source names a local file rather than something `fetch` can load. */
function isFileUrl(source: WasmSource): source is URL | string {
  if (source instanceof URL) return source.protocol === "file:";
  return typeof source === "string" && source.startsWith("file:");
}

/**
 * Load and instantiate the wasm module. Call once (await it) before creating any
 * client. Reads the packaged binary from disk when no {@link WasmSource} is given.
 *
 * A `file:` source — including the exported {@link wasmUrl} — is read from disk
 * too, since Node's `fetch` rejects it. Everything else is forwarded unchanged.
 */
export async function init(
  source?: WasmSource | Promise<WasmSource>,
): Promise<void> {
  const resolved = await source;
  if (resolved === undefined) {
    await initWithSource(await readFile(wasmUrl));
  } else if (isFileUrl(resolved)) {
    await initWithSource(await readFile(new URL(resolved)));
  } else {
    await initWithSource(resolved);
  }
}
