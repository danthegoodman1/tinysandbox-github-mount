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

  readonly #pending = new Map<string, PendingLoad>();

  lengthOf(sha: string): number | undefined {
    return this.#entries.get(sha)?.length;
  }

  loading(sha: string): boolean {
    return this.#pending.has(sha);
  }

  claim(sha: string, source: object, group: LoadGroup): Claim {
    const bytes = this.get(sha);
    if (bytes) return { kind: "hit", bytes };
    const previous = this.#pending.get(sha);
    if (previous && !previous.group.signal.aborted) return { kind: "wait", load: previous };
    const load = new PendingLoad(group, source, (data) => {
      if (this.#pending.get(sha) !== load) return;
      this.#pending.delete(sha);
      if (data) this.set(sha, data);
    });
    this.#pending.set(sha, load);
    return { kind: "owner", load };
  }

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

// A group covers one HTTP request and all its aliases. Only the last
// cancelling caller may abort work shared with another reader.
export class LoadGroup {
  readonly #controller = new AbortController();
  #users = 0;

  get signal(): AbortSignal { return this.#controller.signal; }

  async join<T>(caller: AbortSignal | undefined, start: () => Promise<T>): Promise<T> {
    caller?.throwIfAborted();
    this.#users++;
    let abort: (() => void) | undefined;
    try {
      if (!caller) return await start();
      const stopped = new Promise<never>((_, reject) => {
        abort = () => reject(caller.reason);
        caller.addEventListener("abort", abort, { once: true });
      });
      return await Promise.race([start(), stopped]);
    } finally {
      if (abort) caller!.removeEventListener("abort", abort);
      if (--this.#users === 0 && caller?.aborted) this.#controller.abort();
    }
  }
}

export type Claim =
  | { kind: "hit"; bytes: Uint8Array }
  | { kind: "wait"; load: PendingLoad }
  | { kind: "owner"; load: PendingLoad };

export class PendingLoad {
  readonly #result: Promise<Uint8Array | undefined>;
  #resolve!: (bytes?: Uint8Array) => void;
  #reject!: (error: unknown) => void;

  constructor(
    readonly group: LoadGroup,
    readonly source: object,
    readonly release: (bytes?: Uint8Array) => void,
  ) {
    this.#result = new Promise((resolve, reject) => {
      this.#resolve = resolve;
      this.#reject = reject;
    });
    this.#result.catch(() => {}); // There may be no subscribers.
  }

  async wait(source: object, signal?: AbortSignal): Promise<Uint8Array | undefined> {
    try {
      return await this.group.join(signal, () => this.#result);
    } catch (error) {
      if (signal?.aborted || this.source === source) throw error;
      return undefined; // Another mount may succeed through a different source.
    }
  }

  resolve(bytes?: Uint8Array): void {
    this.release(bytes);
    this.#resolve(bytes);
  }

  reject(error: unknown): void {
    this.release();
    this.#reject(error);
  }
}
