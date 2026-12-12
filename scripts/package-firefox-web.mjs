import { cpSync, mkdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { createHash } from "node:crypto";
import path from "node:path";
import process from "node:process";

const source = path.resolve(process.argv[2] ?? "web/app/dist");
const destination = path.resolve(process.argv[3] ?? "public");
const MAX_PART_SIZE = 20 * 1024 * 1024;

rmSync(destination, { recursive: true, force: true });
mkdirSync(destination, { recursive: true });
cpSync(source, destination, { recursive: true });

for (const filename of ["gecko.wasm.zst", "chrome-assets.tar.zst"]) {
  const file = path.join(destination, filename);
  const bytes = readFileSync(file);
  const version = createHash("sha256").update(bytes).digest("hex").slice(0, 16);
  const partCount = Math.max(1, Math.ceil(bytes.byteLength / MAX_PART_SIZE));
  const partSize = Math.ceil(bytes.byteLength / partCount);
  const parts = [];

  for (let index = 0; index < partCount; index++) {
    const start = index * partSize;
    const end = Math.min(bytes.byteLength, start + partSize);
    const partName = `${filename}.part${index}`;
    writeFileSync(path.join(destination, partName), bytes.subarray(start, end));
    parts.push(partName);
  }

  writeFileSync(
    path.join(destination, `${filename}.parts.json`),
    JSON.stringify({ size: bytes.byteLength, version, parts }) + "\n",
  );
  rmSync(file);
  console.log(`${filename}: ${bytes.byteLength} bytes -> ${parts.length} parts`);
}

writeFileSync(
  path.join(destination, "_headers"),
  [
    "/*",
    "  Cross-Origin-Opener-Policy: same-origin",
    "  Cross-Origin-Embedder-Policy: require-corp",
    "",
  ].join("\n"),
);

if (!statSync(path.join(destination, "index.html")).isFile()) {
  throw new Error(`missing index.html in ${destination}`);
}
