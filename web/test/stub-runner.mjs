// A smoke runner cut down to its end: `STUB_LINES` result lines of 100 bytes each, then the report and the exit of a
// runner that the launcher started, through the call that `run.mjs` makes. Under `STUB_NO_EXIT` it ends with no exit
// call, so its output reaches the launcher whole whatever the runner's exit does.
import { exitAfterDrain } from '../smoke/parts.mjs';

const lines = Number(process.env.STUB_LINES);
for (let i = 0; i < lines; i += 1) console.log(`line ${i}`.padEnd(99, ' '));
const report = { blocks: 1, checks: [[1, 'a', true]], peak: 1, ran: [1], rows: 1 };
const status = 0;
if (process.env.STUB_NO_EXIT) process.send(report, () => process.disconnect());
else process.send(report, () => exitAfterDrain(status));
