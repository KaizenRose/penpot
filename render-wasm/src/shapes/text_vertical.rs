// Vertical (tategaki) text layout: columns flow top->bottom and advance
// right->left. Skia's skparagraph has no vertical writing mode, so this
// module owns the whole vertical pipeline:
//
//   segment spans by glyph orientation -> shape each segment with SkShaper
//   (OpenType `vert`/`vrt2` for upright runs) -> plan kinsoku-aware column
//   breaks -> derive cells (one per upright glyph cluster / one per rotated
//   run) -> paint / position-data / hit-testing from the cells.
//
// Offset discipline: the pass shapes the *original* span texts (after
// text-transform) and keeps UTF-16 offsets into them, so no OffsetMap
// translation is needed anywhere (the WORD JOINER machinery is only for
// skparagraph-driven breaks).
//
// Layouts are computed on demand (like the horizontal path, which rebuilds
// its skparagraph objects per paint); nothing is cached.
//
// Strokes (center/inner/outer, masked to the glyph silhouettes), drop
// shadows and decorations (underline / line-through as bars along the
// column) are painted from the same cells as the fills.
//
// Text-align aligns each column's glyphs along the vertical (inline) axis:
// Left/Start->top, Center->middle, Right/End->bottom of the wrap budget.
// Justify stretches every column but the last to fill the wrap budget,
// distributing the leftover space evenly between the column's cells.
//
// Letter-spacing adds inter-glyph advance along the column — once per
// upright cluster and once per glyph inside a rotated run — mirroring the
// horizontal `letter-spacing` that Skia applies to each glyph advance.
// Upright CJK <-> rotated alphanumeric boundaries additionally receive the
// conventional 1/8-em inter-script gap.
//
// Deferred to a later phase (documented in the phase handoff): emoji
// overlays, inner shadows and block-axis vertical-align.

use skia_safe::{
    self as skia,
    canvas::SaveLayerRec,
    shaper::{
        run_handler::{Buffer, RunInfo},
        Feature, RunHandler,
    },
    textlayout::{TextDecoration, TypefaceFontProvider},
    BlendMode, Canvas, Contains, Font, FontMgr, GlyphId, ImageFilter, Paint, Point as SkPoint,
    TextBlobBuilder,
};

use crate::get_render_state;
use crate::math::Rect;
use crate::shapes::kinsoku::{forbidden_at_line_end, forbidden_at_line_start};
use crate::shapes::{
    merge_fills, FontFeatures, GrowType, PositionData, Stroke, StrokeKind, TextAlign,
    TextCombineUpright, TextContent, TextOrientation, TextSpan, VerticalAlign,
};
use crate::utils::get_fallback_fonts;

/// Characters that stay upright in vertical flow: kana, kanji, CJK
/// punctuation and full-width forms. Everything else rotates sideways
/// under `text-orientation: mixed`.
pub fn is_upright_char(c: char) -> bool {
    matches!(u32::from(c),
        0x2E80..=0x2FDF   // CJK radicals, Kangxi radicals
        | 0x3000..=0x303F // CJK symbols and punctuation
        | 0x3040..=0x30FF // hiragana, katakana
        | 0x31C0..=0x31EF // CJK strokes
        | 0x31F0..=0x31FF // katakana phonetic extensions
        | 0x3200..=0x33FF // enclosed CJK, CJK compatibility
        | 0x3400..=0x4DBF // CJK unified ideographs extension A
        | 0x4E00..=0x9FFF // CJK unified ideographs
        | 0xAC00..=0xD7AF // hangul syllables
        | 0xF900..=0xFAFF // CJK compatibility ideographs
        | 0xFE30..=0xFE4F // CJK compatibility forms
        | 0xFF00..=0xFF60 // full-width forms
        | 0xFFE0..=0xFFE6 // full-width signs
        | 0x20000..=0x2FA1F // CJK extensions B..F
    )
}

#[derive(Debug, PartialEq)]
pub struct Segment {
    pub text: String,
    /// UTF-16 offset of the segment start within its span text.
    pub utf16_start: usize,
    pub upright: bool,
}

/// Split text into maximal runs of same orientation. Under
/// `TextOrientation::Upright` every character is upright.
pub fn segment_by_orientation(text: &str, orientation: TextOrientation) -> Vec<Segment> {
    let mut segments: Vec<Segment> = Vec::new();
    let mut utf16_offset = 0;
    for c in text.chars() {
        let upright = orientation == TextOrientation::Upright || is_upright_char(c);
        match segments.last_mut() {
            Some(last) if last.upright == upright => last.text.push(c),
            _ => segments.push(Segment {
                text: c.to_string(),
                utf16_start: utf16_offset,
                upright,
            }),
        }
        utf16_offset += c.len_utf16();
    }
    segments
}

/// One shaped run: glyphs from a single font, pen-relative positions,
/// per-glyph horizontal advances and per-glyph UTF-8 cluster starts
/// (relative to the shaped segment text).
pub struct ShapedRun {
    pub font: Font,
    pub glyphs: Vec<GlyphId>,
    pub positions: Vec<SkPoint>,
    pub advances: Vec<f32>,
    pub clusters: Vec<u32>,
    pub advance: f32,
    pub utf8_range: std::ops::Range<usize>,
    /// Local-y offset that centres the run's ink after 90° rotation.
    pub rotated_baseline_shift: f32,
}

#[derive(Default)]
struct RunCollector {
    runs: Vec<ShapedRun>,
    scratch_glyphs: Vec<GlyphId>,
    scratch_positions: Vec<SkPoint>,
    scratch_clusters: Vec<u32>,
}

impl RunHandler for RunCollector {
    fn begin_line(&mut self) {}

    fn run_info(&mut self, _info: &RunInfo) {}

    fn commit_run_info(&mut self) {}

    fn run_buffer(&mut self, info: &RunInfo) -> Buffer<'_> {
        self.scratch_glyphs.resize(info.glyph_count, 0);
        self.scratch_positions
            .resize(info.glyph_count, SkPoint::default());
        self.scratch_clusters.resize(info.glyph_count, 0);
        Buffer {
            glyphs: &mut self.scratch_glyphs,
            positions: &mut self.scratch_positions,
            offsets: None,
            clusters: Some(&mut self.scratch_clusters),
            point: SkPoint::default(),
        }
    }

    fn commit_run_buffer(&mut self, info: &RunInfo) {
        if info.glyph_count == 0 {
            return;
        }
        let origin = self.scratch_positions[0];
        let positions: Vec<SkPoint> = self
            .scratch_positions
            .iter()
            .map(|p| SkPoint::new(p.x - origin.x, p.y))
            .collect();
        let end = positions[0].x + info.advance.x;
        let mut advances: Vec<f32> = Vec::with_capacity(info.glyph_count);
        for i in 0..positions.len() {
            let next = if i + 1 < positions.len() {
                positions[i + 1].x
            } else {
                end
            };
            advances.push(next - positions[i].x);
        }
        self.runs.push(ShapedRun {
            rotated_baseline_shift: rotated_run_baseline_shift(
                info.font,
                &self.scratch_glyphs,
                &positions,
            ),
            font: info.font.clone(),
            glyphs: self.scratch_glyphs.clone(),
            positions,
            advances,
            clusters: self.scratch_clusters.clone(),
            advance: info.advance.x,
            utf8_range: info.utf8_range.clone(),
        });
    }

    fn commit_line(&mut self) {}
}

fn feature(tag: &[u8; 4]) -> Feature {
    Feature {
        tag: u32::from_be_bytes(*tag),
        value: 1,
        start: 0,
        end: usize::MAX,
    }
}

/// `vpal` is deliberately absent: SkShaper shapes on a horizontal line,
/// where HarfBuzz would apply the feature's y-placement deltas as glyph
/// offsets without its advance deltas. Vertical layout applies the parsed
/// GPOS `vpal` metrics to upright cells itself.
fn font_feature(font_features: FontFeatures) -> Option<Feature> {
    match font_features {
        FontFeatures::None => None,
        FontFeatures::Palt => Some(feature(b"palt")),
        FontFeatures::Vpal => None,
    }
}

/// Shape one orientation segment on a single unbounded line. Upright
/// segments get the OpenType vertical substitution features so CJK
/// punctuation and brackets take their vertical forms.
fn shape_segment(
    text: &str,
    font: &Font,
    upright: bool,
    font_features: FontFeatures,
    fallback: FontMgr,
) -> Vec<ShapedRun> {
    let shaper = skia::Shaper::new(fallback.clone());
    let mut font_iter = skia::Shaper::new_font_mgr_run_iterator(text, font, Some(fallback));
    let mut bidi_iter = skia::shapers::primitive::trivial_bidi_run_iterator(0, text.len());
    let mut script_iter = skia::Shaper::new_hb_icu_script_run_iterator(text);
    let mut lang_iter = skia::Shaper::new_trivial_language_run_iterator("ja", text.len());

    let mut features = if upright {
        vec![feature(b"vert"), feature(b"vrt2")]
    } else {
        vec![]
    };
    if let Some(font_feature) = font_feature(font_features) {
        features.push(font_feature);
    }

    let mut collector = RunCollector::default();
    shaper.shape_with_iterators_and_features(
        text,
        &mut font_iter,
        &mut bidi_iter,
        &mut script_iter,
        &mut lang_iter,
        &features,
        f32::MAX,
        &mut collector,
    );
    collector.runs
}

/// Vertical advances from a font's `vhea`/`vmtx` tables. Upright cells
/// advance down the column by the glyph's true vertical advance rather
/// than its shaped horizontal advance: identical for full-width CJK, but
/// correct for vertical alternates and proportional glyphs whose `vmtx`
/// differs from `hmtx` (e.g. the vertical kana repeat marks).
struct VerticalMetrics {
    units_per_em: f32,
    /// Advance heights of the first `advances.len()` glyph ids.
    advances: Vec<u16>,
    /// Advance for glyph ids at or beyond the long-metric count.
    last: u16,
}

impl VerticalMetrics {
    /// Parse `vhea`/`vmtx` off the font's typeface. Returns `None` when the
    /// font carries no vertical metrics (the caller then keeps horizontal
    /// advances).
    fn from_font(font: &Font) -> Option<Self> {
        let typeface = font.typeface();
        let units_per_em = typeface.units_per_em()? as f32;
        if units_per_em <= 0.0 {
            return None;
        }
        let vhea = typeface.copy_table_data(u32::from_be_bytes(*b"vhea"))?;
        let vmtx = typeface.copy_table_data(u32::from_be_bytes(*b"vmtx"))?;
        let vhea = vhea.as_bytes();
        let vmtx = vmtx.as_bytes();
        // `numberOfLongVerMetrics` is the trailing u16 of the 36-byte header.
        let num_long = u16::from_be_bytes([*vhea.get(34)?, *vhea.get(35)?]) as usize;
        if num_long == 0 {
            return None;
        }
        // Each long metric is { advanceHeight: u16, topSideBearing: i16 }.
        let mut advances = Vec::with_capacity(num_long);
        for i in 0..num_long {
            let o = i * 4;
            let (Some(&hi), Some(&lo)) = (vmtx.get(o), vmtx.get(o + 1)) else {
                break;
            };
            advances.push(u16::from_be_bytes([hi, lo]));
        }
        let last = *advances.last()?;
        Some(Self {
            units_per_em,
            advances,
            last,
        })
    }

    /// Vertical advance of `glyph` at `font_size`, in pixels at the shaped
    /// size (same units as the horizontal advances).
    fn advance(&self, glyph: GlyphId, font_size: f32) -> f32 {
        let raw = self
            .advances
            .get(glyph as usize)
            .copied()
            .unwrap_or(self.last);
        raw as f32 * font_size / self.units_per_em
    }
}

thread_local! {
    /// Parsed `vhea`/`vmtx` per typeface. Layouts are recomputed on every
    /// paint but a face's vertical metrics never change, so the table
    /// parse (which copies the whole table) is done once per typeface.
    // Keyed by the typeface's unique id (`SkTypefaceID`, a `u32`).
    static VERTICAL_METRICS_CACHE: std::cell::RefCell<
        std::collections::HashMap<u32, Option<std::rc::Rc<VerticalMetrics>>>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

fn vertical_metrics(font: &Font) -> Option<std::rc::Rc<VerticalMetrics>> {
    let id = font.typeface().unique_id();
    VERTICAL_METRICS_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .entry(id)
            .or_insert_with(|| VerticalMetrics::from_font(font).map(std::rc::Rc::new))
            .clone()
    })
}

/// GPOS `vpal` deltas for one typeface, in font units.
struct VpalTable {
    units_per_em: f32,
    deltas: std::collections::HashMap<u16, super::gpos_vpal::VpalDelta>,
}

impl VpalTable {
    fn from_font(font: &Font) -> Option<Self> {
        let typeface = font.typeface();
        let units_per_em = typeface.units_per_em()? as f32;
        if units_per_em <= 0.0 {
            return None;
        }
        let gpos = typeface.copy_table_data(u32::from_be_bytes(*b"GPOS"))?;
        let deltas = super::gpos_vpal::parse_vpal(gpos.as_bytes())?;
        Some(Self {
            units_per_em,
            deltas,
        })
    }

    /// Pixel deltas for a cluster at `font_size`: summed advance delta
    /// (negative when the cell tightens) and the flow-axis shift of the
    /// drawn ink (positive down the column). GPOS `yPlacement` is y-up,
    /// so its sign flips into flow space. `None` when no glyph of the
    /// cluster is covered.
    fn cluster_delta(&self, glyphs: &[GlyphId], font_size: f32) -> Option<(f32, f32)> {
        let scale = font_size / self.units_per_em;
        let mut advance = 0.0f32;
        let mut flow_shift = None;
        for glyph in glyphs {
            if let Some(delta) = self.deltas.get(glyph) {
                advance += delta.y_advance as f32 * scale;
                flow_shift.get_or_insert(-(delta.y_placement as f32) * scale);
            }
        }
        flow_shift.map(|shift| (advance, shift))
    }
}

thread_local! {
    /// Parsed GPOS `vpal` deltas per typeface, keyed by typeface unique id
    /// (same lifetime argument as `VERTICAL_METRICS_CACHE`).
    static VPAL_TABLE_CACHE: std::cell::RefCell<
        std::collections::HashMap<u32, Option<std::rc::Rc<VpalTable>>>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

fn vpal_table(font: &Font) -> Option<std::rc::Rc<VpalTable>> {
    let id = font.typeface().unique_id();
    VPAL_TABLE_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .entry(id)
            .or_insert_with(|| VpalTable::from_font(font).map(std::rc::Rc::new))
            .clone()
    })
}

/// OS/2 typographic ascender/descender, normalised to the em (design units /
/// unitsPerEm). These bound the ideographic em box and are what the browser
/// uses for the vertical central baseline; `hhea`/`Font::metrics` are oversized
/// for CJK faces (their ascent exceeds the em) and would push an upright glyph
/// off the ideographic centre of its cell.
#[derive(Clone, Copy)]
struct TypoMetrics {
    /// sTypoAscender / unitsPerEm (positive, above the baseline).
    ascender: f32,
    /// sTypoDescender / unitsPerEm (negative, below the baseline).
    descender: f32,
}

impl TypoMetrics {
    fn from_font(font: &Font) -> Option<Self> {
        let typeface = font.typeface();
        let units_per_em = typeface.units_per_em()? as f32;
        if units_per_em <= 0.0 {
            return None;
        }
        let os2 = typeface.copy_table_data(u32::from_be_bytes(*b"OS/2"))?;
        let os2 = os2.as_bytes();
        // sTypoAscender @ 68 (i16), sTypoDescender @ 70 (i16); present in every
        // OS/2 table version.
        let ascender = i16::from_be_bytes([*os2.get(68)?, *os2.get(69)?]) as f32;
        let descender = i16::from_be_bytes([*os2.get(70)?, *os2.get(71)?]) as f32;
        Some(Self {
            ascender: ascender / units_per_em,
            descender: descender / units_per_em,
        })
    }
}

thread_local! {
    /// Parsed OS/2 typographic metrics per typeface, cached like the vertical
    /// metrics because layouts recompute every paint but a face's metrics are
    /// constant. Keyed by the typeface's unique id.
    static TYPO_METRICS_CACHE: std::cell::RefCell<
        std::collections::HashMap<u32, Option<TypoMetrics>>,
    > = std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Ascent/descent for centring an upright cell, in Skia's sign convention
/// (ascent negative, descent positive) at the font's current size. Prefers the
/// OS/2 typographic metrics (the ideographic em box, matching the browser's
/// vertical central baseline used by the SVG/foreignObject export); falls back
/// to `Font::metrics` when the face carries no OS/2 table.
fn upright_centre_metrics(font: &Font) -> (f32, f32) {
    let id = font.typeface().unique_id();
    let typo = TYPO_METRICS_CACHE.with(|cache| {
        *cache
            .borrow_mut()
            .entry(id)
            .or_insert_with(|| TypoMetrics::from_font(font))
    });
    if let Some(typo) = typo {
        let size = font.size();
        return (-typo.ascender * size, -typo.descender * size);
    }
    let (_, metrics) = font.metrics();
    (metrics.ascent, metrics.descent)
}

/// A placeable item in the vertical flow: its extent along the column and,
/// for single-character cells, the character (used for kinsoku decisions
/// at column breaks). Rotated runs carry no character and are unsplittable.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FlowItem {
    pub extent: f32,
    pub ch: Option<char>,
}

/// Assign items to columns: returns (column-index, offset-from-top) per
/// item. An item that overflows the column height starts a new column;
/// items taller than the column occupy one on their own. Kinsoku: a break
/// may not leave a forbidden-at-line-end character at the column bottom
/// nor put a forbidden-at-line-start character at the next column top;
/// offending predecessors are pushed to the new column (oidashi), bounded
/// so a pathological run cannot empty its column.
/// Punctuation allowed to hang past the column bottom (ぶら下げ / burasage): the
/// ideographic and full-width comma and period. When such a mark is the item
/// that would overflow the column, it protrudes into the margin instead of
/// wrapping (itself and its predecessor) to the next column.
fn can_hang(c: char) -> bool {
    matches!(c, '、' | '。' | '，' | '．')
}

pub fn plan_columns(items: &[FlowItem], max_height: f32) -> Vec<(usize, f32)> {
    const MAX_KINSOKU_SHIFT: usize = 4;

    let mut placements: Vec<(usize, f32)> = Vec::with_capacity(items.len());
    let mut column = 0usize;
    let mut cursor = 0.0f32;
    let mut column_start = 0usize;

    for (i, item) in items.iter().enumerate() {
        // Burasage: let a comma/period hang past the column bottom rather than
        // break. The next non-hangable item still sees the overflowed cursor
        // and wraps normally; oidashi never pulls the hung marks because they
        // are forbidden-at-line-start, not forbidden-at-line-end.
        if cursor > 0.0 && cursor + item.extent > max_height && !item.ch.is_some_and(can_hang) {
            let mut break_at = i;
            let mut shifted = 0;
            while break_at > column_start
                && shifted < MAX_KINSOKU_SHIFT
                && (items[break_at].ch.is_some_and(forbidden_at_line_start)
                    || items[break_at - 1].ch.is_some_and(forbidden_at_line_end))
            {
                break_at -= 1;
                shifted += 1;
            }
            // Give up on the shift when the moved items plus the current one
            // would overflow the new column too: overflowing the wrap budget
            // is worse than the kinsoku violation.
            let shifted_extent: f32 = items[break_at..i].iter().map(|it| it.extent).sum();
            if break_at < i && shifted_extent + item.extent > max_height {
                break_at = i;
            }
            column += 1;
            let mut new_cursor = 0.0;
            for k in break_at..i {
                placements[k] = (column, new_cursor);
                new_cursor += items[k].extent;
            }
            cursor = new_cursor;
            column_start = break_at;
        }
        placements.push((column, cursor));
        cursor += item.extent;
    }
    placements
}

/// Offset of a column's content along the column (vertical/inline) axis for
/// a given `text-align`. In `vertical-rl` the inline axis runs top->bottom, so
/// Left/Start anchor to the top, Right/End to the bottom and Center to the
/// middle of the wrap budget. `budget` is the column wrap height (the box
/// height); an unbounded budget (auto-width, columns are snug) yields no shift.
/// Justify yields no uniform shift here — its space is distributed between
/// cells per column by `justify_extra` in the placement loop.
pub fn align_offset_along_column(align: TextAlign, budget: f32, used: f32) -> f32 {
    if !budget.is_finite() || budget >= f32::MAX || budget <= 0.0 {
        return 0.0;
    }
    let slack = (budget - used).max(0.0);
    match align {
        TextAlign::Center => slack / 2.0,
        TextAlign::Right | TextAlign::End => slack,
        _ => 0.0,
    }
}

/// Extra along-column offset for the `k`-th cell (0-based, top->bottom) of a
/// justified column of `count` cells, spreading `slack` evenly across the
/// `count - 1` inter-cell gaps so the bottom cell reaches the column bottom.
/// A single-cell column (or no slack) gets no distribution.
pub fn justify_extra(k: usize, count: usize, slack: f32) -> f32 {
    if count <= 1 || slack <= 0.0 {
        return 0.0;
    }
    slack * k as f32 / (count - 1) as f32
}

const INTER_SCRIPT_SPACING_EM: f32 = 0.125;

#[derive(Debug, Clone, Copy)]
enum FlowScript {
    Upright,
    Rotated {
        starts_alphanumeric: bool,
        ends_alphanumeric: bool,
    },
}

/// Full-width punctuation that sets half-width in vertical flow: the glyph
/// occupies the leading (top) half of its em box, so the empty trailing half
/// is compressed away. Covers the ideographic comma and period plus the
/// closing brackets and quotes (jlreq closing-punctuation spacing).
fn sheds_trailing_aki(c: char) -> bool {
    matches!(
        c,
        '、' | '。'
            | '，'
            | '．'
            | '」'
            | '』'
            | '）'
            | '】'
            | '〕'
            | '〉'
            | '》'
            | '｝'
            | '〗'
            | '〙'
            | '’'
            | '”'
    )
}

/// Full-width opening punctuation that sets half-width in vertical flow: the
/// glyph occupies the trailing (bottom) half of its em box, so the empty
/// leading half above it is compressed away. Covers the opening brackets and
/// quotes mirrored from `sheds_trailing_aki` (jlreq opening-punctuation
/// spacing). The compressed cell keeps its glyph pulled up so the ink hugs the
/// preceding character.
fn sheds_leading_aki(c: char) -> bool {
    matches!(
        c,
        '「' | '『' | '（' | '【' | '〔' | '〈' | '《' | '｛' | '〖' | '〘' | '‘' | '“'
    )
}

/// Centered punctuation (jlreq class cl-05 中点類): the middle dot, the
/// full-width colon and the full-width semicolon are placed at the centre of
/// the em box in vertical writing rather than on the horizontal baseline.
fn is_centered_punctuation(c: char) -> bool {
    matches!(c, '・' | '･' | '：' | '；')
}

/// Flow-axis shift that centres a glyph's ink band within its em body: moves
/// the ink midpoint (`(ink_top + ink_bottom) / 2`) to the body midpoint.
fn centered_flow_shift(ink_top: f32, ink_bottom: f32, em_body: f32) -> f32 {
    em_body / 2.0 - (ink_top + ink_bottom) / 2.0
}

/// Japanese inter-script spacing at an upright CJK <-> rotated alphabetic or
/// numeric boundary. Punctuation and explicit whitespace do not create an
/// automatic gap. Use the smaller adjacent font size so a large neighboring
/// run cannot create a disproportionate gap.
fn inter_script_spacing(
    previous: FlowScript,
    previous_font_size: f32,
    next: FlowScript,
    next_font_size: f32,
) -> f32 {
    let boundary = matches!(
        (previous, next),
        (
            FlowScript::Upright,
            FlowScript::Rotated {
                starts_alphanumeric: true,
                ..
            }
        ) | (
            FlowScript::Rotated {
                ends_alphanumeric: true,
                ..
            },
            FlowScript::Upright
        )
    );
    if boundary {
        previous_font_size.min(next_font_size) * INTER_SCRIPT_SPACING_EM
    } else {
        0.0
    }
}

/// Offset that centres a local-y band on the column axis after the run is
/// rotated 90°. The draw-time path supplies the glyphs' actual ink bounds;
/// ascent/descent metrics are only the fallback for runs without visible ink.
pub fn rotated_baseline_shift(top: f32, bottom: f32) -> f32 {
    -(top + bottom) / 2.0
}

fn glyph_run_ink_bounds(
    font: &Font,
    glyphs: &[GlyphId],
    positions: &[SkPoint],
) -> Option<skia::Rect> {
    let mut bounds = vec![skia::Rect::default(); glyphs.len()];
    font.get_bounds(glyphs, &mut bounds, None);

    let mut ink = skia::Rect::new(f32::MAX, f32::MAX, f32::MIN, f32::MIN);
    for (bound, position) in bounds.iter().zip(positions) {
        if bound.right > bound.left && bound.bottom > bound.top {
            ink.left = ink.left.min(bound.left + position.x);
            ink.top = ink.top.min(bound.top + position.y);
            ink.right = ink.right.max(bound.right + position.x);
            ink.bottom = ink.bottom.max(bound.bottom + position.y);
        }
    }

    (ink.right > ink.left && ink.bottom > ink.top).then_some(ink)
}

fn rotated_run_baseline_shift(font: &Font, glyphs: &[GlyphId], positions: &[SkPoint]) -> f32 {
    if let Some(ink) = glyph_run_ink_bounds(font, glyphs, positions) {
        rotated_baseline_shift(ink.top, ink.bottom)
    } else {
        let (_, metrics) = font.metrics();
        rotated_baseline_shift(metrics.ascent, metrics.descent)
    }
}

/// Vertical offset from a cell's top edge to the glyph baseline for an upright
/// cell. Centres the glyph's line box within the em cell (as the Tate-chu-yoko
/// path does) instead of hanging it from the horizontal ascent: CJK faces have
/// an ascent larger than the em, so hanging from it pushes every glyph below
/// its cell and the whole column overflows its bounds.
fn upright_baseline_offset(ascent: f32, descent: f32, font_size: f32) -> f32 {
    font_size / 2.0 - (ascent + descent) / 2.0
}

fn upright_flow_ink_bounds(run: &ShapedRun, glyph: usize, count: usize) -> Option<(f32, f32)> {
    let base_x = run.positions[glyph].x;
    let positions: Vec<SkPoint> = run.positions[glyph..glyph + count]
        .iter()
        .map(|position| SkPoint::new(position.x - base_x, position.y))
        .collect();
    let ink = glyph_run_ink_bounds(&run.font, &run.glyphs[glyph..glyph + count], &positions)?;
    let (ascent, descent) = upright_centre_metrics(&run.font);
    let offset = upright_baseline_offset(ascent, descent, run.font.size());
    Some((ink.top + offset, ink.bottom + offset))
}

fn rotated_flow_ink_bounds(run: &ShapedRun) -> Option<(f32, f32)> {
    let ink = glyph_run_ink_bounds(&run.font, &run.glyphs, &run.positions)?;
    Some((ink.left, ink.right))
}

#[derive(Debug, Clone, Copy)]
pub enum CellKind {
    Upright {
        run: usize,
        glyph: usize,
        count: usize,
    },
    Rotated {
        run: usize,
    },
    TateChuYoko {
        /// Composite of one or more shaped runs (fallback fonts each add a
        /// run) laid side by side; `[run_start, run_start + run_count)`.
        run_start: usize,
        run_count: usize,
        scale: f32,
    },
    Warichu {
        /// Two half-size sub-lines stacked side by side within the column:
        /// runs `[run_start, run_start + first_count)` are the first (right)
        /// sub-line, the rest up to `run_start + run_count` the second (left).
        run_start: usize,
        run_count: usize,
        first_count: usize,
        /// UTF-16 length of the first sub-line's text (the split point,
        /// relative to the cell's `start`).
        first_chars: usize,
    },
}

/// One placed piece of the vertical flow. Offsets are UTF-16,
/// paragraph-relative (all spans concatenated), in original text space.
pub struct VerticalCell {
    pub kind: CellKind,
    pub paragraph: usize,
    pub span: usize,
    pub start: usize,
    pub end: usize,
    pub column: usize,
    pub top: f32,
    /// Advance along the column (vertical/flow axis) — from `vmtx` when
    /// available, else the shaped horizontal advance.
    pub extent: f32,
    /// Shaped horizontal glyph advance, used to centre the glyph on the
    /// column axis (independent of the vertical flow `extent`).
    pub h_advance: f32,
    /// Visible glyph-ink edges along the flow axis, relative to `top`.
    pub ink_top: f32,
    pub ink_bottom: f32,
    pub paint: usize,
    /// Span font size, for decoration bar geometry.
    pub font_size: f32,
    /// Span text decoration, painted as vertical bars along the column.
    pub decoration: Option<TextDecoration>,
    /// Extra flow-axis (vertical) shift applied to the drawn glyph only, used to
    /// pull half-width opening punctuation up into its compressed cell so its
    /// ink hugs the preceding character (jlreq leading aki removal). Zero for
    /// every other cell; never affects extent, caret, or position-data.
    pub glyph_flow_shift: f32,
}

/// A laid-out column, x measured from the *content* left edge (the content
/// block is anchored to the shape's right edge by consumers).
#[derive(Debug, Clone, Copy)]
pub struct VerticalColumn {
    pub x: f32,
    pub width: f32,
    /// Width of the sub-band that holds the base characters. Equals `width`
    /// unless the column reserves a ruby gutter, in which case base glyphs
    /// centre in `[x, x + base_width)` and ruby draws in the remaining
    /// `[x + base_width, x + width)` strip.
    pub base_width: f32,
}

/// A ruby annotation placed alongside one column of base characters.
/// Painted from `ruby_runs`; kept out of `cells` so base metrics, caret and
/// position-data are unaffected.
#[derive(Debug, Clone)]
pub struct RubyCell {
    pub run: usize,
    /// Glyph sub-range `[glyph_start, glyph_start + glyph_len)` into `run`.
    /// A base span that wraps across columns emits one `RubyCell` per column,
    /// each carrying the slice of the shared ruby run that belongs to that
    /// column's base characters.
    pub glyph_start: usize,
    pub glyph_len: usize,
    /// The glyph sub-range expressed as UTF-16 offsets into the span's
    /// (untrimmed) ruby string, from the shaped clusters — equal to the
    /// glyph indices for BMP readings, wider for surrogate pairs.
    pub utf16_start: usize,
    pub utf16_end: usize,
    pub paragraph: usize,
    pub span: usize,
    pub column: usize,
    /// Flow-axis (top, extent) of each base character this ruby annotates,
    /// in flow order, restricted to the annotated column. Group ruby spreads
    /// the annotation over the union; mono ruby maps ruby glyphs onto the
    /// individual segments.
    pub base_segments: Vec<(f32, f32)>,
    pub font_size: f32,
    pub paint: usize,
}

struct RubyColumnSegments {
    column: usize,
    paint: usize,
    segments: Vec<(f32, f32)>,
}

/// One emphasis mark (圏点 / bouten) drawn beside a base character. Kept out of
/// `cells` like ruby, so base metrics, caret and position-data never see it.
/// The mark glyph is the single-glyph `run`; it is centred on the base cell's
/// flow extent and drawn in the column's right-side gutter.
pub struct EmphasisMark {
    pub run: usize,
    pub column: usize,
    /// Flow-axis top and extent of the annotated base cell.
    pub top: f32,
    pub extent: f32,
    pub paint: usize,
}

pub struct VerticalLayout {
    pub runs: Vec<ShapedRun>,
    pub paints: Vec<skia::Paint>,
    pub cells: Vec<VerticalCell>,
    pub columns: Vec<VerticalColumn>,
    /// Shaped ruby annotation runs, indexed by `RubyCell::run`.
    pub ruby_runs: Vec<ShapedRun>,
    pub ruby_cells: Vec<RubyCell>,
    /// Shaped emphasis-mark runs (single glyph each), indexed by
    /// `EmphasisMark::run`.
    pub emphasis_runs: Vec<ShapedRun>,
    pub emphasis_marks: Vec<EmphasisMark>,
    /// Per paragraph: [start, end) range into `columns`.
    pub paragraph_columns: Vec<(usize, usize)>,
    /// Per paragraph: UTF-16 start offset of each span (paragraph-relative).
    pub span_utf16_starts: Vec<Vec<usize>>,
    pub width: f32,
    pub height: f32,
}

impl VerticalLayout {
    /// Content origin (top-left of the laid-out block) in the same
    /// coordinate space as `bounds`. In vertical-rl, block-start is the
    /// right edge, block-center is the horizontal center and block-end is
    /// the left edge.
    pub fn origin(&self, bounds: &Rect, align: VerticalAlign) -> (f32, f32) {
        (
            bounds.left + block_axis_offset(bounds.width(), self.width, align),
            bounds.top,
        )
    }
}

/// Horizontal offset of vertical content within its shape. The existing
/// top/center/bottom values describe block-start/center/end; for vertical-rl
/// those positions map to right/center/left respectively.
pub fn block_axis_offset(container_width: f32, content_width: f32, align: VerticalAlign) -> f32 {
    let slack = (container_width - content_width).max(0.0);
    match align {
        VerticalAlign::Top => slack,
        VerticalAlign::Center => slack / 2.0,
        VerticalAlign::Bottom => 0.0,
    }
}

/// The column-wrap limit for a vertical text content: auto-width shapes
/// grow to fit (columns never wrap), everything else wraps at the shape
/// height. This is the phase's explicit auto-size decision: auto-height
/// behaves like fixed under vertical writing for now.
pub fn wrap_height(text_content: &TextContent, height: f32) -> f32 {
    match text_content.grow_type() {
        GrowType::AutoWidth => f32::MAX,
        _ => f32::max(height, 1.0),
    }
}

/// Expand gaps between already-placed base cells for long ruby annotations.
///
/// This is deliberately post-placement and bounded: it only shifts later base
/// cells in the same span/column, and only into slack before the next cell (or
/// the column bottom). It avoids re-wrapping columns while making the base span
/// long enough for common long jukugo readings when there is room.
fn spread_ruby_base_cells(
    cells: &mut [VerticalCell],
    ruby_spans: &[(usize, usize, f32)],
    max_height: f32,
) {
    for (span_index, ruby_len, ruby_font_size) in ruby_spans {
        let ruby_line = *ruby_font_size * *ruby_len as f32;
        let mut columns: Vec<usize> = cells
            .iter()
            .filter(|cell| cell.span == *span_index)
            .map(|cell| cell.column)
            .collect();
        columns.sort_unstable();
        columns.dedup();

        for column in columns {
            let mut group: Vec<usize> = cells
                .iter()
                .enumerate()
                .filter(|(_, cell)| cell.span == *span_index && cell.column == column)
                .map(|(index, _)| index)
                .collect();
            if group.len() < 2 {
                continue;
            }
            group.sort_by(|a, b| {
                cells[*a]
                    .top
                    .partial_cmp(&cells[*b].top)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

            let first = group[0];
            let last = *group.last().unwrap();
            let base_top = cells[first].top;
            let base_bottom = cells[last].top + cells[last].extent;
            let base_extent = base_bottom - base_top;
            if ruby_line <= base_extent {
                continue;
            }

            let next_top = cells
                .iter()
                .enumerate()
                .filter(|(index, cell)| {
                    cell.column == column && !group.contains(index) && cell.top >= base_bottom
                })
                .map(|(_, cell)| cell.top)
                .min_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            let column_limit = if max_height.is_finite() && max_height < f32::MAX {
                max_height
            } else {
                f32::MAX
            };
            let limit = next_top.unwrap_or(column_limit);
            let spread = (ruby_line - base_extent).min((limit - base_bottom).max(0.0));
            if spread <= 0.0 {
                continue;
            }

            let gap = spread / (group.len() - 1) as f32;
            for (position, index) in group.iter().enumerate().skip(1) {
                cells[*index].top += gap * position as f32;
            }
        }
    }
}

/// Split a TCY `digits` span into pieces: maximal ASCII-digit runs of
/// 2..=max characters become upright composites, everything else keeps the
/// normal vertical layout. Returns (piece text, span-relative UTF-16 start,
/// tcy).
fn split_digit_runs(text: &str, max: usize) -> Vec<(String, usize, bool)> {
    let mut pieces: Vec<(String, usize, bool)> = Vec::new();
    let mut utf16 = 0usize;
    let mut current = String::new();
    let mut current_start = 0usize;
    let mut current_digit = false;
    for c in text.chars() {
        let digit = c.is_ascii_digit();
        if current.is_empty() {
            current_start = utf16;
            current_digit = digit;
        } else if digit != current_digit {
            pieces.push((std::mem::take(&mut current), current_start, current_digit));
            current_start = utf16;
            current_digit = digit;
        }
        current.push(c);
        utf16 += c.len_utf16();
    }
    if !current.is_empty() {
        pieces.push((current, current_start, current_digit));
    }
    for piece in pieces.iter_mut() {
        if piece.2 {
            let len = piece.0.chars().count();
            piece.2 = (2..=max).contains(&len);
        }
    }
    pieces
}

/// Compose `piece` (a whole TCY span or a digit run inside one) into one
/// upright composite cell, shaping with the first family that covers the
/// piece and composing any fallback runs side by side. Returns false when
/// the composite would compress below `MIN_TCY_SCALE`; the caller then
/// falls back to the normal vertical segmentation.
#[allow(clippy::too_many_arguments)]
fn try_push_tcy_composite(
    piece: &str,
    piece_utf16_start: usize,
    span: &TextSpan,
    span_utf16_offset: usize,
    paragraph_index: usize,
    span_index: usize,
    paint_index: usize,
    families: &[String],
    font_provider: &TypefaceFontProvider,
    fallback_mgr: &FontMgr,
    runs: &mut Vec<ShapedRun>,
    para_cells: &mut Vec<VerticalCell>,
    items: &mut Vec<FlowItem>,
    scripts: &mut Vec<FlowScript>,
    trailing_spacings: &mut Vec<f32>,
) -> bool {
    let letter_spacing = span.letter_spacing;
    let probe = piece.chars().next().unwrap_or(' ');
    let candidates = || {
        families.iter().filter_map(|family| {
            font_provider.match_family_style(family, skia::FontStyle::default())
        })
    };
    // Prefer a face that covers the whole run; else one covering the first
    // character; else the span's own face. Any glyph still uncovered is
    // shaped through the fallback manager, which adds extra runs that
    // compose into the same upright cell.
    let typeface = candidates()
        .find(|tf| piece.chars().all(|c| tf.unichar_to_glyph(c as i32) != 0))
        .or_else(|| candidates().find(|tf| tf.unichar_to_glyph(probe as i32) != 0))
        .or_else(|| {
            font_provider.match_family_style(families[0].as_str(), skia::FontStyle::default())
        });
    let Some(typeface) = typeface else {
        return false;
    };
    let font = Font::new(typeface, span.font_size);
    let mut shaped = shape_segment(
        piece,
        &font,
        false,
        span.font_features,
        fallback_mgr.clone(),
    );
    if shaped.is_empty() {
        return false;
    }
    let em = span.font_size.max(1.0);
    let mut combined_advance = 0.0f32;
    let mut run_height = 1.0f32;
    for run in &mut shaped {
        if letter_spacing != 0.0 {
            for (i, position) in run.positions.iter_mut().enumerate() {
                position.x += letter_spacing * i as f32;
            }
            run.advance += letter_spacing * run.glyphs.len() as f32;
        }
        let (_, metrics) = run.font.metrics();
        run_height = run_height.max(metrics.descent - metrics.ascent);
        combined_advance += run.advance;
    }
    // Letter-spacing also separates adjacent fallback runs.
    if letter_spacing != 0.0 && shaped.len() > 1 {
        combined_advance += letter_spacing * (shaped.len() - 1) as f32;
    }
    let scale = (em / combined_advance.max(1.0))
        .min(em / run_height.max(1.0))
        .min(1.0);
    // Width limit: a run wide enough to force the composite below
    // MIN_TCY_SCALE would be squished unreadably and is not tate-chu-yoko
    // material (it exceeds the 2-4 character span the form is meant for).
    if scale < MIN_TCY_SCALE {
        return false;
    }
    let extent = em + letter_spacing;
    let run_start = runs.len();
    let run_count = shaped.len();
    for run in shaped {
        runs.push(run);
    }
    let start = span_utf16_offset + piece_utf16_start;
    let end = start + piece.encode_utf16().count();
    para_cells.push(VerticalCell {
        kind: CellKind::TateChuYoko {
            run_start,
            run_count,
            scale,
        },
        paragraph: paragraph_index,
        span: span_index,
        start,
        end,
        column: 0,
        top: 0.0,
        extent,
        h_advance: combined_advance * scale,
        ink_top: 0.0,
        ink_bottom: em,
        paint: paint_index,
        font_size: span.font_size,
        decoration: span.text_decoration,
        glyph_flow_shift: 0.0,
    });
    items.push(FlowItem { extent, ch: None });
    scripts.push(FlowScript::Upright);
    trailing_spacings.push(letter_spacing);
    true
}

/// Lay out the whole content vertically. Pure of global state: fonts come
/// through the provider/fallback arguments so native tests can supply
/// their own.
pub fn layout_vertical(
    text_content: &TextContent,
    max_height: f32,
    font_provider: &TypefaceFontProvider,
    fallback_mgr: FontMgr,
    fallback_families: &[String],
    bounds: Rect,
) -> VerticalLayout {
    let mut runs: Vec<ShapedRun> = Vec::new();
    let mut paints: Vec<skia::Paint> = Vec::new();
    let mut cells: Vec<VerticalCell> = Vec::new();
    let mut columns: Vec<VerticalColumn> = Vec::new();
    let mut paragraph_columns: Vec<(usize, usize)> = Vec::new();
    let mut span_utf16_starts: Vec<Vec<usize>> = Vec::new();

    for (paragraph_index, paragraph) in text_content.paragraphs().iter().enumerate() {
        let line_height = if paragraph.line_height() > 0.0 {
            paragraph.line_height()
        } else {
            1.2
        };
        let max_font_size = paragraph
            .children()
            .iter()
            .map(|s| s.font_size)
            .fold(12.0, f32::max);
        let column_advance = max_font_size * line_height;

        // Ruby (furigana) reserves a gutter to the right of the base band
        // when any span in the paragraph carries an annotation, keeping the
        // base characters aligned across the whole column run (jlreq group
        // ruby). Ruby is set at half the base em.
        let paragraph_has_ruby = paragraph
            .children()
            .iter()
            .any(|s| !s.ruby.trim().is_empty());
        let ruby_gutter = if paragraph_has_ruby {
            max_font_size * RUBY_FONT_SCALE
        } else {
            0.0
        };
        // Emphasis marks (bouten) share the right-side gutter with ruby; when
        // both are present the wider reservation wins.
        let paragraph_has_emphasis = paragraph
            .children()
            .iter()
            .any(|s| !s.text_emphasis.is_none());
        let emphasis_gutter = if paragraph_has_emphasis {
            max_font_size * EMPHASIS_FONT_SCALE
        } else {
            0.0
        };
        let column_width = column_advance + ruby_gutter.max(emphasis_gutter);

        // Cells of this paragraph, parallel to `items`, placed after
        // column planning.
        let mut para_cells: Vec<VerticalCell> = Vec::new();
        let mut items: Vec<FlowItem> = Vec::new();
        let mut scripts: Vec<FlowScript> = Vec::new();
        let mut trailing_spacings: Vec<f32> = Vec::new();
        let mut span_starts: Vec<usize> = Vec::new();
        let mut span_utf16_offset = 0usize;
        let ruby_spans: Vec<(usize, usize, f32)> = paragraph
            .children()
            .iter()
            .enumerate()
            .filter_map(|(span_index, span)| {
                let ruby_len = span.ruby.trim().chars().count();
                (ruby_len > 0).then_some((span_index, ruby_len, span.font_size * RUBY_FONT_SCALE))
            })
            .collect();

        for (span_index, span) in paragraph.children().iter().enumerate() {
            span_starts.push(span_utf16_offset);
            let text = span.apply_text_transform();
            if text.is_empty() {
                continue;
            }
            paints.push(merge_fills(&span.fills, bounds));
            let paint_index = paints.len() - 1;

            // Candidate families: the span's own font first, then the
            // registered fallback fonts (Noto etc.). The typeface font
            // provider does no per-character fallback, so pick the first
            // family that covers the whole segment (falling back to one that
            // covers its first character).
            let mut families = vec![format!("{}", span.font_family)];
            families.extend(fallback_families.iter().cloned());

            let orientation = span.text_orientation;
            let letter_spacing = span.letter_spacing;
            if span.text_combine_upright == TextCombineUpright::All
                && try_push_tcy_composite(
                    &text,
                    0,
                    span,
                    span_utf16_offset,
                    paragraph_index,
                    span_index,
                    paint_index,
                    &families,
                    font_provider,
                    &fallback_mgr,
                    &mut runs,
                    &mut para_cells,
                    &mut items,
                    &mut scripts,
                    &mut trailing_spacings,
                )
            {
                span_utf16_offset += text.encode_utf16().count();
                continue;
            }
            // Warichu (割注): the span becomes one composite cell holding two
            // half-size sub-lines laid side by side within the column (the
            // first sub-line on the right, jlreq reading order). The split is
            // balanced by character count with the first line the longer one,
            // nudged so the sub-lines respect kinsoku.
            if span.warichu && text.chars().count() >= 2 {
                let candidates = || {
                    families.iter().filter_map(|family| {
                        font_provider.match_family_style(family, skia::FontStyle::default())
                    })
                };
                let probe = text.chars().next().unwrap_or(' ');
                let typeface = candidates()
                    .find(|tf| text.chars().all(|c| tf.unichar_to_glyph(c as i32) != 0))
                    .or_else(|| candidates().find(|tf| tf.unichar_to_glyph(probe as i32) != 0))
                    .or_else(|| {
                        font_provider
                            .match_family_style(families[0].as_str(), skia::FontStyle::default())
                    });
                if let Some(typeface) = typeface {
                    let half_size = span.font_size * WARICHU_FONT_SCALE;
                    let font = Font::new(typeface, half_size);
                    let split_chars = warichu_split_chars(&text);
                    let split_utf8 = text
                        .char_indices()
                        .nth(split_chars)
                        .map(|(i, _)| i)
                        .unwrap_or(text.len());
                    let (first_text, second_text) = text.split_at(split_utf8);
                    let first_chars = first_text.encode_utf16().count();
                    let mut first_runs = shape_segment(
                        first_text,
                        &font,
                        true,
                        span.font_features,
                        fallback_mgr.clone(),
                    );
                    let mut second_runs = shape_segment(
                        second_text,
                        &font,
                        true,
                        span.font_features,
                        fallback_mgr.clone(),
                    );
                    if !first_runs.is_empty() && !second_runs.is_empty() {
                        let first_extent: f32 = first_runs.iter().map(|r| r.advance).sum();
                        let second_extent: f32 = second_runs.iter().map(|r| r.advance).sum();
                        let extent = first_extent.max(second_extent) + letter_spacing;
                        let run_start = runs.len();
                        let first_count = first_runs.len();
                        let run_count = first_count + second_runs.len();
                        runs.append(&mut first_runs);
                        runs.append(&mut second_runs);
                        let end = span_utf16_offset + text.encode_utf16().count();
                        para_cells.push(VerticalCell {
                            kind: CellKind::Warichu {
                                run_start,
                                run_count,
                                first_count,
                                first_chars,
                            },
                            paragraph: paragraph_index,
                            span: span_index,
                            start: span_utf16_offset,
                            end,
                            column: 0,
                            top: 0.0,
                            extent,
                            // Two half-em sub-columns side by side fill the em.
                            h_advance: span.font_size,
                            ink_top: 0.0,
                            ink_bottom: extent - letter_spacing,
                            paint: paint_index,
                            font_size: span.font_size,
                            decoration: span.text_decoration,
                            glyph_flow_shift: 0.0,
                        });
                        items.push(FlowItem { extent, ch: None });
                        scripts.push(FlowScript::Upright);
                        trailing_spacings.push(letter_spacing);
                        span_utf16_offset += text.encode_utf16().count();
                        continue;
                    }
                }
            }
            // `digits` combines runs of 2..=max consecutive ASCII digits
            // (max 4, or 2/3 for the counted variants) into one upright
            // composite; the rest of the span (and every other span) flows
            // through the normal orientation segmentation.
            let pieces: Vec<(String, usize, bool)> =
                if let Some(max) = span.text_combine_upright.digits_max() {
                    split_digit_runs(&text, max)
                } else {
                    vec![(text.clone(), 0, false)]
                };
            for (piece_text, piece_utf16_start, piece_tcy) in &pieces {
                let piece_base = span_utf16_offset + piece_utf16_start;
                if *piece_tcy
                    && try_push_tcy_composite(
                        piece_text,
                        *piece_utf16_start,
                        span,
                        span_utf16_offset,
                        paragraph_index,
                        span_index,
                        paint_index,
                        &families,
                        font_provider,
                        &fallback_mgr,
                        &mut runs,
                        &mut para_cells,
                        &mut items,
                        &mut scripts,
                        &mut trailing_spacings,
                    )
                {
                    continue;
                }
                for segment in segment_by_orientation(piece_text, orientation) {
                    let probe = segment.text.chars().next().unwrap_or(' ');
                    let typeface = families
                        .iter()
                        .filter_map(|family| {
                            font_provider.match_family_style(family, skia::FontStyle::default())
                        })
                        .find(|tf| tf.unichar_to_glyph(probe as i32) != 0)
                        .or_else(|| {
                            font_provider.match_family_style(
                                families[0].as_str(),
                                skia::FontStyle::default(),
                            )
                        });
                    let Some(typeface) = typeface else {
                        continue;
                    };
                    let font = Font::new(typeface, span.font_size);
                    let shaped = shape_segment(
                        &segment.text,
                        &font,
                        segment.upright,
                        span.font_features,
                        fallback_mgr.clone(),
                    );

                    // Map UTF-8 offsets in the segment text to UTF-16 offsets
                    // in the span text.
                    let utf8_to_utf16 = |utf8: usize| -> usize {
                        segment.utf16_start
                            + segment.text[..utf8.min(segment.text.len())]
                                .chars()
                                .map(char::len_utf16)
                                .sum::<usize>()
                    };

                    for mut run in shaped {
                        let run_index = runs.len();
                        let seg_utf16_end = utf8_to_utf16(run.utf8_range.end);
                        if segment.upright {
                            let vmetrics = vertical_metrics(&run.font);
                            // vpal deltas apply here in layout, not in the
                            // shaper: SkShaper shapes on a horizontal line,
                            // where vertical GPOS positioning never fires.
                            let vpal = (span.font_features == FontFeatures::Vpal)
                                .then(|| vpal_table(&run.font))
                                .flatten();
                            // Group glyphs by cluster so combining sequences
                            // stay in one cell.
                            let mut glyph = 0usize;
                            while glyph < run.glyphs.len() {
                                let cluster = run.clusters[glyph];
                                let mut count = 1;
                                while glyph + count < run.glyphs.len()
                                    && run.clusters[glyph + count] == cluster
                                {
                                    count += 1;
                                }
                                let next_cluster_utf8 = run
                                    .clusters
                                    .get(glyph + count)
                                    .map(|c| *c as usize)
                                    .unwrap_or(run.utf8_range.end);
                                let h_advance: f32 =
                                    run.advances[glyph..glyph + count].iter().sum();
                                let h_advance = if h_advance > 0.0 {
                                    h_advance
                                } else {
                                    span.font_size
                                };
                                // Flow down the column by the true vertical
                                // advance when the font has `vmtx`, else the
                                // horizontal advance (exact for full-width CJK).
                                // Letter-spacing widens the gap after each cluster.
                                let extent = vmetrics
                                    .as_ref()
                                    .map(|vm| {
                                        run.glyphs[glyph..glyph + count]
                                            .iter()
                                            .map(|g| vm.advance(*g, span.font_size))
                                            .sum::<f32>()
                                    })
                                    .filter(|v| *v > 0.0)
                                    .unwrap_or(h_advance);
                                // vpal: the font's advance delta tightens the
                                // cell and its placement delta lifts the drawn
                                // ink to keep it inside. The tightened extent
                                // flows into caret, position-data and the aki
                                // sheds (which skip already-half-width cells).
                                let vpal_delta = vpal.as_ref().and_then(|table| {
                                    table.cluster_delta(
                                        &run.glyphs[glyph..glyph + count],
                                        span.font_size,
                                    )
                                });
                                let extent = extent
                                    + vpal_delta.map(|(advance, _)| advance).unwrap_or(0.0)
                                    + letter_spacing;
                                let vpal_flow_shift =
                                    vpal_delta.map(|(_, shift)| shift).unwrap_or(0.0);
                                let start = piece_base + utf8_to_utf16(cluster as usize);
                                let end = piece_base + utf8_to_utf16(next_cluster_utf8);
                                let ch = segment.text[(cluster as usize)..].chars().next();
                                let (mut ink_top, mut ink_bottom) =
                                    upright_flow_ink_bounds(&run, glyph, count)
                                        .unwrap_or((0.0, extent - letter_spacing));
                                ink_top += vpal_flow_shift;
                                ink_bottom += vpal_flow_shift;
                                // Centre middle-dot / colon / semicolon ink in the
                                // em body; the shift moves the drawn glyph only.
                                // A vpal-covered glyph keeps the font's own
                                // centring instead.
                                let glyph_flow_shift = if vpal_delta.is_none()
                                    && ch.is_some_and(is_centered_punctuation)
                                {
                                    let shift = centered_flow_shift(
                                        ink_top,
                                        ink_bottom,
                                        extent - letter_spacing,
                                    );
                                    ink_top += shift;
                                    ink_bottom += shift;
                                    shift
                                } else {
                                    vpal_flow_shift
                                };
                                para_cells.push(VerticalCell {
                                    kind: CellKind::Upright {
                                        run: run_index,
                                        glyph,
                                        count,
                                    },
                                    paragraph: paragraph_index,
                                    span: span_index,
                                    start,
                                    end,
                                    column: 0,
                                    top: 0.0,
                                    extent,
                                    h_advance,
                                    ink_top,
                                    ink_bottom,
                                    paint: paint_index,
                                    font_size: span.font_size,
                                    decoration: span.text_decoration,
                                    glyph_flow_shift,
                                });
                                items.push(FlowItem { extent, ch });
                                scripts.push(FlowScript::Upright);
                                trailing_spacings.push(letter_spacing);
                                glyph += count;
                            }
                        } else {
                            // Spread the sideways glyphs down the column by
                            // letter-spacing (post-rotation +x runs down the
                            // column), matching the per-glyph horizontal spacing.
                            let extent = if letter_spacing != 0.0 {
                                for (i, position) in run.positions.iter_mut().enumerate() {
                                    position.x += letter_spacing * i as f32;
                                }
                                run.advance + letter_spacing * run.glyphs.len() as f32
                            } else {
                                run.advance
                            };
                            let run_text = &segment.text[run.utf8_range.clone()];
                            let starts_alphanumeric =
                                run_text.chars().next().is_some_and(char::is_alphanumeric);
                            let ends_alphanumeric = run_text
                                .chars()
                                .next_back()
                                .is_some_and(char::is_alphanumeric);
                            let start = piece_base + utf8_to_utf16(run.utf8_range.start);
                            let (ink_top, ink_bottom) = rotated_flow_ink_bounds(&run)
                                .unwrap_or((0.0, extent - letter_spacing));
                            para_cells.push(VerticalCell {
                                kind: CellKind::Rotated { run: run_index },
                                paragraph: paragraph_index,
                                span: span_index,
                                start,
                                end: piece_base + seg_utf16_end,
                                column: 0,
                                top: 0.0,
                                extent,
                                // Rotated runs draw from `run.positions`; the
                                // centring path doesn't read `h_advance`.
                                h_advance: run.advance,
                                ink_top,
                                ink_bottom,
                                paint: paint_index,
                                font_size: span.font_size,
                                decoration: span.text_decoration,
                                glyph_flow_shift: 0.0,
                            });
                            items.push(FlowItem { extent, ch: None });
                            scripts.push(FlowScript::Rotated {
                                starts_alphanumeric,
                                ends_alphanumeric,
                            });
                            trailing_spacings.push(letter_spacing);
                        }
                        runs.push(run);
                    }
                }
            }
            span_utf16_offset += text.encode_utf16().count();
        }

        // Adjust the preceding cell's flow advance so the *visible ink* edges
        // have the target gap. Logical advances alone are asymmetric around
        // mixed fonts/glyphs (e.g. `うpenあ`) because their side bearings differ.
        // Preserve the preceding cell's explicit trailing letter-spacing.
        for i in 1..para_cells.len() {
            let target_gap = inter_script_spacing(
                scripts[i - 1],
                para_cells[i - 1].font_size,
                scripts[i],
                para_cells[i].font_size,
            );
            if target_gap > 0.0 {
                let previous = &para_cells[i - 1];
                let natural_gap_without_letter_spacing = previous.extent - trailing_spacings[i - 1]
                    + para_cells[i].ink_top
                    - previous.ink_bottom;
                let correction = target_gap - natural_gap_without_letter_spacing;
                para_cells[i - 1].extent = (previous.extent + correction).max(0.0);
                items[i - 1].extent = para_cells[i - 1].extent;
            }
        }

        // jlreq punctuation aki: full-width closing brackets, the ideographic
        // comma and the ideographic period occupy the leading half of their em
        // box in vertical flow, leaving the trailing half empty. Set them
        // half-width so the gap after 、。」 collapses (solid setting no longer
        // leaves a full em after every punctuation mark). Two adjacent such
        // marks then take one em together. Letter-spacing is preserved.
        for i in 0..para_cells.len() {
            let Some(ch) = items[i].ch else {
                continue;
            };
            let closing = sheds_trailing_aki(ch);
            let opening = sheds_leading_aki(ch);
            if !closing && !opening {
                continue;
            }
            // Pairwise aki (JIS X 4051 / jlreq cl-02 x cl-01): a closing mark
            // followed by an opening bracket keeps a half-em aki between them.
            // The closing cell sheds its trailing half, so the opening keeps
            // its full em here instead of shedding its leading half too, which
            // would set the pair solid. Middle-dot neighbours need no rule:
            // their centred ink leaves the quarter aki jlreq asks for.
            if opening && i > 0 && items[i - 1].ch.is_some_and(sheds_trailing_aki) {
                continue;
            }
            let target = 0.5 * para_cells[i].font_size + trailing_spacings[i];
            if target >= para_cells[i].extent {
                continue;
            }
            // Opening punctuation keeps its ink in the trailing half of the em,
            // so pulling it up by the shed amount lands the glyph inside the
            // compressed cell and hugs the preceding character. Closing
            // punctuation already sits in the leading half; no shift is needed.
            if opening {
                para_cells[i].glyph_flow_shift += -(para_cells[i].extent - target);
            }
            para_cells[i].extent = target;
            items[i].extent = target;
        }

        // Long ruby with no slack: grow the base span's flow extent *before*
        // column planning so the wrap itself makes room (forced spreading).
        // The growth becomes inter-character gaps, so only the cells before
        // the last one grow. Single-character bases keep the capped-overhang
        // behaviour of the post-placement pass.
        for (span_index, ruby_len, ruby_font_size) in &ruby_spans {
            let indices: Vec<usize> = para_cells
                .iter()
                .enumerate()
                .filter(|(_, cell)| cell.span == *span_index)
                .map(|(index, _)| index)
                .collect();
            if indices.len() < 2 {
                continue;
            }
            let ruby_line = *ruby_font_size * *ruby_len as f32;
            let base_total: f32 = indices.iter().map(|index| para_cells[*index].extent).sum();
            let deficit = ruby_line - base_total;
            if deficit <= 0.0 {
                continue;
            }
            let gap = deficit / (indices.len() - 1) as f32;
            for index in &indices[..indices.len() - 1] {
                para_cells[*index].extent += gap;
                items[*index].extent += gap;
            }
        }

        let placements = plan_columns(&items, max_height);
        let columns_used = placements.last().map(|(c, _)| c + 1).unwrap_or(1);

        let column_base = columns.len();
        for _ in 0..columns_used {
            columns.push(VerticalColumn {
                x: 0.0,
                width: column_width,
                base_width: column_advance,
            });
        }
        paragraph_columns.push((column_base, column_base + columns_used));

        // Align each column's cells along the vertical (inline) axis per the
        // paragraph's text-align. The wrap height `max_height` is the budget;
        // a column's used length is its farthest cell bottom.
        let text_align = paragraph.text_align();
        let mut column_used = vec![0.0f32; columns_used];
        let mut column_counts = vec![0usize; columns_used];
        for (item, (column, top)) in items.iter().zip(placements.iter()) {
            column_used[*column] = column_used[*column].max(top + item.extent);
            column_counts[*column] += 1;
        }
        let column_offset: Vec<f32> = column_used
            .iter()
            .map(|used| align_offset_along_column(text_align, max_height, *used))
            .collect();

        // Justify stretches every column but the last (the last "line") to
        // fill the wrap budget; a snug auto-width budget has no slack.
        let justify = matches!(text_align, TextAlign::Justify)
            && max_height.is_finite()
            && max_height < f32::MAX
            && max_height > 0.0;
        let last_column = columns_used.saturating_sub(1);
        let mut column_seen = vec![0usize; columns_used];
        let paragraph_cell_start = cells.len();

        for (mut cell, (column, top)) in para_cells.into_iter().zip(placements) {
            let extra = if justify && column != last_column {
                let slack = (max_height - column_used[column]).max(0.0);
                justify_extra(column_seen[column], column_counts[column], slack)
            } else {
                0.0
            };
            column_seen[column] += 1;
            cell.column = column_base + column;
            cell.top = top + column_offset[column] + extra;
            cells.push(cell);
        }
        spread_ruby_base_cells(&mut cells[paragraph_cell_start..], &ruby_spans, max_height);

        span_utf16_starts.push(span_starts);
    }

    // Columns advance right->left: column 0 is the rightmost.
    let width: f32 = columns.iter().map(|c| c.width).sum();
    let mut right = width;
    for column in columns.iter_mut() {
        right -= column.width;
        column.x = right;
    }

    // Ruby (furigana) post-pass. Runs after column placement because a ruby
    // annotation's strip is positioned from its base characters' final column
    // and flow extent. Group ruby: one annotation over the whole span. A base
    // span that wraps across columns emits one `RubyCell` per column, sharing
    // the shaped ruby run; its glyphs are split across the columns in
    // proportion to each column's base-character count.
    let mut ruby_runs: Vec<ShapedRun> = Vec::new();
    let mut ruby_cells: Vec<RubyCell> = Vec::new();
    for (paragraph_index, paragraph) in text_content.paragraphs().iter().enumerate() {
        for (span_index, span) in paragraph.children().iter().enumerate() {
            let ruby_text = span.ruby.trim();
            if ruby_text.is_empty() {
                continue;
            }
            // Base characters of this span grouped by column, in flow (column
            // index) order; segments within a column sorted along the flow.
            let mut span_columns: Vec<RubyColumnSegments> = Vec::new();
            for cell in &cells {
                if cell.paragraph != paragraph_index || cell.span != span_index {
                    continue;
                }
                match span_columns
                    .iter_mut()
                    .find(|data| data.column == cell.column)
                {
                    Some(data) => data.segments.push((cell.top, cell.extent)),
                    None => span_columns.push(RubyColumnSegments {
                        column: cell.column,
                        paint: cell.paint,
                        segments: vec![(cell.top, cell.extent)],
                    }),
                }
            }
            if span_columns.is_empty() {
                continue;
            }
            span_columns.sort_by_key(|data| data.column);
            for data in span_columns.iter_mut() {
                data.segments
                    .sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
            }

            let ruby_font_size = span.font_size * RUBY_FONT_SCALE;
            let probe = ruby_text.chars().next().unwrap_or(' ');
            let mut families = vec![format!("{}", span.font_family)];
            families.extend(fallback_families.iter().cloned());
            let typeface = families
                .iter()
                .filter_map(|family| {
                    font_provider.match_family_style(family, skia::FontStyle::default())
                })
                .find(|tf| tf.unichar_to_glyph(probe as i32) != 0)
                .or_else(|| {
                    font_provider
                        .match_family_style(families[0].as_str(), skia::FontStyle::default())
                });
            let Some(typeface) = typeface else {
                continue;
            };
            let font = Font::new(typeface, ruby_font_size);
            let mut shaped = shape_segment(
                ruby_text,
                &font,
                true,
                span.font_features,
                fallback_mgr.clone(),
            );
            if shaped.is_empty() {
                continue;
            }
            let run_index = ruby_runs.len();
            let run = shaped.remove(0);
            let glyph_total = run.glyphs.len();
            // UTF-16 offset into the span's (untrimmed) ruby string for a
            // glyph boundary, through the shaped clusters (UTF-8 offsets
            // into the trimmed text) — glyph index != char offset for
            // surrogate-pair readings.
            let trim_utf16 = span.ruby[..span.ruby.len() - span.ruby.trim_start().len()]
                .encode_utf16()
                .count();
            let glyph_to_utf16 = |glyph: usize| -> usize {
                let utf8 = if glyph >= glyph_total {
                    ruby_text.len()
                } else {
                    (run.clusters[glyph] as usize).min(ruby_text.len())
                };
                trim_utf16 + ruby_text[..utf8].encode_utf16().count()
            };

            // Split the ruby glyphs across the base columns by cumulative
            // base-character proportion, so no glyph is dropped and the last
            // column takes the remainder.
            let base_total: usize = span_columns.iter().map(|data| data.segments.len()).sum();
            let mut assigned = 0usize;
            let mut base_seen = 0usize;
            for data in span_columns {
                base_seen += data.segments.len();
                let boundary = if base_total == 0 {
                    glyph_total
                } else {
                    ((glyph_total as f32 * base_seen as f32 / base_total as f32).round() as usize)
                        .min(glyph_total)
                };
                let glyph_len = boundary.saturating_sub(assigned);
                if glyph_len > 0 {
                    ruby_cells.push(RubyCell {
                        run: run_index,
                        glyph_start: assigned,
                        glyph_len,
                        utf16_start: glyph_to_utf16(assigned),
                        utf16_end: glyph_to_utf16(boundary),
                        paragraph: paragraph_index,
                        span: span_index,
                        column: data.column,
                        base_segments: data.segments,
                        font_size: ruby_font_size,
                        paint: data.paint,
                    });
                }
                assigned = boundary;
            }
            ruby_runs.push(run);
        }
    }

    // Emphasis marks (圏点 / bouten): one mark glyph per base cell of every
    // span that carries `text_emphasis`. The mark is shaped once per span and
    // drawn beside each Upright base cell in the right-side gutter. Like ruby,
    // marks stay out of `cells` so base metrics and the editor are untouched.
    // Whitespace cells get no mark (CSS `text-emphasis` behaviour).
    let mut emphasis_runs: Vec<ShapedRun> = Vec::new();
    let mut emphasis_marks: Vec<EmphasisMark> = Vec::new();
    for (paragraph_index, paragraph) in text_content.paragraphs().iter().enumerate() {
        for (span_index, span) in paragraph.children().iter().enumerate() {
            let Some(mark) = span.text_emphasis.mark_char() else {
                continue;
            };
            let mark_font_size = span.font_size * EMPHASIS_FONT_SCALE;
            let mut families = vec![format!("{}", span.font_family)];
            families.extend(fallback_families.iter().cloned());
            let typeface = families
                .iter()
                .filter_map(|family| {
                    font_provider.match_family_style(family, skia::FontStyle::default())
                })
                .find(|tf| tf.unichar_to_glyph(mark as i32) != 0)
                .or_else(|| {
                    font_provider
                        .match_family_style(families[0].as_str(), skia::FontStyle::default())
                });
            let Some(typeface) = typeface else {
                continue;
            };
            let font = Font::new(typeface, mark_font_size);
            let mut shaped = shape_segment(
                &mark.to_string(),
                &font,
                true,
                FontFeatures::None,
                fallback_mgr.clone(),
            );
            if shaped.is_empty() || shaped[0].glyphs.is_empty() {
                continue;
            }
            let run_index = emphasis_runs.len();
            emphasis_runs.push(shaped.remove(0));
            let span_start = span_utf16_starts[paragraph_index][span_index];
            for cell in &cells {
                if cell.paragraph != paragraph_index
                    || cell.span != span_index
                    || !matches!(cell.kind, CellKind::Upright { .. })
                {
                    continue;
                }
                if utf16_range_is_whitespace(
                    &span.text,
                    cell.start - span_start,
                    cell.end - span_start,
                ) {
                    continue;
                }
                emphasis_marks.push(EmphasisMark {
                    run: run_index,
                    column: cell.column,
                    top: cell.top,
                    extent: cell.extent,
                    paint: cell.paint,
                });
            }
        }
    }

    let height = cells
        .iter()
        .map(|c| c.top + c.extent)
        .fold(0.0f32, f32::max);

    VerticalLayout {
        runs,
        paints,
        cells,
        columns,
        ruby_runs,
        ruby_cells,
        emphasis_runs,
        emphasis_marks,
        paragraph_columns,
        span_utf16_starts,
        width,
        height,
    }
}

/// Ruby annotation font size relative to the base em (jlreq default half).
const RUBY_FONT_SCALE: f32 = 0.5;

/// Emphasis-mark (圏点) font size relative to the base em.
const EMPHASIS_FONT_SCALE: f32 = 0.5;

/// Warichu (割注) sub-line font size relative to the base em; two half-size
/// sub-columns side by side fill the base em width.
const WARICHU_FONT_SCALE: f32 = 0.5;

/// Char index where a warichu run splits into its two sub-lines: the
/// balanced midpoint (first line longer), nudged so the second sub-line
/// does not start with a line-start-prohibited character and the first
/// does not end with a line-end-prohibited one. Nudging forward pulls the
/// offending mark up into the first sub-line (jlreq); backward is the
/// fallback, and the midpoint stands when no split satisfies kinsoku.
fn warichu_split_chars(text: &str) -> usize {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let mid = n.div_ceil(2);
    let valid = |split: usize| {
        split >= 1
            && split < n
            && !forbidden_at_line_start(chars[split])
            && !forbidden_at_line_end(chars[split - 1])
    };
    if valid(mid) {
        return mid;
    }
    for distance in 1..n {
        if valid(mid + distance) {
            return mid + distance;
        }
        if mid > distance && valid(mid - distance) {
            return mid - distance;
        }
    }
    mid
}

/// True when the text is entirely whitespace over the given UTF-16 range
/// (text-relative offsets). Emphasis marks skip such cells.
fn utf16_range_is_whitespace(text: &str, start: usize, end: usize) -> bool {
    let mut offset = 0;
    for c in text.chars() {
        if offset >= end {
            break;
        }
        let len = c.len_utf16();
        if offset + len > start && !c.is_whitespace() {
            return false;
        }
        offset += len;
    }
    true
}

/// Minimum tate-chu-yoko composite scale. A run that would compress below this
/// (roughly wider than 2 em) is too long to combine and falls back to normal
/// vertical layout.
const MIN_TCY_SCALE: f32 = 0.5;

/// Distribute `count` ruby glyphs of the given `advance` along a single base
/// segment `[seg_top, seg_top + seg_extent)`, returning each glyph's flow-axis
/// top. Two jlreq regimes:
///
/// - Ruby no longer than the base (`Lr <= seg_extent`): even distribution
///   (均等割り付け). Each glyph gets an equal slot `seg_extent / count` and is
///   centred in its slot, which yields equal inter-glyph gaps and half gaps at
///   both ends.
/// - Ruby longer than the base (`Lr > seg_extent`): the glyphs are packed at
///   their own advance and the block is centred on the base, overhanging both
///   ends symmetrically (オーバーハング). The per-end overhang is capped at one
///   ruby em so a long annotation cannot swallow its neighbours' cells.
fn distribute_ruby_tops(seg_top: f32, seg_extent: f32, count: usize, advance: f32) -> Vec<f32> {
    if count == 0 {
        return Vec::new();
    }
    let line = advance * count as f32;
    if line <= seg_extent {
        let slot = seg_extent / count as f32;
        (0..count)
            .map(|i| seg_top + slot * (i as f32 + 0.5) - advance / 2.0)
            .collect()
    } else {
        let overflow = line - seg_extent;
        let overhang = (overflow / 2.0).min(advance);
        let start = seg_top - overhang;
        (0..count).map(|i| start + advance * i as f32).collect()
    }
}

/// Jukugo ruby for compound words whose annotation cannot be split evenly by
/// base character. The first/last ruby glyphs are centred on the first/last
/// base characters; inner glyphs are interpolated between them, so readings
/// can spill across adjacent base characters without moving the base cells.
fn jukugo_ruby_tops(base_segments: &[(f32, f32)], font_size: f32, glyph_count: usize) -> Vec<f32> {
    if glyph_count == 0 {
        return Vec::new();
    }
    let Some((first_top, first_extent)) = base_segments.first() else {
        return distribute_ruby_tops(0.0, 0.0, glyph_count, font_size);
    };
    let Some((last_top, last_extent)) = base_segments.last() else {
        return distribute_ruby_tops(0.0, 0.0, glyph_count, font_size);
    };
    if glyph_count == 1 {
        let top = *first_top;
        let bottom = *last_top + *last_extent;
        return distribute_ruby_tops(top, (bottom - top).max(0.0), glyph_count, font_size);
    }
    let first_center = *first_top + *first_extent / 2.0;
    let last_center = *last_top + *last_extent / 2.0;
    // Interpolate glyph centres between the first and last base-character
    // centres, but never pack them tighter than one ruby em: when the base
    // centres are closer than the reading needs, an unclamped step would place
    // the kana less than their advance apart and they would overlap. Clamp the
    // step to the glyph advance and centre the block on the base-centre span so
    // the annotation stays symmetric and legible, overhanging the base evenly.
    let divisions = (glyph_count - 1) as f32;
    let step = ((last_center - first_center) / divisions).max(font_size);
    let mid = (first_center + last_center) / 2.0;
    let start_center = mid - step * divisions / 2.0;
    (0..glyph_count)
        .map(|i| start_center + step * i as f32 - font_size / 2.0)
        .collect()
}

/// Flow-axis top of each ruby glyph over a base span. Mono ruby when the ruby
/// glyphs divide evenly across more than one base character: each base
/// character receives an equal share of glyphs, distributed over that
/// character alone. Jukugo ruby handles non-divisible multi-base readings by
/// anchoring the annotation to base character centers. Otherwise group ruby:
/// all glyphs are distributed over the union of the base segments.
fn ruby_glyph_tops(base_segments: &[(f32, f32)], font_size: f32, glyph_count: usize) -> Vec<f32> {
    if glyph_count == 0 {
        return Vec::new();
    }
    let advance = font_size;
    let n_base = base_segments.len();
    if n_base > 1 && glyph_count.is_multiple_of(n_base) {
        let per = glyph_count / n_base;
        let mut tops = Vec::with_capacity(glyph_count);
        for (top, extent) in base_segments {
            tops.extend(distribute_ruby_tops(*top, *extent, per, advance));
        }
        tops
    } else if n_base > 1 && glyph_count > n_base {
        jukugo_ruby_tops(base_segments, font_size, glyph_count)
    } else {
        let top = base_segments.first().map(|s| s.0).unwrap_or(0.0);
        let bottom = base_segments.last().map(|s| s.0 + s.1).unwrap_or(0.0);
        distribute_ruby_tops(top, (bottom - top).max(0.0), glyph_count, advance)
    }
}

/// Production entry point: lay out with the render state's font store.
pub fn layout_from_content(text_content: &TextContent, max_height: f32) -> VerticalLayout {
    let font_provider = get_render_state().fonts().font_provider();
    let fallback_mgr = FontMgr::from(font_provider.clone());
    let fallback_families: Vec<String> = get_fallback_fonts().iter().cloned().collect();
    layout_vertical(
        text_content,
        max_height,
        font_provider,
        fallback_mgr,
        &fallback_families,
        text_content.bounds(),
    )
}

/// Content size (width, height) of a vertical layout for auto-sizing.
pub fn measure_content(text_content: &TextContent, max_height: f32) -> (f32, f32) {
    let layout = layout_from_content(text_content, max_height);
    (layout.width, layout.height)
}

/// Paint the text content vertically inside its bounds. Returns false
/// when the content is not vertical, so the caller falls back to the
/// horizontal path.
pub fn paint_text_vertical(
    canvas: &Canvas,
    text_content: &TextContent,
    vertical_align: VerticalAlign,
) -> bool {
    if !text_content.is_vertical() {
        return false;
    }

    let bounds = text_content.bounds();
    let max_height = wrap_height(text_content, bounds.height());
    let layout = layout_from_content(text_content, max_height);
    paint_layout(canvas, &layout, &bounds, vertical_align);
    true
}

/// Split `total` glyphs across segments proportionally to their extents
/// (rounded per segment, remainder to the last) so no glyph is dropped.
fn split_counts_by_extent(extents: &[f32], total: usize) -> Vec<usize> {
    let mut counts = vec![0usize; extents.len()];
    if extents.is_empty() || total == 0 {
        return counts;
    }
    let sum: f32 = extents.iter().sum();
    if sum <= 0.0 {
        counts[extents.len() - 1] = total;
        return counts;
    }
    let mut assigned = 0usize;
    let last = extents.len() - 1;
    for (index, extent) in extents.iter().enumerate() {
        let count = if index == last {
            total - assigned
        } else {
            (((extent / sum) * total as f32).round() as usize).min(total - assigned)
        };
        counts[index] = count;
        assigned += count;
    }
    counts
}

/// Paint ruby annotations for one horizontally laid-out paragraph. Draw-only:
/// base rects come from the already laid-out skparagraph
/// (`get_rects_for_range`), the annotation is shaped at half the span size
/// and distributed over each line's base rect with the same jlreq
/// distribution the vertical path uses (`distribute_ruby_tops` along the
/// horizontal flow). Lines are not reflowed to reserve an annotation band;
/// the ruby draws in the natural leading above the base line.
pub fn paint_horizontal_ruby(
    canvas: &Canvas,
    text_content: &TextContent,
    paragraph_index: usize,
    laid_out: &skia::textlayout::Paragraph,
    x: f32,
    y: f32,
) {
    let Some(paragraph) = text_content.paragraphs().get(paragraph_index) else {
        return;
    };
    if paragraph
        .children()
        .iter()
        .all(|span| span.ruby.trim().is_empty())
    {
        return;
    }
    let font_provider = get_render_state().fonts().font_provider();
    let fallback_mgr = FontMgr::from(font_provider.clone());
    let fallback_families: Vec<String> = get_fallback_fonts().iter().cloned().collect();
    let bounds = text_content.bounds();
    let (_, offset_map) = paragraph.layout_span_texts();

    let mut char_cursor = 0usize;
    for span in paragraph.children() {
        let span_chars = span.apply_text_transform().chars().count();
        let ruby_text = span.ruby.trim().to_string();
        if ruby_text.is_empty() || span_chars == 0 {
            char_cursor += span_chars;
            continue;
        }
        let start = offset_map.to_shifted(char_cursor);
        let end = offset_map.to_shifted(char_cursor + span_chars - 1) + 1;
        char_cursor += span_chars;
        let rects = laid_out.get_rects_for_range(
            start..end,
            skia::textlayout::RectHeightStyle::Tight,
            skia::textlayout::RectWidthStyle::Tight,
        );
        if rects.is_empty() {
            continue;
        }

        let ruby_font_size = span.font_size * RUBY_FONT_SCALE;
        let mut families = vec![format!("{}", span.font_family)];
        families.extend(fallback_families.iter().cloned());
        let probe = ruby_text.chars().next().unwrap_or(' ');
        let typeface = families
            .iter()
            .filter_map(|family| {
                font_provider.match_family_style(family, skia::FontStyle::default())
            })
            .find(|tf| tf.unichar_to_glyph(probe as i32) != 0)
            .or_else(|| {
                font_provider.match_family_style(families[0].as_str(), skia::FontStyle::default())
            });
        let Some(typeface) = typeface else {
            continue;
        };
        let font = Font::new(typeface, ruby_font_size);
        let shaped = shape_segment(
            &ruby_text,
            &font,
            false,
            span.font_features,
            fallback_mgr.clone(),
        );
        // Flatten (run, glyph) pairs so fallback runs distribute seamlessly.
        let glyphs: Vec<(usize, usize, f32)> = shaped
            .iter()
            .enumerate()
            .flat_map(|(run_index, run)| {
                (0..run.glyphs.len()).map(move |g| {
                    (
                        run_index,
                        g,
                        run.advances.get(g).copied().unwrap_or(ruby_font_size),
                    )
                })
            })
            .collect();
        if glyphs.is_empty() {
            continue;
        }

        let paint = merge_fills(&span.fills, bounds);
        let extents: Vec<f32> = rects.iter().map(|r| r.rect.width()).collect();
        let counts = split_counts_by_extent(&extents, glyphs.len());
        let mut assigned = 0usize;
        for (rect_box, count) in rects.iter().zip(counts) {
            if count == 0 {
                continue;
            }
            let slice = &glyphs[assigned..assigned + count];
            assigned += count;
            let advance = slice
                .iter()
                .map(|(_, _, a)| *a)
                .fold(0.0f32, f32::max)
                .max(1.0);
            let lefts =
                distribute_ruby_tops(rect_box.rect.left(), rect_box.rect.width(), count, advance);
            for ((run_index, glyph, glyph_advance), left) in slice.iter().zip(lefts) {
                let run = &shaped[*run_index];
                let (_, metrics) = run.font.metrics();
                let baseline = y + rect_box.rect.top() - metrics.descent;
                let mut builder = TextBlobBuilder::new();
                let (out_glyphs, points) = builder.alloc_run_pos(&run.font, 1, None);
                out_glyphs[0] = run.glyphs[*glyph];
                points[0] = SkPoint::new(0.0, 0.0);
                if let Some(blob) = builder.make() {
                    let gx = x + left + (advance - glyph_advance) / 2.0;
                    canvas.draw_text_blob(&blob, (gx, baseline), &paint);
                }
            }
        }
    }
}

/// Draw one cell's glyphs with an explicit paint (used both for the fill
/// pass — cell's own fill — and for the stroke / shadow silhouette passes,
/// which override the paint for every cell).
fn draw_cell_glyph(
    canvas: &Canvas,
    layout: &VerticalLayout,
    cell: &VerticalCell,
    origin_x: f32,
    origin_y: f32,
    paint: &Paint,
) {
    let column = &layout.columns[cell.column];
    let x_center = origin_x + column.x + column.base_width / 2.0;
    let y_top = origin_y + cell.top;
    match cell.kind {
        CellKind::Upright { run, glyph, count } => {
            let run = &layout.runs[run];
            let (ascent, descent) = upright_centre_metrics(&run.font);
            let baseline = y_top
                + cell.glyph_flow_shift
                + upright_baseline_offset(ascent, descent, cell.font_size);
            let x = x_center - cell.h_advance / 2.0;
            let mut builder = TextBlobBuilder::new();
            let (glyphs, points) = builder.alloc_run_pos(&run.font, count, None);
            let base_x = run.positions[glyph].x;
            for i in 0..count {
                glyphs[i] = run.glyphs[glyph + i];
                points[i] = SkPoint::new(
                    run.positions[glyph + i].x - base_x,
                    run.positions[glyph + i].y,
                );
            }
            if let Some(blob) = builder.make() {
                canvas.draw_text_blob(&blob, (x, baseline), paint);
            }
        }
        CellKind::Rotated { run } => {
            let run = &layout.runs[run];
            let mut builder = TextBlobBuilder::new();
            let count = run.glyphs.len();
            let (glyphs, points) = builder.alloc_run_pos(&run.font, count, None);
            glyphs.copy_from_slice(&run.glyphs);
            points.copy_from_slice(&run.positions);
            if let Some(blob) = builder.make() {
                canvas.save();
                canvas.translate((x_center, y_top));
                canvas.rotate(90.0, None);
                // After rotation +x runs down the column and +y runs across it;
                // centre the run's actual ink band on the column axis.
                canvas.draw_text_blob(&blob, (0.0, run.rotated_baseline_shift), paint);
                canvas.restore();
            }
        }
        CellKind::TateChuYoko {
            run_start,
            run_count,
            scale,
        } => {
            let composite = &layout.runs[run_start..run_start + run_count];
            let combined_advance: f32 = composite.iter().map(|r| r.advance).sum();
            // Vertical centring uses the tallest run's ascent/descent.
            let (ascent, descent) = composite.iter().fold((0.0f32, 0.0f32), |(a, d), r| {
                let (_, metrics) = r.font.metrics();
                (a.min(metrics.ascent), d.max(metrics.descent))
            });
            let x0 = x_center - (combined_advance * scale) / 2.0;
            let baseline = y_top + cell.font_size / 2.0 - ((ascent + descent) * scale) / 2.0;
            canvas.save();
            canvas.translate((x0, baseline));
            canvas.scale((scale, scale));
            let mut cursor = 0.0f32;
            for run in composite {
                let mut builder = TextBlobBuilder::new();
                let count = run.glyphs.len();
                let (glyphs, points) = builder.alloc_run_pos(&run.font, count, None);
                glyphs.copy_from_slice(&run.glyphs);
                points.copy_from_slice(&run.positions);
                if let Some(blob) = builder.make() {
                    canvas.draw_text_blob(&blob, (cursor, 0.0), paint);
                }
                cursor += run.advance;
            }
            canvas.restore();
        }
        CellKind::Warichu {
            run_start,
            run_count,
            first_count,
            ..
        } => {
            let all = &layout.runs[run_start..run_start + run_count];
            let (first, second) = all.split_at(first_count);
            let quarter = cell.font_size / 4.0;
            // vertical-rl: the first sub-line reads first, on the right half.
            draw_warichu_line(canvas, first, x_center + quarter, y_top, paint);
            draw_warichu_line(canvas, second, x_center - quarter, y_top, paint);
        }
    }
}

/// Draw one warichu sub-line: upright half-size glyphs stacked down the
/// sub-column centred on `x_center`, clusters kept together like the normal
/// upright path.
fn draw_warichu_line(
    canvas: &Canvas,
    runs: &[ShapedRun],
    x_center: f32,
    y_top: f32,
    paint: &Paint,
) {
    let mut cursor = y_top;
    for run in runs {
        let font_size = run.font.size();
        let (ascent, descent) = upright_centre_metrics(&run.font);
        let baseline_offset = upright_baseline_offset(ascent, descent, font_size);
        let mut glyph = 0usize;
        while glyph < run.glyphs.len() {
            let cluster = run.clusters[glyph];
            let mut count = 1;
            while glyph + count < run.glyphs.len() && run.clusters[glyph + count] == cluster {
                count += 1;
            }
            let advance: f32 = run.advances[glyph..glyph + count].iter().sum();
            let advance = if advance > 0.0 { advance } else { font_size };
            let mut builder = TextBlobBuilder::new();
            let (glyphs, points) = builder.alloc_run_pos(&run.font, count, None);
            let base_x = run.positions[glyph].x;
            for i in 0..count {
                glyphs[i] = run.glyphs[glyph + i];
                points[i] = SkPoint::new(
                    run.positions[glyph + i].x - base_x,
                    run.positions[glyph + i].y,
                );
            }
            if let Some(blob) = builder.make() {
                canvas.draw_text_blob(
                    &blob,
                    (x_center - advance / 2.0, cursor + baseline_offset),
                    paint,
                );
            }
            cursor += advance;
            glyph += count;
        }
    }
}

/// Decoration bar geometry for a cell in absolute coordinates. Underline
/// runs along the *left* side of the column (the under side in
/// `vertical-rl`); line-through runs down the column centre. Both span the
/// cell's vertical extent so consecutive decorated cells tile a continuous
/// bar. Returns (rect, thickness-adjusted rect) as a skia rect.
fn decoration_bar(
    layout: &VerticalLayout,
    cell: &VerticalCell,
    origin_x: f32,
    origin_y: f32,
    line_through: bool,
) -> skia::Rect {
    let column = &layout.columns[cell.column];
    let x_center = origin_x + column.x + column.base_width / 2.0;
    let y_top = origin_y + cell.top;
    let thickness = (cell.font_size * 0.06).max(1.0);
    let bar_x = if line_through {
        x_center
    } else {
        x_center - cell.font_size / 2.0 - cell.font_size / 9.0
    };
    skia::Rect::from_ltrb(
        bar_x - thickness / 2.0,
        y_top,
        bar_x + thickness / 2.0,
        y_top + cell.extent,
    )
}

fn draw_cell_decorations(
    canvas: &Canvas,
    layout: &VerticalLayout,
    cell: &VerticalCell,
    origin_x: f32,
    origin_y: f32,
) {
    let Some(decoration) = cell.decoration else {
        return;
    };
    let mut paint = layout.paints[cell.paint].clone();
    paint.set_style(skia::PaintStyle::Fill);
    paint.set_anti_alias(true);
    if decoration.contains(TextDecoration::UNDERLINE) {
        canvas.draw_rect(
            decoration_bar(layout, cell, origin_x, origin_y, false),
            &paint,
        );
    }
    if decoration.contains(TextDecoration::LINE_THROUGH) {
        canvas.draw_rect(
            decoration_bar(layout, cell, origin_x, origin_y, true),
            &paint,
        );
    }
}

/// Paint every cell's glyphs with a single overriding paint (stroke /
/// shadow silhouette passes).
fn paint_glyphs(
    canvas: &Canvas,
    layout: &VerticalLayout,
    bounds: &Rect,
    vertical_align: VerticalAlign,
    paint: &Paint,
) {
    let (origin_x, origin_y) = layout.origin(bounds, vertical_align);
    for cell in &layout.cells {
        draw_cell_glyph(canvas, layout, cell, origin_x, origin_y, paint);
    }
}

/// Fill pass: each cell drawn with its own fill paint, then its decorations.
pub fn paint_layout(
    canvas: &Canvas,
    layout: &VerticalLayout,
    bounds: &Rect,
    vertical_align: VerticalAlign,
) {
    let (origin_x, origin_y) = layout.origin(bounds, vertical_align);
    for cell in &layout.cells {
        let paint = &layout.paints[cell.paint];
        draw_cell_glyph(canvas, layout, cell, origin_x, origin_y, paint);
        draw_cell_decorations(canvas, layout, cell, origin_x, origin_y);
    }
    for ruby in &layout.ruby_cells {
        draw_ruby_cell(canvas, layout, ruby, origin_x, origin_y);
    }
    for mark in &layout.emphasis_marks {
        draw_emphasis_mark(canvas, layout, mark, origin_x, origin_y);
    }
}

/// Draw one emphasis mark (圏点) centred on its base cell's flow extent, in the
/// column's right-side gutter. The mark reuses the base cell's fill paint.
fn draw_emphasis_mark(
    canvas: &Canvas,
    layout: &VerticalLayout,
    mark: &EmphasisMark,
    origin_x: f32,
    origin_y: f32,
) {
    let column = &layout.columns[mark.column];
    let run = &layout.emphasis_runs[mark.run];
    if run.glyphs.is_empty() {
        return;
    }
    let paint = &layout.paints[mark.paint];
    let gutter = column.width - column.base_width;
    let gutter_center = origin_x + column.x + column.base_width + gutter / 2.0;
    let (_, metrics) = run.font.metrics();
    let cell_center = origin_y + mark.top + mark.extent / 2.0;
    let baseline = cell_center - (metrics.ascent + metrics.descent) / 2.0;
    let advance = run.advances.first().copied().unwrap_or(0.0);
    let mut builder = TextBlobBuilder::new();
    let (glyphs, points) = builder.alloc_run_pos(&run.font, 1, None);
    glyphs[0] = run.glyphs[0];
    points[0] = SkPoint::new(0.0, 0.0);
    if let Some(blob) = builder.make() {
        let x = gutter_center - advance / 2.0;
        canvas.draw_text_blob(&blob, (x, baseline), paint);
    }
}

/// Draw one column's slice of a ruby annotation (`[glyph_start, +glyph_len)`)
/// stacked upright in its column's ruby gutter. Each glyph's flow-axis position
/// comes from `ruby_glyph_tops` (mono/group ruby, even distribution or
/// overhang); each glyph is centred across the gutter.
fn draw_ruby_cell(
    canvas: &Canvas,
    layout: &VerticalLayout,
    ruby: &RubyCell,
    origin_x: f32,
    origin_y: f32,
) {
    let column = &layout.columns[ruby.column];
    let run = &layout.ruby_runs[ruby.run];
    let paint = &layout.paints[ruby.paint];
    let end = (ruby.glyph_start + ruby.glyph_len).min(run.glyphs.len());
    if ruby.glyph_start >= end {
        return;
    }
    let gutter_center =
        origin_x + column.x + column.base_width + (column.width - column.base_width) / 2.0;
    let (_, metrics) = run.font.metrics();
    let tops = ruby_glyph_tops(&ruby.base_segments, ruby.font_size, end - ruby.glyph_start);
    for (local, g) in (ruby.glyph_start..end).enumerate() {
        let glyph_top = origin_y + tops[local];
        let baseline = glyph_top - metrics.ascent;
        let mut builder = TextBlobBuilder::new();
        let (glyphs, points) = builder.alloc_run_pos(&run.font, 1, None);
        glyphs[0] = run.glyphs[g];
        points[0] = SkPoint::new(0.0, 0.0);
        if let Some(blob) = builder.make() {
            let h_advance = run.advances.get(g).copied().unwrap_or(ruby.font_size);
            let x = gutter_center - h_advance / 2.0;
            canvas.draw_text_blob(&blob, (x, baseline), paint);
        }
    }
}

/// Developer overlay: draw a jlreq-style character-frame grid over the
/// laid-out vertical cells. For every column it outlines the column band;
/// for every cell it draws the advance box (the real layout cell), the
/// virtual body / em square centred on the column axis, and the glyph-ink
/// band. This exposes solid-setting, aki, letter-spacing and column
/// planning visually, mirroring the grids in the jlreq figures. It is never
/// emitted to exported or persisted output — only the on-screen fills pass
/// calls it, gated by the `TEXT_GRID_VISIBLE` render flag.
pub fn paint_grid(canvas: &Canvas, layout: &VerticalLayout, bounds: &Rect, align: VerticalAlign) {
    let (origin_x, origin_y) = layout.origin(bounds, align);

    let mut column_paint = Paint::default();
    column_paint.set_anti_alias(true);
    column_paint.set_style(skia::PaintStyle::Stroke);
    column_paint.set_stroke_width(1.0);
    column_paint.set_color(skia::Color::from_argb(0x55, 0x88, 0x88, 0x88));

    let mut advance_paint = Paint::default();
    advance_paint.set_anti_alias(true);
    advance_paint.set_style(skia::PaintStyle::Stroke);
    advance_paint.set_stroke_width(1.0);
    advance_paint.set_color(skia::Color::from_argb(0xAA, 0x2F, 0x80, 0xED));

    let mut em_paint = Paint::default();
    em_paint.set_anti_alias(true);
    em_paint.set_style(skia::PaintStyle::Stroke);
    em_paint.set_stroke_width(1.0);
    em_paint.set_color(skia::Color::from_argb(0x99, 0xEB, 0x57, 0x57));

    let mut ink_paint = Paint::default();
    ink_paint.set_anti_alias(true);
    ink_paint.set_style(skia::PaintStyle::Stroke);
    ink_paint.set_stroke_width(1.0);
    ink_paint.set_color(skia::Color::from_argb(0x77, 0x27, 0xAE, 0x60));

    // Column bands over the full used height.
    for column in &layout.columns {
        let x = origin_x + column.x;
        canvas.draw_rect(
            Rect::from_xywh(x, origin_y, column.width, layout.height),
            &column_paint,
        );
    }

    for cell in &layout.cells {
        let column = &layout.columns[cell.column];
        let x_left = origin_x + column.x;
        let y_top = origin_y + cell.top;
        let x_center = x_left + column.base_width / 2.0;

        // Advance box: the real layout cell along the column axis.
        canvas.draw_rect(
            Rect::from_xywh(x_left, y_top, column.base_width, cell.extent),
            &advance_paint,
        );

        // Virtual body / em square, centred on the column axis and on the
        // cell's advance so aki and letter-spacing are visible.
        let em = cell.font_size.max(1.0);
        canvas.draw_rect(
            Rect::from_xywh(
                x_center - em / 2.0,
                y_top + (cell.extent - em) / 2.0,
                em,
                em,
            ),
            &em_paint,
        );

        // Glyph-ink band along the flow axis.
        if cell.ink_bottom > cell.ink_top {
            canvas.draw_line(
                (x_left, origin_y + cell.top + cell.ink_top),
                (x_left + column.width, origin_y + cell.top + cell.ink_top),
                &ink_paint,
            );
            canvas.draw_line(
                (x_left, origin_y + cell.top + cell.ink_bottom),
                (x_left + column.width, origin_y + cell.top + cell.ink_bottom),
                &ink_paint,
            );
        }
    }
}

/// Paint the vertical glyph shadows. The shadow paint carries the
/// blur/offset image filter; drawing the glyphs directly through it renders
/// each glyph's shadow without allocating a full-content offscreen layer
/// (a `save_layer` with the filter can exceed GPU limits on tall columns).
pub fn paint_drop_shadow(
    canvas: &Canvas,
    layout: &VerticalLayout,
    bounds: &Rect,
    vertical_align: VerticalAlign,
    shadow_paint: &Paint,
) {
    let mut paint = shadow_paint.clone();
    paint.set_color(skia::Color::BLACK);
    paint.set_anti_alias(true);
    paint_glyphs(canvas, layout, bounds, vertical_align, &paint);
}

/// Paint a stroke masked to the vertical glyph silhouettes. Center strokes
/// draw the stroked outline directly; inner/outer strokes are masked with
/// `SrcIn` / `SrcOut` against the glyph silhouette (mirrors the horizontal
/// masked-stroke path).
pub fn paint_stroke(
    canvas: &Canvas,
    layout: &VerticalLayout,
    bounds: &Rect,
    vertical_align: VerticalAlign,
    stroke: &Stroke,
    selrect: &Rect,
    blur: Option<&ImageFilter>,
) {
    let (stroke_paints, layer_opacity) =
        crate::render::text::get_text_stroke_paints(stroke, selrect, false);

    if let Some(blur_filter) = blur {
        let mut blur_paint = Paint::default();
        blur_paint.set_image_filter(blur_filter.clone());
        canvas.save_layer(&SaveLayerRec::default().paint(&blur_paint));
    }
    if let Some(opacity) = layer_opacity {
        let mut opacity_paint = Paint::default();
        opacity_paint.set_alpha_f(opacity);
        canvas.save_layer(&SaveLayerRec::default().paint(&opacity_paint));
    }

    for stroke_paint in &stroke_paints {
        match stroke.kind {
            StrokeKind::Center => {
                paint_glyphs(canvas, layout, bounds, vertical_align, stroke_paint)
            }
            StrokeKind::Inner => paint_masked_stroke(
                canvas,
                layout,
                bounds,
                vertical_align,
                stroke_paint,
                BlendMode::SrcIn,
            ),
            StrokeKind::Outer => paint_masked_stroke(
                canvas,
                layout,
                bounds,
                vertical_align,
                stroke_paint,
                BlendMode::SrcOut,
            ),
        }
    }

    if layer_opacity.is_some() {
        canvas.restore();
    }
    if blur.is_some() {
        canvas.restore();
    }
}

fn paint_masked_stroke(
    canvas: &Canvas,
    layout: &VerticalLayout,
    bounds: &Rect,
    vertical_align: VerticalAlign,
    stroke_paint: &Paint,
    blend: BlendMode,
) {
    let mut mask = Paint::default();
    mask.set_color(skia::Color::BLACK);
    mask.set_anti_alias(true);

    canvas.save_layer(&SaveLayerRec::default());
    paint_glyphs(canvas, layout, bounds, vertical_align, &mask);

    let mut blend_paint = Paint::default();
    blend_paint.set_blend_mode(blend);
    canvas.save_layer(&SaveLayerRec::default().paint(&blend_paint));
    paint_glyphs(canvas, layout, bounds, vertical_align, stroke_paint);
    canvas.restore();

    canvas.restore();
}

/// Position-data `direction` value marking a vertical (vertical-rl)
/// strip; 0/1 are the horizontal rtl/ltr values. The CLJS deserializer
/// turns it into `:writing-mode "vertical-rl"` on the entry so the
/// legacy SVG renderer can draw the strip vertically.
pub const DIRECTION_VERTICAL_RL: u32 = 2;

/// Position-data `direction` value marking a ruby annotation strip: the
/// entry's offsets index the span's *ruby* string and the geometry is the
/// exact gutter placement the canvas paints.
pub const DIRECTION_VERTICAL_RUBY: u32 = 3;

/// Position-data entries for the v2 editor / exports: consecutive cells of
/// the same span in the same column merge into one vertical strip.
pub fn position_data(
    layout: &VerticalLayout,
    bounds: &Rect,
    vertical_align: VerticalAlign,
) -> Vec<PositionData> {
    let (origin_x, origin_y) = layout.origin(bounds, vertical_align);
    let mut result: Vec<PositionData> = Vec::new();

    let mut i = 0;
    while i < layout.cells.len() {
        let first = &layout.cells[i];
        let mut end = first.end;
        let mut bottom = first.top + first.extent;
        let mut j = i + 1;
        while j < layout.cells.len() {
            let next = &layout.cells[j];
            if next.paragraph == first.paragraph
                && next.span == first.span
                && next.column == first.column
            {
                end = next.end;
                bottom = next.top + next.extent;
                j += 1;
            } else {
                break;
            }
        }
        let column = &layout.columns[first.column];
        let span_start = layout.span_utf16_starts[first.paragraph][first.span];
        result.push(PositionData {
            paragraph: first.paragraph as u32,
            span: first.span as u32,
            start_pos: (first.start - span_start) as u32,
            end_pos: (end - span_start) as u32,
            x: origin_x + column.x,
            y: origin_y + first.top,
            // Base text occupies the base sub-band; any ruby gutter is
            // excluded so the editor overlay and selection track the glyphs.
            width: column.base_width,
            height: bottom - first.top,
            direction: DIRECTION_VERTICAL_RL,
        });
        i = j;
    }

    // Ruby annotation strips, with the exact flow-axis placement the canvas
    // paints (`ruby_glyph_tops`). `start_pos`/`end_pos` are UTF-16 offsets
    // into the span's ruby string, taken from the shaped clusters so
    // surrogate-pair readings slice correctly. The consumer renders them as
    // their own half-size vertical strips in the column's right-side gutter.
    for ruby in &layout.ruby_cells {
        let run = &layout.ruby_runs[ruby.run];
        let end = (ruby.glyph_start + ruby.glyph_len).min(run.glyphs.len());
        if ruby.glyph_start >= end || ruby.base_segments.is_empty() {
            continue;
        }
        let column = &layout.columns[ruby.column];
        let tops = ruby_glyph_tops(&ruby.base_segments, ruby.font_size, end - ruby.glyph_start);
        let top = tops.iter().copied().fold(f32::MAX, f32::min);
        let bottom = tops.iter().copied().fold(f32::MIN, f32::max) + ruby.font_size;
        result.push(PositionData {
            paragraph: ruby.paragraph as u32,
            span: ruby.span as u32,
            start_pos: ruby.utf16_start as u32,
            end_pos: ruby.utf16_end as u32,
            x: origin_x + column.x + column.base_width,
            y: origin_y + top,
            width: column.width - column.base_width,
            height: bottom - top,
            direction: DIRECTION_VERTICAL_RUBY,
        });
    }
    result
}

/// True when the point (in the same space as `bounds`) hits laid-out text.
pub fn intersects(
    layout: &VerticalLayout,
    bounds: &Rect,
    vertical_align: VerticalAlign,
    x: f32,
    y: f32,
) -> bool {
    let (origin_x, origin_y) = layout.origin(bounds, vertical_align);
    layout.cells.iter().any(|cell| {
        let column = &layout.columns[cell.column];
        let rect = Rect::from_xywh(
            origin_x + column.x,
            origin_y + cell.top,
            column.width,
            cell.extent,
        );
        rect.contains(&SkPoint::new(x, y))
    })
}

/// Caret position (paragraph index, paragraph-relative UTF-16 offset) for
/// a point given relative to the content block's top-left origin.
pub fn caret_from_point(layout: &VerticalLayout, x: f32, y: f32) -> Option<(usize, usize)> {
    if layout.columns.is_empty() {
        return None;
    }

    // Columns are ordered right->left, i.e. descending x.
    let column_index = layout
        .columns
        .iter()
        .position(|c| x >= c.x && x < c.x + c.width)
        .unwrap_or(if x >= layout.width {
            0
        } else {
            layout.columns.len() - 1
        });

    let paragraph = layout
        .paragraph_columns
        .iter()
        .position(|(start, end)| column_index >= *start && column_index < *end)?;

    let column_cells: Vec<&VerticalCell> = layout
        .cells
        .iter()
        .filter(|c| c.column == column_index)
        .collect();

    if column_cells.is_empty() {
        return Some((paragraph, 0));
    }

    for cell in &column_cells {
        if y < cell.top + cell.extent {
            let chars = (cell.end - cell.start).max(1);
            let offset = match cell.kind {
                CellKind::Rotated { .. } => {
                    // Proportional position along the rotated run.
                    let frac = ((y - cell.top) / cell.extent).clamp(0.0, 1.0);
                    cell.start + ((frac * chars as f32).round() as usize).min(chars)
                }
                CellKind::TateChuYoko { .. } => {
                    // The digits run left->right inside the composite, so the
                    // horizontal position picks the offset within it.
                    let column = &layout.columns[cell.column];
                    let left = column.x + column.base_width / 2.0 - cell.h_advance / 2.0;
                    let frac = ((x - left) / cell.h_advance.max(1.0)).clamp(0.0, 1.0);
                    cell.start + ((frac * chars as f32).round() as usize).min(chars)
                }
                CellKind::Warichu { first_chars, .. } => {
                    // Right sub-column holds the first sub-line's characters,
                    // left sub-column the second; the vertical position picks
                    // the offset within the chosen sub-line.
                    let column = &layout.columns[cell.column];
                    let centre = column.x + column.base_width / 2.0;
                    let first = first_chars.min(chars);
                    let (lo, hi) = if x >= centre {
                        (0, first)
                    } else {
                        (first, chars)
                    };
                    let line_chars = (hi - lo).max(1);
                    let frac = ((y - cell.top) / cell.extent.max(1.0)).clamp(0.0, 1.0);
                    cell.start + lo + ((frac * line_chars as f32).round() as usize).min(hi - lo)
                }
                CellKind::Upright { .. } => {
                    if y < cell.top + cell.extent / 2.0 {
                        cell.start
                    } else {
                        cell.end
                    }
                }
            };
            return Some((paragraph, offset));
        }
    }

    Some((paragraph, column_cells.last().unwrap().end))
}

/// Caret rectangle for a paragraph-relative UTF-16 offset, in
/// content-local coordinates. The rect spans the column width; its height
/// is the extent of the character at the offset (used by overtype-mode
/// carets to cover the glyph) or zero when the caret sits after the last
/// character, where a thin bar is drawn instead.
pub fn caret_rect(layout: &VerticalLayout, paragraph: usize, offset: usize) -> Option<Rect> {
    let (col_start, _) = *layout.paragraph_columns.get(paragraph)?;

    let mut result: Option<Rect> = None;
    for cell in layout
        .cells
        .iter()
        .filter(|c| c.paragraph == paragraph && c.start <= offset)
    {
        let column = &layout.columns[cell.column];
        let chars = (cell.end - cell.start).max(1);
        let rect = if offset >= cell.end {
            Rect::from_xywh(column.x, cell.top + cell.extent, column.base_width, 0.0)
        } else {
            match cell.kind {
                CellKind::TateChuYoko { .. } => {
                    // Digits run left->right inside the composite: the offset
                    // moves the caret along the horizontal axis while the
                    // rect keeps the composite's flow extent.
                    let left = column.x + column.base_width / 2.0 - cell.h_advance / 2.0;
                    let width = cell.h_advance / chars as f32;
                    let x = left + (offset - cell.start) as f32 * width;
                    Rect::from_xywh(x, cell.top, width, cell.extent)
                }
                CellKind::Warichu { first_chars, .. } => {
                    // Right sub-column holds the first sub-line's
                    // characters, left sub-column the second (jlreq reading
                    // order); the caret tracks the offset down the chosen
                    // half-width sub-line.
                    let first = first_chars.min(chars);
                    let within = offset - cell.start;
                    let centre = column.x + column.base_width / 2.0;
                    let half = cell.font_size / 2.0;
                    let (band_x, line_start, line_chars) = if within < first {
                        (centre, 0, first)
                    } else {
                        (centre - half, first, chars - first)
                    };
                    let line_chars = line_chars.max(1);
                    let frac = (within - line_start) as f32 / line_chars as f32;
                    Rect::from_xywh(
                        band_x,
                        cell.top + frac * cell.extent,
                        half,
                        cell.extent / line_chars as f32,
                    )
                }
                _ => {
                    let frac = (offset - cell.start) as f32 / chars as f32;
                    Rect::from_xywh(
                        column.x,
                        cell.top + frac * cell.extent,
                        column.base_width,
                        cell.extent / chars as f32,
                    )
                }
            }
        };
        result = Some(rect);
        if offset < cell.end {
            break;
        }
    }

    result.or_else(|| {
        // Empty paragraph: caret at the top of its (empty) first column.
        layout
            .columns
            .get(col_start)
            .map(|column| Rect::from_xywh(column.x, 0.0, column.base_width, 0.0))
    })
}

/// Selection rectangles for a paragraph-relative UTF-16 offset range, in
/// content-local coordinates.
pub fn range_rects(
    layout: &VerticalLayout,
    paragraph: usize,
    start: usize,
    end: usize,
) -> Vec<Rect> {
    let mut rects: Vec<Rect> = Vec::new();
    for cell in layout
        .cells
        .iter()
        .filter(|c| c.paragraph == paragraph && c.end > start && c.start < end)
    {
        let column = &layout.columns[cell.column];
        let chars = (cell.end - cell.start).max(1);
        let sel_top = if start > cell.start {
            cell.top + ((start - cell.start) as f32 / chars as f32) * cell.extent
        } else {
            cell.top
        };
        let sel_bottom = if end < cell.end {
            cell.top + ((end - cell.start) as f32 / chars as f32) * cell.extent
        } else {
            cell.top + cell.extent
        };
        if sel_bottom <= sel_top {
            continue;
        }
        // Merge with the previous rect when contiguous in the same column.
        if let Some(last) = rects.last_mut() {
            if (last.left - column.x).abs() < f32::EPSILON && (last.bottom - sel_top).abs() < 0.01 {
                last.bottom = sel_bottom;
                continue;
            }
        }
        rects.push(Rect::from_ltrb(
            column.x,
            sel_top,
            column.x + column.base_width,
            sel_bottom,
        ));
    }
    rects
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(extent: f32, ch: char) -> FlowItem {
        FlowItem {
            extent,
            ch: Some(ch),
        }
    }

    #[test]
    fn upright_classification() {
        assert!(is_upright_char('あ'));
        assert!(is_upright_char('ア'));
        assert!(is_upright_char('漢'));
        assert!(is_upright_char('。'));
        assert!(is_upright_char('「'));
        assert!(is_upright_char('ー'));
        assert!(is_upright_char('！'));
        assert!(!is_upright_char('A'));
        assert!(!is_upright_char('1'));
        assert!(!is_upright_char(' '));
        assert!(!is_upright_char('.'));
    }

    #[test]
    fn segments_mixed_text() {
        let segments = segment_by_orientation("縦書きABC123です", TextOrientation::Mixed);
        assert_eq!(segments.len(), 3);
        assert_eq!(segments[0].text, "縦書き");
        assert!(segments[0].upright);
        assert_eq!(segments[0].utf16_start, 0);
        assert_eq!(segments[1].text, "ABC123");
        assert!(!segments[1].upright);
        assert_eq!(segments[1].utf16_start, 3);
        assert_eq!(segments[2].text, "です");
        assert!(segments[2].upright);
        assert_eq!(segments[2].utf16_start, 9);
    }

    #[test]
    fn segments_upright_orientation_keeps_latin_upright() {
        let segments = segment_by_orientation("縦ABC", TextOrientation::Upright);
        assert_eq!(segments.len(), 1);
        assert!(segments[0].upright);
    }

    #[test]
    fn segments_empty_text() {
        assert!(segment_by_orientation("", TextOrientation::Mixed).is_empty());
    }

    #[test]
    fn plan_columns_breaks_on_overflow() {
        let items: Vec<FlowItem> = "あいうえお".chars().map(|c| item(10.0, c)).collect();
        let placements = plan_columns(&items, 25.0);
        assert_eq!(
            placements,
            vec![(0, 0.0), (0, 10.0), (1, 0.0), (1, 10.0), (2, 0.0)]
        );
    }

    #[test]
    fn plan_columns_oversized_item_gets_own_column() {
        let items = vec![item(10.0, 'あ'), item(100.0, 'い'), item(10.0, 'う')];
        let placements = plan_columns(&items, 25.0);
        assert_eq!(placements, vec![(0, 0.0), (1, 0.0), (2, 0.0)]);
    }

    #[test]
    fn plan_columns_burasage_hangs_comma_period() {
        // 。 overflows the two-cell column; instead of oidashi (pushing い down
        // with it), burasage lets it hang past the column bottom. The invariant
        // "no forbidden-at-line-start char at a column top" still holds — 。
        // never reaches the next column's top.
        let items = vec![
            item(10.0, 'あ'),
            item(10.0, 'い'),
            item(10.0, '。'),
            item(10.0, 'う'),
        ];
        let placements = plan_columns(&items, 25.0);
        assert_eq!(placements, vec![(0, 0.0), (0, 10.0), (0, 20.0), (1, 0.0)]);
        assert_eq!(placements[2].0, 0, "。 hangs in the current column");
    }

    #[test]
    fn plan_columns_kinsoku_no_forbidden_end_at_column_bottom() {
        // 「 would be left at the bottom of column 0; it moves down.
        let items = vec![
            item(10.0, 'あ'),
            item(10.0, '「'),
            item(10.0, 'い'),
            item(10.0, 'う'),
        ];
        let placements = plan_columns(&items, 25.0);
        assert_eq!(placements, vec![(0, 0.0), (1, 0.0), (1, 10.0), (2, 0.0)]);
    }

    #[test]
    fn plan_columns_kinsoku_shift_is_bounded() {
        // A column full of open brackets cannot be emptied: the shift
        // stops after MAX_KINSOKU_SHIFT characters.
        let items: Vec<FlowItem> = "「「「「「「あ".chars().map(|c| item(10.0, c)).collect();
        let placements = plan_columns(&items, 60.0);
        let first_column_count = placements.iter().filter(|(c, _)| *c == 0).count();
        assert!(first_column_count >= 2);
    }

    #[test]
    fn plan_columns_kinsoku_shift_never_overflows_budget() {
        // A two-item budget: moving the trailing 「「 down with the
        // overflowing い would put three items (30.0) in a 20.0 column;
        // the shift is dropped instead, keeping every column within the
        // wrap budget.
        let items = vec![
            item(10.0, 'あ'),
            item(10.0, '「'),
            item(10.0, '「'),
            item(10.0, 'い'),
        ];
        let placements = plan_columns(&items, 20.0);
        let mut column_used = std::collections::BTreeMap::new();
        for (it, (column, top)) in items.iter().zip(&placements) {
            let used: &mut f32 = column_used.entry(*column).or_default();
            *used = used.max(top + it.extent);
        }
        for (column, used) in column_used {
            assert!(used <= 20.0, "column {column} overflows: {used}");
        }
    }

    // -----------------------------------------------------------------
    // Full layout pipeline (real shaping with the bundled test font;
    // glyph coverage does not matter for offsets/columns, tofu still
    // shapes with real advances)
    // -----------------------------------------------------------------

    use crate::math::Rect as MathRect;
    use crate::shapes::{
        Fill, FontFamily, FontStyle, GrowType, Paragraph, SolidColor, TextAlign,
        TextCombineUpright, TextContent, TextDirection, TextEmphasis, TextOrientation, TextSpan,
        WritingMode,
    };
    use crate::Uuid;

    const TEST_FONT: &[u8] = include_bytes!("../fonts/sourcesanspro-regular.ttf");

    fn test_provider() -> TypefaceFontProvider {
        let font_mgr = FontMgr::new();
        let typeface = font_mgr
            .new_from_data(TEST_FONT, None)
            .expect("failed to load test font");
        let mut provider = TypefaceFontProvider::new();
        // The span font family serializes as "uuid-weight-style"; register
        // the test face under the nil-uuid regular name so it matches.
        let family = format!("{}", FontFamily::new(Uuid::nil(), 400, FontStyle::Normal));
        provider.register_typeface(typeface, Some(family.as_str()));
        provider
    }

    fn make_span(text: &str) -> TextSpan {
        TextSpan {
            text: text.to_string(),
            font_family: FontFamily::new(Uuid::nil(), 400, FontStyle::Normal),
            font_size: 20.0,
            line_height: 1.0,
            letter_spacing: 0.0,
            font_weight: 400,
            font_variant_id: Uuid::nil(),
            text_decoration: None,
            text_transform: None,
            text_direction: TextDirection::LTR,
            text_orientation: TextOrientation::Mixed,
            text_combine_upright: TextCombineUpright::None,
            text_emphasis: TextEmphasis::None,
            ruby: String::default(),
            warichu: false,
            font_features: FontFeatures::None,
            fills: vec![],
        }
    }

    fn make_content(texts: &[&str], height: f32) -> TextContent {
        crate::globals::design_init();
        let mut content = TextContent::new(
            MathRect::from_xywh(0.0, 0.0, 200.0, height),
            GrowType::Fixed,
        );
        for text in texts {
            let mut paragraph = Paragraph::new(
                TextAlign::Left,
                TextDirection::LTR,
                None,
                None,
                1.0,
                0.0,
                vec![make_span(text)],
            );
            paragraph.set_writing_mode(WritingMode::VerticalRl);
            content.add_paragraph(paragraph);
        }
        content
    }

    fn make_content_with_spans(texts: &[&str], height: f32) -> TextContent {
        crate::globals::design_init();
        let mut content = TextContent::new(
            MathRect::from_xywh(0.0, 0.0, 200.0, height),
            GrowType::Fixed,
        );
        let mut paragraph = Paragraph::new(
            TextAlign::Left,
            TextDirection::LTR,
            None,
            None,
            1.0,
            0.0,
            texts.iter().map(|text| make_span(text)).collect(),
        );
        paragraph.set_writing_mode(WritingMode::VerticalRl);
        content.add_paragraph(paragraph);
        content
    }

    fn make_content_aligned(text: &str, height: f32, align: TextAlign) -> TextContent {
        crate::globals::design_init();
        let mut content = TextContent::new(
            MathRect::from_xywh(0.0, 0.0, 200.0, height),
            GrowType::Fixed,
        );
        let mut paragraph = Paragraph::new(
            align,
            TextDirection::LTR,
            None,
            None,
            1.0,
            0.0,
            vec![make_span(text)],
        );
        paragraph.set_writing_mode(WritingMode::VerticalRl);
        content.add_paragraph(paragraph);
        content
    }

    fn make_ruby_content(base: &str, ruby: &str, height: f32) -> TextContent {
        crate::globals::design_init();
        let mut content = TextContent::new(
            MathRect::from_xywh(0.0, 0.0, 200.0, height),
            GrowType::Fixed,
        );
        let mut span = make_span(base);
        span.ruby = ruby.to_string();
        let mut paragraph = Paragraph::new(
            TextAlign::Left,
            TextDirection::LTR,
            None,
            None,
            1.0,
            0.0,
            vec![span],
        );
        paragraph.set_writing_mode(WritingMode::VerticalRl);
        content.add_paragraph(paragraph);
        content
    }

    fn make_emphasis_content(base: &str, emphasis: TextEmphasis, height: f32) -> TextContent {
        crate::globals::design_init();
        let mut content = TextContent::new(
            MathRect::from_xywh(0.0, 0.0, 200.0, height),
            GrowType::Fixed,
        );
        let mut span = make_span(base);
        span.text_emphasis = emphasis;
        span.text_orientation = TextOrientation::Upright;
        let mut paragraph = Paragraph::new(
            TextAlign::Left,
            TextDirection::LTR,
            None,
            None,
            1.0,
            0.0,
            vec![span],
        );
        paragraph.set_writing_mode(WritingMode::VerticalRl);
        content.add_paragraph(paragraph);
        content
    }

    #[test]
    fn emphasis_span_reserves_gutter_and_emits_one_mark_per_upright_cell() {
        let content = make_emphasis_content("AB", TextEmphasis::FilledDot, 400.0);
        let layout = layout_content(&content, 400.0);
        let upright = layout
            .cells
            .iter()
            .filter(|c| matches!(c.kind, CellKind::Upright { .. }))
            .count();
        assert_eq!(upright, 2, "AB upright yields two base cells");
        assert_eq!(
            layout.emphasis_marks.len(),
            upright,
            "one emphasis mark per upright base cell"
        );
        for column in &layout.columns {
            assert!(
                column.width > column.base_width,
                "an emphasis paragraph reserves a gutter beside the base band"
            );
        }
        let mark = &layout.emphasis_marks[0];
        assert!(
            !layout.emphasis_runs[mark.run].glyphs.is_empty(),
            "the emphasis mark must be shaped"
        );
    }

    #[test]
    fn emphasis_skips_whitespace_cells() {
        let content = make_emphasis_content("A B", TextEmphasis::FilledDot, 400.0);
        let layout = layout_content(&content, 400.0);
        let upright = layout
            .cells
            .iter()
            .filter(|c| matches!(c.kind, CellKind::Upright { .. }))
            .count();
        assert_eq!(upright, 3, "'A B' upright yields three base cells");
        assert_eq!(
            layout.emphasis_marks.len(),
            2,
            "the whitespace cell gets no emphasis mark"
        );
    }

    fn make_warichu_content(base: &str, height: f32) -> TextContent {
        crate::globals::design_init();
        let mut content = TextContent::new(
            MathRect::from_xywh(0.0, 0.0, 200.0, height),
            GrowType::Fixed,
        );
        let mut span = make_span(base);
        span.warichu = true;
        span.text_orientation = TextOrientation::Upright;
        let mut paragraph = Paragraph::new(
            TextAlign::Left,
            TextDirection::LTR,
            None,
            None,
            1.0,
            0.0,
            vec![span],
        );
        paragraph.set_writing_mode(WritingMode::VerticalRl);
        content.add_paragraph(paragraph);
        content
    }

    #[test]
    fn warichu_span_composes_two_half_size_sub_lines() {
        let content = make_warichu_content("ABCD", 400.0);
        let layout = layout_content(&content, 400.0);
        assert_eq!(layout.cells.len(), 1, "the whole span is one composite");
        let cell = &layout.cells[0];
        let CellKind::Warichu {
            run_count,
            first_count,
            ..
        } = cell.kind
        else {
            panic!("expected a warichu cell");
        };
        assert!(first_count >= 1 && run_count > first_count);
        // Two chars per sub-line at half size: the block's flow extent is
        // roughly one em, far below the four em of normal layout.
        assert!(
            cell.extent < 2.0 * 20.0,
            "two half-size sub-lines take about one em, got {}",
            cell.extent
        );
        assert!(
            (cell.h_advance - 20.0).abs() < 0.001,
            "the composite fills the full em width"
        );
        assert_eq!(cell.start, 0);
        assert_eq!(cell.end, 4);
    }

    #[test]
    fn warichu_single_char_keeps_normal_layout() {
        let content = make_warichu_content("A", 400.0);
        let layout = layout_content(&content, 400.0);
        assert!(layout
            .cells
            .iter()
            .all(|c| !matches!(c.kind, CellKind::Warichu { .. })));
    }

    #[test]
    fn no_emphasis_emits_no_marks() {
        let content = make_content(&["AB"], 400.0);
        let layout = layout_content(&content, 400.0);
        assert!(layout.emphasis_marks.is_empty());
        assert!(layout.emphasis_runs.is_empty());
    }

    fn layout_content(content: &TextContent, max_height: f32) -> VerticalLayout {
        let provider = test_provider();
        let fallback_mgr = FontMgr::from(provider.clone());
        layout_vertical(
            content,
            max_height,
            &provider,
            fallback_mgr,
            &[],
            content.bounds(),
        )
    }

    #[test]
    fn ruby_span_reserves_gutter_and_emits_ruby_cells() {
        let content = make_ruby_content("AB", "ab", 400.0);
        let layout = layout_content(&content, 400.0);
        assert!(
            !layout.ruby_cells.is_empty(),
            "a span with ruby must emit ruby cells"
        );
        for column in &layout.columns {
            assert!(
                column.width > column.base_width,
                "a ruby paragraph reserves a gutter beside the base band"
            );
        }
        let ruby = &layout.ruby_cells[0];
        assert!(
            !layout.ruby_runs[ruby.run].glyphs.is_empty(),
            "the ruby run must be shaped"
        );
    }

    #[test]
    fn ruby_selection_geometry_excludes_gutter() {
        let content = make_ruby_content("AB", "ab", 400.0);
        let layout = layout_content(&content, 400.0);
        let base_width = layout.columns[0].base_width;
        assert!(base_width < layout.columns[0].width);

        let pd = position_data(&layout, &content.bounds(), VerticalAlign::Top);
        assert!(!pd.is_empty());
        for entry in pd.iter().filter(|e| e.direction == DIRECTION_VERTICAL_RL) {
            assert!(
                (entry.width - base_width).abs() < 0.01,
                "position-data strip must be the base band, not the full column"
            );
        }

        let rects = range_rects(&layout, 0, 0, 10);
        assert!(!rects.is_empty());
        for rect in &rects {
            assert!(
                (rect.width() - base_width).abs() < 0.01,
                "selection rect must be the base band, not the full column"
            );
        }
    }

    #[test]
    fn no_ruby_keeps_base_width_equal_to_width() {
        let content = make_content(&["AB"], 400.0);
        let layout = layout_content(&content, 400.0);
        assert!(layout.ruby_cells.is_empty());
        for column in &layout.columns {
            assert_eq!(
                column.width, column.base_width,
                "columns without ruby must not reserve a gutter"
            );
        }
    }

    #[test]
    fn ruby_shorter_than_base_distributes_evenly() {
        // One base char (extent 100) with 2 ruby glyphs at advance 50: the
        // combined ruby line (100) equals the base, so glyphs sit in equal
        // slots of 50, each centred (slot/2 - advance/2 = 0 offset).
        let tops = ruby_glyph_tops(&[(0.0, 100.0)], 50.0, 2);
        assert_eq!(tops.len(), 2);
        assert!(
            (tops[0] - 0.0).abs() < 0.001,
            "first ruby glyph at slot start"
        );
        assert!(
            (tops[1] - 50.0).abs() < 0.001,
            "second ruby glyph one slot down"
        );

        // A wide base (extent 200) with 2 glyphs of advance 50 must spread out
        // (slot 100) rather than pack tight at advance 50.
        let spread = ruby_glyph_tops(&[(0.0, 200.0)], 50.0, 2);
        assert!(
            (spread[0] - 25.0).abs() < 0.001,
            "ruby glyph centred in its slot"
        );
        assert!(
            (spread[1] - spread[0] - 100.0).abs() < 0.001,
            "even distribution keeps a full slot between glyphs, not the advance"
        );
    }

    #[test]
    fn ruby_longer_than_base_overhangs_symmetrically() {
        // Base extent 40, four ruby glyphs of advance 20 (line 80 > 40): the
        // block centres on the base and overhangs both ends. Overflow is 40,
        // per-end overhang 20 (capped at one ruby em = 20), so it starts 20
        // above the base top.
        let tops = ruby_glyph_tops(&[(0.0, 40.0)], 20.0, 4);
        assert_eq!(tops.len(), 4);
        assert!(tops[0] < 0.0, "long ruby overhangs above the base top");
        let block_center = (tops[0] + tops[3] + 20.0) / 2.0;
        assert!(
            (block_center - 20.0).abs() < 0.001,
            "the ruby block stays centred on the base"
        );
    }

    #[test]
    fn ruby_maps_per_base_char_when_glyphs_divide_evenly() {
        // Two base chars (0..30 and 30..60), two ruby glyphs: mono ruby, one
        // glyph centred over each base character rather than spread over the
        // whole span.
        let tops = ruby_glyph_tops(&[(0.0, 30.0), (30.0, 30.0)], 20.0, 2);
        assert_eq!(tops.len(), 2);
        // Each 20-advance glyph centred in a 30-tall base cell -> top at +5.
        assert!(
            (tops[0] - 5.0).abs() < 0.001,
            "first ruby over first base char"
        );
        assert!(
            (tops[1] - 35.0).abs() < 0.001,
            "second ruby over second base char"
        );
    }

    #[test]
    fn ruby_jukugo_anchors_to_base_centres_when_there_is_room() {
        // Two widely-spaced base chars (0..30 and 90..120), three ruby glyphs:
        // this cannot be split evenly as mono ruby. With room between the base
        // centres, jukugo placement anchors the first and last glyphs to the
        // first/last base centres (15 and 105) and lets the middle glyph spill
        // across the boundary between bases.
        let tops = ruby_glyph_tops(&[(0.0, 30.0), (90.0, 30.0)], 20.0, 3);
        assert_eq!(tops.len(), 3);
        assert!(
            (tops[0] - 5.0).abs() < 0.001,
            "first ruby glyph centres on first base char"
        );
        assert!(
            (tops[1] - 50.0).abs() < 0.001,
            "middle ruby glyph straddles the compound boundary"
        );
        assert!(
            (tops[2] - 95.0).abs() < 0.001,
            "last ruby glyph centres on last base char"
        );
    }

    #[test]
    fn ruby_jukugo_never_overlaps_when_base_centres_are_tight() {
        // Two base chars 30 apart (0..30 and 30..60), three ruby glyphs at a
        // 20-unit advance: the reading needs 40 units between end centres but
        // the base centres are only 30 apart, so pure interpolation would place
        // the kana 15 apart and overlap. The step is clamped to the advance so
        // adjacent glyphs never sit closer than one ruby em.
        let tops = ruby_glyph_tops(&[(0.0, 30.0), (30.0, 30.0)], 20.0, 3);
        assert_eq!(tops.len(), 3);
        for pair in tops.windows(2) {
            assert!(
                pair[1] - pair[0] >= 20.0 - 0.001,
                "adjacent ruby glyphs stay at least one advance apart"
            );
        }
        // Clamped block stays centred on the base span (centre 30).
        assert!((tops[0] - 0.0).abs() < 0.001);
        assert!((tops[1] - 20.0).abs() < 0.001);
        assert!((tops[2] - 40.0).abs() < 0.001);
    }

    #[test]
    fn ruby_base_spreading_expands_gap_for_long_reading() {
        let content = make_ruby_content("日本", "にほんご", 120.0);
        let layout = layout_content(&content, 120.0);
        let ruby_cells: Vec<&VerticalCell> = layout
            .cells
            .iter()
            .filter(|cell| cell.span == 0 && cell.column == 0)
            .collect();
        assert_eq!(ruby_cells.len(), 2);
        let spacing = ruby_cells[1].top - ruby_cells[0].top;
        assert!(
            spacing > 20.0,
            "long ruby should spread the base characters apart, got {}",
            spacing
        );
        let base_extent = ruby_cells[1].top + ruby_cells[1].extent - ruby_cells[0].top;
        assert!(
            base_extent >= 40.0,
            "base span should be at least as long as the 4-glyph half-em ruby line"
        );
    }

    #[test]
    fn ruby_base_spreading_does_not_overlap_following_text() {
        let content = make_content_with_spans(&["日本", "語"], 60.0);
        let mut content = content;
        content.paragraphs_mut()[0].children_mut()[0].ruby = "にほんご".to_string();
        let layout = layout_content(&content, 60.0);
        let mut same_column: Vec<&VerticalCell> = layout
            .cells
            .iter()
            .filter(|cell| cell.column == 0)
            .collect();
        same_column.sort_by(|a, b| {
            a.top
                .partial_cmp(&b.top)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        for pair in same_column.windows(2) {
            assert!(
                pair[0].top + pair[0].extent <= pair[1].top + 0.001,
                "base spreading must not overlap the following cell"
            );
        }
    }

    #[test]
    fn ruby_base_spreading_forces_room_when_no_slack() {
        // Base 日本 (2 em = 40) with a 6-glyph half-em reading (60) followed
        // by 語 in a 60 budget: there is no post-placement slack, so the base
        // extents must grow before planning and push the follower to the next
        // column instead of falling back to overhang.
        let mut content = make_content_with_spans(&["日本", "語"], 60.0);
        content.paragraphs_mut()[0].children_mut()[0].ruby = "にほんごです".to_string();
        let layout = layout_content(&content, 60.0);
        let base: Vec<&VerticalCell> = layout.cells.iter().filter(|c| c.span == 0).collect();
        assert_eq!(base.len(), 2);
        let base_extent =
            base.last().unwrap().top + base.last().unwrap().extent - base.first().unwrap().top;
        assert!(
            base_extent >= 60.0 - 0.001,
            "the base span must grow to the ruby line length, got {}",
            base_extent
        );
        let follower = layout
            .cells
            .iter()
            .find(|c| c.span == 1)
            .expect("follower cell");
        assert_ne!(
            follower.column, base[0].column,
            "the follower must wrap to the next column instead of overlapping"
        );
    }

    #[test]
    fn ruby_base_wrapping_annotates_each_column() {
        // A four-character base in a short shape wraps two per column, so the
        // base occupies two columns. The ruby annotation must follow onto both
        // columns, splitting its glyphs and dropping none.
        crate::globals::design_init();
        let mut content =
            TextContent::new(MathRect::from_xywh(0.0, 0.0, 200.0, 25.0), GrowType::Fixed);
        let mut span = make_span("ABCD");
        span.ruby = "abcd".to_string();
        span.text_orientation = TextOrientation::Upright;
        let mut paragraph = Paragraph::new(
            TextAlign::Left,
            TextDirection::LTR,
            None,
            None,
            1.0,
            0.0,
            vec![span],
        );
        paragraph.set_writing_mode(WritingMode::VerticalRl);
        content.add_paragraph(paragraph);
        let layout = layout_content(&content, 25.0);

        let base_columns: std::collections::BTreeSet<usize> =
            layout.cells.iter().map(|c| c.column).collect();
        assert!(
            base_columns.len() > 1,
            "the base must wrap across columns for this test"
        );

        let ruby_columns: std::collections::BTreeSet<usize> =
            layout.ruby_cells.iter().map(|r| r.column).collect();
        assert!(
            ruby_columns.len() > 1,
            "every base column must carry its ruby, not just the first"
        );
        assert!(!layout.ruby_cells.is_empty());
        let run = layout.ruby_cells[0].run;
        let placed: usize = layout.ruby_cells.iter().map(|r| r.glyph_len).sum();
        assert_eq!(
            placed,
            layout.ruby_runs[run].glyphs.len(),
            "all ruby glyphs are placed across the columns, none dropped"
        );
    }

    #[test]
    fn tate_chu_yoko_span_becomes_one_upright_cell() {
        let mut content = make_content_with_spans(&["20", "年"], 200.0);
        content.paragraphs_mut()[0].children_mut()[0]
            .set_text_combine_upright(TextCombineUpright::All);

        let layout = layout_content(&content, 200.0);

        assert_eq!(layout.cells.len(), 2);
        assert!(matches!(layout.cells[0].kind, CellKind::TateChuYoko { .. }));
        assert_eq!(layout.cells[0].start, 0);
        assert_eq!(layout.cells[0].end, 2);
        assert_eq!(layout.cells[0].extent, 20.0);
        assert_eq!(layout.cells[1].start, 2);
    }

    #[test]
    fn tate_chu_yoko_composes_covered_run_to_single_cell() {
        // A CJK-covering face keeps the whole marked span in one upright
        // composite cell (run_count >= 1); the next span is a separate cell.
        let mut content = make_content_with_spans(&["くく", "あ"], 400.0);
        content.paragraphs_mut()[0].children_mut()[0]
            .set_text_combine_upright(TextCombineUpright::All);
        let layout = layout_with(&vmtx_provider(), &content);
        let CellKind::TateChuYoko { run_count, .. } = layout.cells[0].kind else {
            panic!("expected a Tate-chu-yoko cell");
        };
        assert!(run_count >= 1, "composite references at least one run");
        assert_eq!(layout.cells[0].start, 0);
        assert_eq!(layout.cells[0].end, 2);
        assert_eq!(layout.cells[1].start, 2);
    }

    #[test]
    fn tate_chu_yoko_wide_run_falls_back_to_normal_layout() {
        // A run far wider than the em would compress below MIN_TCY_SCALE; it is
        // not combined into a squished composite but laid out normally.
        let mut content = make_content_with_spans(&["123456789"], 400.0);
        content.paragraphs_mut()[0].children_mut()[0]
            .set_text_combine_upright(TextCombineUpright::All);
        let layout = layout_content(&content, 400.0);
        assert!(
            !layout
                .cells
                .iter()
                .any(|c| matches!(c.kind, CellKind::TateChuYoko { .. })),
            "an over-wide run must not become a tate-chu-yoko composite"
        );
    }

    #[test]
    fn split_digit_runs_honours_the_max_parameter() {
        // max 2: only exactly-two-digit runs combine.
        let pieces = split_digit_runs("平成31年123日", 2);
        let flags: Vec<(&str, bool)> = pieces
            .iter()
            .map(|(text, _, tcy)| (text.as_str(), *tcy))
            .collect();
        assert_eq!(
            flags,
            vec![
                ("平成", false),
                ("31", true),
                ("年", false),
                ("123", false),
                ("日", false),
            ]
        );
        // max 3 admits the three-digit run.
        let pieces = split_digit_runs("平成31年123日", 3);
        assert!(pieces.iter().any(|(text, _, tcy)| text == "123" && *tcy));
    }

    #[test]
    fn split_digit_runs_marks_two_to_four_digit_runs() {
        let pieces = split_digit_runs("平成31年12345日5", 4);
        let flags: Vec<(&str, usize, bool)> = pieces
            .iter()
            .map(|(text, start, tcy)| (text.as_str(), *start, *tcy))
            .collect();
        assert_eq!(
            flags,
            vec![
                ("平成", 0, false),
                ("31", 2, true),
                ("年", 4, false),
                ("12345", 5, false),
                ("日", 10, false),
                ("5", 11, false),
            ]
        );
    }

    #[test]
    fn tate_chu_yoko_digits_combines_only_digit_runs() {
        let mut content = make_content_with_spans(&["あ31く"], 400.0);
        content.paragraphs_mut()[0].children_mut()[0]
            .set_text_combine_upright(TextCombineUpright::Digits);
        let layout = layout_with(&vmtx_provider(), &content);
        let tcy: Vec<&VerticalCell> = layout
            .cells
            .iter()
            .filter(|c| matches!(c.kind, CellKind::TateChuYoko { .. }))
            .collect();
        assert_eq!(tcy.len(), 1, "exactly the digit run combines");
        assert_eq!(tcy[0].start, 1);
        assert_eq!(tcy[0].end, 3);
        // The surrounding characters keep their own cells in text order.
        let starts: Vec<usize> = layout.cells.iter().map(|c| c.start).collect();
        let mut sorted = starts.clone();
        sorted.sort_unstable();
        assert_eq!(starts, sorted, "cells stay in text order");
        assert_eq!(layout.cells.len(), 3);
    }

    #[test]
    fn caret_from_point_lands_inside_tcy_composite() {
        let mut content = make_content_with_spans(&["1234", "あ"], 400.0);
        content.paragraphs_mut()[0].children_mut()[0]
            .set_text_combine_upright(TextCombineUpright::All);
        let layout = layout_content(&content, 400.0);
        let cell = &layout.cells[0];
        assert!(matches!(cell.kind, CellKind::TateChuYoko { .. }));
        let column = &layout.columns[cell.column];
        let y_mid = cell.top + cell.extent / 2.0;
        let (_, at_left) = caret_from_point(&layout, column.x + 0.5, y_mid).unwrap();
        let (_, at_right) =
            caret_from_point(&layout, column.x + column.base_width - 0.5, y_mid).unwrap();
        assert!(at_left <= 1, "left edge maps near the start, got {at_left}");
        assert!(
            at_right >= 3,
            "right edge maps near the end, got {at_right}"
        );
    }

    #[test]
    fn caret_rect_tracks_horizontal_axis_inside_tcy_composite() {
        let mut content = make_content_with_spans(&["1234", "あ"], 400.0);
        content.paragraphs_mut()[0].children_mut()[0]
            .set_text_combine_upright(TextCombineUpright::All);
        let layout = layout_content(&content, 400.0);
        let cell = &layout.cells[0];
        assert!(matches!(cell.kind, CellKind::TateChuYoko { .. }));
        let left = layout.columns[cell.column].x + layout.columns[cell.column].base_width / 2.0
            - cell.h_advance / 2.0;
        let digit = cell.h_advance / 4.0;
        for i in 0..4 {
            let rect = caret_rect(&layout, 0, cell.start + i).expect("caret rect");
            assert!(
                (rect.left - (left + i as f32 * digit)).abs() < 0.01,
                "digit {i} caret sits at its horizontal slot, got {}",
                rect.left
            );
            assert!(
                (rect.width() - digit).abs() < 0.01,
                "digit {i} caret is one digit wide, got {}",
                rect.width()
            );
            assert!(
                (rect.top - cell.top).abs() < 0.01 && (rect.height() - cell.extent).abs() < 0.01,
                "digit {i} caret spans the composite's flow extent"
            );
        }
        // After the composite the caret falls back to the flow axis.
        let rect = caret_rect(&layout, 0, cell.end).expect("caret rect");
        assert!(rect.height() < 0.01 || rect.top >= cell.top + cell.extent - 0.01);
    }

    #[test]
    fn warichu_split_balances_and_respects_kinsoku() {
        // Balanced midpoint when nothing forbids it, first line longer.
        assert_eq!(warichu_split_chars("あいうえおか"), 3);
        assert_eq!(warichu_split_chars("あいうえお"), 3);
        // A comma at the midpoint may end the first sub-line...
        assert_eq!(warichu_split_chars("あい、うえ"), 3);
        // ...but must not start the second one: the split moves forward.
        assert_eq!(warichu_split_chars("あいう、えお"), 4);
        // An opening bracket must not end the first sub-line.
        assert_eq!(warichu_split_chars("あい「うえお"), 4);
        // Pathological all-forbidden text keeps the midpoint.
        assert_eq!(warichu_split_chars("、、、、"), 2);
    }

    #[test]
    fn warichu_cell_carries_kinsoku_split() {
        let content = make_warichu_content("あいう、えお", 400.0);
        let layout = layout_content(&content, 400.0);
        let cell = layout
            .cells
            .iter()
            .find(|c| matches!(c.kind, CellKind::Warichu { .. }))
            .expect("a warichu cell");
        let CellKind::Warichu { first_chars, .. } = cell.kind else {
            unreachable!();
        };
        assert_eq!(
            first_chars, 4,
            "the comma is pulled up into the first sub-line"
        );
        // The caret for the second sub-line's first character restarts at
        // the composite top, left of the axis.
        let column = &layout.columns[cell.column];
        let centre = column.x + column.base_width / 2.0;
        let rect = caret_rect(&layout, 0, cell.start + 4).expect("caret rect");
        assert!((rect.top - cell.top).abs() < 0.01);
        assert!(rect.left < centre);
    }

    #[test]
    fn caret_rect_tracks_sub_lines_inside_warichu() {
        let content = make_warichu_content("割注二行説明", 400.0);
        let layout = layout_content(&content, 400.0);
        let cell = layout
            .cells
            .iter()
            .find(|c| matches!(c.kind, CellKind::Warichu { .. }))
            .expect("a warichu cell");
        let column = &layout.columns[cell.column];
        let centre = column.x + column.base_width / 2.0;
        let half = cell.font_size / 2.0;
        // First sub-line (offsets 0..3) sits right of the column axis.
        let first = caret_rect(&layout, 0, cell.start).expect("caret rect");
        assert!(
            (first.left - centre).abs() < 0.01,
            "first sub-line caret starts at the axis, got {}",
            first.left
        );
        assert!(
            (first.width() - half).abs() < 0.01,
            "sub-line caret is half-size wide, got {}",
            first.width()
        );
        assert!((first.top - cell.top).abs() < 0.01);
        // Second sub-line (offsets 3..6) sits left of the axis, restarting
        // at the composite top.
        let second = caret_rect(&layout, 0, cell.start + 3).expect("caret rect");
        assert!(
            (second.left - (centre - half)).abs() < 0.01,
            "second sub-line caret sits left of the axis, got {}",
            second.left
        );
        assert!(
            (second.top - cell.top).abs() < 0.01,
            "second sub-line restarts at the composite top, got {}",
            second.top
        );
        // Offsets advance down the sub-line.
        let deeper = caret_rect(&layout, 0, cell.start + 4).expect("caret rect");
        assert!(
            deeper.top > second.top,
            "later offsets move down the sub-line"
        );
    }

    fn visible_flow_gap(previous: &VerticalCell, next: &VerticalCell) -> f32 {
        next.top + next.ink_top - (previous.top + previous.ink_bottom)
    }

    fn spaced_content(text: &str, letter_spacing: f32) -> TextContent {
        crate::globals::design_init();
        let mut content = TextContent::new(
            MathRect::from_xywh(0.0, 0.0, 200.0, 1000.0),
            GrowType::Fixed,
        );
        let mut span = make_span(text);
        span.letter_spacing = letter_spacing;
        let mut paragraph = Paragraph::new(
            TextAlign::Left,
            TextDirection::LTR,
            None,
            None,
            1.0,
            0.0,
            vec![span],
        );
        paragraph.set_writing_mode(WritingMode::VerticalRl);
        content.add_paragraph(paragraph);
        content
    }

    #[test]
    fn letter_spacing_extends_upright_cells() {
        // Each upright cluster gains `letter_spacing` of flow advance, so
        // cells stack further apart down the column; the centring width
        // (`h_advance`) is unaffected.
        let plain = layout_content(&spaced_content("あい", 0.0), 1000.0);
        let spaced = layout_content(&spaced_content("あい", 5.0), 1000.0);
        assert_eq!(plain.cells.len(), spaced.cells.len());
        for i in 0..plain.cells.len() {
            assert!(
                (spaced.cells[i].extent - plain.cells[i].extent - 5.0).abs() < 0.01,
                "cell {i} extent grows by letter-spacing"
            );
            assert!(
                (spaced.cells[i].h_advance - plain.cells[i].h_advance).abs() < 0.01,
                "cell {i} centring width is unchanged"
            );
        }
        assert!(
            spaced.cells[1].top - plain.cells[1].top - 5.0 > -0.01,
            "the second cell is pushed down by the spacing"
        );
    }

    #[test]
    fn letter_spacing_spreads_rotated_run() {
        // A sideways Latin run grows by `letter_spacing` per glyph and its
        // glyphs shift apart along the (post-rotation) column axis.
        let plain = layout_content(&spaced_content("AB", 0.0), 1000.0);
        let spaced = layout_content(&spaced_content("AB", 5.0), 1000.0);
        let plain_cell = plain
            .cells
            .iter()
            .find(|c| matches!(c.kind, CellKind::Rotated { .. }))
            .expect("a rotated cell");
        let spaced_cell = spaced
            .cells
            .iter()
            .find(|c| matches!(c.kind, CellKind::Rotated { .. }))
            .expect("a rotated cell");
        let (CellKind::Rotated { run: plain_run }, CellKind::Rotated { run: spaced_run }) =
            (plain_cell.kind, spaced_cell.kind)
        else {
            unreachable!();
        };
        let glyphs = spaced.runs[spaced_run].glyphs.len();
        assert!(glyphs >= 2, "AB shapes to at least two glyphs");
        assert!(
            (spaced_cell.extent - plain_cell.extent - 5.0 * glyphs as f32).abs() < 0.01,
            "rotated extent grows by letter_spacing * glyph count"
        );
        let plain_gap = plain.runs[plain_run].positions[1].x - plain.runs[plain_run].positions[0].x;
        let spaced_gap =
            spaced.runs[spaced_run].positions[1].x - spaced.runs[spaced_run].positions[0].x;
        assert!(
            (spaced_gap - plain_gap - 5.0).abs() < 0.01,
            "adjacent glyph gap grows by letter-spacing"
        );
    }

    // A tiny Noto Sans JP subset carrying `vmtx`/`vhea`: U+3031 (〱, the
    // vertical kana repeat mark) has a 2em vertical advance vs a 1em
    // horizontal advance; U+3042/U+304F are symmetric controls.
    const VMTX_TEST_FONT: &[u8] = include_bytes!("../fonts/notosansjp-vmtx-test.ttf");

    fn vmtx_provider() -> TypefaceFontProvider {
        let font_mgr = FontMgr::new();
        let typeface = font_mgr
            .new_from_data(VMTX_TEST_FONT, None)
            .expect("failed to load vmtx test font");
        let mut provider = TypefaceFontProvider::new();
        let family = format!("{}", FontFamily::new(Uuid::nil(), 400, FontStyle::Normal));
        provider.register_typeface(typeface, Some(family.as_str()));
        provider
    }

    fn layout_with(provider: &TypefaceFontProvider, content: &TextContent) -> VerticalLayout {
        let fallback_mgr = FontMgr::from(provider.clone());
        layout_vertical(
            content,
            1000.0,
            provider,
            fallback_mgr,
            &[],
            content.bounds(),
        )
    }

    #[test]
    fn vertical_advance_uses_vmtx() {
        // 〱 flows down the column by its 2em vertical advance (vmtx), not
        // its 1em horizontal width; the glyph still centres on the 1em width.
        let content = make_content(&["〱"], 1000.0);
        let layout = layout_with(&vmtx_provider(), &content);
        let cell = &layout.cells[0];
        let CellKind::Upright { run, glyph, count } = cell.kind else {
            panic!("expected an upright cell");
        };
        let horizontal: f32 = layout.runs[run].advances[glyph..glyph + count].iter().sum();
        assert!(
            (horizontal - 20.0).abs() < 0.5,
            "horizontal advance ~1em, got {horizontal}"
        );
        assert!(
            (cell.extent - 40.0).abs() < 0.5,
            "vertical extent ~2em from vmtx, got {}",
            cell.extent
        );
        assert!(
            (cell.h_advance - 20.0).abs() < 0.5,
            "h_advance stays ~1em, got {}",
            cell.h_advance
        );
    }

    #[test]
    fn vertical_advance_symmetric_glyph_unchanged() {
        // A glyph whose vmtx equals its hmtx keeps extent == h_advance.
        let content = make_content(&["く"], 1000.0);
        let layout = layout_with(&vmtx_provider(), &content);
        let cell = &layout.cells[0];
        assert!(
            (cell.extent - 20.0).abs() < 0.5,
            "extent ~1em, got {}",
            cell.extent
        );
        assert!(
            (cell.h_advance - cell.extent).abs() < 0.01,
            "symmetric glyph: extent == h_advance"
        );
    }

    // Subset of Noto Sans JP carrying GSUB `vert` and GPOS `vpal`: the
    // vertical alternates of 、。「」 halve their vertical advances (「 also
    // lifts its ink by 481 units) and the あ/く alternates tighten by
    // 58/60 units with small placement lifts.
    const VPAL_TEST_FONT: &[u8] = include_bytes!("../fonts/notosansjp-vpal-test.ttf");

    fn vpal_provider() -> TypefaceFontProvider {
        let font_mgr = FontMgr::new();
        let typeface = font_mgr
            .new_from_data(VPAL_TEST_FONT, None)
            .expect("failed to load vpal test font");
        let mut provider = TypefaceFontProvider::new();
        let family = format!("{}", FontFamily::new(Uuid::nil(), 400, FontStyle::Normal));
        provider.register_typeface(typeface, Some(family.as_str()));
        provider
    }

    fn vpal_content(text: &str, font_features: FontFeatures) -> TextContent {
        let mut content = make_content(&[text], 1000.0);
        content.paragraphs_mut()[0].children_mut()[0].font_features = font_features;
        content
    }

    #[test]
    fn vpal_tightens_upright_kana() {
        let provider = vpal_provider();
        let plain = layout_with(&provider, &vpal_content("あ", FontFeatures::None));
        let tight = layout_with(&provider, &vpal_content("あ", FontFeatures::Vpal));
        assert!(
            (plain.cells[0].extent - 20.0).abs() < 0.01,
            "without vpal あ keeps its full em, got {}",
            plain.cells[0].extent
        );
        // あ's vertical alternate carries YAdvance -58, YPlacement 39.
        let expected = 20.0 * (1000.0 - 58.0) / 1000.0;
        assert!(
            (tight.cells[0].extent - expected).abs() < 0.01,
            "vpal advance delta tightens the extent, got {}",
            tight.cells[0].extent
        );
        let expected_shift = -20.0 * 39.0 / 1000.0;
        assert!(
            (tight.cells[0].glyph_flow_shift - expected_shift).abs() < 0.01,
            "vpal placement lifts the drawn ink, got {}",
            tight.cells[0].glyph_flow_shift
        );
    }

    #[test]
    fn vpal_punctuation_is_not_double_compressed() {
        // 、's vertical alternate already halves its advance under vpal;
        // the aki shed must not compress the half-width cell again.
        let provider = vpal_provider();
        let layout = layout_with(&provider, &vpal_content("あ、あ", FontFeatures::Vpal));
        assert!(
            (layout.cells[1].extent - 10.0).abs() < 0.01,
            "、 is exactly half-width under vpal, got {}",
            layout.cells[1].extent
        );
    }

    #[test]
    fn vpal_opening_bracket_uses_font_placement() {
        // Under vpal the opening bracket's lift comes from the font's own
        // YPlacement (481 units), not the aki shed's synthetic half-em.
        let provider = vpal_provider();
        let shed = layout_with(&provider, &vpal_content("あ「あ", FontFeatures::None));
        let vpal = layout_with(&provider, &vpal_content("あ「あ", FontFeatures::Vpal));
        assert!(
            (shed.cells[1].glyph_flow_shift + 10.0).abs() < 0.01,
            "without vpal the shed lifts 「 by the shed amount, got {}",
            shed.cells[1].glyph_flow_shift
        );
        let expected = -20.0 * 481.0 / 1000.0;
        assert!(
            (vpal.cells[1].glyph_flow_shift - expected).abs() < 0.01,
            "with vpal 「 lifts by the font's placement delta, got {}",
            vpal.cells[1].glyph_flow_shift
        );
        assert!(
            (vpal.cells[1].extent - 10.0).abs() < 0.01,
            "「 is half-width under vpal, got {}",
            vpal.cells[1].extent
        );
    }

    #[test]
    fn closing_punctuation_sets_half_width() {
        // 「く、」く」: the comma and the closing bracket compress to half the
        // em advance; the surrounding ideographs keep their full advance.
        let content = make_content(&["く、」く"], 1000.0);
        let layout = layout_with(&vmtx_provider(), &content);
        assert_eq!(layout.cells.len(), 4, "one cell per character");
        let em = 20.0;
        assert!(
            (layout.cells[0].extent - em).abs() < 1.0,
            "leading ideograph keeps full advance, got {}",
            layout.cells[0].extent
        );
        assert!(
            layout.cells[1].extent <= 0.5 * em + 0.01,
            "、 sets half-width, got {}",
            layout.cells[1].extent
        );
        assert!(
            layout.cells[2].extent <= 0.5 * em + 0.01,
            "」 sets half-width, got {}",
            layout.cells[2].extent
        );
        assert!(
            (layout.cells[3].extent - em).abs() < 1.0,
            "trailing ideograph keeps full advance, got {}",
            layout.cells[3].extent
        );
    }

    #[test]
    fn closing_then_opening_keeps_half_em_aki() {
        // く」「く: the closing bracket sheds its trailing half, but the
        // opening bracket after it keeps its full em (leading half blank), so
        // the pair keeps the half-em aki JIS X 4051 asks for instead of
        // setting solid.
        let content = make_content(&["く」「く"], 1000.0);
        let layout = layout_with(&vmtx_provider(), &content);
        assert_eq!(layout.cells.len(), 4, "one cell per character");
        let em = 20.0;
        assert!(
            layout.cells[1].extent <= 0.5 * em + 0.01,
            "」 sheds its trailing aki, got {}",
            layout.cells[1].extent
        );
        assert!(
            (layout.cells[2].extent - em).abs() < 1.0,
            "「 after a closing mark keeps its full em, got {}",
            layout.cells[2].extent
        );
        assert_eq!(
            layout.cells[2].glyph_flow_shift, 0.0,
            "the unshed opening bracket is not shifted"
        );
    }

    #[test]
    fn opening_punctuation_sheds_leading_aki() {
        // く「く: the opening bracket compresses to half the em advance and its
        // glyph is pulled up (negative flow shift) so the ink hugs the
        // preceding ideograph. The surrounding ideographs keep full advance and
        // no shift.
        let content = make_content(&["く「く"], 1000.0);
        let layout = layout_with(&vmtx_provider(), &content);
        assert_eq!(layout.cells.len(), 3, "one cell per character");
        let em = 20.0;
        assert!(
            (layout.cells[0].extent - em).abs() < 1.0,
            "leading ideograph keeps full advance, got {}",
            layout.cells[0].extent
        );
        assert_eq!(
            layout.cells[0].glyph_flow_shift, 0.0,
            "ideograph is not shifted"
        );
        assert!(
            layout.cells[1].extent <= 0.5 * em + 0.01,
            "「 sets half-width, got {}",
            layout.cells[1].extent
        );
        assert!(
            layout.cells[1].glyph_flow_shift < -0.01,
            "「 glyph is pulled up into the compressed cell, got {}",
            layout.cells[1].glyph_flow_shift
        );
        assert!(
            (layout.cells[2].extent - em).abs() < 1.0,
            "trailing ideograph keeps full advance, got {}",
            layout.cells[2].extent
        );
    }

    #[test]
    fn centered_punctuation_shift_centres_ink_in_em_body() {
        assert!(is_centered_punctuation('・'));
        assert!(is_centered_punctuation('：'));
        assert!(is_centered_punctuation('；'));
        assert!(!is_centered_punctuation('あ'));
        // Ink hugging the bottom of the body (14..18 in a 20 body) shifts up so
        // its midpoint (16) lands on the body midpoint (10): shift == -6.
        let shift = centered_flow_shift(14.0, 18.0, 20.0);
        assert!((shift + 6.0).abs() < 1e-4, "expected -6, got {shift}");
        // Already-centred ink needs no shift.
        assert!(centered_flow_shift(8.0, 12.0, 20.0).abs() < 1e-4);
    }

    #[test]
    fn plain_ideographs_keep_full_advance() {
        let content = make_content(&["くくく"], 1000.0);
        let layout = layout_with(&vmtx_provider(), &content);
        for cell in &layout.cells {
            assert!(
                (cell.extent - 20.0).abs() < 1.0,
                "no punctuation: full advance kept, got {}",
                cell.extent
            );
        }
    }

    #[test]
    fn vertical_metrics_parse_vmtx() {
        let font_mgr = FontMgr::new();
        let typeface = font_mgr.new_from_data(VMTX_TEST_FONT, None).unwrap();
        let font = Font::new(typeface, 20.0);
        let vm = VerticalMetrics::from_font(&font).expect("vmtx present");
        // gid 1 = 〱 (2000 units), gid 3+ fall back to the last long metric.
        assert!((vm.advance(1, 20.0) - 40.0).abs() < 0.01);
        assert!((vm.advance(3, 20.0) - 20.0).abs() < 0.01);
        assert!((vm.advance(99, 20.0) - 20.0).abs() < 0.01);
    }

    #[test]
    fn vertical_metrics_absent_without_vmtx() {
        // The bundled Source Sans face carries no `vmtx`.
        let font_mgr = FontMgr::new();
        let typeface = font_mgr.new_from_data(TEST_FONT, None).unwrap();
        let font = Font::new(typeface, 20.0);
        assert!(VerticalMetrics::from_font(&font).is_none());
    }

    #[test]
    fn layout_cells_tile_the_text() {
        let text = "縦書きのAB12テスト。";
        let content = make_content(&[text], 1000.0);
        let layout = layout_content(&content, 1000.0);

        let mut expected = 0usize;
        for cell in &layout.cells {
            assert_eq!(cell.paragraph, 0);
            assert_eq!(cell.start, expected, "cells must tile without gaps");
            assert!(cell.end > cell.start);
            expected = cell.end;
        }
        assert_eq!(expected, text.encode_utf16().count());
    }

    #[test]
    fn layout_columns_respect_wrap_height() {
        let content = make_content(&["あいうえおかきくけこ"], 100.0);
        let layout = layout_content(&content, 60.0);

        assert!(layout.columns.len() > 1, "content must wrap into columns");
        for column_index in 0..layout.columns.len() {
            let bottom = layout
                .cells
                .iter()
                .filter(|c| c.column == column_index)
                .map(|c| c.top + c.extent)
                .fold(0.0f32, f32::max);
            assert!(bottom <= 60.0 + 0.01, "column overflows the wrap height");
        }
        // Columns advance leftward: column 0 is the rightmost.
        assert!(layout.columns[0].x > layout.columns[1].x);
        let total: f32 = layout.columns.iter().map(|c| c.width).sum();
        assert!((layout.width - total).abs() < 0.01);
    }

    #[test]
    fn layout_kinsoku_no_period_at_column_top() {
        // Wrap height fits exactly 2 characters per column; the 。 after
        // the second character would start column 2 without kinsoku.
        let content = make_content(&["あい。うえお"], 100.0);
        let cell_extent = {
            let layout = layout_content(&content, 1000.0);
            layout.cells[0].extent
        };
        let layout = layout_content(&content, cell_extent * 2.0 + 0.1);

        for column_index in 0..layout.columns.len() {
            let first = layout
                .cells
                .iter()
                .filter(|c| c.column == column_index)
                .min_by(|a, b| a.top.partial_cmp(&b.top).unwrap());
            if let Some(first) = first {
                if first.top == 0.0 && first.end - first.start == 1 {
                    let text: Vec<char> = "あい。うえお".chars().collect();
                    let c = text[first.start];
                    assert!(
                        !forbidden_at_line_start(c),
                        "column starts with forbidden char {c}"
                    );
                }
            }
        }
    }

    #[test]
    fn layout_each_paragraph_starts_a_new_column() {
        let content = make_content(&["あい", "うえ"], 1000.0);
        let layout = layout_content(&content, 1000.0);

        assert_eq!(layout.paragraph_columns.len(), 2);
        let (p0_start, p0_end) = layout.paragraph_columns[0];
        let (p1_start, _) = layout.paragraph_columns[1];
        assert_eq!(p0_start, 0);
        assert_eq!(p0_end, p1_start);
        assert!(layout
            .cells
            .iter()
            .all(|c| (c.paragraph == 0) == (c.column < p0_end)));
    }

    #[test]
    fn layout_empty_paragraph_still_takes_a_column() {
        let content = make_content(&["あ", "", "い"], 1000.0);
        let layout = layout_content(&content, 1000.0);
        assert_eq!(layout.columns.len(), 3);
        assert_eq!(layout.paragraph_columns[1], (1, 2));
    }

    #[test]
    fn caret_round_trip() {
        let text = "あいうえお";
        let content = make_content(&[text], 1000.0);
        let layout = layout_content(&content, 1000.0);

        for cell in &layout.cells {
            let column = &layout.columns[cell.column];
            // A point in the upper half of the cell resolves to its start.
            let (paragraph, offset) = caret_from_point(
                &layout,
                column.x + column.width / 2.0,
                cell.top + cell.extent * 0.25,
            )
            .expect("caret");
            assert_eq!(paragraph, 0);
            assert_eq!(offset, cell.start);

            // caret_rect for that offset lands inside the same column and
            // carries the character extent (for overtype carets).
            let rect = caret_rect(&layout, paragraph, offset).expect("caret rect");
            assert!((rect.x() - column.x).abs() < 0.01);
            let chars = (cell.end - cell.start).max(1);
            assert!((rect.height() - cell.extent / chars as f32).abs() < 0.01);
        }

        // After the last character there is no glyph to cover: zero height.
        let end_offset = layout.cells.last().unwrap().end;
        let rect = caret_rect(&layout, 0, end_offset).expect("caret rect");
        assert_eq!(rect.height(), 0.0);
    }

    #[test]
    fn selection_rects_cover_the_range() {
        let text = "あいうえお";
        let content = make_content(&[text], 1000.0);
        let layout = layout_content(&content, 1000.0);

        let rects = range_rects(&layout, 0, 1, 3);
        assert!(!rects.is_empty());
        let covered: f32 = rects.iter().map(|r| r.height()).sum();
        let expected: f32 = layout
            .cells
            .iter()
            .filter(|c| c.start >= 1 && c.end <= 3)
            .map(|c| c.extent)
            .sum();
        assert!((covered - expected).abs() < 0.01);
    }

    #[test]
    fn position_data_merges_by_column_and_maps_span_offsets() {
        let text = "あいうえお";
        let content = make_content(&[text], 1000.0);
        let layout = layout_content(&content, 1000.0);
        let bounds = content.bounds();

        let data = position_data(&layout, &bounds, VerticalAlign::Top);
        assert_eq!(data.len(), 1, "one column, one span => one entry");
        assert_eq!(data[0].start_pos, 0);
        assert_eq!(data[0].end_pos, text.encode_utf16().count() as u32);
        // Right-anchored: the strip ends at the bounds right edge.
        assert!((data[0].x + data[0].width - bounds.right).abs() < 0.01);
    }

    #[test]
    fn position_data_emits_ruby_annotation_strips() {
        let content = make_ruby_content("漢字", "かんじ", 400.0);
        let layout = layout_content(&content, 400.0);
        let bounds = content.bounds();
        let data = position_data(&layout, &bounds, VerticalAlign::Top);

        let base: Vec<&PositionData> = data
            .iter()
            .filter(|d| d.direction == DIRECTION_VERTICAL_RL)
            .collect();
        let ruby: Vec<&PositionData> = data
            .iter()
            .filter(|d| d.direction == DIRECTION_VERTICAL_RUBY)
            .collect();
        assert_eq!(base.len(), 1);
        assert_eq!(ruby.len(), 1, "one annotated column => one ruby strip");
        assert_eq!(ruby[0].start_pos, 0);
        assert_eq!(ruby[0].end_pos, 3, "offsets index the ruby string");
        // The strip sits in the gutter, to the right of the base band.
        assert!(ruby[0].x >= base[0].x + base[0].width - 0.001);
        assert!(ruby[0].width > 0.0);
        assert!(ruby[0].height > 0.0);
    }

    #[test]
    fn position_data_ruby_offsets_are_utf16_for_non_bmp_readings() {
        // Two surrogate-pair reading characters: 2 glyphs but 4 UTF-16
        // units. The strip offsets must slice the ruby string by UTF-16.
        let content = make_ruby_content("\u{6f22}\u{5b57}", "\u{1d4aa}\u{1d4ab}", 400.0);
        let layout = layout_content(&content, 400.0);
        let bounds = content.bounds();
        let data = position_data(&layout, &bounds, VerticalAlign::Top);
        let ruby: Vec<&PositionData> = data
            .iter()
            .filter(|d| d.direction == DIRECTION_VERTICAL_RUBY)
            .collect();
        assert_eq!(ruby.len(), 1);
        assert_eq!(ruby[0].start_pos, 0);
        assert_eq!(
            ruby[0].end_pos, 4,
            "surrogate pairs count two UTF-16 units each"
        );
    }

    #[test]
    fn split_counts_by_extent_drops_no_glyph() {
        assert_eq!(split_counts_by_extent(&[60.0, 40.0], 5), vec![3, 2]);
        assert_eq!(split_counts_by_extent(&[100.0], 4), vec![4]);
        assert_eq!(split_counts_by_extent(&[0.0, 0.0], 3), vec![0, 3]);
        assert_eq!(
            split_counts_by_extent(&[1.0, 1.0, 1.0], 2)
                .iter()
                .sum::<usize>(),
            2
        );
        assert!(split_counts_by_extent(&[], 3).is_empty());
    }

    #[test]
    fn block_axis_alignment_maps_start_center_end_to_right_center_left() {
        assert_eq!(block_axis_offset(200.0, 40.0, VerticalAlign::Top), 160.0);
        assert_eq!(block_axis_offset(200.0, 40.0, VerticalAlign::Center), 80.0);
        assert_eq!(block_axis_offset(200.0, 40.0, VerticalAlign::Bottom), 0.0);
        assert_eq!(block_axis_offset(20.0, 40.0, VerticalAlign::Top), 0.0);
    }

    #[test]
    fn position_data_follows_block_axis_alignment() {
        let content = make_content(&["あいう"], 1000.0);
        let layout = layout_content(&content, 1000.0);
        let bounds = content.bounds();
        let top = position_data(&layout, &bounds, VerticalAlign::Top);
        let center = position_data(&layout, &bounds, VerticalAlign::Center);
        let bottom = position_data(&layout, &bounds, VerticalAlign::Bottom);

        assert!(top[0].x > center[0].x);
        assert!(center[0].x > bottom[0].x);
        assert!((bottom[0].x - bounds.left).abs() < 0.01);
    }

    #[test]
    fn wrapped_vertical_content_grows_across_columns() {
        let content = make_content(&["あいうえおかきくけこ"], 60.0);
        let layout = layout_content(&content, 60.0);
        assert!(layout.columns.len() > 1);
        assert!(layout.width > layout.columns[0].width);
        assert!(layout.height <= 60.0 + 0.01);
    }

    #[test]
    fn layout_mixed_text_has_rotated_run() {
        let content = make_content(&["あAB1い"], 1000.0);
        let layout = layout_content(&content, 1000.0);
        assert!(layout
            .cells
            .iter()
            .any(|c| matches!(c.kind, CellKind::Rotated { .. })));
        // The rotated run covers the Latin range 1..4 (UTF-16).
        let rotated = layout
            .cells
            .iter()
            .find(|c| matches!(c.kind, CellKind::Rotated { .. }))
            .unwrap();
        assert_eq!(rotated.start, 1);
        assert_eq!(rotated.end, 4);
    }

    #[test]
    fn mixed_spans_preserve_fill_color_and_opacity() {
        let mut content = make_content_with_spans(&["あ", "A", "い"], 1000.0);
        let colors = [
            skia::Color::from_argb(255, 255, 0, 0),
            skia::Color::from_argb(128, 0, 255, 0),
            skia::Color::from_argb(64, 0, 0, 255),
        ];
        for (span, color) in content.paragraphs_mut()[0]
            .children_mut()
            .iter_mut()
            .zip(colors)
        {
            span.fills = vec![Fill::Solid(SolidColor(color))];
        }

        let layout = layout_content(&content, 1000.0);
        assert_eq!(layout.paints.len(), colors.len());
        for (paint, color) in layout.paints.iter().zip(colors) {
            assert_eq!(paint.color(), color);
        }
        assert!(layout
            .cells
            .iter()
            .any(|cell| matches!(cell.kind, CellKind::Rotated { .. })));
    }

    #[test]
    fn inter_script_spacing_separates_cjk_and_latin() {
        let expected_gap = 20.0 * INTER_SCRIPT_SPACING_EM;

        let cjk_latin = layout_content(&make_content(&["あa"], 1000.0), 1000.0);
        assert_eq!(cjk_latin.cells.len(), 2);
        assert!(
            (visible_flow_gap(&cjk_latin.cells[0], &cjk_latin.cells[1]) - expected_gap).abs()
                < 0.01
        );

        let latin_cjk = layout_content(&make_content(&["aあ"], 1000.0), 1000.0);
        assert_eq!(latin_cjk.cells.len(), 2);
        assert!(
            (visible_flow_gap(&latin_cjk.cells[0], &latin_cjk.cells[1]) - expected_gap).abs()
                < 0.01
        );
    }

    #[test]
    fn inter_script_spacing_is_visually_symmetric_around_latin_run() {
        let layout = layout_content(&make_content(&["うpenあ"], 1000.0), 1000.0);
        assert_eq!(layout.cells.len(), 3);
        let expected_gap = 20.0 * INTER_SCRIPT_SPACING_EM;
        let before = visible_flow_gap(&layout.cells[0], &layout.cells[1]);
        let after = visible_flow_gap(&layout.cells[1], &layout.cells[2]);
        assert!((before - expected_gap).abs() < 0.01);
        assert!((after - expected_gap).abs() < 0.01);
        assert!((before - after).abs() < 0.01);
    }

    #[test]
    fn inter_script_spacing_preserves_explicit_letter_spacing() {
        let letter_spacing = 3.0;
        let layout = layout_content(&spaced_content("うpenあ", letter_spacing), 1000.0);
        assert_eq!(layout.cells.len(), 3);
        let expected_gap = 20.0 * INTER_SCRIPT_SPACING_EM + letter_spacing;
        assert!((visible_flow_gap(&layout.cells[0], &layout.cells[1]) - expected_gap).abs() < 0.01);
        assert!((visible_flow_gap(&layout.cells[1], &layout.cells[2]) - expected_gap).abs() < 0.01);
    }

    #[test]
    fn inter_script_spacing_crosses_span_boundaries() {
        let joined = layout_content(&make_content(&["あa"], 1000.0), 1000.0);
        let split = layout_content(&make_content_with_spans(&["あ", "a"], 1000.0), 1000.0);
        assert_eq!(joined.cells.len(), split.cells.len());
        for (joined, split) in joined.cells.iter().zip(&split.cells) {
            assert!((joined.top - split.top).abs() < 0.01);
            assert!((joined.extent - split.extent).abs() < 0.01);
        }
    }

    #[test]
    fn inter_script_spacing_excludes_punctuation_and_whitespace() {
        let cjk_extent = layout_content(&make_content(&["あ"], 1000.0), 1000.0).cells[0].extent;
        for text in ["あ.", "あ a"] {
            let layout = layout_content(&make_content(&[text], 1000.0), 1000.0);
            assert!(
                (layout.cells[0].extent - cjk_extent).abs() < 0.01,
                "{text:?} must not add spacing immediately after the CJK cell"
            );
        }
    }

    #[test]
    fn align_offset_helper_maps_edges() {
        // Unbounded budget (auto-width): no shift.
        assert_eq!(
            align_offset_along_column(TextAlign::Center, f32::MAX, 40.0),
            0.0
        );
        // Left/Start anchors to the top.
        assert_eq!(align_offset_along_column(TextAlign::Left, 100.0, 40.0), 0.0);
        // Center splits the slack.
        assert_eq!(
            align_offset_along_column(TextAlign::Center, 100.0, 40.0),
            30.0
        );
        // Right/End pushes to the bottom.
        assert_eq!(
            align_offset_along_column(TextAlign::Right, 100.0, 40.0),
            60.0
        );
        assert_eq!(align_offset_along_column(TextAlign::End, 100.0, 40.0), 60.0);
        // Overfull column: no negative shift.
        assert_eq!(
            align_offset_along_column(TextAlign::Right, 40.0, 100.0),
            0.0
        );
    }

    #[test]
    fn text_align_shifts_column_cells() {
        let text = "あいう";
        // Baseline (top-aligned) used length of the single column.
        let used = {
            let content = make_content_aligned(text, 1000.0, TextAlign::Left);
            let layout = layout_content(&content, 1000.0);
            layout
                .cells
                .iter()
                .map(|c| c.top + c.extent)
                .fold(0.0f32, f32::max)
        };

        let top_of = |align: TextAlign| {
            let content = make_content_aligned(text, 1000.0, align);
            let layout = layout_content(&content, 1000.0);
            layout.cells[0].top
        };

        assert!(top_of(TextAlign::Left).abs() < 0.01);
        assert!((top_of(TextAlign::Center) - (1000.0 - used) / 2.0).abs() < 0.5);
        assert!((top_of(TextAlign::Right) - (1000.0 - used)).abs() < 0.5);
        // Cells stay in reading order and keep tiling under the shift.
        let content = make_content_aligned(text, 1000.0, TextAlign::Right);
        let layout = layout_content(&content, 1000.0);
        for pair in layout.cells.windows(2) {
            assert!(pair[1].top >= pair[0].top);
        }
    }

    #[test]
    fn text_align_auto_width_stays_top() {
        // Auto-width columns are snug: alignment must not shift them.
        crate::globals::design_init();
        let mut content = TextContent::new(
            MathRect::from_xywh(0.0, 0.0, 200.0, 60.0),
            GrowType::AutoWidth,
        );
        let mut paragraph = Paragraph::new(
            TextAlign::Right,
            TextDirection::LTR,
            None,
            None,
            1.0,
            0.0,
            vec![make_span("あいうえお")],
        );
        paragraph.set_writing_mode(WritingMode::VerticalRl);
        content.add_paragraph(paragraph);

        let layout = layout_content(&content, wrap_height(&content, 60.0));
        assert!(layout.cells[0].top.abs() < 0.01);
    }

    #[test]
    fn justify_extra_distributes_slack() {
        // Top cell unmoved; bottom cell absorbs the whole slack; the middle
        // cell of three gets half.
        assert_eq!(justify_extra(0, 3, 20.0), 0.0);
        assert_eq!(justify_extra(1, 3, 20.0), 10.0);
        assert_eq!(justify_extra(2, 3, 20.0), 20.0);
        // Degenerate columns / no slack: no distribution.
        assert_eq!(justify_extra(0, 1, 20.0), 0.0);
        assert_eq!(justify_extra(1, 2, 0.0), 0.0);
    }

    #[test]
    fn rotated_baseline_shift_centres_band() {
        let top = -30.0;
        let bottom = 10.0;
        let shift = rotated_baseline_shift(top, bottom);
        assert!(((top + bottom) / 2.0 + shift).abs() < f32::EPSILON);
        // Symmetric metrics need no shift.
        assert_eq!(rotated_baseline_shift(-20.0, 20.0), 0.0);
    }

    #[test]
    fn rotated_run_centres_actual_lowercase_ink() {
        let layout = layout_content(&make_content(&["a"], 1000.0), 1000.0);
        let cell = &layout.cells[0];
        let CellKind::Rotated { run } = cell.kind else {
            panic!("expected a rotated run");
        };
        let run = &layout.runs[run];
        let mut bounds = vec![skia::Rect::default(); run.glyphs.len()];
        run.font.get_bounds(&run.glyphs, &mut bounds, None);
        let top = bounds
            .iter()
            .zip(&run.positions)
            .map(|(bound, position)| bound.top + position.y)
            .fold(f32::MAX, f32::min);
        let bottom = bounds
            .iter()
            .zip(&run.positions)
            .map(|(bound, position)| bound.bottom + position.y)
            .fold(f32::MIN, f32::max);
        let shift = run.rotated_baseline_shift;
        assert!(((top + bottom) / 2.0 + shift).abs() < 0.01);

        // Lowercase ink does not occupy the face's full ascent/descent band;
        // this guards against regressing to font-wide metric centring.
        let (_, metrics) = run.font.metrics();
        let metrics_shift = rotated_baseline_shift(metrics.ascent, metrics.descent);
        assert!((shift - metrics_shift).abs() > 0.1);
    }

    #[test]
    fn justify_fills_non_last_columns() {
        use std::collections::BTreeMap;
        let text = "あいうえお";
        // Uniform per-cell extent for the test font.
        let e = {
            let content = make_content_aligned(text, 1000.0, TextAlign::Left);
            layout_content(&content, 1000.0).cells[0].extent
        };
        // A 2.5-cell budget wraps into three columns: {0,1}, {2,3}, {4}. The
        // first two break with 0.5e of slack; the last column is one cell.
        let budget = e * 2.5;
        let content = make_content_aligned(text, budget, TextAlign::Justify);
        let layout = layout_content(&content, budget);

        let mut by_col: BTreeMap<usize, Vec<&VerticalCell>> = BTreeMap::new();
        for c in &layout.cells {
            by_col.entry(c.column).or_default().push(c);
        }
        assert!(by_col.len() >= 2, "text must wrap into multiple columns");
        let last = *by_col.keys().max().unwrap();

        for (&col, col_cells) in &by_col {
            if col != last && col_cells.len() > 1 {
                assert!(col_cells[0].top.abs() < 0.01, "col {col} top cell at top");
                let bottom = col_cells.last().unwrap().top + col_cells.last().unwrap().extent;
                assert!(
                    (bottom - budget).abs() < 0.5,
                    "justified col {col} fills the budget, bottom {bottom} vs {budget}"
                );
            }
        }
        // The last column keeps its natural top (start-aligned, not stretched).
        assert!(
            by_col[&last][0].top.abs() < 0.01,
            "last column is not justified"
        );
    }

    // -----------------------------------------------------------------
    // Strokes / shadows / decorations
    // -----------------------------------------------------------------

    use crate::shapes::{Stroke, StrokeStyle};

    fn make_decorated_content(text: &str, decoration: TextDecoration) -> TextContent {
        crate::globals::design_init();
        let mut span = make_span(text);
        span.text_decoration = Some(decoration);
        let mut content = TextContent::new(
            MathRect::from_xywh(0.0, 0.0, 200.0, 1000.0),
            GrowType::Fixed,
        );
        let mut paragraph = Paragraph::new(
            TextAlign::Left,
            TextDirection::LTR,
            None,
            None,
            1.0,
            0.0,
            vec![span],
        );
        paragraph.set_writing_mode(WritingMode::VerticalRl);
        content.add_paragraph(paragraph);
        content
    }

    #[test]
    fn cells_carry_font_size_and_decoration() {
        let content = make_decorated_content("あい", TextDecoration::UNDERLINE);
        let layout = layout_content(&content, 1000.0);
        assert!(!layout.cells.is_empty());
        for cell in &layout.cells {
            assert_eq!(cell.font_size, 20.0);
            assert_eq!(cell.decoration, Some(TextDecoration::UNDERLINE));
        }
    }

    #[test]
    fn decoration_bar_underline_left_of_center_line_through_centered() {
        let content = make_decorated_content("あい", TextDecoration::UNDERLINE);
        let layout = layout_content(&content, 1000.0);
        let (ox, oy) = layout.origin(&content.bounds(), VerticalAlign::Top);
        let cell = &layout.cells[0];
        let column = &layout.columns[cell.column];
        let x_center = ox + column.x + column.width / 2.0;

        let underline = decoration_bar(&layout, cell, ox, oy, false);
        let strike = decoration_bar(&layout, cell, ox, oy, true);

        // Underline sits left of the column axis; line-through is centered.
        assert!(underline.center_x() < x_center);
        assert!((strike.center_x() - x_center).abs() < 0.01);
        // Both bars span the cell's vertical extent.
        assert!((underline.height() - cell.extent).abs() < 0.01);
        // Bar thickness is at least 1px.
        assert!(underline.width() >= 1.0 - 0.01);
    }

    #[test]
    fn paint_passes_do_not_panic() {
        let content = make_decorated_content("あいAB。", TextDecoration::LINE_THROUGH);
        let layout = layout_content(&content, 1000.0);
        let bounds = content.bounds();
        let selrect = content.bounds();

        let mut surface = skia::surfaces::raster_n32_premul((256, 256)).unwrap();
        let canvas = surface.canvas();

        // Shape transforms are applied on the caller's canvas. Exercise a
        // non-trivial transform with mixed upright/rotated cells so every
        // vertical paint pass remains transform-safe.
        canvas.translate((12.0, 8.0));
        canvas.rotate(7.0, Some((64.0, 64.0).into()));

        paint_layout(canvas, &layout, &bounds, VerticalAlign::Top);
        paint_drop_shadow(
            canvas,
            &layout,
            &bounds,
            VerticalAlign::Top,
            &Paint::default(),
        );

        // With a real drop-shadow image filter (as `drop_shadow_paints` builds).
        let mut shadow_paint = Paint::default();
        shadow_paint.set_image_filter(skia::image_filters::drop_shadow(
            (12.0, 12.0),
            (6.0, 6.0),
            skia::Color::from_argb(230, 0, 0, 255),
            None,
            None,
            None,
        ));
        paint_drop_shadow(canvas, &layout, &bounds, VerticalAlign::Top, &shadow_paint);

        for kind in [
            Stroke::new_center_stroke(3.0, StrokeStyle::Solid, None, None, None, None),
            Stroke::new_inner_stroke(3.0, StrokeStyle::Solid, None, None, None, None),
            Stroke::new_outer_stroke(3.0, StrokeStyle::Solid, None, None, None, None),
        ] {
            paint_stroke(
                canvas,
                &layout,
                &bounds,
                VerticalAlign::Top,
                &kind,
                &selrect,
                None,
            );
        }
    }
}
