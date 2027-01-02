// @ts-check
/**
 * Public entry point for the xa11y Node.js bindings.
 *
 * This file re-exports the raw napi-rs bindings from `./native.js` with three
 * sugar layers on top:
 *
 *   1. Typed error subclasses -- the napi `Error` thrown from Rust carries a
 *      `XA11Y_*` tag in its `message`. We catch, split, and re-throw as a
 *      `XA11yError` subclass so consumers can do `instanceof` checks.
 *
 *   2. Subscription as EventEmitter -- `Subscription` extends `EventEmitter`.
 *      The native `_NativeSubscription` is internal; the public class emits
 *      typed events (`'focusChanged'`, `'valueChanged'`, ...) and supports
 *      `close()` / `signal` for cancellation.
 *
 *   3. `waitForEvent()` on App and Subscription -- a Playwright-style one-shot
 *      wait with optional predicate and timeout.
 *
 * The Rust-facing API is considered unstable. Always import from this file.
 */

'use strict';

const { EventEmitter } = require('node:events');
const native = require('./native.js');

// ── Error types ────────────────────────────────────────────────────────────

/** Base class for all xa11y-thrown errors. */
class XA11yError extends Error {
  constructor(message) {
    super(message);
    this.name = 'XA11yError';
    // Whether the failed action may already have taken effect:
    // 'not_delivered' is safe to retry, 'unknown' is not. Populated from the
    // native payload in `toTypedError`; 'unknown' is the conservative
    // default for an error that arrives without one.
    /** @type {'not_delivered' | 'unknown'} */ this.delivery = 'unknown';
  }
}

class PermissionDeniedError extends XA11yError {
  constructor(message) {
    super(message);
    this.name = 'PermissionDeniedError';
    // Core reports this variant as not delivered, so a hand-built one agrees.
    this.delivery = 'not_delivered';
  }
}

class AccessibilityNotEnabledError extends XA11yError {
  constructor(message) {
    super(message);
    this.name = 'AccessibilityNotEnabledError';
    // Core reports this variant as not delivered, so a hand-built one agrees.
    this.delivery = 'not_delivered';
  }
}

class SelectorNotMatchedError extends XA11yError {
  constructor(message) {
    super(message);
    this.name = 'SelectorNotMatchedError';
    // Core reports this variant as not delivered, so a hand-built one agrees.
    this.delivery = 'not_delivered';
    // Structured diagnosis (tenet 6) — populated from the native payload in
    // `toTypedError`. Defaults keep every field present so consumers never
    // need existence checks.
    /** @type {string | null} */ this.selector = null;
    /** @type {string | null} */ this.condition = null;
    /** @type {string | null} */ this.lastObserved = null;
    /** @type {string | null} */ this.hiddenReason = null;
    /** @type {string | null} */ this.autoScroll = null;
    /** @type {string | null} */ this.pending = null;
    /** @type {import('./index').PointerTargetDiagnosis | null} */ this.pointerTarget = null;
    /** @type {string[]} */ this.candidates = [];
    /** @type {string | null} */ this.scope = null;
    /** @type {number | null} */ this.elapsedMs = null;
  }
}

/**
 * The element no longer names a live node, so nothing was done to it. A
 * subclass of `SelectorNotMatchedError`, so existing handlers keep catching
 * it. `reason` says why (`removed`, `process_exited`, `process_restarted`,
 * `identity_changed`, `evicted`); `element` says what was captured.
 */
class ElementStaleError extends SelectorNotMatchedError {
  constructor(message) {
    super(message);
    this.name = 'ElementStaleError';
    /** @type {string | null} */ this.reason = null;
    /** @type {string | null} */ this.element = null;
  }
}

class ActionNotSupportedError extends XA11yError {
  constructor(message) {
    super(message);
    this.name = 'ActionNotSupportedError';
    // Core reports this variant as not delivered, so a hand-built one agrees.
    this.delivery = 'not_delivered';
  }
}

/**
 * This platform or session cannot do the operation at all, whatever the
 * element. A subclass of `ActionNotSupportedError`, so existing handlers keep
 * catching it.
 */
class UnsupportedError extends ActionNotSupportedError {
  constructor(message) {
    super(message);
    this.name = 'UnsupportedError';
  }
}

class TimeoutError extends XA11yError {
  constructor(message) {
    super(message);
    this.name = 'TimeoutError';
    // Structured diagnosis (tenet 6) — populated from the native payload in
    // `toTypedError`. Defaults keep every field present so consumers never
    // need existence checks.
    /** @type {string | null} */ this.selector = null;
    /** @type {string | null} */ this.condition = null;
    /** @type {string | null} */ this.lastObserved = null;
    /** @type {string | null} */ this.hiddenReason = null;
    /** @type {string | null} */ this.autoScroll = null;
    /** @type {string | null} */ this.pending = null;
    /** @type {import('./index').PointerTargetDiagnosis | null} */ this.pointerTarget = null;
    /** @type {string[]} */ this.candidates = [];
    /** @type {string | null} */ this.scope = null;
    /** @type {number | null} */ this.elapsedMs = null;
  }
}

class InvalidSelectorError extends XA11yError {
  constructor(message) {
    super(message);
    this.name = 'InvalidSelectorError';
    // Core reports this variant as not delivered, so a hand-built one agrees.
    this.delivery = 'not_delivered';
  }
}

class InvalidActionDataError extends XA11yError {
  constructor(message) {
    super(message);
    this.name = 'InvalidActionDataError';
    // Core reports this variant as not delivered, so a hand-built one agrees.
    this.delivery = 'not_delivered';
    // Geometry of an off-display pointer target, populated from the native
    // payload in `toTypedError`; `null` for every other invalid argument.
    /** @type {import('./index').PointerTargetDiagnosis | null} */ this.pointerTarget = null;
  }
}

/**
 * A text range is out of bounds, reversed, or splits a surrogate pair.
 * Offsets are UTF-16 code units. A subclass of `InvalidActionDataError`, as
 * in Python, so an existing `instanceof InvalidActionDataError` check still
 * catches it.
 */
class InvalidTextRangeError extends InvalidActionDataError {
  constructor(message) {
    super(message);
    this.name = 'InvalidTextRangeError';
    // Structured range (tenet 6) — populated from the native payload in
    // `toTypedError`. `length` is the text's current length when the check
    // knew it, so a range made stale by an edit says how long the text is.
    /** @type {number | null} */ this.start = null;
    /** @type {number | null} */ this.end = null;
    /** @type {number | null} */ this.length = null;
  }
}

/** Process-wide configuration is invalid, such as `XA11Y_DEFAULT_TIMEOUT`. */
class InvalidConfigError extends InvalidActionDataError {
  constructor(message) {
    super(message);
    this.name = 'InvalidConfigError';
  }
}

/** The element has no bounds, so no screen point can be computed for it. */
class NoElementBoundsError extends InvalidActionDataError {
  constructor(message) {
    super(message);
    this.name = 'NoElementBoundsError';
  }
}

class PlatformError extends XA11yError {
  constructor(message) {
    super(message);
    this.name = 'PlatformError';
  }
}

const CODE_TO_CLASS = {
  XA11Y_PERMISSION_DENIED: PermissionDeniedError,
  XA11Y_ACCESSIBILITY_NOT_ENABLED: AccessibilityNotEnabledError,
  XA11Y_SELECTOR_NOT_MATCHED: SelectorNotMatchedError,
  XA11Y_ELEMENT_STALE: ElementStaleError,
  XA11Y_ACTION_NOT_SUPPORTED: ActionNotSupportedError,
  XA11Y_TEXT_VALUE_NOT_SUPPORTED: ActionNotSupportedError,
  XA11Y_TIMEOUT: TimeoutError,
  XA11Y_INVALID_SELECTOR: InvalidSelectorError,
  XA11Y_INVALID_ACTION_DATA: InvalidActionDataError,
  XA11Y_INVALID_TEXT_RANGE: InvalidTextRangeError,
  XA11Y_PLATFORM: PlatformError,
  XA11Y_NO_ELEMENT_BOUNDS: NoElementBoundsError,
  XA11Y_UNSUPPORTED: UnsupportedError,
  // Invalid process-wide configuration (e.g. a malformed
  // XA11Y_DEFAULT_TIMEOUT environment variable) -- an invalid-value error,
  // same family as a bad per-call timeout argument.
  XA11Y_INVALID_CONFIG: InvalidConfigError,

  // Fallback tag emitted by `map_err` for a core error variant this build of
  // the binding does not know. `xa11y::Error` is `#[non_exhaustive]`; a
  // matched pair of versions never emits this (the parity check fails first),
  // but a mismatched pair should still raise a typed xa11y error.
  XA11Y_UNKNOWN: XA11yError,
};

/**
 * Separator between the human-readable message and the JSON diagnosis
 * payload in native error reasons. Mirrors `DIAGNOSIS_SEP` in
 * `src/errors.rs`.
 */
const DIAGNOSIS_SEP = '\u001f';

/** Convert any thrown value into a typed xa11y error if it carries our tag. */
function toTypedError(err) {
  if (!(err instanceof Error) || typeof err.message !== 'string') return err;
  // Split off the structured diagnosis payload, if present.
  let message = err.message;
  let diagnosis = null;
  const sep = message.indexOf(DIAGNOSIS_SEP);
  if (sep >= 0) {
    try {
      diagnosis = JSON.parse(message.slice(sep + 1));
      message = message.slice(0, sep);
    } catch {
      // Malformed payload: keep the full original message rather than
      // silently dropping bytes from the error (the message still renders
      // the same content in prose).
      diagnosis = null;
    }
  }
  const colon = message.indexOf(':');
  if (colon < 0) return err;
  const tag = message.slice(0, colon);
  const Cls = CODE_TO_CLASS[tag];
  if (!Cls) return err;
  const detail = message.slice(colon + 2);
  const typed = new Cls(detail);
  typed.code = tag;
  typed.stack = err.stack;
  if (diagnosis && typeof diagnosis === 'object') {
    if (diagnosis.delivery === 'not_delivered' || diagnosis.delivery === 'unknown') {
      typed.delivery = diagnosis.delivery;
    }
    typed.selector = diagnosis.selector ?? null;
    typed.condition = diagnosis.condition ?? null;
    typed.lastObserved = diagnosis.lastObserved ?? null;
    typed.hiddenReason = diagnosis.hiddenReason ?? null;
    typed.autoScroll = diagnosis.autoScroll ?? null;
    typed.pending = diagnosis.pending ?? null;
    typed.pointerTarget = diagnosis.pointerTarget ?? null;
    typed.candidates = Array.isArray(diagnosis.candidates) ? diagnosis.candidates : [];
    typed.scope = diagnosis.scope ?? null;
    typed.elapsedMs = diagnosis.elapsedMs ?? null;
    if (typed instanceof ElementStaleError) {
      typed.reason = diagnosis.reason ?? null;
      typed.element = diagnosis.element ?? null;
    }
    if (typed instanceof InvalidTextRangeError) {
      typed.start = diagnosis.start ?? null;
      typed.end = diagnosis.end ?? null;
      typed.length = diagnosis.length ?? null;
    }
  }
  return typed;
}

/**
 * Construct a JS-side terminal error with the same structured diagnosis and
 * human-readable rendering that native errors receive through `toTypedError`.
 * Retry-signal errors may be empty internally, but anything thrown to a
 * consumer from a JS poll loop routes through this helper.
 */
function diagnosedError(ErrorClass, summary, diagnosis) {
  const {
    selector = null,
    condition = null,
    lastObserved = null,
    hiddenReason = null,
    autoScroll = null,
    pending = null,
    candidates = [],
    scope = null,
    elapsedMs = null,
  } = diagnosis;
  let message = summary;
  if (condition) message += `; waiting for: ${condition}`;
  if (selector) message += `; selector: ${selector}`;
  if (lastObserved) message += `; last observed: ${lastObserved}`;
  if (hiddenReason) message += `; hidden because: ${hiddenReason}`;
  if (autoScroll) message += `; auto-scroll: ${autoScroll}`;
  if (pending) message += `; still pending: ${pending}`;
  if (candidates.length > 0) message += `; candidates: ${candidates.join(', ')}`;
  if (scope) message += `\nsearch scope (bounded):\n${scope}`;

  const err = new ErrorClass(message);
  err.selector = selector;
  err.condition = condition;
  err.lastObserved = lastObserved;
  err.hiddenReason = hiddenReason;
  err.autoScroll = autoScroll;
  err.pending = pending;
  err.candidates = candidates;
  err.scope = scope;
  err.elapsedMs = elapsedMs;
  // A JS-side poll loop only observes; it never dispatches an action.
  err.delivery = 'not_delivered';
  return err;
}

/** Wrap a function so any thrown (or rejected) napi error becomes typed. */
function wrap(fn) {
  return function wrapped(...args) {
    try {
      const result = fn.apply(this, args);
      if (result && typeof result.then === 'function') {
        return result.then(
          (v) => v,
          (err) => {
            throw toTypedError(err);
          },
        );
      }
      return result;
    } catch (err) {
      throw toTypedError(err);
    }
  };
}

// ── Patch native classes ────────────────────────────────────────────────────

/**
 * Turn each `CaptureError.error` of a resolved capture from the native
 * encoding (`map_err`'s reason: tag, message, structured payload) into the
 * typed error a rejected call would carry, so a failed read keeps its
 * diagnosis (`delivery`, `pending`, `reason`, ...) as fields.
 */
function typeCaptureErrors(capture) {
  if (!capture || !Array.isArray(capture.nodes)) return capture;
  for (const node of capture.nodes) {
    for (const failure of node.errors ?? []) {
      if (typeof failure.error === 'string') {
        failure.error = toTypedError(new Error(failure.error));
      }
    }
  }
  return capture;
}

function patchPrototypeMethods(cls) {
  if (!cls || !cls.prototype) return;
  for (const key of Object.getOwnPropertyNames(cls.prototype)) {
    if (key === 'constructor') continue;
    const desc = Object.getOwnPropertyDescriptor(cls.prototype, key);
    if (!desc || !desc.configurable || typeof desc.value !== 'function') continue;
    let value = wrap(desc.value);
    if (key === 'capture') {
      const typed = value;
      value = function capture(...args) {
        return typed.apply(this, args).then(typeCaptureErrors);
      };
    }
    Object.defineProperty(cls.prototype, key, { ...desc, value });
  }
}

patchPrototypeMethods(native.App);
patchPrototypeMethods(native.ShellSurface);
patchPrototypeMethods(native.Element);
patchPrototypeMethods(native.Locator);
patchPrototypeMethods(native.Event);
patchPrototypeMethods(native.InputSim);
patchPrototypeMethods(native.Screenshot);
patchPrototypeMethods(native.Text);
patchPrototypeMethods(native.Capabilities);

// ── Locator.waitUntil (JS-side polling loop) ───────────────────────────────
//
// Implemented on top of the existing `elements()` call rather than surfaced
// through napi, mirroring the Rust `Locator::wait_until` internal loop.
// The 50ms poll interval matches the Python equivalent in
// `xa11y-python/src/lib.rs::Locator::wait_until`.
Object.defineProperty(native.Locator.prototype, 'waitUntil', {
  configurable: true,
  writable: true,
  value: async function waitUntil(predicate, opts = {}) {
    // Default resolves from the process-wide setting (setDefaultTimeout /
    // XA11Y_DEFAULT_TIMEOUT, else 5s); an explicit opts.timeout wins.
    const { timeout = native.getDefaultTimeout().timeout, signal } = opts;
    const deadline = Date.now() + timeout;

    if (signal && signal.aborted) {
      throw new DOMException('The operation was aborted', 'AbortError');
    }

    while (true) {
      // Predicate sees `undefined` when no element matches (mirror of
      // Python's `None`) so callers can wait for detachment, too.
      const elements = await this.elements();
      const el = elements[0];
      if (await predicate(el)) return;

      if (signal && signal.aborted) {
        throw new DOMException('The operation was aborted', 'AbortError');
      }
      const remaining = deadline - Date.now();
      if (remaining <= 0) {
        // Mirror the structured diagnosis fields native timeouts carry
        // (tenet 6); `el` is the final poll's observation.
        throw diagnosedError(TimeoutError, `Timeout after ${timeout}ms`, {
          condition: 'custom predicate',
          selector: this.selector,
          lastObserved: el
            ? `matched ${el.role}${el.name ? ` "${el.name}"` : ''}`
            : 'selector never matched',
          elapsedMs: timeout,
        });
      }

      await new Promise((resolve, reject) => {
        const delay = Math.min(50, remaining);
        const timer = setTimeout(() => {
          if (signal) signal.removeEventListener('abort', onAbort);
          resolve();
        }, delay);
        const onAbort = () => {
          clearTimeout(timer);
          reject(new DOMException('The operation was aborted', 'AbortError'));
        };
        if (signal) signal.addEventListener('abort', onAbort, { once: true });
      });
    }
  },
});

// ── Subscription (EventEmitter wrapper) ────────────────────────────────────

const sourceFailure = Symbol('sourceFailure');

/**
 * EventEmitter-based subscription for accessibility events.
 *
 * Events are emitted both under their specific type name (`'focusChanged'`,
 * `'valueChanged'`, ...) and the catch-all `'event'` name. Use standard
 * `.on()` / `.once()` / `.off()` to attach handlers.
 *
 * @example
 * ```js
 * const sub = await app.subscribe();
 * sub.on('focusChanged', (ev) => console.log(ev.target?.name));
 * sub.on('event', (ev) => metrics.record(ev.type));
 * // ...
 * sub.close();
 * ```
 */
class Subscription extends EventEmitter {
  /** @param {object} nativeSub - A _NativeSubscription instance from Rust */
  constructor(nativeSub) {
    super();
    this._native = nativeSub;
    this._closed = false;

    // Register the wake-up callback. Each time Rust pushes events, it calls
    // this function on the JS main thread. We drain and emit.
    this._native.start((error) => {
      if (this._closed) return;
      const events = this._native.drain();
      for (const ev of events) {
        this.emit(ev.type, ev);
        this.emit('event', ev);
      }
      if (error) {
        this._failure = new PlatformError(error.message);
        this.emit(sourceFailure, this._failure);
        this.close();
      }
    });
  }

  /**
   * How many events the buffer has dropped, in total, because it was full.
   * A dropped event leaves a gap in `Event.sequence`.
   */
  get dropped() {
    return this._native.dropped;
  }

  /** Whether the subscription has been closed. */
  get closed() {
    return this._closed;
  }

  /** Stop event delivery and release the underlying platform subscription. */
  close() {
    if (this._closed) return;
    this._closed = true;
    this._native.close();
    this.removeAllListeners();
  }

  /**
   * Wait for a single event matching `type` and optional `predicate`.
   *
   * @param {string} type - Event type name (e.g. `'focusChanged'`) or `'event'`
   * @param {object} [opts]
   * @param {(ev: object) => boolean} [opts.predicate] - Filter function
   * @param {number} [opts.timeout] - Timeout in milliseconds. Defaults to the
   *   process-wide default timeout; `0` accepts only an event already queued.
   * @param {AbortSignal} [opts.signal] - Abort signal for cancellation
   * @returns {Promise<object>} The matching event
   */
  waitForEvent(type, opts = {}) {
    return new Promise((resolve, reject) => {
      // Default resolves from the process-wide setting (setDefaultTimeout /
      // XA11Y_DEFAULT_TIMEOUT, else 5s); an explicit opts.timeout wins. Read
      // in here so an invalid environment value rejects like any failure.
      const {
        predicate,
        timeout = getDefaultTimeout().timeout,
        signal,
      } = opts;
      if (this._closed) {
        reject(this._failure ?? new PlatformError('Subscription is closed'));
        return;
      }

      let timer = null;
      let seen = 0;

      const cleanup = () => {
        if (timer) clearTimeout(timer);
        this.off(type, onEvent);
        this.off(sourceFailure, onFailure);
        if (signal) signal.removeEventListener('abort', onAbort);
      };

      const onFailure = (error) => {
        cleanup();
        reject(error);
      };

      const onEvent = (ev) => {
        if (predicate && !predicate(ev)) {
          seen += 1;
          return;
        }
        cleanup();
        resolve(ev);
      };

      const onAbort = () => {
        cleanup();
        reject(new DOMException('The operation was aborted', 'AbortError'));
      };

      if (signal) {
        if (signal.aborted) {
          onAbort();
          return;
        }
        signal.addEventListener('abort', onAbort, { once: true });
      }

      // Armed for 0 too: as everywhere else, 0 means "do not wait", never
      // "wait forever".
      timer = setTimeout(() => {
        cleanup();
        reject(
          diagnosedError(TimeoutError, `Timeout after ${timeout}ms`, {
            condition: predicate ? `event '${type}' matching predicate` : `event '${type}'`,
            lastObserved: `${seen} event(s) received, none matched`,
            elapsedMs: timeout,
          }),
        );
      }, timeout);

      this.on(sourceFailure, onFailure);
      this.on(type, onEvent);
    });
  }

  /**
   * Wait for a single event matching `predicate`, regardless of type.
   *
   * Convenience wrapper over `waitForEvent('event', { predicate, ...opts })`.
   *
   * @param {(ev: object) => boolean} predicate
   * @param {object} [opts]
   * @param {number} [opts.timeout] - Milliseconds, as for `waitForEvent`
   * @param {AbortSignal} [opts.signal]
   * @returns {Promise<object>}
   */
  waitFor(predicate, opts = {}) {
    return this.waitForEvent('event', { ...opts, predicate });
  }
}

// ── subscribe() (shared by App and Element) ────────────────────────────────

// Captured after `patchPrototypeMethods`, so rejections are already typed.
const nativeAppSubscribe = native.App.prototype.subscribe;
const nativeElementSubscribe = native.Element.prototype.subscribe;

/**
 * Open a native subscription on `target` and wrap it in the EventEmitter
 * `Subscription`. One code path for `App.subscribe` and
 * `Element.subscribe`, so the two cannot drift apart in shape.
 *
 * @param {Function} nativeSubscribe - the native `(kinds, buffer)` method
 * @param {object} target - the native App or Element it is called on
 * @param {{ kinds?: string[], buffer?: number, signal?: AbortSignal }} [opts]
 * @param {number} extraArgs - how many arguments followed `opts`
 * @returns {Promise<Subscription>}
 */
async function subscribeWith(nativeSubscribe, target, opts, extraArgs) {
  // The old Element shape was positional `(kinds, buffer)`. Read as options,
  // `subscribe(['focusChanged'])` would find no `kinds` and
  // `subscribe(null, 16)` no `buffer`, and both would silently subscribe to
  // everything with the default buffer. Refuse them instead.
  if (
    extraArgs > 0 ||
    (opts !== undefined && opts !== null && (typeof opts !== 'object' || Array.isArray(opts)))
  ) {
    throw new InvalidActionDataError(
      `subscribe: pass an options object { kinds, buffer, signal }, got ${
        extraArgs > 0
          ? `${extraArgs + 1} positional arguments`
          : Array.isArray(opts)
            ? 'an array'
            : typeof opts
      }`,
    );
  }
  if (opts === undefined || opts === null) opts = {};
  const nativeSub = await nativeSubscribe.call(target, opts.kinds, opts.buffer);
  const sub = new Subscription(nativeSub);

  if (opts.signal) {
    const signal = opts.signal;
    if (signal.aborted) {
      sub.close();
      return sub;
    }
    const onAbort = () => sub.close();
    signal.addEventListener('abort', onAbort, { once: true });
    // Clean up the abort listener when the sub is closed independently.
    const origClose = sub.close.bind(sub);
    sub.close = function () {
      signal.removeEventListener('abort', onAbort);
      origClose();
    };
  }

  return sub;
}

// The native method resolves to the internal `_NativeSubscription`; the
// public one takes the same options object as `App.subscribe` and resolves
// to the EventEmitter `Subscription`.
Object.defineProperty(native.Element.prototype, 'subscribe', {
  configurable: true,
  writable: true,
  value: function subscribe(opts, ...extra) {
    return subscribeWith(nativeElementSubscribe, this, opts, extra.length);
  },
});

// ── App wrapper ────────────────────────────────────────────────────────────

// Keep App.find's failure snapshot aligned with the native app lookup
// diagnostics in xa11y-core/src/app.rs. The final row reports truncation, so
// the snapshot never implies that it contains the complete application list.
const APP_FIND_DIAG_LIMIT = 20;

function appFindScope(apps) {
  const rows = apps.slice(0, APP_FIND_DIAG_LIMIT).map((app) => {
    const pid = app.pid ?? 'unknown';
    const name = JSON.stringify(app.name ?? '');
    return `pid=${pid} name=${name}`;
  });
  if (apps.length > APP_FIND_DIAG_LIMIT) {
    rows.push(`… (+${apps.length - APP_FIND_DIAG_LIMIT} more)`);
  }
  return rows.length > 0 ? rows.join('\n') : '(no applications enumerated)';
}

function appFindTimeoutError(timeout, condition, apps) {
  const lastObserved = `${apps.length} application${apps.length === 1 ? '' : 's'} enumerated; none satisfied the predicate`;
  const scope = appFindScope(apps);
  return diagnosedError(
    SelectorNotMatchedError,
    `No application matched predicate after ${timeout}ms`,
    { condition, lastObserved, scope },
  );
}

/**
 * User-facing `App` class. Extends the native class so properties and
 * instance methods behave identically, but overrides the three async static
 * factories and `subscribe()` to produce the EventEmitter-based Subscription.
 */
class App extends native.App {
  static [Symbol.hasInstance](instance) {
    return instance instanceof native.App;
  }

  static async byName(name, options) {
    try {
      const a = await native.App.byName(name, options);
      Object.setPrototypeOf(a, App.prototype);
      return a;
    } catch (err) {
      throw toTypedError(err);
    }
  }

  static async byPid(pid, options) {
    try {
      const a = await native.App.byPid(pid, options);
      Object.setPrototypeOf(a, App.prototype);
      return a;
    } catch (err) {
      throw toTypedError(err);
    }
  }

  static async foreground(options) {
    try {
      const a = await native.App.foreground(options);
      Object.setPrototypeOf(a, App.prototype);
      return a;
    } catch (err) {
      throw toTypedError(err);
    }
  }

  static async list(options) {
    try {
      const apps = await native.App.list(options);
      for (const a of apps) Object.setPrototypeOf(a, App.prototype);
      return apps;
    } catch (err) {
      throw toTypedError(err);
    }
  }

  /**
   * Find an application matching `predicate`, polling until one appears or
   * the timeout elapses.
   *
   * `predicate` receives each running `App` on every poll (it may be async);
   * the first for which it returns truthy is returned. This is a JS-side
   * poll loop over `App.list()`, mirroring `Locator.waitUntil` — the
   * predicate runs as plain JS on the main thread, so it can use any logic.
   * Rejects with `SelectorNotMatchedError` if nothing matches before
   * `timeout`. A falsy return keeps polling; if the predicate *throws*, the
   * search aborts and that error propagates (it is not treated as no-match).
   *
   * @param {(app: App) => boolean | Promise<boolean>} predicate
   * @param {object} [options]
   * @param {number} [options.timeout] - Timeout in milliseconds; defaults to the process-wide default timeout (see `setDefaultTimeout`)
   * @param {string} [options.condition] - Human-readable description of the application being sought
   * @param {AbortSignal} [options.signal] - Abort signal for cancellation
   * @param {string} [options.backend] - Accessibility source to enumerate, as for `App.list`
   * @returns {Promise<App>}
   * @example
   * ```js
   * const app = await App.find(
   *   (a) => a.pid === pid || ['my-app', 'My App'].includes(a.name),
   *   { timeout: 30000 },
   * );
   * ```
   */
  static async find(predicate, options = {}) {
    // Default resolves from the process-wide setting (setDefaultTimeout /
    // XA11Y_DEFAULT_TIMEOUT, else 5s); an explicit options.timeout wins.
    const {
      timeout = native.getDefaultTimeout().timeout,
      condition = 'application matching predicate',
      signal,
      backend,
    } = options;
    const deadline = Date.now() + timeout;

    if (signal && signal.aborted) {
      throw new DOMException('The operation was aborted', 'AbortError');
    }

    while (true) {
      const apps = await App.list(backend === undefined ? undefined : { backend });
      for (const app of apps) {
        if (await predicate(app)) return app;
      }

      if (signal && signal.aborted) {
        throw new DOMException('The operation was aborted', 'AbortError');
      }
      const remaining = deadline - Date.now();
      if (remaining <= 0) {
        throw appFindTimeoutError(timeout, condition, apps);
      }

      await new Promise((resolve, reject) => {
        const delay = Math.min(50, remaining);
        const timer = setTimeout(() => {
          if (signal) signal.removeEventListener('abort', onAbort);
          resolve();
        }, delay);
        const onAbort = () => {
          clearTimeout(timer);
          reject(new DOMException('The operation was aborted', 'AbortError'));
        };
        if (signal) signal.addEventListener('abort', onAbort, { once: true });
      });
    }
  }

  /**
   * Subscribe to accessibility events from this application.
   *
   * @param {object} [opts]
   * @param {string[]} [opts.kinds] - Keep only these event types
   * @param {number} [opts.buffer] - Most events to buffer (default 4096)
   * @param {AbortSignal} [opts.signal] - Abort signal; closes the sub on abort
   * @returns {Promise<Subscription>}
   */
  subscribe(opts, ...extra) {
    return subscribeWith(nativeAppSubscribe, this, opts, extra.length);
  }

  /**
   * Wait for a single accessibility event from this application.
   *
   * Creates a temporary subscription, waits for a matching event, then
   * closes it. For multiple waits, use `.subscribe()` and call
   * `.waitForEvent()` on the subscription directly.
   *
   * @param {string} type - Event type name (e.g. `'focusChanged'`) or `'event'`
   * @param {object} [opts]
   * @param {(ev: object) => boolean} [opts.predicate]
   * @param {number} [opts.timeout] - Milliseconds, as for `waitForEvent`
   * @param {AbortSignal} [opts.signal]
   * @returns {Promise<object>}
   */
  async waitForEvent(type, opts = {}) {
    const sub = await this.subscribe({ signal: opts.signal });
    try {
      return await sub.waitForEvent(type, opts);
    } finally {
      sub.close();
    }
  }
}

// ── ShellSurface wrapper ───────────────────────────────────────────────────

/**
 * User-facing `ShellSurface` class — the shell counterpart of `App`.
 *
 * Extends the native class so properties and instance methods behave
 * identically, and overrides the two async static factories so their
 * rejections carry the typed `XA11yError` subclasses. The napi statics are
 * sealed (non-configurable), so overriding here is the only way to reach
 * them — the same reason `App` wraps its own.
 */
class ShellSurface extends native.ShellSurface {
  static [Symbol.hasInstance](instance) {
    return instance instanceof native.ShellSurface;
  }

  static async list() {
    try {
      const surfaces = await native.ShellSurface.list();
      for (const s of surfaces) Object.setPrototypeOf(s, ShellSurface.prototype);
      return surfaces;
    } catch (err) {
      throw toTypedError(err);
    }
  }

  static async byKind(kind, options) {
    try {
      // `byKind` parses `kind` before any accessibility call, so an unknown
      // kind throws synchronously from native; inside this async static that
      // surfaces as a rejection, like every other bad argument.
      const s = await native.ShellSurface.byKind(kind, options);
      Object.setPrototypeOf(s, ShellSurface.prototype);
      return s;
    } catch (err) {
      throw toTypedError(err);
    }
  }
}

// ── Top-level locator ────────────────────────────────────────────────────────

/**
 * Create a top-level Locator searching from the system root.
 *
 * @param {string} selector
 * @returns {native.Locator}
 */
function locator(selector) {
  return wrap(native.locator)(selector);
}

/**
 * Set the process-wide default timeout: `setDefaultTimeout({ timeout: ms })`.
 *
 * Becomes the default for every auto-waiting action method, `wait*` call,
 * and app lookup (`App.byName` / `App.byPid`) that doesn't pass an explicit
 * timeout. An explicit per-call timeout always wins. Takes precedence over
 * the `XA11Y_DEFAULT_TIMEOUT` environment variable (which stays in seconds).
 * Pass `{ timeout: 0 }` for "single attempt, no polling" semantics. A bare
 * number, a missing `timeout`, or one that is not a non-negative whole
 * number of milliseconds throws `InvalidActionDataError`.
 *
 * @param {{ timeout: number }} options
 */
function setDefaultTimeout(options) {
  return wrap(native.setDefaultTimeout)(options);
}

/**
 * Get the effective process-wide default timeout as `{ timeout: ms }`, the
 * shape `setDefaultTimeout` takes.
 *
 * Resolution order: the `setDefaultTimeout()` value, else the
 * `XA11Y_DEFAULT_TIMEOUT` environment variable (seconds, read once on first
 * use), else the built-in 5000 ms.
 *
 * @returns {{ timeout: number }}
 */
function getDefaultTimeout() {
  return wrap(native.getDefaultTimeout)();
}

/**
 * Allow or stop reads of protected content, process-wide.
 *
 * Protected content currently means the contents of password fields. While
 * reads are off, xa11y does not ask the platform for a password field's value
 * or text: `value` is `null`, `contentWithheld` is `true`, and `text()` reads
 * fail with `UnsupportedError`. `setValue` still works.
 *
 * `true` removes the objection made by an earlier `false`. It does not
 * override `XA11Y_PROTECTED_CONTENT_READS=0`, so read the effective answer
 * from `getProtectedContentReads()`. Call it at startup: elements read
 * earlier keep what they hold.
 *
 * @param {boolean} enabled
 */
function setProtectedContentReads(enabled) {
  return wrap(native.setProtectedContentReads)(enabled);
}

/**
 * Whether xa11y may read protected content: `true` unless
 * `setProtectedContentReads(false)` or the `XA11Y_PROTECTED_CONTENT_READS`
 * environment variable (`0` or `false`, read once) turns the reads off.
 *
 * @returns {boolean}
 */
function getProtectedContentReads() {
  return wrap(native.getProtectedContentReads)();
}

/**
 * What a platform's backend can report: one answer per feature, read from a
 * static table without connecting to any app. With no options, describes the
 * running platform and OS version; pass `{ platform, osVersion }` to describe
 * another.
 *
 * @param {{ platform?: string, osVersion?: string }} [options]
 * @returns {Capabilities}
 */
function capabilities(options) {
  return wrap(native.capabilities)(options);
}

/**
 * Construct an `InputSim` backed by the platform's native input path.
 * Errors are wrapped in typed `XA11yError` subclasses like every other
 * entry point.
 */
function inputSim() {
  return wrap(native.inputSim)();
}

/**
 * Normalise one `annotate` entry into a `Locator`.
 *
 * A `Locator` brings its own scope. A bare string builds a rootless one,
 * exactly as `locator(s)` does, and `screenshot` then refuses it with
 * `InvalidSelectorError`: a rootless search runs once per application and
 * concatenates the results, so each legend entry's `<selector>:nth(n)` would
 * count within one application while the legend counts across all of them,
 * and the entry would name a different element than the box it labels. Scope
 * the group with `app.locator('button')`.
 *
 * A string stays a legal argument *shape* so the refusal names the fix rather
 * than reading as a type error. Splitting the union here keeps the native
 * entry point taking one concrete type.
 *
 * @param {unknown} entry
 * @param {number} at
 * @returns {import('./native.js').Locator}
 */
function annotationGroup(entry, at) {
  if (typeof entry === 'string') return locator(entry);
  if (entry instanceof native.Locator) return entry;
  throw new InvalidActionDataError(
    `screenshot: annotate[${at}] must be a Locator or a selector string, got ` +
      `${entry === null ? 'null' : typeof entry}`,
  );
}

/**
 * Capture pixels from the screen.
 *
 * With no arguments, captures the full primary display. Pass `element` to
 * capture the pixels under an element's current bounds, or `region` as
 * `{x, y, width, height}` to capture an explicit rectangle in logical
 * screen coordinates. Fractional edges round inward after display scaling.
 * Passing both throws `InvalidActionDataError`.
 *
 * `annotate` draws a numbered box over every element each locator matches and
 * fills in `legend` / `omitted` / `truncated` on the result. Each entry is one
 * group, with its own colour and tag letter, and must be scoped to an
 * application — `app.locator('button')`. A rootless group, which is what a
 * bare selector string builds, throws `InvalidSelectorError`; see
 * {@link annotationGroup}. Cropping and annotating are independent:
 * annotations outside the captured area land in `omitted` rather than being
 * clamped to an edge.
 *
 * @param {object} [options]
 * @param {import('./native.js').Element} [options.element]
 * @param {{x: number, y: number, width: number, height: number}} [options.region]
 * @param {Array<import('./native.js').Locator | string>} [options.annotate]
 * @returns {Promise<import('./native.js').Screenshot>}
 */
function screenshot(options) {
  if (options && options.element && options.region) {
    throw new InvalidActionDataError(
      'screenshot: pass either `element` or `region`, not both',
    );
  }
  if (options && options.annotate !== undefined && options.annotate !== null) {
    if (!Array.isArray(options.annotate)) {
      throw new InvalidActionDataError(
        'screenshot: `annotate` must be an array of Locators or selector strings',
      );
    }
    // Every entry is parsed before the capture starts, so a bad argument
    // costs no pixels and cannot leave a half-drawn result behind.
    const groups = options.annotate.map(annotationGroup);
    return wrap(native._screenshotAnnotated)(
      groups,
      options.element ?? null,
      options.region ?? null,
    );
  }
  if (options && options.element) {
    return wrap(native._screenshotElement)(options.element);
  }
  if (options && options.region) {
    return wrap(native._screenshotRegion)(options.region);
  }
  return wrap(native._screenshot)();
}

// ── Re-exports ──────────────────────────────────────────────────────────────

// Node's ESM loader finds this module's named exports by statically scanning
// the object literal below, and stops reading it at the first value that is
// not a plain identifier. Keep every value a local name, or `import {
// screenshot } from '@crowecawcaw/xa11y'` fails with a SyntaxError.
const {
  CancelToken,
  Capabilities,
  Element,
  Event,
  InputSim,
  Locator,
  Screenshot,
  Text,
  _makeTestInput,
  _makeTestLocator,
  _makeTestTableLocator,
  _makeTestApp,
  _makeTestActionProbe,
  _makeDisconnectedSubscription,
  _makeTestTextEventSubscription,
  _makeTestFloodSubscription,
  _makeTestCaptureFailureApp,
  _makeTestStaleElements,
  _makeTestDocumentLocator,
} = native;
// Wrapped, unlike the helpers above: these lookups fail on purpose in the
// shell tests (no such surface / an ambiguous shell), and a test asserting
// the structured diagnosis must see the same typed error a consumer of
// `ShellSurface.byKind` gets.
const _makeTestShellSurfaces = wrap(native._makeTestShellSurfaces);
const _makeTestShellSurfaceByKind = wrap(native._makeTestShellSurfaceByKind);
const _makeTestAmbiguousShellSurfaceByKind = wrap(native._makeTestAmbiguousShellSurfaceByKind);

module.exports = {
  App,
  CancelToken,
  Capabilities,
  Element,
  Event,
  InputSim,
  Locator,
  Screenshot,
  ShellSurface,
  Subscription,
  Text,
  capabilities,
  getDefaultTimeout,
  getProtectedContentReads,
  inputSim,
  locator,
  screenshot,
  setDefaultTimeout,
  setProtectedContentReads,

  // Error classes
  XA11yError,
  PermissionDeniedError,
  AccessibilityNotEnabledError,
  SelectorNotMatchedError,
  ElementStaleError,
  ActionNotSupportedError,
  UnsupportedError,
  InvalidConfigError,
  NoElementBoundsError,
  TimeoutError,
  InvalidSelectorError,
  InvalidActionDataError,
  InvalidTextRangeError,
  PlatformError,

  // @internal -- used by unit tests
  _makeTestInput,
  _makeTestLocator,
  _makeTestTableLocator,
  _makeTestApp,
  _makeTestActionProbe,
  _makeDisconnectedSubscription,
  _makeTestTextEventSubscription,
  _makeTestFloodSubscription,
  _makeTestCaptureFailureApp,
  _makeTestStaleElements,
  _makeTestDocumentLocator,
  _makeTestShellSurfaces,
  _makeTestShellSurfaceByKind,
  _makeTestAmbiguousShellSurfaceByKind,
  _Subscription: Subscription,
};
