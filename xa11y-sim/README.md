# xa11y-sim

Estimates what an xa11y query costs on Linux, macOS and Windows, for a given
tree and selector, without a desktop. It exists to compare query strategies
before writing them in a provider.

```bash
cargo run --release -p xa11y-sim -- suite                    # the desktop performance queries
cargo run --release -p xa11y-sim -- run --op first --query 'button[name="Item 900"]' --tree wide:2000
cargo run --release -p xa11y-sim -- run --op tree --tree dump.json --platform macos --calls
cargo run --release -p xa11y-sim -- validate                 # against recorded CI runs
cargo run --release -p xa11y-sim -- help
```

`--tree` takes a built-in shape or a JSON dump of nested
`{role, name, value, children}`, the shape `tree()` returns. The command exits
1 if a strategy returns a different answer from core's reference resolver.

## What is real and what is modelled

| | |
|---|---|
| `plan_query`, `Descendant`, selector parsing, matching, result order | The production code in `xa11y-core` |
| Each provider's traversal, caching and parallelism | A port (`linux.rs`, `macos.rs`, `windows.rs`) |
| Native calls | A cost: service time in the app, plus latency |
| Time | A virtual clock with N client workers and one app thread |

The app's single accessibility thread is what makes this more than a call
counter: calls overlap in flight and queue at the app, so extra client
parallelism stops helping where it stops helping in reality.

Everything platform-specific is a port, so **the simulator cannot find a bug in
a provider, or notice that a provider changed**. The recorded call counts are
the check on that, and they need re-recording when a provider's reads change.

## How far to trust it

Costs are in `profiles.json`. Each strategy prints its basis:

- `calibrated`: production's own path, compared with recorded times and calls.
- `derived`: new control flow over calls with calibrated costs.
- `measured`: relies on a native call timed locally, on Chromium only.
- `extrapolated`: fitted to published timings of 79- to 139-node trees.
- `assumed`: relies on a native call nobody has timed.

Fidelity on the 4,350-node Electron tree, after scaling each run by one
machine-speed factor:

| | Call counts | Fitted run | Held-out run |
|---|---|---|---|
| Linux | within 3% above 100 calls | within 20% | within 20% |
| macOS | within 0.2% above 100 calls | within 21%, full capture +49% | within 38%, full capture +46% |
| Windows | not recorded | none | none |

The early hit, which takes 5 ms, is off by up to 57% on macOS.

Two results are the best evidence that it predicts changes and not only the
paths it was fitted to. Both use a third machine and Chromium 1243, with
production xa11y built as is and with the 60 ms read-ahead cap in
`collection.rs` raised to 5 s. The profile was rescaled for that machine.

| Query | Now, measured | Now, simulated | Uncapped, measured | Uncapped, simulated |
|---|---|---|---|---|
| count, name substring | 602–624 ms | 507 ms | 258–316 ms | 259 ms |
| count, role only | 519–570 ms | 470 ms | 195–236 ms | 222 ms |
| `[name] button`, first | 781–829 ms | 743 ms | 303–304 ms | 330 ms |

The Linux service time (`call`) comes from this experiment, because recordings
of production alone cannot separate it from latency. An earlier value fitted to
recordings predicted a 1.1x gain where the measured one was 2.0–2.7x. **Confirm
a promising estimate with a real benchmark before relying on its size.**

Known gaps:

- Windows has no large-tree measurements and no call counts. Its large-tree
  numbers extend small-tree costs in a straight line. Use them to rank, at most.
- macOS serial paths are priced too high. Worker count, latency and service
  time are not separated there.
- `Collection` costs come from Chromium. GTK 4 and AccessKit do not have the
  interface.
- Not modelled: retries, stale nodes, a tree that changes mid-query, slow or
  hung apps, and unions of compound selectors.

`calibrate` refits the Linux and macOS costs to `recorded/fit.json`.
`recorded/holdout.json` is never fitted.

## Simulator or mock?

They answer different questions, and this is only the first.

- **Simulator (this crate).** Which strategy is worth building, on what tree
  shapes, on platforms you do not have. A strategy takes tens of lines and runs
  in milliseconds, with the same result every time.
- **Mock.** Whether the provider you then wrote is correct. The D-Bus peer
  tests in `xa11y-linux` already do this over the real wire. A mock server
  measures its own scheduling, so its timings say little about Chromium, and
  macOS and Windows have no wire to stand one up on.

The gap between them is the port. If simulator use grows, the next step is a
narrow native-reads trait in each provider (`Reads` in `walk.rs` is a sketch
of it), so that the production traversal itself runs on the virtual clock.
The obstacle is rayon: the traversals block OS threads, so they would need an
executor the simulator can drive.
