/**
 * xa11y -- Cross-platform accessibility client library for Node.js.
 *
 * @example
 * ```ts
 * import { App } from '@crowecawcaw/xa11y';
 *
 * const app = await App.byName('Safari');
 * await app.locator('button[name="OK"]').press();
 *
 * // Subscribe to events (Playwright-style)
 * const sub = await app.subscribe();
 * sub.on('focusChanged', (ev) => console.log(ev.target?.name));
 * sub.close();
 * ```
 *
 * @packageDocumentation
 */

import { EventEmitter } from 'node:events';

// Re-export Rust-generated classes (except App and _NativeSubscription,
// which are shadowed by the JS wrapper classes below). `Element.subscribe`
// is replaced on the prototype by index.js; its generated declaration in
// native.d.ts already names the public shape (`SubscribeOptions` in,
// `Subscription` out, both imported from this file), identical to
// `App.subscribe`.
export {
  CancelToken,
  Capabilities,
  Element,
  Event,
  InputSim,
  Locator,
  Screenshot,
  Text,
  capabilities,
  inputSim,
  locator,
  _makeTestApp,
  _makeTestInput,
  _makeTestLocator,
  _makeTestTableLocator,
} from './native.js';

// Forward the narrowed types from native.d.ts.
export type {
  AnchorName,
  AnnouncementInfo,
  AppListOptions,
  BackendName,
  AnnouncementOriginName,
  Capability,
  CapabilitiesOptions,
  Capture,
  CaptureDetailName,
  CaptureError,
  CaptureOptions,
  CaptureStepName,
  CapturedNode,
  CapturedRelation,
  CapturedText,
  CaptureStats,
  CellInfo,
  CellKindName,
  CheckedState,
  ClickOptions,
  CollectionInfo,
  CountValue,
  DragOptions,
  DeliveryName,
  EventTypeName,
  HeaderKindName,
  HiddenReasonName,
  AutoScrollOutcomeName,
  LandmarkName,
  LegendEntry,
  LiveRegionInfo,
  MouseButtonName,
  Omission,
  OmissionReasonName,
  PlatformName,
  PolitenessName,
  Relation,
  RelationKindName,
  Rect,
  RowInfo,
  ShellSurfaceKindName,
  SupportName,
  TableInfo,
  TextAttributes,
  TextChange,
  TextChangeKindName,
  TextFindOptions,
  Truncation,
  TextLines,
  TextRange,
  TextRun,
  TextRuns,
  TextScriptName,
  TextUnitName,
  TimeoutOptions,
  DefaultTimeout,
} from './native.js';
import type {
  AnchorName,
  AppListOptions,
  AutoScrollOutcomeName,
  BackendName,
  DefaultTimeout,
  Capture,
  CaptureOptions,
  Element,
  Event,
  DeliveryName,
  EventTypeName,
  HiddenReasonName,
  Locator,
  Rect,
  Screenshot,
  ShellSurfaceKindName,
  TreeNode,
} from './native.js';

// ── Options ───────────────────────────────────────────────────────────────

export interface SubscribeOptions {
  /** Abort signal; closes the subscription when aborted. */
  signal?: AbortSignal;
  /**
   * Keep only these event types (`'announcement'`, `'focusChanged'`). A
   * type this platform never sends rejects with `UnsupportedError`
   * at once rather than never arriving.
   */
  kinds?: EventTypeName[];
  /**
   * Most events to buffer; the oldest are dropped first. Default 4096. A
   * whole number of at least 1: anything else rejects with
   * `InvalidActionDataError`.
   */
  buffer?: number;
}

export interface AppLookupOptions {
  /**
   * Explicit accessibility source; overrides `XA11Y_ACCESSIBILITY_SOURCE`.
   * `uia` and `ia2` require Windows.
   */
  backend?: BackendName;
  /**
   * Poll the accessibility API until the app appears, up to this many
   * milliseconds. Defaults to the process-wide default timeout (see
   * {@link setDefaultTimeout}; 5000ms unless overridden) — pass `0` for a
   * single attempt with no waiting. Only "not found" errors trigger a
   * retry; permission errors and the like fail fast.
   */
  timeout?: number;
}

export interface WebAccessibilityOptions {
  /**
   * How many milliseconds to wait for the web content to appear once the
   * app has taken the request. Defaults to the process-wide default timeout
   * (see {@link setDefaultTimeout}; 5000ms unless overridden). Pass `0` to
   * check once.
   */
  timeout?: number;
}

export interface ShellSurfaceLookupOptions {
  /**
   * Poll the accessibility API until exactly one surface of the kind
   * appears, up to this many milliseconds. Defaults to the process-wide
   * default timeout (see {@link setDefaultTimeout}; 5000ms unless
   * overridden) — pass `0` for a single attempt with no waiting. Only "no
   * such surface yet" triggers a retry; an enumeration failure, and an
   * ambiguous shell, fail fast.
   */
  timeout?: number;
}

export interface WaitForEventOptions {
  /** Only resolve for events matching this predicate. */
  predicate?: (event: Event) => boolean;
  /**
   * Timeout in milliseconds. Defaults to the process-wide default timeout
   * (see {@link setDefaultTimeout}; 5000ms unless overridden). Pass `0` to
   * accept only an event that is already queued. Rejects with `TimeoutError`.
   */
  timeout?: number;
  /** Abort signal for cancellation. Rejects with `AbortError`. */
  signal?: AbortSignal;
}

export interface WaitUntilOptions {
  /**
   * Timeout in milliseconds. Defaults to the process-wide default timeout
   * (see {@link setDefaultTimeout}). Rejects with `TimeoutError`.
   */
  timeout?: number;
  /** Abort signal for cancellation. Rejects with `AbortError`. */
  signal?: AbortSignal;
}

export interface FindOptions {
  /**
   * Timeout in milliseconds. Defaults to the process-wide default timeout
   * (see {@link setDefaultTimeout}). Rejects with
   * `SelectorNotMatchedError` if no application matches in time.
   */
  timeout?: number;
  /**
   * Human-readable description of the application being sought. Included in
   * timeout error messages and in `SelectorNotMatchedError.condition`.
   * Default: `"application matching predicate"`.
   */
  condition?: string;
  /** Abort signal for cancellation. Rejects with `AbortError`. */
  signal?: AbortSignal;
  /** Accessibility source to enumerate, as for {@link App.list}. */
  backend?: BackendName;
}

// Add `waitUntil` to the napi-generated `Locator` class via interface merging.
// The method is attached to `native.Locator.prototype` in index.js.
declare module './native.js' {
  interface Locator {
    /**
     * Poll until `predicate` returns true, or the timeout elapses.
     *
     * The predicate is passed the first matching element, or `undefined` if
     * none match — this lets callers wait for either appearance or
     * detachment.
     */
    waitUntil(
      predicate: (element: Element | undefined) => boolean | Promise<boolean>,
      opts?: WaitUntilOptions,
    ): Promise<void>;
  }
}

// ── Subscription (EventEmitter) ───────────────────────────────────────────

/**
 * EventEmitter-based subscription for accessibility events.
 *
 * Events are emitted under their specific type name (`'focusChanged'`,
 * `'valueChanged'`, ...) and the catch-all `'event'` name.
 */
export class Subscription extends EventEmitter {
  /** Whether the subscription has been closed. */
  readonly closed: boolean;
  /**
   * How many events the buffer has dropped, in total, because it was full.
   * A dropped event leaves a gap in `Event.sequence`.
   */
  readonly dropped: number;

  /** Stop event delivery and release the underlying platform subscription. */
  close(): void;

  // Typed listener overloads.
  on(type: EventTypeName, listener: (event: Event) => void): this;
  on(type: 'event', listener: (event: Event) => void): this;
  once(type: EventTypeName, listener: (event: Event) => void): this;
  once(type: 'event', listener: (event: Event) => void): this;
  off(type: EventTypeName | 'event', listener: (event: Event) => void): this;

  /**
   * Wait for a single event matching `type` and optional predicate.
   *
   * @example
   * ```ts
   * const ev = await sub.waitForEvent('focusChanged', {
   *   predicate: (e) => e.target?.role === 'button',
   *   timeout: 3000,
   * });
   * ```
   */
  waitForEvent(
    type: EventTypeName | 'event',
    opts?: WaitForEventOptions,
  ): Promise<Event>;

  /**
   * Wait for a single event matching `predicate`, regardless of type.
   * Convenience wrapper over `waitForEvent('event', { predicate, ...opts })`.
   */
  waitFor(
    predicate: (event: Event) => boolean,
    opts?: Omit<WaitForEventOptions, 'predicate'>,
  ): Promise<Event>;
}

// ── App (full declaration with subscribe + waitForEvent) ──────────────────
//
// The native App class is generated from Rust (native.d.ts). The JS wrapper
// in index.js extends it and overrides `subscribe()` to return the
// EventEmitter-based Subscription. We declare the full public type here
// rather than re-exporting the native one, so the return type of
// `subscribe()` and the extra `waitForEvent()` method are correctly typed.

export declare class App {
  /** Find an application by exact name. */
  static byName(name: string, options?: AppLookupOptions): Promise<App>;
  /** Find an application by process ID. */
  static byPid(pid: number, options?: AppLookupOptions): Promise<App>;
  /**
   * Resolve the application that currently holds the system foreground.
   *
   * Uses the platform's direct foreground query rather than enumerating and
   * tagging by pid. The result is the foreground process's `Application` node
   * — one per process on every platform — not the exact window holding focus;
   * on Windows that is the synthesized node of the foreground process (the
   * modal case, issues #304/#305), and this stays reliable when an app shows
   * a modal dialog. To reach the exact foreground window, call `windows()` and
   * pick the entry reporting `active`. Polls while nothing holds focus; see
   * `byName` for the `options.timeout` behaviour. The returned app has
   * `isForeground === true`.
   */
  static foreground(options?: AppLookupOptions): Promise<App>;
  /**
   * List all running applications with an accessibility tree.
   * `options.backend` names the accessibility source, as for `byName`.
   */
  static list(options?: AppListOptions): Promise<App[]>;
  /**
   * Find an application matching `predicate`, polling until one appears or
   * the timeout elapses.
   *
   * The predicate receives each running `App` on every poll (it may be
   * async); the first for which it returns truthy resolves the promise.
   * Rejects with `SelectorNotMatchedError` if nothing matches in time.
   *
   * @example
   * ```ts
   * const app = await App.find(
   *   (a) => a.pid === pid || ['my-app', 'My App'].includes(a.name),
   *   { timeout: 30000 },
   * );
   * ```
   */
  static find(
    predicate: (app: App) => boolean | Promise<boolean>,
    options?: FindOptions,
  ): Promise<App>;

  get name(): string;
  get pid(): number | null;

  /**
   * Whether this application is the foreground application.
   *
   * Named `isForeground` because "focused" is reserved for element-level
   * keyboard focus (`Element.focused`) elsewhere in the API. Tagging is
   * window-precise: on Windows apps surface as one synthesized `Application`
   * node per process, so a pid match there is unambiguous; on Linux the AT-SPI
   * registry can surface several entries for one pid, and only the entry
   * reporting the window-level `active` flag gets `isForeground`. Use
   * {@link App.foreground} to resolve the foreground application directly,
   * then pick the exact foreground window from its `windows()`.
   */
  get isForeground(): boolean;

  /** Create a `Locator` scoped to this application's accessibility tree. */
  locator(selector: string): Locator;
  /** Get direct children (typically windows) of this application. */
  children(): Promise<Element[]>;
  /**
   * List the top-level windows of this application.
   *
   * Each call queries the provider — results are not cached. The windows
   * are the application's top-level windows with role `window` or
   * `dialog`, in enumeration order. On Windows the application entry is a
   * synthesized process node whose children are the process's top-level
   * windows (main window plus modal dialogs). On Linux the answer is
   * process-complete: the windows of every same-pid AT-SPI Application
   * entry are merged (an app that registers several entries reports its
   * whole process), so the results need not be the direct children of
   * this node and no single z-order spans them.
   * Calling `windows` on a non-application element fails with
   * `ActionNotSupportedError`.
   */
  windows(): Promise<Element[]>;

  /**
   * Turn on the accessibility tree for the app's web content, then wait for
   * that content to appear.
   *
   * Chromium and Electron build the accessibility tree for their web content
   * only when a client asks for it. Until then a selector for an element on
   * the page finds nothing. This makes that request; xa11y never makes it
   * implicitly.
   *
   * On macOS it sets `AXManualAccessibility` (Electron) on the application
   * element, rejecting with `AccessibilityNotEnabledError` when the app
   * neither accepts the write nor reads it back as set; relaunch such an app with
   * `--force-renderer-accessibility`. It never sets
   * `AXEnhancedUserInterface`. It does not check that the app is
   * Chromium-based: an app that keeps the value counts as having taken the
   * request, and the call then rejects with `TimeoutError` because no web
   * content appears. The attribute stays set to true afterwards and is not
   * restored. It then waits up to `options.timeout` ms until some
   * `web_area` has
   * a child, rejecting with `TimeoutError` and a diagnosis otherwise. On
   * Linux and Windows it rejects with `UnsupportedError` saying what
   * to do instead: on Linux, launch the app with
   * `--force-renderer-accessibility`.
   */
  enableWebAccessibility(options?: WebAccessibilityOptions): Promise<void>;

  /**
   * Get an `Element` handle for the application root.
   *
   * Useful for invoking Element-level methods (`children()`, `parent()`,
   * etc.) without going through a locator. Synchronous — the App already
   * holds the application's accessibility data.
   */
  asElement(): Element;

  /**
   * Read the subtree into a bounded capture: every node read, pre-order,
   * with which limits cut it. Read breadth-first, so when `maxNodes` cuts,
   * the top of the tree is complete. `detail` adds `'text'`,
   * `'formatting'` (text plus its attribute runs, at most `maxRuns` in
   * total) and/or `'relations'`. `timeout` (ms) resolves with what was
   * read when it runs out, with `truncated.byTime`; calling `cancel()` on
   * the `cancel` token does the same, with `truncated.byCancel`.
   */
  capture(options?: CaptureOptions | null): Promise<Capture>;

  /**
   * Capture this application's accessibility tree as a recursive snapshot,
   * rooted at the application element.
   *
   * `maxDepth` limits traversal depth: `0` = only the application node,
   * `1` = application + direct children (typically windows), and so on.
   * Omit for the full subtree.
   */
  tree(maxDepth?: number | null): Promise<TreeNode>;

  /**
   * Render this application's accessibility tree as an indented string.
   *
   * Returns the string without printing it. The primary inspection helper
   * — call `console.log(await app.dump())` to discover the role and name
   * of every element in the app before writing selectors.
   *
   * For the same output from the shell, use `xa11y tree --app NAME`.
   */
  dump(maxDepth?: number | null): Promise<string>;

  /**
   * Subscribe to accessibility events from this application.
   *
   * Returns an `EventEmitter`-based `Subscription`. Use `.on()` /
   * `.once()` to attach handlers and `.close()` to stop delivery.
   *
   * @example
   * ```ts
   * const sub = await app.subscribe({ signal: ctrl.signal });
   * sub.on('focusChanged', (ev) => console.log(ev.target?.name));
   * ```
   */
  subscribe(opts?: SubscribeOptions): Promise<Subscription>;

  /**
   * Wait for a single accessibility event from this application.
   *
   * Creates a temporary subscription, waits for a matching event, then
   * closes it. For multiple waits, use `.subscribe()` directly.
   *
   * @example
   * ```ts
   * const [opened] = await Promise.all([
   *   app.waitForEvent('windowOpened'),
   *   app.locator('button[name="Settings"]').press(),
   * ]);
   * ```
   */
  waitForEvent(
    type: EventTypeName | 'event',
    opts?: WaitForEventOptions,
  ): Promise<Event>;
}

// ── ShellSurface (full declaration; shadows the native class) ─────────────
//
// The native ShellSurface class is generated from Rust (native.d.ts). The JS
// wrapper in index.js extends it and overrides the static factories so their
// rejections carry typed errors. As with `App`, this declaration — not the
// native one — is what consumers see, so every member lives here.

export declare class ShellSurface {
  /**
   * List the OS shell surfaces currently on screen.
   *
   * The listing is live: `flyout` surfaces appear only while they are open,
   * and enumerating never opens, closes, or presses anything. A platform with
   * no surface of a given kind simply returns none.
   */
  static list(): Promise<ShellSurface[]>;

  /**
   * Wait for **exactly one** surface of `kind`.
   *
   * Polls until the surface exists or `options.timeout` (ms) elapses; see
   * {@link App.byName} for the default-timeout behaviour. An unknown kind
   * rejects with `InvalidActionDataError` before any accessibility call.
   *
   * Rejects with `SelectorNotMatchedError` both when no surface of `kind` is
   * present and when **several** are — ambiguity is refused rather than
   * first-matched, and the error's `candidates` name the surfaces that were
   * found so the caller can disambiguate with {@link ShellSurface.list} and a
   * pid.
   *
   * @example
   * ```ts
   * const taskbar = await ShellSurface.byKind('taskbar', { timeout: 0 });
   * await taskbar.locator("button[name='Show Hidden Icons']").press();
   * const flyout = await ShellSurface.byKind('flyout', { timeout: 3000 });
   * ```
   */
  static byKind(
    kind: ShellSurfaceKindName,
    options?: ShellSurfaceLookupOptions,
  ): Promise<ShellSurface>;

  /** What this surface is (e.g. `'taskbar'`, `'status_items'`). */
  get kind(): ShellSurfaceKindName;

  /**
   * Human-readable name: the owning app for per-app surfaces (`'Safari'` menu
   * bar, `'Arq'` status items), the platform's own name otherwise
   * (`'Taskbar'`, `'Dock'`). Falls back to the kind's spelling when the
   * platform vends no name for the root.
   */
  get name(): string;

  /**
   * Owning process where the platform reports one honestly, else `null`.
   *
   * On macOS this is the true owner. On Windows it is the *host*
   * (explorer.exe / ShellHost.exe) because UIA carries no per-icon owner —
   * reported as the host, never faked. On Linux it is the panel process.
   */
  get pid(): number | null;

  /** Create a `Locator` scoped to this surface's accessibility tree. */
  locator(selector: string): Locator;

  /** Get direct children of the surface root. */
  children(): Promise<Element[]>;

  /**
   * Get an `Element` handle for the surface root.
   *
   * Useful for invoking Element-level methods (`children()`, `parent()`,
   * etc.) without going through a locator. Synchronous — the surface already
   * holds the root's accessibility data.
   */
  asElement(): Element;

  /**
   * Read the subtree into a bounded capture: every node read, pre-order,
   * with which limits cut it. Read breadth-first, so when `maxNodes` cuts,
   * the top of the tree is complete. `detail` adds `'text'`,
   * `'formatting'` (text plus its attribute runs, at most `maxRuns` in
   * total) and/or `'relations'`. `timeout` (ms) resolves with what was
   * read when it runs out, with `truncated.byTime`; calling `cancel()` on
   * the `cancel` token does the same, with `truncated.byCancel`.
   */
  capture(options?: CaptureOptions | null): Promise<Capture>;

  /**
   * Capture this surface's accessibility tree as a recursive snapshot, rooted
   * at the surface element.
   *
   * `maxDepth` limits traversal depth: `0` = only the surface node, `1` =
   * surface + direct children, and so on. Omit for the full subtree.
   */
  tree(maxDepth?: number | null): Promise<TreeNode>;

  /**
   * Render this surface's accessibility tree as an indented string.
   *
   * Returns the string without printing it. For the same output from the
   * shell, use `xa11y tree --shell KIND`.
   */
  dump(maxDepth?: number | null): Promise<string>;
}

// ── Screenshot ────────────────────────────────────────────────────────────

export interface ScreenshotOptions {
  /** Capture the pixels under this element's current bounds. */
  element?: Element;
  /**
   * Desktop rectangle with finite, possibly fractional coordinates and
   * positive dimensions. Edges round inward on the native pixel grid.
   * An empty or out-of-range result raises `InvalidActionDataError`.
   * Read `shot.effectiveRegion` for the desktop bounds actually captured.
   */
  region?: Rect;
  /**
   * Draw a numbered box over every element each locator matches, and fill in
   * `legend` / `omitted` / `truncated` on the result.
   *
   * Each entry is one group, with its own colour and tag letter, and must be
   * scoped to an application — `app.locator('button')`. An entry that is
   * neither a `Locator` nor a string throws `InvalidActionDataError`.
   *
   * A rootless group throws `InvalidSelectorError`. A bare string builds one,
   * exactly as {@link locator} does, and a rootless search runs once per
   * application and concatenates — so each entry's `<selector>:nth(n)` would
   * count within one application while the legend counts across all of them,
   * and the entry would name a different element than the box it labels.
   */
  annotate?: Array<Locator | string>;
}

/**
 * Capture pixels from the screen.
 *
 * With no arguments, captures the full primary display. Pass `element` to
 * capture an element's bounds, or `region` to capture an explicit rectangle.
 * Passing both throws `InvalidActionDataError`. See {@link ScreenshotOptions.region}
 * for pixel alignment.
 *
 * @example
 * ```ts
 * const full = await screenshot();
 * const region = await screenshot({ region: { x: 0, y: 0, width: 100, height: 100 } });
 * const el = await screenshot({ element: await locator('button').element() });
 *
 * // Annotated: boxes over every button in one application, plus a legend
 * // that maps each tag back to a selector. The group is scoped to `app`
 * // because a rootless one throws `InvalidSelectorError`.
 * const app = await App.byName('Calculator');
 * const shot = await screenshot({ annotate: [app.locator('button')] });
 * for (const entry of shot.legend) console.log(entry.tag, entry.selector);
 * ```
 */
export declare function screenshot(options?: ScreenshotOptions): Promise<Screenshot>;

/**
 * Set the process-wide default timeout, in milliseconds:
 * `setDefaultTimeout({ timeout: 30000 })`.
 *
 * Becomes the default for every auto-waiting action method, `wait*` call,
 * and app lookup (`App.byName` / `App.byPid` / `App.find`) that doesn't
 * pass an explicit timeout. An explicit per-call timeout always wins. Takes
 * precedence over the `XA11Y_DEFAULT_TIMEOUT` environment variable
 * (seconds, read once on first use, shared with the other bindings).
 *
 * Pass `{ timeout: 0 }` for "single attempt, no polling" semantics. A bare
 * number (this used to take seconds), a missing `timeout`, or one that is
 * not a non-negative whole number of milliseconds throws
 * `InvalidActionDataError`.
 */
export declare function setDefaultTimeout(options: DefaultTimeout): void;

/**
 * Get the effective process-wide default timeout as `{ timeout: ms }`, the
 * shape {@link setDefaultTimeout} takes.
 *
 * Resolution order: the {@link setDefaultTimeout} value, else the
 * `XA11Y_DEFAULT_TIMEOUT` environment variable, else the built-in 5000 ms.
 */
export declare function getDefaultTimeout(): DefaultTimeout;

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
 */
export declare function setProtectedContentReads(enabled: boolean): void;

/**
 * Whether xa11y may read protected content: `true` unless
 * `setProtectedContentReads(false)` or the `XA11Y_PROTECTED_CONTENT_READS`
 * environment variable (`0` or `false`, read once) turns the reads off.
 */
export declare function getProtectedContentReads(): boolean;

// ── JS-only: typed error hierarchy ─────────────────────────────────────────

/** Base class for all xa11y errors. */
export class XA11yError extends Error {
  /**
   * Whether the failed action may already have taken effect. Always set on
   * errors xa11y throws.
   *
   * `'not_delivered'`: the failure happened before the action was
   * dispatched (selector not matched, action not supported, element stale, an
   * auto-wait that timed out), so a retry is safe. `'unknown'`: the action
   * was dispatched or may have been (a D-Bus `NoReply`, an AX
   * `CannotComplete`, a UIA timeout, any platform error), so a retry can
   * apply it twice.
   */
  delivery: DeliveryName;
  /**
   * The `XA11Y_*` code of the Rust error variant, for example
   * `'XA11Y_NO_ELEMENT_BOUNDS'`. It tells apart the variants that share a
   * class. Set on every error from the native layer.
   */
  code?: string;
}

/** Accessibility permissions have not been granted. */
export class PermissionDeniedError extends XA11yError {}

/**
 * The target app advertises an accessibility tree but it is empty.
 *
 * Raised on Linux when a Chromium/Electron app is launched without
 * `--force-renderer-accessibility`, so the renderer accessibility bridge
 * never populates the window's subtree. In a bare session with no settings
 * daemon (CI, Xvfb, a container) the app needs both the flag and
 * `ACCESSIBILITY_ENABLED=1` in its environment.
 */
export class AccessibilityNotEnabledError extends XA11yError {}

/** Geometry checked before refusing an off-display pointer target. */
export interface PointerTargetDiagnosis {
  /** Requested point in the public desktop coordinate space. */
  point: { x: number; y: number };
  elementBounds: Rect | null;
  anchor: AnchorName | { offset: { dx: number; dy: number } } | null;
  /** Point after the backend's coordinate conversion. */
  checkedPoint: { x: number; y: number };
  coordinateSpace: string;
  /** At most 32 regions; validation checks every region before truncating. */
  displays: Rect[];
  omittedDisplays: number;
  /**
   * Where the displays came from, when the backend records it (Linux: RandR
   * monitors, the X11 root window on a server without RandR 1.5, the Wayland
   * compositor's outputs, or the `XA11Y_SCREEN_WIDTH` / `XA11Y_SCREEN_HEIGHT`
   * override); `null` on macOS and Windows.
   */
  displaySource: string | null;
}

/**
 * No element matched the selector (also used for stale elements).
 *
 * Carries a structured diagnosis so the failure is understandable without
 * re-running it under manual tree dumps. Every field is always present
 * (`null` / `[]` when not applicable); the same content is rendered into
 * the message.
 */
export class SelectorNotMatchedError extends XA11yError {
  /** The selector that failed to match. */
  selector: string | null;
  /** What the operation was waiting for / trying to find, if known. */
  condition: string | null;
  /** What the failing operation last observed. */
  lastObserved: string | null;
  /** Always `null` for this class (parity with {@link TimeoutError}). */
  hiddenReason: HiddenReasonName | null;
  /** Always `null` for this class (parity with {@link TimeoutError}). */
  autoScroll: AutoScrollOutcomeName | null;
  /** Always `null` for this class (parity with {@link TimeoutError}). */
  pending: string | null;
  /**
   * Always `null` for this class: an off-display pointer target rejects with
   * {@link InvalidActionDataError}, whose `pointerTarget` carries the geometry.
   */
  pointerTarget: PointerTargetDiagnosis | null;
  /** Bounded near-miss candidates (e.g. same-role elements). */
  candidates: string[];
  /** Bounded rendering of the search scope (tree dump or app list). */
  scope: string | null;
  /** Always `null` for this class (parity with {@link TimeoutError}). */
  elapsedMs: number | null;
}

/** Why an element is stale (`ElementStaleError.reason`). */
export type StaleReasonName =
  | 'removed'
  | 'process_exited'
  | 'process_restarted'
  | 'identity_changed'
  | 'evicted';

/**
 * The element no longer names a live node, so nothing was done to it.
 *
 * A subclass of {@link SelectorNotMatchedError}, so existing handlers keep
 * catching it. xa11y never re-matches a stale element by name: re-resolve with
 * a locator to act on whatever is there now.
 */
export class ElementStaleError extends SelectorNotMatchedError {
  /** Why the element is stale. */
  reason: StaleReasonName | null;
  /** What was captured: `role "name"`, or the handle when that is all the provider still has. */
  element: string | null;
}

/** The requested action is not supported on the target element. */
export class ActionNotSupportedError extends XA11yError {}

/**
 * This platform or session cannot do the operation at all, whatever the
 * element: no capture backend, a text unit the toolkit has no boundaries for,
 * a window verb the desktop has no API for. A subclass of
 * {@link ActionNotSupportedError}, so existing handlers keep catching it.
 */
export class UnsupportedError extends ActionNotSupportedError {}

/**
 * An operation exceeded its timeout.
 *
 * Carries a structured diagnosis: what the wait was for (`condition` +
 * `selector`), what it last observed, and — when the selector never
 * matched — bounded scope context (`candidates` + `scope`). Every field is
 * always present (`null` / `[]` when not applicable); the same content is
 * rendered into the message.
 */
export class TimeoutError extends XA11yError {
  /** Wall-clock milliseconds the operation waited before giving up. */
  elapsedMs: number | null;
  /** What the wait was for: `'visible'`, `'attached'`, `'press target actionable (visible && enabled)'`, ... */
  condition: string | null;
  /** The selector being resolved, when the wait had one. */
  selector: string | null;
  /** The last poll's observation (matched-with-states vs never matched). */
  lastObserved: string | null;
  /**
   * Why the last observed element was not visible, when it matched but read
   * `visible: false`: `'scrolled_out'` (scroll it into view first),
   * `'window_minimized'` (restore its window), `'not_showing'` or
   * `'unknown'`. `null` when nothing hidden was observed.
   */
  hiddenReason: HiddenReasonName | null;
  /**
   * What the action's auto-scroll came to, when its target was enabled and
   * `hiddenReason` was `'scrolled_out'`: `'refused'` (the element has no
   * semantic scroll; it was asked once), `'no_effect'` (the platform
   * accepted the call, and the next check still read the element not
   * visible, scrolled out or hidden otherwise) or `'revealed'` (the next
   * check read it visible, and something else, such as `enabled: false`,
   * kept the wait going). It describes the first check after the latest
   * accepted scroll, so `'revealed'` with `hiddenReason: 'scrolled_out'`
   * means the element came into view and later scrolled back out. `null`
   * when the wait never tried to scroll.
   */
  autoScroll: AutoScrollOutcomeName | null;
  /**
   * The platform call still running when the deadline passed, such as
   * `'GetChildren on button "OK"'`. The timeout bounds the reads it makes,
   * so a hung application ends the wait on time and this names the call it
   * hung in. `null` when every read returned and the wait ran out.
   */
  pending: string | null;
  pointerTarget: PointerTargetDiagnosis | null;
  /** Bounded near-miss candidates; collected only when the selector never matched. */
  candidates: string[];
  /** Bounded rendering of the search scope; collected only when the selector never matched. */
  scope: string | null;
}

/** The selector string has invalid syntax. */
export class InvalidSelectorError extends XA11yError {}

/**
 * The data passed to an action method was rejected (e.g. out-of-range slider
 * value, or a pointer target that is not on any display).
 */
export class InvalidActionDataError extends XA11yError {
  /**
   * Geometry of an off-display pointer target: the requested point, the
   * checked point and coordinate space, the displays checked, and any element
   * bounds and anchor. `null` for every other invalid argument.
   */
  pointerTarget: PointerTargetDiagnosis | null;
}

/**
 * A text range is out of bounds, reversed, or splits a surrogate pair.
 *
 * Offsets are UTF-16 code units. A subclass of {@link InvalidActionDataError}
 * (as in Python), so existing checks for that class still catch it. The
 * fields are always present on errors xa11y throws.
 */
export class InvalidTextRangeError extends InvalidActionDataError {
  /** Start of the rejected range. */
  start: number | null;
  /** End of the rejected range. */
  end: number | null;
  /**
   * The text's current length, when the check knew it — so a range made
   * stale by an edit says how long the text is now. `null` otherwise.
   */
  length: number | null;
}

/** Process-wide configuration is invalid, such as `XA11Y_DEFAULT_TIMEOUT`. */
export class InvalidConfigError extends InvalidActionDataError {}

/** The element has no bounds, so no screen point can be computed for it. */
export class NoElementBoundsError extends InvalidActionDataError {}

/** An OS-level accessibility error occurred. */
export class PlatformError extends XA11yError {}
