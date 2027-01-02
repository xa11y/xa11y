'use strict';

// Element.locator: search from an element already held (#804).

const { test } = require('node:test');
const assert = require('node:assert/strict');
const { getApp } = require('./helpers');

test('an element locator searches inside that element', async () => {
  const app = await getApp();
  const [window] = await app.windows();
  const inside = window.locator('button');
  const buttons = await inside.elements();
  assert.ok(buttons.length > 0, 'the window has buttons');
  assert.equal(await inside.count(), buttons.length);
  // A button is not inside itself, though the window it is in has it.
  assert.equal(await buttons[0].locator(`button[name="${buttons[0].name}"]`).exists(), false);
  const parent = await buttons[0].parent();
  const found = await parent.locator('button').elements();
  assert.ok(found.length > 0 && found.length <= buttons.length);
  assert.equal(await found[0].sameAs(buttons[0]), true);
});
