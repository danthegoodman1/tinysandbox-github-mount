// Builds the fixture repositories with real git and dumps their objects to
// spec/fixtures/*.json. Commit dates and identities are fixed, so every SHA is
// reproducible. Run: node spec/generate-fixtures.mjs
import { execFileSync } from "node:child_process";
import { chmodSync, mkdirSync, mkdtempSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const outDir = join(dirname(fileURLToPath(import.meta.url)), "fixtures");

function git(cwd, args, input) {
  return execFileSync("git", args, {
    cwd,
    input,
    env: {
      ...process.env,
      GIT_AUTHOR_NAME: "Fixture",
      GIT_AUTHOR_EMAIL: "fixture@example.invalid",
      GIT_AUTHOR_DATE: "2026-01-01T00:00:00Z",
      GIT_COMMITTER_NAME: "Fixture",
      GIT_COMMITTER_EMAIL: "fixture@example.invalid",
      GIT_COMMITTER_DATE: "2026-01-01T00:00:00Z",
      GIT_CONFIG_GLOBAL: "/dev/null",
      GIT_CONFIG_SYSTEM: "/dev/null",
    },
    maxBuffer: 64 * 1024 * 1024,
  });
}

function write(root, path, content, mode) {
  const full = join(root, path);
  mkdirSync(dirname(full), { recursive: true });
  writeFileSync(full, content);
  if (mode) chmodSync(full, mode);
}

function commit(root, message, { stage = true } = {}) {
  if (stage) git(root, ["add", "-A"]);
  git(root, ["commit", "-q", "--no-gpg-sign", "-m", message]);
  return git(root, ["rev-parse", "HEAD"]).toString().trim();
}

function dump(root, { defaultBranch, branches, tags }) {
  const commits = {};
  const trees = {};
  const blobs = {};

  function walkTree(sha) {
    if (trees[sha]) return;
    const raw = git(root, ["ls-tree", "-z", sha]).toString();
    const entries = raw.split("\0").filter(Boolean).map((line) => {
      const tab = line.indexOf("\t");
      const [mode, type, oid] = line.slice(0, tab).split(" ");
      return { name: line.slice(tab + 1), mode, type, sha: oid };
    });
    trees[sha] = entries;
    for (const entry of entries) {
      if (entry.type === "tree") walkTree(entry.sha);
      if (entry.type === "blob" && !blobs[entry.sha]) {
        blobs[entry.sha] = git(root, ["cat-file", "blob", entry.sha]).toString("base64");
      }
    }
  }

  for (const sha of new Set([...Object.values(branches), ...Object.values(tags)])) {
    const tree = git(root, ["rev-parse", `${sha}^{tree}`]).toString().trim();
    commits[sha] = { tree };
    walkTree(tree);
  }
  return { defaultBranch, branches, tags, commits, trees, blobs };
}

function largeText() {
  let text = "";
  for (let i = 0; i < 500; i++) text += `line ${String(i).padStart(4, "0")}\n`;
  return text;
}

function buildBasic(root) {
  git(root, ["init", "-q", "-b", "main"]);
  write(root, "README.md", "old readme\n");
  write(root, "src/main.rs", "fn main() {}\n");
  const v1 = commit(root, "first");

  write(root, "README.md", "# basic\n\nhello\n");
  write(root, "src/lib/mod.rs", "pub fn f() {}\n");
  write(root, "bin/run.sh", "#!/bin/sh\necho run\n", 0o755);
  write(root, "docs/guide.md", "guide\n");
  write(root, "empty.txt", "");
  write(root, "ünï cødé.txt", "unicode\n");
  write(root, "with space.txt", "space\n");
  write(root, "data/large.txt", largeText());
  write(root, "assets/logo.bin", Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x01, 0x02, 0x03]));
  write(root, ".gitmodules", '[submodule "vendor/sub"]\n\tpath = vendor/sub\n\turl = https://github.com/fixture/sub\n');
  symlinkSync("README.md", join(root, "link"));
  symlinkSync("docs", join(root, "docs-link"));
  git(root, ["add", "-A"]);
  git(root, ["update-index", "--add", "--cacheinfo", "160000,1111111111111111111111111111111111111111,vendor/sub"]);
  const main = commit(root, "second", { stage: false });

  git(root, ["checkout", "-q", "-b", "dev"]);
  write(root, "dev-only.txt", "dev\n");
  git(root, ["add", "dev-only.txt"]);
  const dev = commit(root, "dev", { stage: false });
  git(root, ["checkout", "-q", "main"]);

  return dump(root, { defaultBranch: "main", branches: { main, dev }, tags: { v1 } });
}

function buildWide(root) {
  git(root, ["init", "-q", "-b", "trunk"]);
  for (const dir of ["a", "b", "c"]) {
    for (let i = 0; i < 5; i++) write(root, `${dir}/f${i}.txt`, `${dir}${i}\n`);
  }
  write(root, "a/deep/x.txt", "deep\n");
  write(root, "top.txt", "top\n");
  const trunk = commit(root, "wide");
  return dump(root, { defaultBranch: "trunk", branches: { trunk }, tags: {} });
}

function buildDuplicates(root) {
  git(root, ["init", "-q", "-b", "main"]);
  for (const name of ["a", "b", "c"]) write(root, name, "# basic\n\nhello\n");
  const main = commit(root, "shared blob");
  return dump(root, { defaultBranch: "main", branches: { main }, tags: {} });
}

const work = mkdtempSync(join(tmpdir(), "tinysandbox-github-fixtures-"));
try {
  mkdirSync(outDir, { recursive: true });
  for (const [name, build] of [["basic", buildBasic], ["wide", buildWide], ["duplicates", buildDuplicates]]) {
    const root = join(work, name);
    mkdirSync(root);
    const fixture = build(root);
    writeFileSync(join(outDir, `${name}.json`), `${JSON.stringify(fixture, null, 2)}\n`);
    console.log(`${name}: ${JSON.stringify({ branches: fixture.branches, tags: fixture.tags })}`);
  }
} finally {
  rmSync(work, { recursive: true, force: true });
}
