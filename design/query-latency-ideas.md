# Query latency on large trees: options

What could make queries on large trees faster, in rough order of value for
effort. Estimates are for the 4,350-node Electron tree in
`test-apps/electron/large-tree.html` on a hosted CI runner. Unless marked
*measured*, they come from [`xa11y-sim`](../xa11y-sim/README.md), whose limits
are listed there. Nothing here is implemented.

## Where the time goes

The app answers accessibility calls on one thread. On Linux a miss for
`button[name="…"]` makes 9,311 D-Bus calls in 480 ms: 4,348 `GetChildren`,
4,348 `GetRole`, 605 `Name`. So there are three levers:

1. **Overlap calls better.** With four blocking workers, each call costs about
   51 µs of wall time. The app needs about 21 µs to serve it.
2. **Make fewer calls.** Batch fields, and do not read what is discarded.
3. **Let the app filter.** Send the role to the app and read only what matches.

The current planner chooses between two strategies using fixed ranks, and most
of the available gain is in strategies it does not have. Better predictions
matter once it has more to choose from.

## Low-hanging fruit

| | Change | Affects | Now | Estimate |
|---|---|---|---|---|
| 1 | macOS: apply the node budget while capturing. A 32-node capture snapshots all 600 siblings. One batch per node also replaces three calls. | `capture:32` | 217 ms | 11 ms |
| 2 | Linux: let read-ahead continue past 60 ms while it is completing reads. | counts, descendants | 434 / 622 ms | 220 / 285 ms. *Measured locally: 2.0–2.7x* |
| 3 | macOS: put `AXChildren` in the batch `tree()` already sends. | `tree()` | 960 ms | 1.7x faster |
| 4 | macOS: the same single batch for full captures. | full capture | 1,705 ms | 1.7x faster |
| 5 | macOS: fetch name fields in the listing batch when the selector has a name and no role. | `[name="…"] button` | 699 ms | 1.5x faster |
| 6 | Linux: call `GetText(0, -1)` without `CharacterCount`. | `tree()` | 2,192 ms | 1.1x faster |
| 7 | Instrument Windows calls and add it to the large-tree benchmark. | — | — | Makes Windows work measurable |

Notes:

- **2** needs its original purpose kept: the cap bounds speculative work when an
  object is slow. Stop when no read has completed for a few milliseconds, or
  when latency rises, instead of at a fixed time. The 8,192-node limit stays.
- **6** has to keep the `characterCount == 0` behaviour of toolkits that answer
  `GetText` oddly on empty objects.

## Medium

| | Change | Affects | Now | Estimate |
|---|---|---|---|---|
| 8 | Linux: read `tree()` and captures through the pipeline, across parents. | `tree()` | 2,192 ms | 7x faster |
| | | full capture | 4,249 ms | 4.6x faster |
| | | `capture:32` | 56 ms | 3.8x faster |
| 9 | Linux: for `first` and `exists`, search about 64 nodes in order, then switch to read-ahead. | late hit, miss | 488 / 480 ms | 2x faster, early hits unchanged |
| 10 | macOS: snapshot matches concurrently. | 973 results | 824 ms | 1.3x faster |
| 11 | Windows: use projection and packets for compound selectors, which always take the full resolver today. | `[name="…"] button` | not recorded | 3–6x (extrapolated) |
| 12 | Windows Qt: do not jump to a whole-window packet after four child reads when the tree is large. | early hit | not recorded | 290 → 8 ms (extrapolated) |

**9 is the useful form of a reactive plan.** The provider learns mid-query that
the target is not near the start and changes strategy, keeping what it has read.
It needs no prediction, and the probe's reads are reused. The search must
consume the read-ahead in order and stop at the hit. If it waits for the whole
tree, as the simulated version does, a hit in the middle gets slower: 0.8x for
item 900 of a flat list of 2,000. 12 is the same rule on Windows. The packet's cost grows with the window, so the
switch should happen when the walk has spent about what a packet would cost.

**Better predictions.** Per-app statistics could feed `with_estimated_costs`:
node count, fan-out, matches per role, and service time and latency per call.
They hold no element data, so they do not break the rule against caching results
between queries. A wrong estimate costs time, never correctness. Pair them with
9, so that a bad guess is also cut short.

## Ambitious

**13. Linux role pushdown.** `Collection.GetMatches` has the app return only
nodes with the wanted roles. xa11y then reads their names and follows parent
links to prove each match is under the root.

- *Measured on Chromium*: 81–87 ms from an unoptimized Python client, against
  554–716 ms for production on the same machine, with the same results for an
  early hit, a late hit and a miss. In a comparison of the full tree the result
  was complete and in document order.
- Estimated on CI: miss 480 → 40 ms, substring count 434 → 95 ms, `[name="…"]
  button` 622 → 160 ms. An early hit gets slower (7 → 18 ms), so it belongs
  behind the probe in 9.
- **It needs a maintainer's decision.** `query-planner-study` found toolkits
  where `Collection` is incomplete: GTK 3 sockets omit descendants in other
  processes, and Qt returns extra ones past the depth limit. GTK 4 and AccessKit do not implement it. It
  would have to be enabled per toolkit, and an incomplete answer looks like "not
  found". That is close to what tenet 1 forbids.

**14. Windows condition pushdown.** `FindAllBuildCache` with a role and name
condition. The simulator says 1.5–3x over a packet for flat queries, but its
condition cost is a guess. Time it first (after 7).

**15. macOS search predicates.** `AXUIElementsForSearchPredicate` may do for web
content what 13 does on Linux. Not tried, and not modelled.

**16. UIA Remote Operations** (Windows 11) would run the walk inside the
provider's process. Large effort, with a second code path for Windows 10.

**17. An event-maintained mirror of the tree.** The largest possible gain for
polling waits, which re-resolve every 100 ms. It reverses the current policy of
no caching between queries, and toolkits drop events. A smaller step is to use
events only to wake a wait early; past attempts at shorter retries made things
slower.

## Ruled out for Chromium

- **`Cache.GetItems` on Linux**, proposed in `rich-accessibility.md`. Chromium
  does not implement it (`UnknownMethod`; its cache object exposes no
  interfaces), so it cannot help Electron. GTK 3 may still have it.
- **More worker threads.** They approach the same 21 µs floor as 2, 8 and 9,
  with a blocked thread per call.

## Suggested order

2 and 1 first: each is a contained change with a large effect. Then 8 and 9,
which reuse the pipeline from 2. Do 7 before any Windows work. Decide on 13 after
9, because it needs 9's probe and should be judged against the faster baseline.
