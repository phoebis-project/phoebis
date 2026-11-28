// The smoke's launcher over the stub runner. The line behind its return shows a launcher that hands control back to
// its caller before its process ends, where `run.mjs` would start its blocks.
import { launch } from '../smoke/launch.mjs';

await launch(new URL('./stub-runner.mjs', import.meta.url).href);
console.log('launch returned');
