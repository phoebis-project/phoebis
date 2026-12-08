#!/usr/bin/env node
// Holds the production build to a split entry and a small first load. The chart pages load as their own chunks, so
// nothing the first paint loads carries Recharts code. The first load, the entry with the chunks it loads statically,
// stays under a limit of this check's own, with no tie to the bundler's chunk-size advisory. Run from web/ after
// `npm run build`. It reads the built files rather than a manifest, since the UI crate embeds all of dist/ and would
// serve one.
import { readdirSync, readFileSync } from 'node:fs';
import { basename, dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const dist = join(dirname(fileURLToPath(import.meta.url)), '..', 'dist');
// Kilobytes of 1000 bytes, the unit the build's output prints. The limit sits at the next hundred above the first
// load, so that a growth of the first load shows.
const FIRST_LOAD_LIMIT_KB = 900;

const html = readFileSync(join(dist, 'index.html'), 'utf8');
// The classic theme script comes first in the head and is not a chunk; the entry is the module script.
const tag = html.match(/<script\b[^>]*\btype="module"[^>]*>/);
const src = tag?.[0].match(/\bsrc="([^"]+)"/)?.[1];
if (!src) {
  console.error('dist/index.html names no module script');
  process.exit(1);
}
const entry = basename(src);
const chunks = readdirSync(join(dist, 'assets')).filter((name) => name.endsWith('.js'));
const read = (name) => readFileSync(join(dist, 'assets', name), 'utf8');
// Sizes are summed and compared in bytes and divided by 1000 for print alone: a sum of figures in kB drifts in floating
// point and can fail a first load that sits at the limit.
const bytesOf = (name) => Buffer.byteLength(read(name));
const bytesIn = (names) => [...names].reduce((sum, name) => sum + bytesOf(name), 0);
const kB = (bytes) => `${(bytes / 1000).toFixed(1)} kB`;
const sizes = (names) => (names.length ? names.map((name) => `${name} ${kB(bytesOf(name))}`).join(', ') : 'nothing');
console.log(`chunks ${chunks.length}, entry ${entry} ${kB(bytesOf(entry))}`);

// A module both the entry and a chart page import lands in a shared chunk the entry loads before its first paint, so
// Recharts can reach the first paint without being in the entry. The static imports are followed from the entry;
// a dynamic `import("./x.js")` has a parenthesis before its quote and is left out.
const loaded = new Set([entry]);
for (const name of loaded) {
  for (const [, next] of read(name).matchAll(/\b(?:from|import)\s*["']\.\/([^"']+\.js)["']/g)) loaded.add(next);
}
const shared = [...loaded].filter((name) => name !== entry);
console.log(`loaded with the entry: ${sizes(shared)}`);
const firstLoadBytes = bytesIn(loaded);
console.log(`first load ${kB(firstLoadBytes)} of ${FIRST_LOAD_LIMIT_KB} kB`);

const failures = [];
if (chunks.length === 1) failures.push('the build emitted one chunk');
if (firstLoadBytes > FIRST_LOAD_LIMIT_KB * 1000) {
  failures.push(`the entry and the chunks it loads statically pass ${FIRST_LOAD_LIMIT_KB} kB`);
}
for (const name of loaded) {
  const which = name === entry ? 'the entry' : `${name}, loaded with the entry,`;
  if (read(name).includes('recharts-')) failures.push(`${which} carries Recharts code`);
}
// The API reference page is the bundle's second entry: its shell names a module script under dist/assets/, the
// chunks that entry loads statically carry no Recharts code, the chunks the console loads carry no Vue code, and
// neither entry loads the other. Its first load is printed and takes no ceiling, since its size is Scalar's and a
// ceiling would move with each Scalar release.
const referenceHtml = readFileSync(join(dist, 'api-reference', 'index.html'), 'utf8');
const referenceTag = referenceHtml.match(/<script\b[^>]*\btype="module"[^>]*>/);
const referenceSrc = referenceTag?.[0].match(/\bsrc="([^"]+)"/)?.[1];
if (!referenceSrc) {
  failures.push('dist/api-reference/index.html names no module script');
} else {
  const referenceEntry = basename(referenceSrc);
  if (!referenceSrc.startsWith('/assets/')) failures.push(`the reference entry is loaded from ${referenceSrc}, not from /assets/`);
  if (!chunks.includes(referenceEntry)) {
    failures.push(`the reference entry ${referenceEntry} is not under dist/assets`);
  } else {
    console.log(`reference entry ${referenceEntry} ${kB(bytesOf(referenceEntry))}`);
    const referenceLoaded = new Set([referenceEntry]);
    for (const name of referenceLoaded) {
      for (const [, next] of read(name).matchAll(/\b(?:from|import)\s*["']\.\/([^"']+\.js)["']/g)) referenceLoaded.add(next);
    }
    const referenceShared = [...referenceLoaded].filter((name) => name !== referenceEntry);
    console.log(`loaded with the reference entry: ${sizes(referenceShared)}`);
    console.log(`reference first load ${kB(bytesIn(referenceLoaded))}`);
    for (const name of referenceLoaded) {
      if (read(name).includes('recharts-')) failures.push(`${name}, loaded by the reference, carries Recharts code`);
    }
    // `__v_isRef` is the ref flag of Vue's reactivity core, which Scalar runs on and the console never loads. The
    // reference has to carry it, or the marker no longer names Vue and the console's check would pass on nothing.
    const VUE_MARKER = '__v_isRef';
    if (![...referenceLoaded].some((name) => read(name).includes(VUE_MARKER))) {
      failures.push(`no chunk the reference loads carries ${VUE_MARKER}, so the Vue check reads nothing`);
    }
    for (const name of loaded) {
      const which = name === entry ? 'the entry' : `${name}, loaded with the entry,`;
      if (read(name).includes(VUE_MARKER)) failures.push(`${which} carries Vue code`);
    }
    if (loaded.has(referenceEntry)) failures.push('the console entry loads the reference entry');
    if (referenceLoaded.has(entry)) failures.push('the reference entry loads the console entry');
  }
}
for (const failure of failures) console.error(failure);
process.exit(failures.length ? 1 : 0);
