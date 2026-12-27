import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { build } from "vite";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const distDir = path.join(__dirname, "dist");
const iconsSrcDir = path.join(__dirname, "icons");

async function run() {
  fs.rmSync(distDir, { recursive: true, force: true });
  fs.mkdirSync(path.join(distDir, "icons"), { recursive: true });

  // 1. Build popup HTML + CSS + TS
  await build({
    root: __dirname,
    base: "./",
    build: {
      outDir: distDir,
      emptyOutDir: false,
      rollupOptions: {
        input: path.join(__dirname, "popup.html"),
      },
    },
    logLevel: "warn",
  });

  // 2. Build background service worker (single ESM bundle)
  await build({
    root: __dirname,
    build: {
      outDir: distDir,
      emptyOutDir: false,
      lib: {
        entry: path.join(__dirname, "src/background.ts"),
        formats: ["es"],
        fileName: () => "background.js",
      },
      rollupOptions: {
        output: { inlineDynamicImports: true },
      },
    },
    logLevel: "warn",
  });

  // 3. Build content script (single IIFE bundle containing Defuddle + preprocessors)
  await build({
    root: __dirname,
    build: {
      outDir: distDir,
      emptyOutDir: false,
      lib: {
        entry: path.join(__dirname, "src/content.ts"),
        name: "KuuClipperContent",
        formats: ["iife"],
        fileName: () => "content.js",
      },
      rollupOptions: {
        output: { inlineDynamicImports: true },
      },
    },
    logLevel: "warn",
  });

  // 4. Copy manifest and pre-generated icons
  fs.copyFileSync(path.join(__dirname, "manifest.json"), path.join(distDir, "manifest.json"));
  for (const sz of [16, 32, 48, 128]) {
    const fileName = `icon${sz}.png`;
    fs.copyFileSync(path.join(iconsSrcDir, fileName), path.join(distDir, "icons", fileName));
  }

  console.log("[kuu/extension] Built Edge/Chrome MV3 extension at:", distDir);
}

run().catch((err) => {
  console.error(err);
  process.exit(1);
});
