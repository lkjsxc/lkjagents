// Builds web/dist: index.html plus assets/app.js and assets/app.css. Deterministic: no hashes, no timestamps.
import { build } from "esbuild";
import { copyFile, mkdir, readdir, rm } from "node:fs/promises";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = dirname(fileURLToPath(import.meta.url));
const dist = join(root, "dist");
await rm(dist, { recursive: true, force: true });
await mkdir(join(dist, "assets"), { recursive: true });
await build({
  entryPoints: [join(root, "src/main.ts")],
  outfile: join(dist, "assets/app.js"),
  bundle: true,
  format: "esm",
  target: "es2022",
  minify: true,
  legalComments: "none",
  charset: "utf8",
  logLevel: "warning",
});
await copyFile(join(root, "src/index.html"), join(dist, "index.html"));
await copyFile(join(root, "src/app.css"), join(dist, "assets/app.css"));
await copyFile(join(root, "src/icon.svg"), join(dist, "assets/icon.svg"));
// Bundled OFL fonts (Geist, Geist Mono); app.css names them by relative URL.
await mkdir(join(dist, "assets/fonts"), { recursive: true });
for (const name of (await readdir(join(root, "src/fonts"))).filter((file) => file.endsWith(".woff2")).sort())
  await copyFile(join(root, "src/fonts", name), join(dist, "assets/fonts", name));
