# Handoff — Japanese Text Support in Penpot

> Engineering handoff for improving Japanese text support. Not a marketing document.
> This is a multi-phase effort spanning well beyond a single week.

## How to use this document

You are the agent picking up this work. Read in this order:

1. **This section + "Context" + "Decisions taken"** — what we're building and the
   constraints already fixed.
2. **"Editor versions — the dual-mode constraint"** — the single most important
   structural fact for scoping. Misunderstand this and you build in the wrong place.
3. **"Required reading"** — project memories to load before touching code.
4. **"Current architecture" + "Implementation entry points"** — where the code is.
5. **"Implementation phases"** — what to build, in what order. Start at Phase 0.

The two hardest, most failure-prone facts to internalize early: (a) Skia has **no**
vertical writing-mode, so vertical layout is engine work *we* own (Phase 0 gates it);
(b) the **CLJS↔Rust binary protocol** is hand-maintained and silently corrupts data if
the two sides drift — see "Binary protocol coupling".

## Context

Penpot's text engine can render CJK glyphs (script detection + automatic Noto fallback
already exist), but it cannot produce designs that *feel* Japanese. The layout model
assumes horizontal, left-to-right Latin flow. There is no vertical writing, no ruby, no
tate-chu-yoko, no Japanese line-breaking (kinsoku), no vertical punctuation forms, and no
OpenType feature control. Layout and line-breaking are delegated to Skia's `textlayout`
(skparagraph), which has no vertical-writing API — so the hardest items require layout
work we own, not a Skia flag flip.

**Decisions taken:**
- Target the **WASM/Skia render path** only. The legacy *non-WASM* renderer
  (`fo_text`/`svg_text`) is out of scope — *except* the export pipeline, which still
  routes through a headless browser (see Export).
- **Support BOTH editor modes (v2 and v3).** Both drive WASM rendering, so most work is
  shared; only the editor-input layer is implemented twice. See "Editor versions".
- **MVP = vertical writing foundation**, gated behind a **feature flag**, preceded by
  low-risk horizontal-text wins (fallback + line-breaking) that ship independently.
- Initial target is **Japanese typography**, not full CJK parity for Chinese/Korean.
- `vertical-rl` is the MVP vertical mode; `vertical-lr` deferred unless product asks.
- Ruby starts **mono-ruby only**; group/jukugo ruby deferred.
- Tate-chu-yoko starts as **explicit formatting**, with optional conservative
  auto-detection (1–2 digit numeric runs) only after product approval.
- Advanced features stay behind the feature flag until viewport rendering, editing, and
  exports all agree.

## Required reading before implementing

Load these project memories in order (Serena `read_memory`):

1. `critical-info`
2. `frontend/core`
3. `common/core`
4. `common/text-subtleties`
5. `render-wasm/core`
6. `render-wasm/ffi-rendering-subtleties`
7. `exporter/core`
8. `frontend/ui-packages-text-editor-workflow`
9. `frontend/testing` and `frontend/cljs-repl`
10. `frontend/handling-crashes`, `tools/paren-repair`

Do **not** make file-model or WASM-ABI changes casually. Any shared text-model change
must cover schema validation, file migration, change records + undo/redo, copy/paste
serialization, import/export, plugins/codegen exposure, and derived `position-data`
regeneration. See "Data-model change checklist".

## Editor versions — the dual-mode constraint (read before scoping)

"v2" and "v3" are **not** old-vs-new render paths. They are two **editor-input layers
that both render through the same WASM/Skia pipeline.** The meaningful split is
**render vs. edit**, not v2 vs. v3.

- **v2 editor** (flag `text-editor/v2`) — the **current production** editor. It is
  `v2_editor.cljs` mounting the **`frontend/text-editor` JS package**
  (`@penpot/text-editor` — `TextEditor.js` DOM contenteditable editor;
  `dwt/create-editor` in `data/workspace/texts.cljs` is `editor.v2/create` from that
  package). It already drives WASM rendering (`wasm.api`, `v2-sync-wasm-text-layout`,
  `workspace-v2-editor-state`). It is *not* the legacy editor.
- **v3 editor** (flag `text-editor-wasm/v1`) — the **in-development WASM-native** input
  layer. The editor itself (caret, selection, editing state, blink, hit-testing) is
  implemented **in Rust**: `render-wasm/src/state/text_editor.rs`,
  `render/text_editor.rs`, `wasm/text_editor.rs`. The CLJS side is only a thin
  contenteditable event-capture layer (`v3_editor.cljs`, with its own IME `composing?`
  handling) plus the bridge `app.render-wasm.text-editor`. Expected to GA, but not yet
  the default.
- The actual legacy is the **non-WASM render path**: draft-js editor (`shapes/text/editor.cljs`)
  + `fo_text`/`svg_text`/`html_text` renderers — out of scope.

**Feature-flag coupling** (in `frontend/src/app/main/features.cljs`):
```clojure
;; The WASM renderer requires the v2 text editor (hard dependency).
(if (contains? features "render-wasm/v1")
  (conj features "text-editor/v2")
  (disj features "text-editor/v2" "text-editor-wasm/v1"))
```
**Production today = `render-wasm/v1` + `text-editor/v2`.** Enabling the WASM renderer
force-enables the v2 editor. v3 is the future native editor.

### The work splits cleanly

Both editors feed the same `set-shape-text-content` → `texts.cljs` serialization → Skia
layout/render → `position-data`. So:

**Shared WASM layer — implement ONCE, benefits v2 and v3 (~80% of effort):**
- Data-model attrs (`writing-mode`, `text-orientation`, ruby/TCY) in `common/`.
- Binary-protocol serialization (`texts.cljs` / `serializers.cljs` / `deserializers.cljs`).
- Rust layout + render + `position-data` (`text.rs`, `render/text.rs`, `wasm/text.rs`).
- CJK fallback, kinsoku line-breaking, vertical punctuation, OpenType features.
- Export (foreignObject capture + potrace, PDF, bitmap).

**Editor-input layer — implement TWICE (the only real dual-mode cost):**
- **v2:** the `frontend/text-editor` JS package (DOM caret/selection/IME) +
  `v2_editor.cljs` + `v2-sync-wasm-text-layout` / `workspace-v2-editor-state` in
  `data/workspace/texts.cljs`. This is DOM/CSS work in the JS package.
- **v3:** the Rust text editor (`render-wasm/src/{state,render,wasm}/text_editor.rs`) +
  `v3_editor.cljs` + `render-wasm.text-editor`. Most v3 caret/selection work is Rust
  engine work sitting next to the shared layout code — different skill set than v2's.
- New behavior per editor: vertical caret/selection geometry, remapped arrow-key
  navigation (Up/Down within a column, Left/Right between columns, reversed vs Latin),
  Home/End + selection extension, vertical pointer hit-testing, IME under vertical, and
  (Phase 4) ruby/TCY editing affordances.

### Sequencing & testing

- **Do the v2 editor-input work before v3.** v2 ships to users first; the "v3 = newer"
  naming is misleading. Order: shared WASM layer → v2 editor input → v3 editor input.
  (Caveat: v3's caret/selection lives in Rust next to the shared layout code, so some
  v3 work will naturally fall out of the vertical layout pass — bank it, but don't let
  it reorder the v2-first plan.)
- The vertical-writing feature flag must be **orthogonal** to the editor/renderer flags.
- Test matrix: `{v2, v3} × {horizontal, vertical} × {viewport, export}`. A change correct
  in v3 can be broken in v2 (different caret/sync code) and vice-versa.

## Current architecture (what we're building on)

Pipeline: **CLJS content tree → editor DOM → WASM serialization → Skia layout in Rust →
`position-data` → render**. Content tree is intentionally narrow:
`root → paragraph-set → paragraph → text nodes` (with spans).

- **Layout/shaping**: `render-wasm/src/shapes/text.rs`. Uses `skia::textlayout`
  `ParagraphBuilder`/`ParagraphStyle`/`TextStyle`. Paragraph style built in
  `Paragraph::paragraph_to_style` (`text.rs:1161`); span style in `TextSpan::to_style`
  (`text.rs:1273`). Layout entry is `build_paragraphs_from_paragraph_builders()`
  (`text.rs:295`) + `paragraph.layout(width)` — does all line-breaking, width-based,
  paragraph positions accumulating on the **y axis**. Three grow modes
  (AutoWidth/AutoHeight/Fixed). HarfBuzz runs inside Skia for shaping.
- **Direction today**: only `TextDirection` LTR/RTL (`text.rs:1070`, alias to Skia enum)
  at paragraph and span level. No `writing-mode`, no `text-orientation`. Vertical box
  alignment is only top/center/bottom. (`:writing-mode` exists in
  `common/src/app/common/svg.cljc` only as an SVG-attr allowlist entry — **not** wired
  into the text model.)
- **Fonts/fallback**: `render-wasm/src/render/fonts.rs` (`FontStore`/`FontStore::add`,
  linear fallback list; the `store_font` extern is in `src/wasm/fonts.rs`). Fallback chain built in `text.rs` `to_style()` ≈
  `[primary, default(Source Sans Pro), noto-color-emoji, …JS-provided fallbacks]`.
  **Already present**: script detection
  (`frontend/src/app/render_wasm/api/texts.cljs` — `unicode-ranges` map ~171-222,
  `collect-used-languages` ~229-245) and automatic Noto injection
  (`frontend/src/app/render_wasm/api/fonts.cljs:407-462`, e.g. Japanese→Noto Sans JP).
  **Caveat (Han unification):** the `:japanese` range is kana-only
  (U+3040–30FF, U+31F0–31FF, half-width U+FF66–FF9F); kanji match `:chinese`
  (U+4E00–9FFF, U+3400–4DBF) → kanji-only Japanese text gets **Noto Sans SC**
  (Chinese regional glyph variants), and CJK punctuation (U+3000–303F 、。「」)
  matches neither range. Any detection extension needs a JP-vs-CN disambiguation
  policy (kana presence, user locale, explicit lang tag).
- **Data model / attrs**: `common/src/app/common/types/text.cljc` (attr groups
  `paragraph-attrs`, `text-node-attrs`, `text-span-attrs`; defaults
  `default-paragraph-attrs`/`default-text-attrs`). Schema + `position-data` schema in
  `common/src/app/common/types/shape/text.cljc`.
- **Serialization to WASM**: `frontend/src/app/render_wasm/api/texts.cljs` writes a
  **fixed-size** binary layout — `PARAGRAPH-ATTR-U8-SIZE 12`, `SPAN-ATTR-U8-SIZE 64`.
  Keyword→enum mapping in `frontend/src/app/render_wasm/serializers.cljs`
  (`translate-text-direction`, etc. — note: **not** under `api/`). `position-data` read
  back in `render_wasm/deserializers.cljs` (`read-position-data-entry`: 9×32-bit fields
  per entry — u32 for paragraph/span/start/end/`direction`, f32 for x/y/width/height).
- **Editors** (two input layers, both rendering through WASM — see "Editor versions"):
  - v2 (production): `frontend/text-editor/src/editor/TextEditor.js` (DOM
    root→paragraph→span→node; per-span style allowlist in `content/dom/TextSpan.js`
    `STYLES`), mounted by `.../shapes/text/v2_editor.cljs`, synced via
    `v2-sync-wasm-text-layout` / `workspace-v2-editor-state` in
    `data/workspace/texts.cljs`. **IME composition already handled** in the JS package
    (`beforeinput`/`input`, `insertCompositionText`,
    `SelectionController.fixInsertCompositionText`).
  - v3 (WASM-native): Rust editor in `render-wasm/src/state/text_editor.rs` /
    `render/text_editor.rs` / `wasm/text_editor.rs`; thin contenteditable capture layer
    `.../shapes/text/v3_editor.cljs` (own IME `composing?` handling) + bridge
    `app.render-wasm.text-editor`.
- **Export**: SVG export captures text as `foreignObject` nodes via a headless browser,
  then rasterizes/traces them to paths with `potrace`
  (`exporter/src/app/renderer/svg.cljs`). Position extraction uses `position-data`/DOM
  Range (`frontend/src/app/util/text_position_data.js`). PDF export is a headless-browser
  capture (`exporter/src/app/renderer/pdf.cljs`). Bitmap export should match WASM
  viewport rendering. All font-dependent paths load fonts then capture.

## Feature breakdown

1. **Vertical writing (tategaki)** — `writing-mode: vertical-rl`. Columns top→bottom,
   advancing right→left. The foundation; everything else assumes it.
2. **Vertical punctuation / orientation** — 、。「」『』（）［］【】ー！？ etc. need vertical
   glyph forms / repositioning, and upright vs rotated orientation for Latin/kana
   (`text-orientation: upright|mixed`). Depends on OpenType `vert`/`vrt2` (possibly
   `vkna`) substitution + vertical metrics (`vmtx`).
3. **Ruby / furigana** — small annotation text aligned to a base run, above (horizontal)
   or right (vertical). New data model + custom mini-layout; not expressible in
   skparagraph. **Source-of-truth content, not generated `position-data`.** MVP =
   mono-ruby only.
4. **Tate-chu-yoko (TCY)** — short horizontal runs (1–4 digits/acronyms) composed into
   one upright cell within vertical flow. Per-run inline metadata (*not* encoded into raw
   text) + composite cluster placement.
5. **Japanese line-breaking (kinsoku shori)** — forbid certain chars at line start
   (、。」』）］】！？) or end (「『（［【), plus small kana, prolonged sound mark ー,
   iteration marks, middle dot, and oikomi/oidashi behavior. Skia's default break iterator
   does not enforce kinsoku. Align with UAX #14 where practical, with Japanese tailoring.
6. **Better CJK font fallback** — beyond the current linear list: per-script matching,
   weight coverage, ordering so kana/kanji never fall to a Latin face.
7. **Better mixed text** — kanji/kana/Latin/numbers/symbols in one run with correct
   metrics (`palt` proportional kana), baseline/orientation handling, and CJK↔Latin
   spacing.

## Phasing strategy & rationale

Ship low-risk, high-value **horizontal** improvements (CJK fallback + line-breaking)
early and independently — they reuse existing detection, give users visible wins, and
don't risk locking in a weak model. Vertical writing is the highest-value but riskiest
item, so de-risk it with a **Phase 0 spike first**, then build it behind a feature flag.

The Phase 0 spike and the horizontal wins are **independent**: the horizontal work does
not depend on the spike's outcome and can ship on its own. Run them in parallel. The
horizontal work also produces the kinsoku character-class tables and the fixture corpus
that the vertical phases reuse. Do not let the vertical spike block shippable horizontal
improvements.

## Affected engine areas

| Area | Files | Change |
|---|---|---|
| Layout core | `render-wasm/src/shapes/text.rs`, `src/render/text.rs`, `src/wasm/text.rs` | Add writing-mode/orientation to `Paragraph`/`TextSpan`; custom vertical layout (likely bypassing skparagraph for vertical); glyph rotation/positioning; ruby/TCY composite placement. Rust layout assumes horizontal geometry in several places — width-based `layout()`, y-accumulated paragraph positioning, decoration segments, `position-data` rect extraction — each needs a vertical branch. |
| Fonts/shaping | `render-wasm/src/render/fonts.rs`, `paragraph_to_style()`/`to_style()` in `text.rs` | OpenType feature flags (`vert`,`vrt2`,`vkna`,`palt`,`ruby`); smarter fallback (script→face matching, weight coverage). May need direct HarfBuzz buffers for vertical metrics. |
| WASM API / serialize | `frontend/src/app/render_wasm/api/texts.cljs`; `render_wasm/serializers.cljs` and `render_wasm/deserializers.cljs` (one level up from `api/`) | Bump `PARAGRAPH-ATTR-U8-SIZE`/`SPAN-ATTR-U8-SIZE`; encode writing-mode, orientation, TCY flag, ruby refs; extend `position-data` (orientation, ruby geometry). Keep CLJS/Rust byte layouts in lockstep. |
| Data model | `common/src/app/common/types/text.cljc`, `.../shape/text.cljc` | New attr groups (`text-writing-mode-attrs`, `text-orientation-attrs`, ruby/TCY); schema + defaults + migration. |
| Editor — v2 (production) | `frontend/text-editor/src/editor/TextEditor.js`, `content/dom/TextSpan.js`, `controllers/SelectionController.js`; `.../ui/workspace/shapes/text/v2_editor.cljs`; `v2-sync-wasm-text-layout` / `workspace-v2-editor-state` in `.../data/workspace/texts.cljs` | Vertical caret/selection/IME (DOM/CSS work in the JS package); new per-span styles in `TextSpan.js` `STYLES`; ruby/TCY in the v2 sync path. **Do this first — it ships first.** |
| Editor — v3 (WASM-native) | `render-wasm/src/state/text_editor.rs`, `render/text_editor.rs`, `wasm/text_editor.rs`; CLJS `v3_editor.cljs` + `render-wasm.text-editor` | Same behaviors as v2, but caret/selection geometry is **Rust engine work** next to the vertical layout pass; verify IME capture under vertical in `v3_editor.cljs`. |
| App UI / workspace | `.../data/workspace/texts*`, `.../ui/shapes/text/*`, both `v2_editor.cljs` and `v3_editor.cljs` | Toolbar/sidebar controls (writing-mode toggle, ruby, TCY); thread attrs through edit ops; render dispatch. Gate UI behind a flag **orthogonal** to the v2/v3 editor flags. |
| Export | `exporter/src/app/renderer/svg.cljs`, `pdf.cljs`, `frontend/src/app/util/text_position_data.js`, `text_svg_position.cljs` | Vertical/orientation/ruby must survive the foreignObject-capture → potrace SVG pipeline and the PDF browser capture; position extraction currently assumes horizontal baselines. |
| Fonts (asset) | `frontend/src/app/main/fonts.cljs`, `render_wasm/api/fonts.cljs` | Ensure Noto Sans JP (+ vertical-capable faces) ship/preload; weight coverage; deterministic load ordering (font load can change metrics post-layout → must invalidate/re-layout). |

## Technical challenges (the hard parts)

- **Skia has no vertical writing-mode.** skparagraph cannot lay out vertical text. Either
  (a) keep skparagraph for shaping/measuring runs and write a **custom vertical layout
  pass** in Rust (place glyph clusters top→bottom, columns right→left, orientation per
  cluster), or (b) drive HarfBuzz directly with vertical features. Both are real engine
  work; (a) reuses more of the existing Skia path. **Central risk — gate everything on
  the Phase 0 spike.**
- **Binary protocol coupling (critical).** The CLJS writer (`texts.cljs`,
  `PARAGRAPH-ATTR-U8-SIZE 12` / `SPAN-ATTR-U8-SIZE 64`, with `mem/assert-written` guards)
  and the Rust reader (`render-wasm/src/wasm/text.rs`, `RawParagraph`/`RawTextSpan`
  `try_from`) share a hand-maintained byte layout. Bumping a size on one side without the
  other **silently corrupts every following field**. Add new attrs to both sides
  atomically, keep `assert-written` byte counts correct, and re-run a round-trip test.
- **Auto-size semantics flip in vertical.** "width" and "height" swap roles for
  AutoWidth/AutoHeight/Fixed in `vertical-rl`. **Define this explicitly before
  implementation** — it affects bounds, grow modes, transforms, resize, and snapping.
- **Kinsoku line-breaking.** Skia's break opportunities don't encode Japanese rules. Need
  a break-decision layer (ICU `BreakIterator` ja-locale, or curated kinsoku character
  classes) between text and line assignment. Start with a defined subset, expand through
  fixtures. Must apply to **viewport rendering and export**, not just the editor.
- **OpenType vertical forms.** Correct 、。ー「」『』（）depend on `vert`/`vrt2` GSUB
  substitution and vertical advances (`vmtx`). Requires feature activation in shaping and
  a font carrying the tables (Noto Sans JP does). Define graceful fallback when a custom
  font lacks vertical alternates. No feature-settings plumbing exists today.
- **Ruby geometry.** Base/ruby alignment, overhang rules, line-height inflation,
  interaction with line-breaking (a ruby group should not split awkwardly). Entirely
  custom; affects `position-data` shape; source-of-truth content + schema/migration.
- **TCY composition.** Detect/mark the run, shape it horizontally, scale/condense to one
  em-cell, place upright in the vertical column. Needs persistent inline metadata.
- **Editor caret/selection in vertical (×2 editors).** Physical vs logical navigation:
  Up/Down within a column, Left/Right between columns (reversed vs Latin). Home/End and
  selection extension remap; selection rectangles rotate; hit-testing
  (`intersect_position_in_shape`) assumes horizontal. The `position-data`/hit-test
  geometry in Rust is shared, but each editor consumes it through its own
  caret/selection/IME code, so this work is duplicated across v2 (DOM/CSS in the
  `frontend/text-editor` JS package) and v3 (Rust in
  `render-wasm/src/state/text_editor.rs` and friends).
- **Mixed-script metrics.** Proportional kana (`palt`), inter-script spacing
  (CJK↔Latin), consistent baselines across fallback faces.
- **Font-load layout shift.** Fallback fonts can load after initial layout and change
  metrics → must trigger layout invalidation / `position-data` regeneration.

## Default policies to decide up front

- **Latin in vertical text:** MVP keeps Latin **rotated sideways** (per the chosen
  vertical shaping path) unless the run is marked TCY. Add explicit `upright|mixed`
  orientation controls only after the basic vertical path is stable.
- **TCY:** explicit-formatting-only vs automatic vs both. Recommended MVP: explicit
  formatting + (optional, only with product sign-off) conservative auto-detection for
  1–2 digit numeric runs.

## Dependencies

- **Font shaping**: HarfBuzz (via Skia) — vertical metrics + feature application;
  possibly direct HB usage for vertical.
- **OpenType features**: `vert`, `vrt2`, `vkna`, `palt`, `ruby`, vertical metrics tables;
  requires fonts that carry them (Noto Sans JP). Net-new plumbing.
- **ICU**: candidate for kinsoku/break iteration and script segmentation; adds binary
  size to the WASM bundle (investigate footprint vs. a curated table). WASM heap starts
  256 MB.
- **Export**: vertical/ruby/orientation must survive the foreignObject-capture → potrace
  SVG pipeline and the browser PDF capture; position extraction assumes horizontal
  baselines and must read the new geometry. **If vector-preserving output is too risky
  for advanced features, define a temporary raster fallback** for vertical/ruby/TCY text
  and document the tradeoff.
- **Text editing**: IME composition already works; vertical caret/selection geometry and
  ruby/TCY editing are new.

## Implementation phases

**Phase 0 — Spike, de-risk & build the fixture corpus (no shipped feature).**
- Prototype the custom vertical layout pass in `text.rs` for a single mixed kanji/kana
  paragraph (columns top→bottom, right→left), using Skia run shaping + manual placement.
  Confirm `vert`/`vrt2` activation with Noto Sans JP. Smallest possible Rust/WASM path;
  do **not** edit the file model yet.
- Inspect whether current Skia bindings expose: vertical writing, OpenType feature
  control, vertical glyph alternates, custom line breakers, ruby-like placement.
- Decide: custom-pass-over-Skia vs. direct-HarfBuzz. Measure ICU footprint.
- Build a reusable **Japanese typography fixture corpus**: horizontal JP; mixed
  kanji/kana/Latin/numbers/symbols; punctuation near line boundaries; vertical JP;
  vertical punctuation; prolonged sound mark ー; brackets 「」『』（）［］【】; short
  numeric/acronym runs for TCY; simple ruby examples. Compare current behavior across
  editor, WASM viewport, PNG, SVG, PDF.
- **Output:** documented architecture decision (go/no-go + chosen layout strategy); the
  fixture corpus; a list of unsupported Skia/browser/export behaviors.

**Phase 1 — Low-risk horizontal wins (ships independently of the spike).**
- Solidify CJK fallback ordering (kana/kanji never fall to a Latin face); extend Japanese
  script/punctuation detection beyond the current kana-focused range — kanji currently
  classify as `:chinese` → Noto Sans **SC** (wrong regional variants for JP), and CJK
  punctuation U+3000–303F matches no range, so define a JP-vs-CN disambiguation policy;
  ensure Noto Sans JP is registered as WASM fallback when Japanese is present; verify
  deterministic load + re-layout on font load.
- Horizontal kinsoku line-breaking (forbidden start/end chars; small kana; ー; basic
  oikomi) — applied to viewport **and** export, not just the editor.
- Tests for fallback detection and line-break cases.
- *Exit:* horizontal Japanese avoids obvious invalid breaks; mixed-text fallback
  substantially improved; viewport and exports use the expected fonts.

**Phase 2 — Vertical writing foundation (MVP, feature-flagged).**
- `:writing-mode` (horizontal-tb | vertical-rl) + `:text-orientation` (mixed | upright)
  attrs end-to-end (model → serialize → Rust → position-data → render → editor toggle),
  default `horizontal-tb`, behind a feature flag, horizontal behavior unchanged.
- Vertical layout pass for kanji/kana with correct vertical punctuation forms
  (、。「」（）ー …) via OpenType vert features.
- Vertical bounds, auto-size (per the explicitly-defined semantics), generated
  `position-data`, transforms, resize.
- Vertical caret/selection + hit-testing for basic cases, validated with real IME —
  **in the v2 editor first, then v3.** The shared model → serialize → Rust →
  position-data → render work above is done once and lights up both.
- Export parity for static vertical text (PNG/bitmap first; SVG paths + PDF).
- *Exit:* horizontal files unchanged; a JP shape can switch to `vertical-rl`, be
  edited/resized/selected/rendered and exported as bitmap; core punctuation acceptable.

**Phase 3 — Export & mixed-script hardening.**
- Align viewer/SVG/PDF/PNG-WebP output with viewport rendering; export-specific handling
  if foreignObject/browser CSS output differs (raster fallback if needed).
- Mixed-script metrics: `palt`, CJK↔Latin spacing, baseline alignment; defined Latin
  orientation default; verify decorations/strokes/shadows/fills/opacity/transforms.
- Justification/last-line behavior in vertical.
- *Exit:* vertical text acceptable across major export formats; mixed examples have
  defined behavior + tests; flag ready for wider internal testing.

**Phase 4 — Tate-chu-yoko + Ruby (most complex).**
- TCY: inline model + editor command + composite upright cell placement + export.
- Ruby: data model (base↔ruby association, source-of-truth content), mono-ruby layout
  (above/right), line-height inflation, break interaction; editor UI; `position-data`
  extension; copy/paste, undo/redo, import/export, tests.

**Phase 5 — Advanced polish.**
- Full kinsoku (line-adjustment/oidashi/burasagari), advanced spacing, OpenType feature
  UI surface, variable-font axes if pursued; `vertical-lr` if product asks.

## Prioritization (value × complexity)

| Feature | User value | Complexity | Phase |
|---|---|---|---|
| CJK fallback / mixed-text metrics | High | Low–Med (foundation partly exists) | 1 |
| Horizontal kinsoku line-breaking | High (avoids "wrong"-looking text) | Med–High | 1–2 |
| Vertical writing + vertical punctuation | Very high (table stakes for JP) | High (custom layout) | 2 (MVP) |
| Tate-chu-yoko | Medium–High | High | 4 |
| Ruby / furigana | High for some, niche overall | Very high | 4 |
| Advanced kinsoku / OT feature UI | Low–Med | Med | 5 |

## Data-model change checklist (any source-of-truth content change)

Writing-mode is the easy one (root/paragraph-level attr). TCY needs inline run metadata;
ruby needs an inline structured node/annotation model. Whatever you add must cover:

- Common schema validation (`common/.../types/text.cljc`, `.../shape/text.cljc`).
- File migration for older files (writing-mode defaults to `horizontal-tb`; absent
  ruby/TCY).
- Change records + undo/redo.
- Copy/paste serialization.
- Import/export.
- Plugin API — text attrs **are** exposed there (`frontend/src/app/plugins/text.cljs`
  already surfaces `:direction` etc. with validation regexes); decide exposure +
  validation for each new attr, and update the TS types in `plugins/`.
- Shared typography assets (`common/src/app/common/types/typography.cljc`,
  `typography-ref-id`) and typography-composite design tokens
  (`common/.../types/tokens_lib.cljc`): decide whether writing-mode/orientation join
  them, and ensure applying a typography doesn't clobber the new attrs.
- `library/` module (programmatic file building, `library/src/lib/builder.cljs`)
  consumes the text content model — keep its schema/support in sync.
- Codegen/inspect view (viewer inspect mode emits CSS for text shapes).
- Derived `position-data` regeneration/invalidation.

## Implementation entry points

**Reuse, don't reinvent:**
- Script detection: `frontend/src/app/render_wasm/api/texts.cljs` (`unicode-ranges`
  ~171-222, `collect-used-languages` ~229-245; JP/CN/KR Unicode-range regexes). Extend
  this — but see the Han-unification caveat under "Current architecture".
- Noto auto-fallback: `frontend/src/app/render_wasm/api/fonts.cljs:407-462`
  (`add-noto-fonts`, language→Noto map incl. `:japanese → gfont-noto-sans-jp`).
- Font variant resolution: `frontend/src/app/main/fonts.cljs` (`find-closest-variant`,
  `get-default-variant`).
- **Direction (LTR/RTL) is the closest analog for plumbing a new typographic attr
  end-to-end** — follow the exact same path for vertical writing-mode. Trace
  `:text-direction`: `common/types/text.cljc` →
  `serializers.cljs/translate-text-direction` → `texts.cljs/write-paragraph` /
  `write-spans` → Rust `Paragraph.text_direction` → `position-data.direction` → editor.

**Binary protocol coupling (critical):** CLJS writer (`texts.cljs`,
`PARAGRAPH-ATTR-U8-SIZE 12` / `SPAN-ATTR-U8-SIZE 64`, `mem/assert-written` guards) and
Rust reader (`render-wasm/src/wasm/text.rs`, `RawParagraph`/`RawTextSpan` `try_from`)
must change together. Add new attrs to both, keep byte counts correct, re-run a
round-trip test.

**Rust data structures to extend:** `render-wasm/src/shapes/text.rs` — `Paragraph`
(~1083), `TextSpan` (~1225), `PositionData` (~1377); style builders `paragraph_to_style`
(1161) / `to_style` (1273). Layout entry `build_paragraphs_from_paragraph_builders()`
(295) + `paragraph.layout(width)` — the vertical pass wraps or replaces this. Text WASM
API: `render-wasm/src/wasm/text.rs` (`set_shape_text_content`, `calculate_position_data`,
`update_shape_text_layout`, `intersect_position_in_shape`). Font store:
`render-wasm/src/render/fonts.rs` (`FontStore::add`, fallback `HashSet`); the
`store_font` extern lives in `render-wasm/src/wasm/fonts.rs`.

## Build / watch / test commands

- **render-wasm** (from `render-wasm/`): build+copy `./build`; watch `./watch`; tests
  `./test` or `cargo test <name>`; lint `./lint`; fmt `cargo fmt --check`. WASM heap
  256 MB. **Rust is not hot-reloaded — rebuild `./build` after Rust edits; run
  `pnpm run wasm:update` in `frontend/text-editor` so the editor uses fresh WASM.**
- **text-editor** (from `frontend/text-editor/`): dev `pnpm run dev`; tests
  `pnpm run test`; browser watch `pnpm run test:watch:e2e`; fmt `pnpm run fmt:js`.
- **frontend** (from `frontend/`): `pnpm run lint:clj`, `pnpm run check-fmt:clj`,
  `pnpm run check-fmt:js`, `pnpm run test:quiet`; JS libs `pnpm run build:app:libs` /
  `pnpm run watch:app:libs`.
- **common**: module lint/format + tests (see `common/core`).
- **exporter** (from `exporter/`): `pnpm run lint`, `pnpm run check-fmt`.
- Do not change exported WASM function signatures without updating the CLJS bridge
  (`app.render-wasm.api.*`) in the same change.
- After every CLJS edit, confirm `mcp__penpot__cljs_compiler_output` is `:ok`.
- Fix any Clojure/CLJS paren errors with `tools/paren-repair.bb` before lint/format.

## Gotchas

- `position-data` is generated/derived state, not source-of-truth file data
  (`mem:common/text-subtleties`); token propagation / off-current-page updates drop it
  for regeneration.
- The frontend can crash silently after `execute_code` returns; detect via
  `(some? (:exception @app.main.store/state))` over `cljs_repl`
  (`mem:frontend/handling-crashes`).
- CLJS hot-reloads in the browser, render-wasm does not. A too-soon test run shows stale
  results.

## Verification

- **Spike (Phase 0)**: build `render-wasm` (`./build`), load a vertical JP paragraph in
  the workspace; visually confirm column flow + vertical punctuation. Use
  `cljs_repl`/`execute_code` MCP tools to inject content and read back `position-data`.
  Watch for silent crashes.
- **Rust**: `cargo test` in `render-wasm/`; layout unit tests for vertical placement and
  kinsoku decisions; fallback registration/ordering; vertical `position-data`; hit
  testing; decoration/stroke/shadow under vertical.
- **CLJS/data model (`common/`)**: schema validation for new attrs/inline structures;
  migration tests for files without writing-mode/ruby/TCY; `position-data`
  invalidation/regeneration; serialize↔deserialize round-trip (byte sizes match).
- **Editor (both v2 and v3)**: Vitest/browser tests for vertical caret/selection, IME
  composition, insert/delete/select mixed JP, copy/paste, ruby/TCY editing when
  implemented. Run against **both editor-input layers** — the v2 path
  (`frontend/text-editor` package + `v2_editor.cljs` + `data/workspace/texts.cljs`) and
  the v3 path (Rust `text_editor.rs` tests + `v3_editor.cljs`). Exercise the full matrix:
  `{v2, v3} × {horizontal, vertical} × {viewport, export}`.
- **Export**: PNG/WebP for horizontal + vertical JP; SVG for vertical text + punctuation;
  PDF for vertical text + fallback fonts; regression fixtures for mixed
  kanji/kana/Latin/numbers/symbols.
- **Manual QA**: create horizontal JP with mixed Latin/numbers; resize
  fixed/auto-height/auto-width boxes; switch to vertical + edit with IME; punctuation near
  boundaries; export PNG/SVG/PDF; reopen and verify the text model persists.
- **Lint/format per module** before done (render-wasm `./lint` + `cargo fmt --check`;
  frontend/common module checks; exporter `lint`/`check-fmt`; fix paren errors with
  `tools/paren-repair.bb`).

## Risks & unknowns

- **Can we get acceptable vertical layout without abandoning skparagraph?** Biggest
  unknown — gate everything on the Phase 0 spike.
- **ICU in WASM** — bundle-size/build impact; is a curated kinsoku table enough for MVP?
- **Export fidelity** — does foreignObject-capture + potrace path-tracing degrade
  vertical/ruby text? Does PDF (browser) honor it? Needs early end-to-end check; raster
  fallback is the escape hatch.
- **Editor UX in vertical** — caret/selection/IME under a rotated coordinate system;
  arrow-key semantics; potential refactor of hit-testing; duplicated across v2 and v3.
- **Binary protocol churn** — every attr addition is a coordinated CLJS↔Rust change;
  consider a versioned/guarded layout to reduce breakage.
- **Font availability** — confirm shipped/preloaded faces carry `vert`/`vrt2`/`vmtx` and
  full weights; licensing for any bundled JP fonts. Font load can shift layout.
- **Browser vs WASM vs export divergence** — keep the three rendering surfaces in sync;
  do not solve anything browser-only.
- **Legacy render paths** — out of scope for the editor, but verify nothing still routes
  JP text through `fo_text`/`svg_text`/`html_text` outside export. Notably, the
  **viewer** picks WASM vs legacy SVG **per file** (`viewer/interactions.cljs` renders
  `viewport-wasm*` only when the file has `render-wasm/v1`); files viewed without it
  fall back to `app.main.ui.shapes.text` and will not show vertical text. Same question
  for dashboard/viewer thumbnails and the inspect view.
