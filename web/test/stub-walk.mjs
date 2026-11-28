// A walk of the browser pass cut down to its end: a failure list longer than a pipe holds, then the walk's end through
// the call that `views.mjs` makes.
import { failWalk } from '../e2e/parts.mjs';

failWalk(Array.from({ length: 40000 }, (_, i) => `failure ${i}`.padEnd(100, ' ')));
