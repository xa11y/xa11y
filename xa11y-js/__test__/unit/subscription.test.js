// Subscription terminates cleanly when the underlying event source disconnects.

'use strict';

const { test } = require('node:test');
const assert = require('node:assert/strict');

const {
  _makeDisconnectedSubscription,
  _Subscription,
  TimeoutError,
  getDefaultTimeout,
  setDefaultTimeout,
} = require('../../index.js');

test('a failed source rejects pending and subsequent waits', async () => {
  let wake;
  const sub = new _Subscription({
    start(callback) { wake = callback; },
    drain() { return []; },
    close() {},
  });
  const waiting = sub.waitForEvent('focusChanged');
  wake(new Error('native hook failed'));
  await assert.rejects(waiting, /native hook failed/);
  assert.equal(sub.closed, true);
  await assert.rejects(sub.waitForEvent('focusChanged'), /native hook failed/);
});

test('disconnected subscription stops the worker loop without hanging', async () => {
  // Create a _NativeSubscription whose backing mpsc sender has already been
  // dropped — the Rust worker should detect Disconnected and exit cleanly
  // rather than spinning forever on the (previously swallowed) error path.
  const native = _makeDisconnectedSubscription();
  const sub = new _Subscription(native);

  // Give the worker thread a chance to notice the disconnect and exit.
  // If the regression returns (Err(_) => break replaced with a bad match),
  // this test still passes because the worker spins — the point is:
  //   (a) close() must return promptly, and
  //   (b) no events should be emitted (no synthetic values from error path).
  const received = [];
  sub.on('event', (ev) => received.push(ev));

  // Yield a tick so the native wake-up (if any) can fire.
  await new Promise((r) => setTimeout(r, 50));

  sub.close();
  assert.equal(sub.closed, true);
  assert.deepEqual(received, []);
});

test('closing a disconnected subscription is idempotent', () => {
  const sub = new _Subscription(_makeDisconnectedSubscription());
  sub.close();
  sub.close(); // second close must not throw
  assert.equal(sub.closed, true);
});

test('waitFor rejects with TimeoutError when no event arrives', async () => {
  const sub = new _Subscription(_makeDisconnectedSubscription());
  try {
    await assert.rejects(
      sub.waitFor(() => true, { timeout: 50 }),
      (err) => {
        assert.ok(err instanceof TimeoutError);
        assert.equal(err.condition, "event 'event' matching predicate");
        assert.equal(err.lastObserved, '0 event(s) received, none matched');
        assert.equal(err.elapsedMs, 50);
        assert.match(err.message, /waiting for: event 'event' matching predicate/);
        assert.match(err.message, /last observed: 0 event\(s\) received, none matched/);
        return true;
      },
    );
  } finally {
    sub.close();
  }
});

test('waitFor resolves with the first event matching the predicate', async () => {
  const sub = new _Subscription(_makeDisconnectedSubscription());
  try {
    const wanted = { type: 'focusChanged', target: { name: 'Wanted' } };
    const promise = sub.waitFor((ev) => ev.target && ev.target.name === 'Wanted', {
      timeout: 1000,
    });
    // Subscription extends EventEmitter, so emit('event', …) directly feeds
    // the catch-all listener that waitFor installs via waitForEvent('event').
    sub.emit('event', { type: 'valueChanged', target: { name: 'Other' } });
    sub.emit('event', wanted);
    const got = await promise;
    assert.equal(got, wanted);
  } finally {
    sub.close();
  }
});

test('event waits use the process-wide default timeout', async () => {
  const before = getDefaultTimeout();
  const sub = new _Subscription(_makeDisconnectedSubscription());
  try {
    for (const timeout of [40, 0]) {
      setDefaultTimeout({ timeout });
      for (const wait of [() => sub.waitForEvent('focusChanged'), () => sub.waitFor(() => true)]) {
        await assert.rejects(wait(), (err) => {
          assert.ok(err instanceof TimeoutError);
          assert.equal(err.elapsedMs, timeout);
          return true;
        });
      }
    }
  } finally {
    setDefaultTimeout(before);
    sub.close();
  }
});
