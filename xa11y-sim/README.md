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

`current` is what the providers do now, on Linux for Chromium. `v0.17` is what
they did before the first simulated changes, and the other strategies each
change one thing about it. Each file in `recorded/` names the strategy that
models it.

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

- `calibrated`: compared with recorded times and calls.
- `derived`: new control flow over calls with calibrated costs.
- `measured`: relies on a native call timed locally, on Chromium only.
- `extrapolated`: fitted to published timings of 79- to 139-node trees.
- `assumed`: relies on a native call nobody has timed.

Fidelity of `v0.17` on the 4,350-node Electron tree, after scaling each run by
one machine-speed factor:

| | Call counts | Fitted run | Held-out run |
|---|---|---|---|
| Linux | within 3% above 100 calls | within 20% | within 20% |
| macOS | within 0.2% above 100 calls | within 21%, full capture +49% | within 38%, full capture +46% |

Fidelity of `current` and of Windows, scaled the same way. The Windows costs
were set by hand from an earlier run, whose baseline is the last row. The row
above it is a later run after `tree()` and first-match lookups had changed, so
it shows a prediction.
Linux and macOS costs were not refitted.

| | Call counts | Times |
|---|---|---|
| Linux | within 3% above 100 calls | within 20% |
| macOS | within 11% above 100 calls | within 35%, 32-node capture +54% |
| Windows Chromium | within 5 calls | within 21%, early lookup -36%, 32-node capture -28% |
| Windows Chromium, before | within 2 calls | within 27% |

A lookup that takes under 10 ms can be off by 66%: costs that do not grow with
the tree are not modelled.

It was also used to predict changes. Both comparisons below are on Linux, on a
third machine with Chromium 1243. In the first, 0.17 was built as is and with
the 60 ms read-ahead cap in `collection.rs` raised to 5 s. The profile was
rescaled for that machine.

| Query | 0.17, measured | 0.17, simulated | Uncapped, measured | Uncapped, simulated |
|---|---|---|---|---|
| count, name substring | 602–624 ms | 507 ms | 258–316 ms | 259 ms |
| count, role only | 519–570 ms | 470 ms | 195–236 ms | 222 ms |
| `[name] button`, first | 781–829 ms | 743 ms | 303–304 ms | 330 ms |

The second is every change that followed from it, `v0.17` against `current`:

| Operation | Measured | | Simulated |
|---|---|---|---|
| first match, late | 707 → 142 ms | 5.0x | 6.6x |
| miss | 699 → 454 ms | 1.5x | 2.0x |
| count, name substring | 661 → 239 ms | 2.8x | 2.0x |
| `[name] button`, first | 885 → 308 ms | 2.9x | 2.1x |
| union, all | 1,279 → 649 ms | 2.0x | 2.4x |
| `tree()` | 3,555 → 934 ms | 3.8x | 7.1x |
| capture, 32 nodes | 26 → 22 ms | 1.2x | 3.8x |
| capture, all | 6,190 → 2,299 ms | 2.7x | 4.6x |

Every change it favoured was an improvement, but the sizes were off. The model
is too optimistic about `tree()` and full captures by about twofold, and about a
small capture by threefold.

The Linux service time (`call`) comes from this experiment, because recordings
of production alone cannot separate it from latency. An earlier value fitted to
recordings predicted a 1.1x gain where the measured one was 2.0–2.7x. **Confirm
a promising estimate with a real benchmark before relying on its size.**

Known gaps:

- Qt and WPF on Windows have no large-tree measurements and no call counts.
  Their large-tree numbers extend small-tree costs in a straight line. Use them
  to rank, at most.
- macOS serial paths are priced too high. Worker count, latency and service
  time are not separated there.
- `Collection` costs come from Chromium. GTK 4 and AccessKit do not have the
  interface.
- An `:nth` past the first segment (`list > row:nth(3) > button`) is priced as
  native narrowing. The providers now answer it with core's plain tree walk,
  which costs more.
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
