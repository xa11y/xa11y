// Locator behaviour against the Rust mock provider.

'use strict';

const { test } = require('node:test');
const assert = require('node:assert/strict');

const xa11y = require('../../index.js');
const {
  _makeTestApp,
  _makeTestLocator,
  InvalidSelectorError,
  Locator,
  SelectorNotMatchedError,
  TimeoutError,
} = xa11y;

function root() {
  return _makeTestLocator();
}

// ── nth, then chaining ──────────────────────────────────────────────────────

test('chaining after nth searches only that match', async () => {
  const toolbar = _makeTestApp().locator('toolbar');
  assert.equal(await toolbar.first().child('button').count(), 2);
  assert.equal(await toolbar.nth(2).child('button').count(), 0);
});

test('chaining after nth of an alternation is an error', async () => {
  const chained = _makeTestApp().locator('toolbar, group').nth(2).child('button');
  await assert.rejects(chained.count(), (err) => {
    assert.ok(err instanceof InvalidSelectorError);
    assert.match(err.message, /nth\(2\)/);
    return true;
  });
});

// ── waitStable (issue #530) ─────────────────────────────────────────────────

test('waitStable resolves with the element once its bounds hold still', async () => {
  const el = await root().descendant('button[name="Back"]').waitStable({ timeout: 1000 });
  assert.equal(el.name, 'Back');
  assert.ok(el.bounds, 'a stable element has bounds');
});

test('waitStable rejects with a diagnosis when the match is not visible', async () => {
  await assert.rejects(root().descendant('static_text').waitStable({ timeout: 300 }), (err) => {
    assert.ok(err instanceof TimeoutError);
    assert.ok(err.condition.startsWith('stable (visible bounds observed unchanged for at least 750 ms'), err.condition);
    assert.ok(err.lastObserved.includes('matched but not visible'), err.lastObserved);
    return true;
  });
});

test('count matches the mock tree', async () => {
  assert.equal(await root().count(), 1);
  const buttons = root().descendant('button');
  assert.equal(await buttons.count(), 2);
});

test('exists() does not throw on miss', async () => {
  assert.equal(await root().descendant('button[name="Back"]').exists(), true);
  assert.equal(await root().descendant('button[name="NoSuch"]').exists(), false);
});

test('element() resolves to a live Element snapshot', async () => {
  const el = await root().descendant('button[name="Back"]').element();
  assert.equal(el.role, 'button');
  assert.equal(el.name, 'Back');
  assert.equal(el.enabled, true);
  assert.deepEqual(el.actions.sort(), ['focus', 'press']);
});

test('element() throws SelectorNotMatchedError on miss', async () => {
  await assert.rejects(
    root().descendant('button[name="Nope"]').element(),
    (err) => err instanceof SelectorNotMatchedError,
  );
});

test('elements() returns all matches', async () => {
  const buttons = await root().descendant('button').elements();
  assert.equal(buttons.length, 2);
  assert.deepEqual(
    buttons.map((b) => b.name).sort(),
    ['Back', 'Forward'],
  );
});

test('child() narrows the selector', async () => {
  const win = root().child('window');
  assert.equal(await win.count(), 1);
  const button = win.descendant('button[name="Back"]');
  assert.equal(await button.exists(), true);
});

test('nth() is 1-based', async () => {
  const first = await root().descendant('button').first().element();
  const second = await root().descendant('button').nth(2).element();
  assert.notEqual(first.name, second.name);
});

test('locator properties are preserved across chains', () => {
  const base = root();
  const derived = base.child('window').descendant('button[name="Back"]');
  assert.ok(derived instanceof Locator);
  assert.ok(typeof derived.selector === 'string');
  assert.ok(derived.selector.includes('button'));
});

test('waitUntil resolves when predicate is satisfied by a present element', async () => {
  const loc = root().descendant('button[name="Back"]');
  await loc.waitUntil((el) => el !== undefined && el.name === 'Back', {
    timeout: 1000,
  });
});

test('waitUntil sees `undefined` when no element matches', async () => {
  const loc = root().descendant('button[name="Nope"]');
  await loc.waitUntil((el) => el === undefined, { timeout: 1000 });
});

test('waitUntil rejects with TimeoutError when predicate never matches', async () => {
  const loc = root();
  await assert.rejects(
    loc.waitUntil(() => false, { timeout: 50 }),
    (err) => err instanceof TimeoutError,
  );
});

test('waitUntil supports async predicates', async () => {
  const loc = root().descendant('button[name="Back"]');
  await loc.waitUntil(
    async (el) => {
      await new Promise((r) => setTimeout(r, 1));
      return el !== undefined;
    },
    { timeout: 1000 },
  );
});

// ── one element, or every match ─────────────────────────────────────────────

test('count and elements honour first and nth', async () => {
  const buttons = _makeTestLocator().descendant('button');
  assert.equal(await buttons.count(), 2);
  assert.equal(await buttons.nth(2).count(), 1);
  assert.deepEqual((await buttons.nth(2).elements()).map((e) => e.name), ['Forward']);
  assert.equal(await buttons.nth(99).count(), 0);
  assert.deepEqual(await buttons.nth(99).elements(), []);
  assert.equal(await buttons.nth(99).exists(), false);
});

test('a locator without an index resolves as first() does', async () => {
  const buttons = _makeTestLocator().descendant('button');
  const [implicit, explicit, [head]] = [
    await buttons.element(), await buttons.first().element(), await buttons.elements(),
  ];
  assert.equal(implicit.name, 'Back');
  assert.equal(explicit.name, 'Back');
  assert.equal(head.name, 'Back');
});
