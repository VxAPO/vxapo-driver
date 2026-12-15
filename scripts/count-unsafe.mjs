import { readFileSync, readdirSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function rustFiles(dir) {
  const out = [];
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) out.push(...rustFiles(full));
    else if (entry.name.endsWith(".rs")) out.push(full);
  }
  return out;
}

const files = rustFiles(join(root, "src"));
let occurrences = 0;
let safetyNotes = 0;
let unsafeFiles = 0;
const perFile = [];

for (const file of files) {
  const text = readFileSync(file, "utf8");
  const hits = text.match(/\bunsafe\b/g);
  const count = hits ? hits.length : 0;
  if (count > 0) {
    unsafeFiles += 1;
    occurrences += count;
    perFile.push([count, relative(root, file).replaceAll("\\", "/")]);
  }
  safetyNotes += (text.match(/\/\/\s*SAFETY:/g) ?? []).length;
}

perFile.sort((a, b) => b[0] - a[0]);
const top = perFile.slice(0, 5).map(([count, file]) => `${file} (${count})`).join(", ");

if (process.argv.includes("--check")) {
  const readme = readFileSync(join(root, "README.md"), "utf8");
  const zh = readme.includes(`${occurrences} 处 / ${unsafeFiles} 个文件`);
  const en = readme.includes(`${occurrences} occurrences / ${unsafeFiles} files`);
  const safety = readme.includes(`${safetyNotes}`) && readme.includes("// SAFETY:");
  if (!zh || !en || !safety) {
    console.error(
      `README unsafe counts are stale: expect ${occurrences} occurrences / ${unsafeFiles} files / ${safetyNotes} SAFETY notes`,
    );
    process.exit(1);
  }
  console.log(
    `unsafe counts in sync: ${occurrences} occurrences / ${unsafeFiles} files / ${safetyNotes} SAFETY notes`,
  );
} else {
  console.log(`unsafe occurrences: ${occurrences}`);
  console.log(`files with unsafe: ${unsafeFiles}`);
  console.log(`SAFETY notes: ${safetyNotes}`);
  console.log(`top files: ${top}`);
}
