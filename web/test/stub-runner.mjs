// A smoke runner cut down to what the launcher reads: `STUB_LINES` result lines of 100 bytes each and a report. It ends
// with no exit call, so its output reaches the launcher whole whatever a runner's exit does.
const lines = Number(process.env.STUB_LINES);
for (let i = 0; i < lines; i += 1) console.log(`line ${i}`.padEnd(99, ' '));
process.send({ blocks: 1, checks: [[1, 'a', true]], peak: 1, ran: [1], rows: 1 }, () => process.disconnect());
