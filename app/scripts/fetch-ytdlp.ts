// Downloads the pinned standalone yt-dlp for macOS into src-tauri/binaries/, where Tauri expects the sidecar
// (bundle.externalBin). Run by `npm run fetch-ytdlp`; node runs this file directly, no build step.
//
// The pin (src-tauri/yt-dlp.pin.json) holds the version and sha256. The download must match the pin AND the
// SHA2-256SUMS file published with the release, so a swapped release asset is caught. Idempotent.
import { createHash } from 'node:crypto';
import { chmod, mkdir, readFile, rename, writeFile } from 'node:fs/promises';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const root = join(dirname(fileURLToPath(import.meta.url)), '..', 'src-tauri');
const binDir = join(root, 'binaries');
// yt-dlp_macos is a universal (x86_64 + arm64) build, so one file serves both target triples.
const targets = ['aarch64-apple-darwin', 'x86_64-apple-darwin'].map((t) => join(binDir, `yt-dlp-${t}`));

const sha256 = (data: Uint8Array): string => createHash('sha256').update(data).digest('hex');

async function matches(path: string, want: string): Promise<boolean> {
  try {
    return sha256(await readFile(path)) === want;
  } catch {
    return false;
  }
}

async function get(url: string): Promise<Uint8Array> {
  const response = await fetch(url);
  if (!response.ok) throw new Error(`${url}: HTTP ${response.status}`);
  return new Uint8Array(await response.arrayBuffer());
}

const pin = JSON.parse(await readFile(join(root, 'yt-dlp.pin.json'), 'utf8')) as {
  version: string;
  asset: string;
  sha256: string;
};

const missing: string[] = [];
for (const target of targets) {
  if (!(await matches(target, pin.sha256))) missing.push(target);
}
if (missing.length === 0) {
  console.log(`yt-dlp ${pin.version} already present`);
  process.exit(0);
}

const base = `https://github.com/yt-dlp/yt-dlp/releases/download/${pin.version}`;
const binary = await get(`${base}/${pin.asset}`);
const actual = sha256(binary);
if (actual !== pin.sha256) {
  throw new Error(`${pin.asset}: sha256 ${actual} differs from the pin ${pin.sha256}`);
}
const sums = new TextDecoder().decode(await get(`${base}/SHA2-256SUMS`));
const published = sums
  .split('\n')
  .map((line) => line.trim().split(/\s+/))
  .find(([, name]) => name === pin.asset)?.[0];
if (published !== actual) {
  throw new Error(`${pin.asset}: sha256 ${actual} differs from SHA2-256SUMS (${published ?? 'no entry'})`);
}

await mkdir(binDir, { recursive: true });
for (const target of missing) {
  const tmp = `${target}.tmp`;
  await writeFile(tmp, binary);
  await chmod(tmp, 0o755);
  await rename(tmp, target);
}
console.log(`yt-dlp ${pin.version} written to ${binDir}`);
