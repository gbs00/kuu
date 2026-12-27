import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const pkgRoot = path.resolve(__dirname, "..");
const repoRoot = path.resolve(pkgRoot, "..", "..");
const entryPoint = path.join(pkgRoot, "src", "worker.ts");
const outFile = path.join(
  repoRoot,
  "apps",
  "desktop",
  "src-tauri",
  "resources",
  "defuddle-worker.cjs"
);

fs.mkdirSync(path.dirname(outFile), { recursive: true });

// Stub optional native/unused dependencies so the bundled CJS worker is 100% standalone
// with zero runtime dependency on workspace node_modules.
const optionalStubPlugin = {
  name: "kuu-optional-stubs",
  setup(b) {
    b.onResolve({ filter: /^(?:canvas|temml)$/ }, (args) => ({
      path: args.path,
      namespace: "kuu-empty-stub",
    }));
    b.onLoad({ filter: /.*/, namespace: "kuu-empty-stub" }, () => ({
      contents: "module.exports = {};",
      loader: "js",
    }));
  },
};

const result = await build({
  entryPoints: [entryPoint],
  outfile: outFile,
  bundle: true,
  platform: "node",
  format: "cjs",
  target: "node18",
  minify: true,
  sourcemap: false,
  legalComments: "none",
  metafile: true,
  plugins: [optionalStubPlugin],
});

const builtCode = fs.readFileSync(outFile, "utf8");
const byteLen = Buffer.byteLength(builtCode, "utf8");

// Static audit: verify zero external non-builtin requires remain in the bundled CJS file.
const builtinModules = new Set([
  "assert",
  "buffer",
  "child_process",
  "crypto",
  "events",
  "fs",
  "http",
  "https",
  "net",
  "os",
  "path",
  "process",
  "querystring",
  "readline",
  "stream",
  "string_decoder",
  "timers",
  "tls",
  "tty",
  "url",
  "util",
  "v8",
  "vm",
  "zlib",
]);

const externalRequires = new Set();
for (const match of builtCode.matchAll(/require\(["']([^"']+)["']\)/g)) {
  const mod = match[1].replace(/^node:/, "");
  if (!builtinModules.has(mod)) {
    externalRequires.add(match[1]);
  }
}

if (externalRequires.size > 0) {
  throw new Error(
    `[kuu/extractor] Worker bundle still has external non-builtin requires: ${[
      ...externalRequires,
    ].join(", ")}`
  );
}

// Static audit: ensure our worker bundle does not pull Node http/https/net modules.
const networkBuiltins = [];
for (const match of builtCode.matchAll(/require\(["'](?:node:)?(http|https|net|tls|dgram|dns)["']\)/g)) {
  networkBuiltins.push(match[1]);
}
if (networkBuiltins.length > 0) {
  throw new Error(
    `[kuu/extractor] Worker bundle unexpectedly imports network builtins: ${[
      ...new Set(networkBuiltins),
    ].join(", ")}`
  );
}

const inputCount = Object.keys(result.metafile.inputs).length;
console.log(
  `[kuu/extractor] Built standalone Defuddle worker: ${outFile} (${(byteLen / 1024).toFixed(1)} KiB, ${inputCount} inputs)`
);
