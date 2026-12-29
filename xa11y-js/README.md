# @crowecawcaw/xa11y

[![npm](https://img.shields.io/npm/v/@crowecawcaw/xa11y)](https://www.npmjs.com/package/@crowecawcaw/xa11y)
[![CI](https://github.com/xa11y/xa11y/actions/workflows/ci.yml/badge.svg)](https://github.com/xa11y/xa11y/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](https://github.com/xa11y/xa11y/blob/main/LICENSE)
[![Docs](https://img.shields.io/badge/docs-xa11y.dev-blueviolet)](https://xa11y.dev)

Cross-platform accessibility library for Node.js. One API for macOS, Windows,
and Linux — built on top of the Rust [`xa11y`](https://github.com/xa11y/xa11y)
crate, exposed via [napi-rs](https://napi.rs).

**Use cases:** UI testing, AI agent tooling, desktop automation, accessibility
auditing.

**[Documentation](https://xa11y.dev)** ·
**[JavaScript API](https://xa11y.dev/api/javascript/)** ·
**[Rust API](https://docs.rs/xa11y)** ·
**[Python API](https://xa11y.dev/api/python/)**

## Quick example

```js
import { App } from '@crowecawcaw/xa11y';

const safari = await App.byName('Safari');

// Find elements with CSS-like selectors via locator
for (const button of await safari.locator('button').elements()) {
  console.log(button.name);
}

// Interact with elements (re-resolves on every call)
await safari.locator('button[name="Submit"]').press();
await safari.locator('text_field[name^="Search"]').setValue('hello world');
```

## Installation

```bash
npm install @crowecawcaw/xa11y
```

Requires Node.js 18 or newer. Pre-built native binaries are published for
Linux with glibc (x64/arm64), macOS (x64/arm64), and Windows (x64/arm64).

When packaging an Electron app or staging dependencies yourself, keep the
wrapper and the target's optional native package, including its `.node` file.
The [install guide](https://xa11y.dev/guides/install/#package-a-node-or-electron-app)
lists the six package names and shows how to test the final artifact.

> **macOS:** Grant your terminal (or the process running Node) two permissions
> in **System Settings → Privacy & Security**: **Accessibility** *and* **Screen
> & System Audio Recording** (macOS 26+). Accessibility lets xa11y read the AX
> tree. The second is required to read window content. Without it, only menu
> bars are visible. On macOS 27 and newer, the Accessibility grant lives in the
> **Device Control and Data Access** pane.

## Async by default

Every operation that touches the accessibility tree is asynchronous and runs
on a worker thread, so the Node event loop is never blocked. Property getters
on `Element` snapshots are synchronous because the data is captured up front.

```js
const app = await App.byName('com.example.MyApp');
const submit = await app.locator('button[name="Submit"]').element();

console.log(submit.role);   // sync — already captured
console.log(submit.enabled); // sync
await submit.children();    // async — re-queries the provider
```

## Locators auto-wait

Action methods on `Locator` poll the tree until the element is **visible** and
**enabled**, up to a 5-second budget, before performing the action. This makes
tests resilient to UI populating asynchronously.

```js
// Waits until the dialog appears AND its OK button is enabled, then clicks it.
await app.locator('dialog[name="Save Changes?"] button[name="OK"]').press();
```

Every timing argument is milliseconds, passed as `{ timeout }` in an options
object. A bare number throws, so a call written for the old seconds argument
fails loudly instead of waiting a thousandth as long:

```js
await app.locator('dialog').waitVisible({ timeout: 10000 });
setDefaultTimeout({ timeout: 30000 }); // the 5-second budget, raised
```

## Subscribing to events

Subscriptions extend Node's `EventEmitter`, so you can use the familiar
`.on()` / `.once()` / `.off()` API. Events are emitted both under their
specific type name and the catch-all `'event'` name. Call `close()` (or
pass an `AbortSignal`) to tear down the subscription. `Element.subscribe()`
takes the same options (`kinds`, `buffer`, `signal`) and returns the same
`Subscription` as `App.subscribe()`.

```js
const sub = await app.subscribe();
sub.on('focusChanged', (ev) => console.log('focus moved to', ev.target?.name));
sub.on('event', (ev) => console.log(ev.type, ev.appName));
// ... later
sub.close();
```

### Waiting for a single event

Use `waitForEvent()` for Playwright-style one-shot waits with optional
predicate and timeout:

```js
const [opened] = await Promise.all([
  app.waitForEvent('windowOpened'),
  app.locator('button[name="Settings"]').press(),
]);

// With predicate + timeout
const ev = await sub.waitForEvent('focusChanged', {
  predicate: (e) => e.target?.role === 'button',
  timeout: 3000,
});
```

### AbortSignal support

Both `subscribe()` and `waitForEvent()` accept an `AbortSignal` for
cancellation:

```js
const ctrl = new AbortController();
const sub = await app.subscribe({ signal: ctrl.signal });
sub.on('focusChanged', (ev) => { /* ... */ });
// ctrl.abort() closes the subscription automatically
```

## Errors

All operations throw subclasses of `XA11yError`:

| Class | When |
| --- | --- |
| `PermissionDeniedError` | Accessibility permissions not granted (macOS) |
| `SelectorNotMatchedError` | `element()` / actions found nothing |
| `ActionNotSupportedError` | The element doesn't support the action |
| `TimeoutError` | A `wait*` or auto-wait budget expired |
| `InvalidSelectorError` | Bad selector or action data |
| `PlatformError` | Other OS-level failure |

Catch a specific subclass and let the rest propagate:

```js
import { App, SelectorNotMatchedError } from '@crowecawcaw/xa11y';

try {
  await app.locator('button[name="Submit"]').press();
} catch (err) {
  if (err instanceof SelectorNotMatchedError) {
    /* expected miss */
  } else {
    throw err;
  }
}
```

## License

MIT — see [LICENSE](https://github.com/xa11y/xa11y/blob/main/LICENSE).
