import { GithubVfsError } from "./errors.js";
import { gitBlobSha } from "./util.js";

export interface BlobCacheOptions {
  /** Byte budget for cached blob bodies. Default 256 MiB. */
  maxBytes?: number;
}

/**
 * Byte-bounded LRU of blob bodies keyed by Git blob SHA. Bodies are immutable,
 * so one cache can serve any number of mounts and repositories.
 */
export class BlobCache {
  readonly maxBytes: number;
  constructor(options: BlobCacheOptions = {}) {
    const maxBytes = options.maxBytes ?? 256 * 1024 * 1024;
    if (!Number.isSafeInteger(maxBytes) || maxBytes < 0) throw new RangeError("maxBytes must be a non-negative safe integer");
    this.maxBytes = maxBytes;
    states.set(this, new CacheState(maxBytes));
  }

  get bytes(): number { return cacheState(this).bytes; }
  get size(): number { return cacheState(this).size; }
  has(sha: string): boolean { return cacheState(this).has(sha); }
  delete(sha: string): boolean { return cacheState(this).delete(sha); }
  clear(): void { cacheState(this).clear(); }

  /** Returns a private copy so callers cannot change verified data. */
  get(sha: string): Uint8Array | undefined {
    return cacheState(this).get(sha)?.slice();
  }

  /** Seeds a verified entry. Oversized bodies are not retained. */
  async set(sha: string, bytes: Uint8Array): Promise<void> {
    const owned = new Uint8Array(bytes);
    if (await gitBlobSha(owned) !== sha) throw new GithubVfsError("EIO", `cache entry does not match ${sha}`);
    cacheState(this).set(sha, owned);
  }
}

// Only package internals may borrow or publish a verified array without copying.
const states = new WeakMap<BlobCache, CacheState>();
export function cacheState(cache: BlobCache): CacheState {
  return states.get(cache)!;
}

class CacheState {
  constructor(readonly maxBytes: number) {}
  readonly #entries = new Map<string, Uint8Array>();
  #bytes = 0;

  /** Total bytes held. */
  get bytes(): number {
    return this.#bytes;
  }

  /** Number of blobs held. */
  get size(): number {
    return this.#entries.size;
  }

  /** Returns a cached body and marks it recently used. */
  get(sha: string): Uint8Array | undefined {
    const bytes = this.#entries.get(sha);
    if (bytes !== undefined) {
      this.#entries.delete(sha);
      this.#entries.set(sha, bytes);
    }
    return bytes;
  }

  has(sha: string): boolean {
    return this.#entries.has(sha);
  }

  /** Stores a body, evicting least recently used blobs to stay within `maxBytes`. Bodies larger than the budget are skipped. */
  set(sha: string, bytes: Uint8Array): void {
    if (this.#entries.has(sha)) {
      this.get(sha);
      return;
    }
    if (bytes.length > this.maxBytes) return;
    this.#entries.set(sha, bytes);
    this.#bytes += bytes.length;
    for (const [oldest, body] of this.#entries) {
      if (this.#bytes <= this.maxBytes) break;
      this.#entries.delete(oldest);
      this.#bytes -= body.length;
    }
  }

  delete(sha: string): boolean {
    const bytes = this.#entries.get(sha);
    if (bytes === undefined) return false;
    this.#entries.delete(sha);
    this.#bytes -= bytes.length;
    return true;
  }

  clear(): void {
    this.#entries.clear();
    this.#bytes = 0;
  }
}

/**
 * In-flight loads per cache, shared by every mount on that cache. A load
 * resolves to the body, or to `undefined` when a batch ended without it.
 */
const inflight = new WeakMap<BlobCache, Map<string, Promise<Uint8Array | undefined>>>();

export interface PendingLoad {
  resolve(bytes: Uint8Array | undefined): void;
  reject(error: unknown): void;
}

export function loadingOf(cache: BlobCache, sha: string): Promise<Uint8Array | undefined> | undefined {
  return inflight.get(cache)?.get(sha);
}

/** Registers a load of `sha`; the caller must settle it. */
export function beginLoad(cache: BlobCache, sha: string): PendingLoad {
  let loads = inflight.get(cache);
  if (!loads) inflight.set(cache, (loads = new Map()));
  let settle!: PendingLoad;
  const promise = new Promise<Uint8Array | undefined>((resolve, reject) => {
    settle = { resolve, reject };
  });
  // Waiters observe failures; the registry itself must never raise an unhandled rejection.
  promise.catch(() => {});
  loads.set(sha, promise);
  const finish = () => {
    if (loads.get(sha) === promise) loads.delete(sha);
  };
  return {
    resolve(bytes) {
      finish();
      settle.resolve(bytes);
    },
    reject(error) {
      finish();
      settle.reject(error);
    },
  };
}
