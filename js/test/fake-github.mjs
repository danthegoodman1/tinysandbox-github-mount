// In-process fake GitHub implementing spec/README.md "Fake GitHub" over a
// fixture. `fetch` is a drop-in for globalThis.fetch; `counts` tallies
// requests by kind.

export const API_BASE = "https://api.github.test";
export const GRAPHQL_URL = "https://api.github.test/graphql";
export const RAW_BASE = "https://raw.github.test";

const textDecoder = new TextDecoder("utf-8", { fatal: true });

function decodeSegments(path) {
  return path.split("/").map((segment) => decodeURIComponent(segment));
}

export function createFakeGithub({ fixture, name, fake = {}, apiBaseUrl = API_BASE, graphqlUrl = GRAPHQL_URL, rawBaseUrl = RAW_BASE }) {
  const counts = { resolve: 0, tree: 0, blob: 0, raw: 0, graphql: 0, other: 0 };
  const faults = (fake.faults ?? []).map((fault) => ({ ...fault, left: fault.times ?? 1 }));
  const requests = [];
  const graphqlTextLimit = fake.graphqlTextLimit ?? 512000;

  const blobBytes = (sha) => (fixture.blobs[sha] === undefined ? undefined : Buffer.from(fixture.blobs[sha], "base64"));

  function respond(status, body = "", headers = {}) {
    return new Response(status === 204 ? null : body, { status, headers });
  }

  function json(value, status = 200) {
    return respond(status, JSON.stringify(value), { "content-type": "application/json" });
  }

  function notFound() {
    return json({ message: "Not Found", status: "404" }, 404);
  }

  function resolveRef(ref) {
    const { branches, tags, commits, defaultBranch } = fixture;
    if (ref === "HEAD") return branches[defaultBranch];
    if (Object.hasOwn(branches, ref)) return branches[ref];
    if (Object.hasOwn(tags, ref)) return tags[ref];
    if (ref.startsWith("refs/heads/") && Object.hasOwn(branches, ref.slice(11))) return branches[ref.slice(11)];
    if (ref.startsWith("refs/tags/") && Object.hasOwn(tags, ref.slice(10))) return tags[ref.slice(10)];
    if (/^[0-9a-f]{7,40}$/.test(ref)) {
      const matches = Object.keys(commits).filter((sha) => sha.startsWith(ref));
      if (matches.length === 1) return matches[0];
    }
    return undefined;
  }

  /** Walks `components` from tree `treeSha`; returns the entry `{ type, sha, mode }` or undefined. */
  function walk(treeSha, components) {
    let current = { type: "tree", sha: treeSha, mode: "040000" };
    for (const component of components) {
      if (current.type !== "tree") return { notDir: true };
      const entry = fixture.trees[current.sha].find((item) => item.name === component);
      if (!entry) return undefined;
      current = entry;
    }
    return current;
  }

  function listing(treeSha, recursive) {
    const entries = [];
    const visit = (sha, prefix) => {
      for (const entry of fixture.trees[sha]) {
        const item = { path: prefix + entry.name, mode: entry.mode, type: entry.type, sha: entry.sha };
        if (entry.type === "blob") item.size = blobBytes(entry.sha).length;
        entries.push(item);
        if (recursive && entry.type === "tree") visit(entry.sha, `${item.path}/`);
      }
    };
    visit(treeSha, "");
    let truncated = false;
    const limit = fake.truncateRecursiveAbove;
    if (recursive && limit != null && entries.length > limit) {
      entries.length = limit;
      truncated = true;
    }
    return { sha: treeSha, url: `${apiBaseUrl}/trees/${treeSha}`, tree: entries, truncated };
  }

  function bytesResponse(bytes, rangeHeader) {
    if (!rangeHeader) return respond(200, bytes, { "content-type": "application/octet-stream" });
    const match = /^bytes=(\d+)-(\d*)$/.exec(rangeHeader);
    if (!match) return respond(400, "bad range");
    const start = Number(match[1]);
    const end = Math.min(match[2] === "" ? bytes.length - 1 : Number(match[2]), bytes.length - 1);
    if (start >= bytes.length || end < start) return respond(416, "range not satisfiable", { "content-range": `bytes */${bytes.length}` });
    return respond(206, bytes.subarray(start, end + 1), { "content-range": `bytes ${start}-${end}/${bytes.length}` });
  }

  function graphql(body) {
    const parsed = JSON.parse(body);
    const { owner, name: repoName } = parsed.variables ?? {};
    if (owner !== "fixture" || repoName !== name) {
      return json({ data: { repository: null }, errors: [{ type: "NOT_FOUND", message: "Could not resolve to a Repository" }] });
    }
    const repository = {};
    for (const [, alias, oid] of parsed.query.matchAll(/(\w+)\s*:\s*object\(\s*oid\s*:\s*"([0-9a-f]{40})"\s*\)/g)) {
      const bytes = blobBytes(oid);
      if (bytes === undefined) {
        repository[alias] = null;
        continue;
      }
      let text = null;
      let isBinary = bytes.includes(0);
      if (!isBinary) {
        try {
          text = textDecoder.decode(bytes);
        } catch {
          isBinary = true;
        }
      }
      let isTruncated = false;
      if (!isBinary && bytes.length > graphqlTextLimit) {
        isTruncated = true;
        let cut = graphqlTextLimit;
        while (cut > 0 && (bytes[cut] & 0xc0) === 0x80) cut--;
        text = textDecoder.decode(bytes.subarray(0, cut));
      }
      repository[alias] = { oid, byteSize: bytes.length, isBinary, isTruncated, text: isBinary ? null : text };
    }
    return json({ data: { repository } });
  }

  function classify(url, method) {
    if (method === "POST" && url.href === graphqlUrl) return { kind: "graphql" };
    if (url.href.startsWith(`${rawBaseUrl}/`)) return { kind: "raw", rest: url.pathname };
    if (!url.href.startsWith(`${apiBaseUrl}/`)) return { kind: "other" };
    const path = url.href.slice(apiBaseUrl.length).split("?")[0];
    let match;
    if ((match = /^\/repos\/([^/]+)\/([^/]+)\/commits\/(.+)$/.exec(path))) return { kind: "resolve", owner: match[1], repo: match[2], rest: match[3] };
    if ((match = /^\/repos\/([^/]+)\/([^/]+)\/git\/trees\/(.+)$/.exec(path))) return { kind: "tree", owner: match[1], repo: match[2], rest: match[3] };
    if ((match = /^\/repos\/([^/]+)\/([^/]+)\/git\/blobs\/([^/]+)$/.exec(path))) return { kind: "blob", owner: match[1], repo: match[2], rest: match[3] };
    return { kind: "other" };
  }

  async function fetch(input, init = {}) {
    const url = new URL(typeof input === "string" ? input : input.url);
    const method = (init.method ?? "GET").toUpperCase();
    const headers = new Headers(init.headers ?? {});
    const route = classify(url, method);
    counts[route.kind]++;
    requests.push({ kind: route.kind, method, url: url.href, headers: Object.fromEntries(headers) });
    if (init.signal?.aborted) throw init.signal.reason ?? new DOMException("aborted", "AbortError");

    const fault = faults.find((item) => item.kind === route.kind && item.left > 0);
    if (fault) {
      fault.left--;
      return respond(fault.status, fault.body ?? `fault ${fault.status}`, fault.headers ?? {});
    }

    const authorization = headers.get("authorization");
    if (fake.private && !authorization) return notFound();
    if (authorization && fake.token && authorization !== `Bearer ${fake.token}`) {
      return json({ message: "Bad credentials", status: "401" }, 401);
    }

    switch (route.kind) {
      case "graphql":
        if (!authorization) return json({ message: "This endpoint requires you to be authenticated.", status: "401" }, 401);
        return graphql(init.body);
      case "raw": {
        const [owner, repo, commit, ...path] = decodeSegments(route.rest.slice(1));
        if (owner !== "fixture" || repo !== name || !fixture.commits[commit]) return notFound();
        const entry = walk(fixture.commits[commit].tree, path);
        if (!entry || entry.notDir || entry.type !== "blob") return notFound();
        return bytesResponse(blobBytes(entry.sha), headers.get("range"));
      }
      case "other":
        return notFound();
    }

    if (decodeURIComponent(route.owner) !== "fixture" || decodeURIComponent(route.repo) !== name) return notFound();

    if (route.kind === "resolve") {
      if (headers.get("accept") !== "application/vnd.github.sha") return respond(415, "unsupported accept");
      const sha = resolveRef(decodeSegments(route.rest).join("/"));
      if (!sha) return json({ message: `No commit found for SHA: ${route.rest}`, status: "422" }, 422);
      return respond(200, sha, { "content-type": "application/vnd.github.sha", etag: `"${sha}"` });
    }

    if (route.kind === "tree") {
      const colon = route.rest.indexOf(":");
      const objectSha = colon === -1 ? route.rest : route.rest.slice(0, colon);
      const path = colon === -1 ? [] : decodeSegments(route.rest.slice(colon + 1)).filter((part) => part !== "");
      let treeSha;
      if (fixture.commits[objectSha]) treeSha = fixture.commits[objectSha].tree;
      else if (fixture.trees[objectSha] && colon === -1) {
        if (fake.childTreeStatus) return respond(fake.childTreeStatus, "child tree fault");
        treeSha = objectSha;
      }
      else return notFound();
      const entry = walk(treeSha, path);
      if (!entry) return notFound();
      if (entry.notDir || entry.type !== "tree") {
        return json({ message: "Invalid object requested. SHA must identify a commit or a tree.", status: "422" }, 422);
      }
      return json(listing(entry.sha, url.searchParams.has("recursive")));
    }

    // blob
    if (headers.get("accept") !== "application/vnd.github.raw") return respond(415, "unsupported accept");
    const bytes = blobBytes(route.rest);
    if (bytes === undefined) return notFound();
    return bytesResponse(bytes, headers.get("range"));
  }

  return { fetch, counts, requests };
}
