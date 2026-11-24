import { createHash } from "node:crypto";
import { readdirSync, readFileSync } from "node:fs";

import { API_BASE, GRAPHQL_URL, RAW_BASE, createFakeGithub } from "./fake-github.mjs";

export const SPEC_DIR = new URL("../../spec/", import.meta.url);

export function loadFixture(name) {
  return JSON.parse(readFileSync(new URL(`fixtures/${name}.json`, SPEC_DIR), "utf8"));
}

export function loadScenarioFiles() {
  const dir = new URL("scenarios/", SPEC_DIR);
  return readdirSync(dir)
    .filter((file) => file.endsWith(".json"))
    .sort()
    .map((file) => ({ file, scenarios: JSON.parse(readFileSync(new URL(file, dir), "utf8")) }));
}

export function gitBlobSha(bytes) {
  return createHash("sha1").update(`blob ${bytes.length}\0`).update(bytes).digest("hex");
}

/** Mount options for a scenario against a fake serving `fixtureName`. */
export function scenarioOptions(fixtureName, mount, fakeGithub) {
  const options = {
    owner: "fixture",
    repo: fixtureName,
    apiBaseUrl: API_BASE,
    graphqlUrl: GRAPHQL_URL,
    rawBaseUrl: RAW_BASE,
    retryBaseDelayMs: 0,
    ...mount,
    fetch: fakeGithub.fetch,
  };
  return options;
}

export function fakeFor(fixtureName, fake = {}) {
  return createFakeGithub({ fixture: loadFixture(fixtureName), name: fixtureName, fake });
}

/** Builds a fixture from `{ path: content }` with real blob SHAs and synthetic tree and commit SHAs. */
export function buildFixture(files, { defaultBranch = "main" } = {}) {
  const blobs = {};
  const trees = {};
  const root = { children: new Map() };
  for (const [path, content] of Object.entries(files)) {
    const parts = path.split("/");
    let node = root;
    for (const part of parts.slice(0, -1)) {
      if (!node.children.has(part)) node.children.set(part, { children: new Map() });
      node = node.children.get(part);
    }
    const bytes = Buffer.from(content);
    const sha = gitBlobSha(bytes);
    blobs[sha] = bytes.toString("base64");
    node.children.set(parts.at(-1), { sha, mode: "100644" });
  }
  const writeTree = (node) => {
    const entries = [...node.children].sort(([a], [b]) => (a < b ? -1 : 1)).map(([name, child]) =>
      child.children ? { name, mode: "040000", type: "tree", sha: writeTree(child) } : { name, mode: child.mode, type: "blob", sha: child.sha });
    const sha = createHash("sha1").update(JSON.stringify(entries)).digest("hex");
    trees[sha] = entries;
    return sha;
  };
  const tree = writeTree(root);
  const commit = createHash("sha1").update(`commit ${tree}`).digest("hex");
  return { defaultBranch, branches: { [defaultBranch]: commit }, tags: {}, commits: { [commit]: { tree } }, trees, blobs };
}
