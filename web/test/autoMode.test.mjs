import assert from 'node:assert/strict';
import { test } from 'node:test';
import * as d from './dist/api.js';

test("the Request shape row names the request's auto-mode standing", () => {
  assert.deepEqual(
    [d.autoModeLabel('server'), d.autoModeLabel('stripped'), d.autoModeLabel('body_shape'), d.autoModeLabel(null)],
    [
      'asked for a server-side check',
      'carried the safeguards member, which a release up to 0.4.1 dropped',
      'refused for its body shape',
      'not requested',
    ],
  );
});
