'use strict';

// Every case runs in a process of its own: the setting is process-wide, and
// the environment variable is read once.

const { test } = require('node:test');
const assert = require('node:assert/strict');
const path = require('node:path');
const { execFileSync } = require('node:child_process');

const INDEX_JS = path.join(__dirname, '..', '..', 'index.js');
const SHOW = 'console.log(x.getProtectedContentReads());';

function run(code, envValue) {
  const env = { ...process.env };
  delete env.XA11Y_PROTECTED_CONTENT_READS;
  if (envValue !== undefined) env.XA11Y_PROTECTED_CONTENT_READS = envValue;
  return execFileSync(
    process.execPath,
    ['-e', `const x = require(process.argv[1]); ${code}`, INDEX_JS],
    { env, stdio: 'pipe' },
  )
    .toString()
    .trim();
}

test('either side turns protected content reads off', () => {
  assert.equal(run(SHOW), 'true');
  assert.equal(run(SHOW, '1'), 'true');
  assert.equal(run(SHOW, '0'), 'false');
  assert.equal(run(`x.setProtectedContentReads(false); ${SHOW}`), 'false');
  assert.equal(run(`x.setProtectedContentReads(false); ${SHOW}`, '1'), 'false');
  // Code cannot turn back on what the environment turned off.
  assert.equal(run(`x.setProtectedContentReads(true); ${SHOW}`, '0'), 'false');
  assert.equal(
    run(
      `x.setProtectedContentReads(false); x.setProtectedContentReads(true); ${SHOW}`,
    ),
    'true',
  );
});

test('an invalid variable and a non-boolean argument are errors', () => {
  assert.throws(() => run(SHOW, 'nope'), /XA11Y_PROTECTED_CONTENT_READS/);
  assert.throws(() => run("x.setProtectedContentReads('no')"));
});
