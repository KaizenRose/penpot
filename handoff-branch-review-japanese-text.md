# Handoff — Japanese Text: Full Branch Review

> The feature work on `poc-japanese-text` is **complete**: every phase
> (0–5) item is closed, including the last one (TCY `digits <n>`). This
> session's job is the PoC→production step: review the whole branch as
> if preparing the PR against `develop`. Nothing here is about adding
> features.

## Branch state (as of 2026-07-10)

- Branch `poc-japanese-text`, ~35 commits ahead of `origin/develop`
  (which is itself merged into the branch at least twice).
- True branch-only diff (`git diff origin/develop...HEAD`): **82 files,
  +12361 / −220** — all Japanese-text scoped. Biggest pieces:
  `render-wasm/src/shapes/text_vertical.rs` (+5065, the whole vertical
  pipeline), `kinsoku.rs` (+460), `gpos_vpal.rs` (+274), `text.rs`
  (+432), sidebar `menus/text.cljs` (+310), `svg_text.cljs` (+222).
- Everything is behind the `text-vertical/v1` feature flag on the
  frontend side; renderer code paths activate only for
  `writing-mode: vertical-rl` content.
- Verification baseline at HEAD (`a5024d0d9f`): render-wasm **164
  tests**, frontend CLJS **424 tests / 1628 assertions**, fmt + clippy +
  cljfmt + clj-kondo + msgfmt + prettier clean, full live showcase
  (items 1–22) smoke-tested with no workspace crash.

## Known pre-PR cleanup (mechanical, do first)

1. **Tracked handoff files.** 19 `handoff-phase*-japanese-text.md` files
   are committed on the branch (they predate the decision to keep
   handoffs untracked; the newest ones — 5b and this file — are
   untracked). Remove them from the tree in a cleanup commit (keep them
   on disk; they're the session log).
2. **Commit history.** 20 of the branch's own commits have
   non-conforming messages ("phase 4", "phase4", "ruby text", "phase
   1"…), all in the early half; the later half follows
   `mem:workflow/creating-commits`. Decide with the user: interactive
   history rewrite is not available in this environment, so either a
   scripted `git rebase --onto` plan, a squash-merge PR (message
   quality then only matters for the PR body), or leave as-is. Note the
   branch contains merge commits from develop — a rebase must deal with
   them.
3. `frontend/src/app/render_wasm/api/shared.js` is **gitignored** and
   build-generated; confirm no stale copy is committed anywhere.

## Review focus areas (ranked by risk)

1. **`text_vertical.rs` (~5k lines).** The heart. Contracts worth
   re-verifying while reading:
   - Cell/FlowItem/scripts/trailing_spacings are parallel per-cell
     sequences — every push site must push all of them.
   - Aki sheds are unconditional except: the closing→opening pairwise
     rule, cells already ≤ half-width (this guard is what prevents
     vpal double-compression), and vpal-covered glyphs keeping the
     font's own placement.
   - Composites (TCY/warichu) are built only through
     `try_push_tcy_composite` / the warichu block; all cell offsets are
     `piece_base`-relative.
   - Ruby never moves base cells after forced spreading; RubyCell
     carries both glyph and UTF-16 ranges (keep them in sync).
2. **Span binary protocol.** `RawTextSpan` is 76 bytes before fill
   data, 3 explicit padding bytes; byte 5 = text-combine-upright
   (0–4 now), byte 8 = font-features. `raw_struct_sizes_match_cljs_writer`
   and the CLJS byte-level tests in
   `frontend/test/frontend_tests/render_wasm/texts_test.cljs` guard it.
   Check the CLJS writer (`api/texts.cljs write-spans`) against the Rust
   struct field by field once, end to end.
3. **Position-data contract.** `direction`: 0/1 horizontal rtl/ltr, 2
   vertical strip, 3 vertical ruby strip (offsets index the span's
   *ruby* string, UTF-16). Consumers: `calculate-position-data` /
   `ruby-strip-entry` in `api.cljs`, static SVG `svg_text.cljs`, legacy
   export. Anything new consuming position-data must branch on 3.
4. **Cross-surface value tables.** The same string enums live in five
   places each (common attr values, plugin regex + d.ts, sidebar
   options, CLJS→wasm serializer via generated `shared.js`, CSS export
   mapping). Spot-check each enum end to end:
   `text-combine-upright` (`none|all|digits|digits2|digits3` — CSS
   export maps digits→`digits 4`, digits2→`digits 2`, digits3→`digits
   3`), `font-features` (`none|palt|vpal`), `warichu`, `text-emphasis`,
   `text-orientation`, `ruby`.
   Regex gotcha found this session: JS alternation is leftmost-first,
   so longer alternatives must come first (`digits2|digits3|digits`).
5. **`select*` options contract.** The DS select matches and reports
   options by `:id` — the id must BE the persisted value. This session
   fixed the font-features and digit-count selects; grep the branch's
   UI additions for any other `select*`/option list with suffixed ids.
6. **GPOS/vmtx parsers** (`gpos_vpal.rs`, `VerticalMetrics`): bounds
   handling on malformed fonts (both are `Option`-returning and clamp,
   but a fuzz-minded read is cheap insurance).
7. **Editor v2/v3 interop**: caret/selection mapping
   (`caret_from_point`, `caret_rect`, `range_rects`) vs composites;
   kinsoku WORD JOINER OffsetMap in horizontal text.
8. **Exports**: browser/foreignObject CSS emulation vs static SVG vs
   canvas visual parity — the showcase file is the test bed.

## Deliberate decisions to not "fix" during review

- Horizontal ruby is draw-only (no line-height reservation): matches
  browsers under explicit line-height. By design.
- `vpal` is intentionally absent from the HarfBuzz feature vector;
  vertical layout applies parsed GPOS deltas itself (SkShaper shapes on
  a horizontal line, where vpal's y-deltas corrupt composite offsets).
- Oikomi (push-in) is deliberately not implemented (unconditional sheds
  leave no compressible aki; burasage covers overflow).
- Legacy `"digits"` keeps max 4 (not the CSS default 2) for
  compatibility with content authored during the PoC.
- Ruby glyph distribution across columns is proportional
  (`split_counts_by_extent`), not cluster-exact — acceptable, documented.

## Practical recipes

- **Rust**: `docker exec penpot-devenv-ws0-main bash -lc "cd
  /home/penpot/penpot/render-wasm && ./test"` (also `cargo fmt --check`,
  `./lint`). Host-side `cargo test` fails on skia-bindings; always use
  the container.
- **Wasm rebuild**: `... && ./build"` (~4 min; regenerates
  `shared.js`), then the page needs a **manual refresh**, and auto-sized
  text needs a `characters` touch before stored bounds refresh.
- **Frontend tests**: `docker exec -e CI=true penpot-devenv-ws0-main
  bash -lc "cd /home/penpot/penpot/frontend && CI=true pnpm install &&
  CI=true pnpm run test:quiet"`. `cljfmt`/`clj-kondo` at
  `/opt/utils/bin/` in the container; `msgfmt` on the host.
- **Live smoke**: file "Japo text" (Drafts), one page, showcase items
  1–22 at y=150/190, x=1400..7900 step 300. MCP plugin tab suspends
  when unfocused — select the tab via Playwright (`browser_tabs`) to
  wake it; `cljs_repl` nREPL was dead this session, use Playwright
  `browser_evaluate` on the main frame instead. Crash check:
  `(some? (:exception @app.main.store/state))` → must be false.
- `/code-review` at high effort on the working diff, and consider
  `/code-review ultra` for the multi-agent cloud pass — it is
  user-triggered, so ask the user to run it if wanted.

## Suggested review session shape

1. Mechanical cleanup (tracked handoffs, history decision with user).
2. Self-review the three-dot diff module by module (render-wasm →
   common/frontend data → UI → plugin API → exports), logging findings.
3. Fix what the review surfaces; re-run the full verification baseline.
4. Rebase onto current `origin/develop` (or plan the squash), re-run
   tests once more post-rebase.
5. Draft the PR body per `mem:workflow/creating-prs` (feature-flag
   rollout note, protocol changes, i18n additions, test coverage
   summary).
