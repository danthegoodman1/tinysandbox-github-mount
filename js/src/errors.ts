/** Errno names a mount reports. Both tinysandbox hosts read `error.code`. */
export type GithubErrno = "EACCES" | "EBADF" | "EEXIST" | "EINVAL" | "EIO" | "EISDIR" | "ENOENT" | "ENOTDIR";

/** A mount failure: an errno for the filesystem, plus the HTTP detail behind it. */
export class GithubVfsError extends Error {
  readonly code: GithubErrno;
  /** HTTP status of the response that caused the failure, when one did. */
  readonly status: number | undefined;

  constructor(code: GithubErrno, message: string = code, options: { status?: number; cause?: unknown } = {}) {
    super(message, options.cause === undefined ? undefined : { cause: options.cause });
    this.name = "GithubVfsError";
    this.code = code;
    this.status = options.status;
  }
}

export function fail(code: GithubErrno, message?: string): never {
  throw new GithubVfsError(code, message ?? code);
}

/** Maps any failure on the read path to a read errno: EACCES for auth, otherwise EIO. */
export function readError(error: unknown): GithubVfsError {
  if (error instanceof GithubVfsError) {
    if (error.code === "EACCES" || error.code === "EIO") return error;
    return new GithubVfsError("EIO", error.message, { status: error.status, cause: error });
  }
  return new GithubVfsError("EIO", error instanceof Error ? error.message : String(error), { cause: error });
}
