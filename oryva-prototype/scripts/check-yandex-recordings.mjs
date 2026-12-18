// Node 22.13+. Run against a trusted Electron checkout, without its app or account storage.
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import assert from "node:assert/strict";

const [, , checkout, revision = "origin/main"] = process.argv;
assert(checkout, "expected Electron checkout path");
function section(file, start, end) {
  const source = execFileSync("git", ["-C", checkout, "show", `${revision}:src/${file}`], { encoding: "utf8" });
  const from = source.indexOf(start);
  const to = source.indexOf(end, from);
  assert(from >= 0 && to > from, `Review changed Electron source: ${file}`);
  return source.slice(from, to);
}
const file = "features/library/services/import/sources/yandexMusic/yandexMusicImport.ts";
const code = [
  section("shared/media/matching/phonetic.ts", "function normalizeWords", "export function normalizeTrackString"),
  section(file, "const SAME_RECORDING_TOLERANCE_MS", "function accountKey"),
  section(file, "function recordingKey", "function canonicalSnapshot"),
  section(file, "class TrackIndex", "async function forEachTrack"),
  "export { TrackIndex };",
].join("\n");
const { TrackIndex } = await import(`data:text/javascript,${encodeURIComponent(stripTypeScriptTypes(code))}`);
const index = new TrackIndex();
const rows = JSON.parse(readFileSync(new URL("../oryva-platform/tests/fixtures/yandex-recordings.json", import.meta.url)));
for (const [id, title, names, durationMs, expected] of rows) {
  const track = { id, title, artists: names.map(name => ({ name })), durationMs };
  const missing = !index.has(track);
  assert.equal(missing, expected, `source ${id}`);
  if (missing) index.add(track);
}
console.log(`Electron: ${rows.length} recording decisions passed`);
