# TUI render cache (#172)

Goal: frame cost independent of log length, so the spinner, keys and wheel stay cheap.

## Approach

1. Benchmark first: an `#[ignore]` test renders a long synthetic log into a `TestBackend`
   at a fixed size, timing N spinner frames and a PgUp/PgDn sequence. Record before/after in
   debug and release.
2. `RowCache` (tui/render.rs): per log entry, its rendered `Line`s and wrapped row count at
   one width. Cleared when the width or `expanded` changes; an entry slot is invalidated
   when the entry changes in place (a ToolResult filling its ToolCall), the whole cache when
   the log is cleared (reattach), and the front drained with a panel's cap. Pending tool
   calls animate the spinner, so they are re-rendered every frame (few, at the tail).
3. Render only the entries overlapping the viewport, with a small in-entry scroll offset.
   Wrapping is per `Line`, so per-entry row counts sum to the old full-paragraph count and
   the slice renders identically. Total rows come from the cache, so main-log and panel
   scroll widen to `usize` (the old `as u16` wrapped past 65,535 rows).
4. Same cache for the focused panel.
5. Batch ready input events before one redraw, via `futures::poll!` on the `EventStream`
   (registers the task's real waker; `now_or_never` would park crossterm's wake thread on
   a no-op waker and stall input). Stop draining on a mode transition, quit or editor
   request.

Spinner ticks become cheap as a consequence of 2-3: only the visible slice is rebuilt.

## Risks

- A log mutation that skips invalidation renders stale. Mutation sites: `App::push`,
  ToolResult fill (event.rs), `enter_foreground`'s clear, panel extend/drain.
- Splash lines depend on session info, so they stay uncached (small).
