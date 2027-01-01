'use strict';

const { test } = require('node:test');
const assert = require('node:assert/strict');
const { ElementStaleError } = require('../../../xa11y-js/index.js');
const { appEnv, getApp, one, sleep } = require('./helpers');

test('captured duplicate keeps its identity across reorder and replacement', {
  skip: appEnv !== 'accesskit',
}, async () => {
  const app = await getApp();
  const duplicates = app.locator('button[name="Duplicate Action"]');
  const secondMatch = duplicates.nth(2);
  const advance = app.locator('button[name="Advance Duplicate Fixture"]');

  async function expectCounts(stage, first, second, replacement) {
    const expected = `Duplicate counts ${stage}: ${first}/${second}/${replacement}`;
    const deadline = Date.now() + 3000;
    let actual;
    do {
      actual = (await one(app, '[name^="Duplicate counts "]')).name;
      if (actual === expected) return;
      await sleep(30);
    } while (Date.now() < deadline);
    assert.equal(actual, expected);
  }

  await expectCounts(0, 0, 0, 0);
  assert.equal(await duplicates.count(), 2);
  await secondMatch.press();
  await expectCounts(0, 0, 1, 0);
  const captured = await secondMatch.element();

  await advance.press();
  await expectCounts(1, 0, 1, 0);
  let secondCount = 1;
  try {
    await captured.press();
    secondCount++;
  } catch (error) {
    assert.ok(error instanceof ElementStaleError, String(error));
    assert.equal(error.delivery, 'not_delivered');
  }
  await expectCounts(1, 0, secondCount, 0);

  // The same nth locator now finds the original first control.
  await secondMatch.press();
  await expectCounts(1, 1, secondCount, 0);

  await advance.press();
  await expectCounts(2, 1, secondCount, 0);
  assert.equal(await duplicates.count(), 2);
  await assert.rejects(captured.press(), (error) =>
    error instanceof ElementStaleError && error.delivery === 'not_delivered');
  await expectCounts(2, 1, secondCount, 0);

  // A locator inside the replaced control fails at once too (#804). It does
  // not report "nothing there", or wait for what cannot come back.
  const inside = captured.locator('static_text');
  const started = Date.now();
  await assert.rejects(inside.exists(), ElementStaleError);
  await assert.rejects(inside.waitVisible({ timeout: 20000 }), ElementStaleError);
  assert.ok(Date.now() - started < 10000, 'waited for a replaced element');

  // The replacement is actionable through a fresh match.
  await duplicates.first().press();
  await expectCounts(2, 1, secondCount, 1);
});
