import { GithubVfsError, fail } from "./errors.js";
import { MAX_PATH_DEPTH, compareUtf8 } from "./util.js";

export interface FileNode {
  kind: "file";
  sha: string;
  len: number;
  /** Path within the repository, including the mounted subdirectory. */
  repoPath: string[];
  /** Position in mount order. */
  order: number;
}

export interface DirNode {
  kind: "dir";
  children: Map<string, TreeNode>;
  /** Children in readdir order, filled by `finalize`. */
  sorted: Array<[string, TreeNode]>;
  /** Mount-order range of the files beneath this directory, filled by `finalize`. */
  firstFile: number;
  endFile: number;
}

export type TreeNode = FileNode | DirNode;

/** One entry of a GitHub tree listing. */
export interface TreeEntry {
  path: string;
  mode: string;
  type: string;
  sha: string;
  size?: number;
}

function dir(): DirNode {
  return { kind: "dir", children: new Map(), sorted: [], firstFile: 0, endFile: 0 };
}

export function validName(name: string): boolean {
  return name !== "" && name !== "." && name !== ".." && !name.includes("/") && !name.includes("\0");
}

/** The in-memory index of a mounted tree. */
export class TreeIndex {
  readonly root: DirNode = dir();
  readonly files: FileNode[] = [];
  readonly #subdir: string[];
  readonly #report: (error: GithubVfsError) => void;

  constructor(subdir: string[], report: (error: GithubVfsError) => void) {
    this.#subdir = subdir;
    this.#report = report;
  }

  #skip(path: string, reason: string): void {
    this.#report(new GithubVfsError("EINVAL", `skipped tree entry ${JSON.stringify(path)}: ${reason}`));
  }

  /** Adds a listing entry at `components` below the mount root. */
  add(components: string[], entry: TreeEntry): boolean | void {
    const path = components.join("/");
    if (!components.every(validName)) return this.#skip(path, "invalid name");
    if (components.length > MAX_PATH_DEPTH) return this.#skip(path, `deeper than ${MAX_PATH_DEPTH} components`);

    let kind: "file" | "dir";
    if (entry.type === "blob" && ["100644", "100755", "120000"].includes(entry.mode)) kind = "file";
    else if ((entry.type === "tree" && ["040000", "40000"].includes(entry.mode)) || (entry.type === "commit" && entry.mode === "160000")) kind = "dir";
    else return this.#skip(path, `unsupported mode ${entry.mode}`);

    let parent = this.root;
    for (const name of components.slice(0, -1)) {
      let next = parent.children.get(name);
      if (next === undefined) parent.children.set(name, (next = dir()));
      if (next.kind !== "dir") return this.#skip(path, "parent is a file");
      parent = next;
    }
    const name = components[components.length - 1]!;
    const existing = parent.children.get(name);
    if (kind === "dir") {
      if (existing === undefined) parent.children.set(name, dir());
      else if (existing.kind !== "dir") return this.#skip(path, "directory collides with a file");
      return entry.type === "tree";
    }
    if (existing !== undefined) return this.#skip(path, "file collides with a directory");
    if (typeof entry.size !== "number" || !Number.isSafeInteger(entry.size) || entry.size < 0) {
      fail("EIO", `tree entry ${JSON.stringify(path)} has no valid size`);
    }
    parent.children.set(name, { kind: "file", sha: entry.sha, len: entry.size, repoPath: [...this.#subdir, ...components], order: 0 });
  }

  /** Sorts every directory and assigns mount order. */
  finalize(): void {
    const visit = (node: DirNode) => {
      node.sorted = [...node.children].sort(([a], [b]) => compareUtf8(a, b));
      node.firstFile = this.files.length;
      for (const [, child] of node.sorted) {
        if (child.kind === "dir") visit(child);
        else {
          child.order = this.files.length;
          this.files.push(child);
        }
      }
      node.endFile = this.files.length;
    };
    visit(this.root);
  }

  lookup(components: string[]): TreeNode {
    let node: TreeNode = this.root;
    for (const name of components) {
      if (node.kind !== "dir") fail("ENOTDIR");
      const next: TreeNode | undefined = node.children.get(name);
      if (next === undefined) fail("ENOENT");
      node = next;
    }
    return node;
  }
}
