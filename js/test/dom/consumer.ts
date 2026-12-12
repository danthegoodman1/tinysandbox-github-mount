import { GithubMount } from "@tinysandbox/github";
import type { JsEngine, Vfs } from "@tinysandbox/js-runtime";

declare const engine: JsEngine;
const mount = await GithubMount.open({ owner: "fixture", repo: "basic" });
const vfs: Vfs = mount.runtimeVfs();
await engine.runFile("/index.js", { vfs });
