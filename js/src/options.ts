import { BlobCache } from "./cache.js";
import { GithubVfsError, fail } from "./errors.js";
import { subdirComponents } from "./util.js";

/** A token, or a function that returns the current one (for expiring GitHub App tokens). */
export type TokenSource = string | (() => string | Promise<string>);

/** Persistent second-level blob store, keyed by Git blob SHA. */
export interface BlobStore {
  get(sha: string): Uint8Array | undefined | null | Promise<Uint8Array | undefined | null>;
  put(sha: string, bytes: Uint8Array): void | Promise<void>;
}

/** Mount options. See spec/README.md in the repository for every default. */
export interface GithubMountOptions {
  owner: string;
  repo: string;
  /** Commit SHA, branch, or tag. Default `HEAD`, the default branch. */
  ref?: string;
  /** Repository directory to mount as the root. */
  subdir?: string;
  token?: TokenSource;
  apiBaseUrl?: string;
  graphqlUrl?: string;
  /** Anonymous read base URL; `null` reads anonymous blobs through the API. */
  rawBaseUrl?: string | null;
  /** Batch reads through GraphQL when a token is present. Default true. */
  graphql?: boolean;
  readaheadFiles?: number;
  readaheadBytes?: number;
  batchMaxFileBytes?: number;
  graphqlBatchFiles?: number;
  graphqlBatchBytes?: number;
  largeFileBytes?: number;
  rangeChunkBytes?: number;
  /** Size of the mount's own cache. Ignored when `cache` is given. */
  cacheBytes?: number;
  maxRetries?: number;
  retryBaseDelayMs?: number;
  maxRetryDelayMs?: number;
  concurrency?: number;
  apiVersion?: string;
  /** Sent as `User-Agent` when set. */
  userAgent?: string;
  /** Fetch implementation. Default `globalThis.fetch`. */
  fetch?: typeof fetch;
  /** Shared blob cache. Default a new cache of `cacheBytes`. */
  cache?: BlobCache;
  blobStore?: BlobStore;
  /** Receives every failed request and operation, and skipped tree entries. */
  onError?: (error: GithubVfsError) => void;
  /** Cancels the requests `GithubMount.open` sends. */
  signal?: AbortSignal;
}

export interface ResolvedOptions {
  owner: string;
  repo: string;
  ref: string;
  subdir: string[];
  token: TokenSource | undefined;
  apiBaseUrl: string;
  graphqlUrl: string;
  rawBaseUrl: string | null;
  graphql: boolean;
  readaheadFiles: number;
  readaheadBytes: number;
  batchMaxFileBytes: number;
  graphqlBatchFiles: number;
  graphqlBatchBytes: number;
  largeFileBytes: number;
  rangeChunkBytes: number;
  maxRetries: number;
  retryBaseDelayMs: number;
  maxRetryDelayMs: number;
  concurrency: number;
  apiVersion: string;
  userAgent: string | undefined;
  fetch: typeof fetch;
  cache: BlobCache;
  blobStore: BlobStore | undefined;
  onError: ((error: GithubVfsError) => void) | undefined;
}

const DEFAULT_API = "https://api.github.com";
const DEFAULT_RAW = "https://raw.githubusercontent.com";
const KiB = 1024;
const MiB = 1024 * KiB;

function trimSlash(url: string): string {
  return url.replace(/\/+$/, "");
}

function count(options: GithubMountOptions, name: keyof GithubMountOptions, fallback: number, min = 0): number {
  const value = options[name] ?? fallback;
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < min) {
    fail("EINVAL", `${name} must be a safe integer of at least ${min}`);
  }
  return value;
}

export function defaultGraphqlUrl(apiBaseUrl: string): string {
  return apiBaseUrl.endsWith("/api/v3") ? `${apiBaseUrl.slice(0, -"/api/v3".length)}/api/graphql` : `${apiBaseUrl}/graphql`;
}

export function resolveOptions(options: GithubMountOptions): ResolvedOptions {
  if (!options || typeof options !== "object") fail("EINVAL", "options are required");
  for (const name of ["owner", "repo"] as const) {
    if (typeof options[name] !== "string" || options[name] === "") fail("EINVAL", `${name} must be a non-empty string`);
  }
  const ref = options.ref ?? "HEAD";
  if (typeof ref !== "string" || ref === "") fail("EINVAL", "ref must be a non-empty string");
  const apiBaseUrl = trimSlash(options.apiBaseUrl ?? DEFAULT_API);
  const rawBaseUrl = options.rawBaseUrl === undefined
    ? (apiBaseUrl === DEFAULT_API ? DEFAULT_RAW : null)
    : options.rawBaseUrl === null ? null : trimSlash(options.rawBaseUrl);
  const fetchImpl = options.fetch ?? globalThis.fetch;
  if (typeof fetchImpl !== "function") fail("EINVAL", "no fetch implementation is available");
  const token = options.token;
  if (token !== undefined && typeof token !== "string" && typeof token !== "function") fail("EINVAL", "token must be a string or a function");

  return {
    owner: options.owner,
    repo: options.repo,
    ref,
    subdir: subdirComponents(options.subdir),
    token: token === "" ? undefined : token,
    apiBaseUrl,
    graphqlUrl: trimSlash(options.graphqlUrl ?? defaultGraphqlUrl(apiBaseUrl)),
    rawBaseUrl,
    graphql: options.graphql ?? true,
    readaheadFiles: count(options, "readaheadFiles", 16),
    readaheadBytes: count(options, "readaheadBytes", MiB),
    batchMaxFileBytes: count(options, "batchMaxFileBytes", 256 * KiB),
    graphqlBatchFiles: count(options, "graphqlBatchFiles", 100, 1),
    graphqlBatchBytes: count(options, "graphqlBatchBytes", 4 * MiB),
    largeFileBytes: count(options, "largeFileBytes", 4 * MiB),
    rangeChunkBytes: count(options, "rangeChunkBytes", MiB, 1),
    maxRetries: count(options, "maxRetries", 3),
    retryBaseDelayMs: count(options, "retryBaseDelayMs", 250),
    maxRetryDelayMs: count(options, "maxRetryDelayMs", 10_000),
    concurrency: count(options, "concurrency", 8, 1),
    apiVersion: options.apiVersion ?? "2026-03-10",
    userAgent: options.userAgent,
    fetch: fetchImpl,
    cache: options.cache ?? new BlobCache({ maxBytes: count(options, "cacheBytes", 256 * MiB) }),
    blobStore: options.blobStore,
    onError: options.onError,
  };
}
