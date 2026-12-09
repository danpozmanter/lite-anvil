use std::collections::HashMap;

use crate::editor::buffer;
use crate::editor::event::{EditorEvent, EventResult};
#[cfg(feature = "sdl")]
use crate::editor::lsp_client::InlayHint;
#[cfg(feature = "sdl")]
use crate::editor::relex;
use crate::editor::style_ctx::StyleContext;
#[cfg(feature = "sdl")]
use crate::editor::tokenizer::{self, CompiledSyntax};
use crate::editor::types::Rect;
use crate::editor::view::{DrawContext, UpdateContext, View};

/// Native document editor view state.
/// The actual buffer is managed by native::buffer::BufferState.
#[derive(Debug)]
pub struct DocView {
    rect: Rect,
    pub buffer_id: Option<u64>,
    pub scroll_x: f64,
    pub scroll_y: f64,
    pub target_scroll_x: f64,
    pub target_scroll_y: f64,
    pub blink_timer: f64,
    pub last_line_count: usize,
    pub gutter_width: f64,
    /// Cached monospace character width in pixels for the code font, refreshed
    /// each frame from the active draw context. Used for horizontal scroll math
    /// in command handlers that don't have direct draw-context access.
    pub code_char_w: f64,
    /// Fold ranges: Vec of (start_line, end_line) where lines start+1..=end are hidden.
    pub folds: Vec<(usize, usize)>,
    /// Whether to render whitespace markers (dots for spaces, arrows for tabs).
    pub show_whitespace: bool,
    /// Bookmarked lines (1-based, kept sorted).
    pub bookmarks: Vec<usize>,
    /// Per-frame text-measurement cache for `draw_native`, mutated through a
    /// shared reference while drawing. Invalidated by the same inputs that
    /// rebuild `cached_render` (buffer change, scroll, view size, font), so
    /// the widest-line and per-row column geometry are measured once per
    /// frame instead of remeasured for the scrollbar, selections, and cursor.
    width_cache: std::cell::RefCell<WidthCache>,
}

impl DocView {
    pub fn new() -> Self {
        Self {
            rect: Rect::default(),
            buffer_id: None,
            scroll_x: 0.0,
            scroll_y: 0.0,
            target_scroll_x: 0.0,
            target_scroll_y: 0.0,
            blink_timer: 0.0,
            last_line_count: 0,
            gutter_width: 0.0,
            code_char_w: 0.0,
            folds: Vec::new(),
            show_whitespace: false,
            bookmarks: Vec::new(),
            width_cache: std::cell::RefCell::new(WidthCache::default()),
        }
    }
}

impl Default for DocView {
    fn default() -> Self {
        Self::new()
    }
}

impl DocView {
    /// Indent guide offsets for the blank lines among `lines`, keyed by line number.
    fn blank_line_guides(
        &self,
        lines: &[RenderLine],
        indent_size: usize,
        space_w: f64,
        tab_w: f64,
    ) -> HashMap<usize, Vec<f64>> {
        let first = lines.iter().map(|l| l.line_number).min();
        let last = lines.iter().map(|l| l.line_number).max();
        let (Some(buf_id), Some(first), Some(last)) = (self.buffer_id, first, last) else {
            return HashMap::new();
        };
        buffer::with_buffer(buf_id, |b| {
            let last = last.min(b.lines.len());
            if first == 0 || first > last {
                return Ok(HashMap::new());
            }
            Ok(blank_line_guides_in(
                &b.lines,
                first..=last,
                indent_size,
                space_w,
                tab_w,
            ))
        })
        .unwrap_or_default()
    }
}

/// A resolved line for native document drawing.
///
/// When line wrapping is off, each logical line produces exactly one
/// `RenderLine` with `wrap_start_col = 0`. When wrapping is on, a long
/// logical line is split into multiple `RenderLine` entries that all share
/// the same `line_number`; continuation rows carry `wrap_start_col` equal
/// to the 0-based character offset of the first char shown in that row
/// (so cursor and click math can add it back to get a logical column).
#[derive(Debug, Clone)]
pub struct RenderLine {
    pub line_number: usize,
    pub wrap_start_col: usize,
    pub tokens: Vec<RenderToken>,
}

/// A token within a rendered line.
///
/// `is_inlay` marks LSP inlay-hint tokens injected into the token stream for
/// display. Inlay tokens take pixel space but contribute no buffer columns —
/// cursor/selection/click math walks tokens and treats inlay characters as
/// pure overlay so cursor positions stay aligned with the underlying buffer.
#[derive(Debug, Clone)]
pub struct RenderToken {
    pub text: String,
    pub color: [u8; 4],
    pub is_inlay: bool,
}

/// Build the rendered prefix string corresponding to the first `buffer_col`
/// buffer characters in a row's token stream. Inlay tokens whose anchor
/// falls strictly before the cursor are included in full (so their pixel
/// width pushes the cursor to the right of the overlay); inlays whose
/// anchor coincides with the cursor are skipped (cursor sits before them).
/// Used by cursor/selection/click math so coordinates stay aligned with
/// the underlying buffer instead of with the rendered inlay overlay.
pub(crate) fn rendered_prefix_to_buffer_col(tokens: &[RenderToken], buffer_col: usize) -> String {
    let mut out = String::new();
    let mut col_consumed = 0usize;
    for tok in tokens {
        if col_consumed >= buffer_col {
            break;
        }
        if tok.is_inlay {
            out.push_str(&tok.text);
        } else {
            for ch in tok.text.chars() {
                if col_consumed >= buffer_col {
                    break;
                }
                out.push(ch);
                col_consumed += 1;
            }
        }
    }
    out
}

/// Count of buffer (non-inlay) characters across the row's tokens.
pub(crate) fn row_buffer_char_count(tokens: &[RenderToken]) -> usize {
    tokens
        .iter()
        .filter(|t| !t.is_inlay)
        .map(|t| t.text.chars().count())
        .sum()
}

/// A selection range for rendering.
#[derive(Debug, Clone, Copy)]
pub struct SelectionRange {
    pub line1: usize,
    pub col1: usize,
    pub line2: usize,
    pub col2: usize,
}

/// Cached text measurements for one `draw_native` frame, valid while `key`
/// matches the current frame inputs.
#[derive(Debug, Default)]
struct WidthCache {
    key: Option<WidthKey>,
    /// Widest visible rendered line in pixels (drives the horizontal
    /// scrollbar); `None` until measured for the current key.
    max_line_w: Option<f64>,
    /// Per visual row (indexed by position in the `lines` slice) the
    /// cumulative pixel offset of every buffer-column boundary. An entry is
    /// `None` until that row's selection or cursor geometry is first needed.
    col_x: Vec<Option<Vec<f64>>>,
}

/// Identity of the inputs that determine `draw_native`'s text measurements.
/// Mirrors the `cached_render` invalidation in `main_loop` (buffer change,
/// scroll, view size, font) and additionally tracks the rendered-line
/// identity so an inlay re-tokenize, which leaves `change_id` untouched,
/// still drops stale widths.
#[derive(Debug, Clone, Copy, PartialEq)]
struct WidthKey {
    lines_ptr: usize,
    lines_len: usize,
    total_tokens: usize,
    change_id: i64,
    scroll_y: u64,
    rect_w: u64,
    rect_h: u64,
    font: u64,
    font_height: u64,
}

/// Leading spaces and tabs of a rendered line.
fn leading_whitespace(text: &str) -> &str {
    &text[..text.len() - text.trim_start_matches([' ', '\t']).len()]
}

/// Pixel offsets of the indent guides for a line led by `leading`: one at the
/// start of each completed run of `indent_size` spaces and one per tab, with
/// tabs snapping to the next tab stop as the text renderer draws them.
fn indent_guide_offsets(leading: &str, indent_size: usize, space_w: f64, tab_w: f64) -> Vec<f64> {
    let indent_size = indent_size.max(1);
    let mut offsets = Vec::new();
    let mut x = 0.0_f64;
    let mut run_start = 0.0;
    let mut run = 0usize;
    for ch in leading.chars() {
        if ch == '\t' {
            offsets.push(if run > 0 { run_start } else { x });
            run = 0;
            let r = if tab_w > 0.0 {
                x.rem_euclid(tab_w)
            } else {
                0.0
            };
            x += if r == 0.0 { tab_w } else { tab_w - r };
        } else {
            if run == 0 {
                run_start = x;
            }
            run += 1;
            x += space_w;
            if run == indent_size {
                offsets.push(run_start);
                run = 0;
            }
        }
    }
    offsets
}

/// Guide offsets for each blank line among `lines`, taken from the shallower
/// of the nearest non-blank lines above and below it, so a block's guides run
/// unbroken through the blank lines inside it and stop where the block ends.
fn blank_line_guides_in(
    buffer_lines: &[String],
    visible: std::ops::RangeInclusive<usize>,
    indent_size: usize,
    space_w: f64,
    tab_w: f64,
) -> HashMap<usize, Vec<f64>> {
    let is_blank = |n: usize| buffer_lines[n - 1].trim().is_empty();
    let guides = |n: usize| {
        indent_guide_offsets(
            leading_whitespace(&buffer_lines[n - 1]),
            indent_size,
            space_w,
            tab_w,
        )
    };
    let (first, last) = (*visible.start(), *visible.end());
    let mut above: Option<usize> = (1..first).rev().find(|&n| !is_blank(n));
    let mut above_of: HashMap<usize, Option<usize>> = HashMap::new();
    for n in first..=last {
        if is_blank(n) {
            above_of.insert(n, above);
        } else {
            above = Some(n);
        }
    }
    let mut below: Option<usize> = (last + 1..=buffer_lines.len()).find(|&n| !is_blank(n));
    let mut result = HashMap::new();
    for n in (first..=last).rev() {
        if !is_blank(n) {
            below = Some(n);
            continue;
        }
        let offsets = match (above_of.get(&n).copied().flatten(), below) {
            (Some(a), Some(b)) => {
                let (ga, gb) = (guides(a), guides(b));
                if ga.len() <= gb.len() { ga } else { gb }
            }
            _ => Vec::new(),
        };
        result.insert(n, offsets);
    }
    result
}

/// Pixel advance of `ch` at running width `w`, reproducing the renderer's
/// `group_text_width` exactly: tabs snap to the next tab stop from the row
/// start, every other codepoint contributes its own glyph advance. `tab_w`
/// memoizes the font's tab width for the rest of the frame.
fn char_pixel_advance(
    ctx: &dyn DrawContext,
    font: u64,
    tab_w: &mut Option<f32>,
    w: f32,
    ch: char,
    buf: &mut [u8; 4],
) -> f32 {
    if ch == '\t' {
        let tw = *tab_w.get_or_insert_with(|| ctx.font_width(font, "\t") as f32);
        let r = w.rem_euclid(tw);
        if r == 0.0 { tw } else { tw - r }
    } else {
        ctx.font_width(font, ch.encode_utf8(buf)) as f32
    }
}

/// Cumulative rendered pixel offset of each buffer-column boundary in a
/// visual row: index `k` is the width of the row's first `k` buffer
/// characters, including any inlay overlays that precede them. Equals
/// `font_width(rendered_prefix_to_buffer_col(tokens, k))` for every `k`
/// while measuring the whole row in a single left-to-right pass.
fn build_row_col_x(
    ctx: &dyn DrawContext,
    font: u64,
    tab_w: &mut Option<f32>,
    tokens: &[RenderToken],
) -> Vec<f64> {
    let mut col_x = Vec::with_capacity(row_buffer_char_count(tokens) + 1);
    // Accumulate in f32 in token-stream order so the running offset matches
    // the renderer's f32 fold bit for bit at every recorded boundary.
    let mut w = 0.0f32;
    let mut buf = [0u8; 4];
    col_x.push(0.0);
    for tok in tokens {
        if tok.is_inlay {
            for ch in tok.text.chars() {
                w += char_pixel_advance(ctx, font, tab_w, w, ch, &mut buf);
            }
        } else {
            for ch in tok.text.chars() {
                w += char_pixel_advance(ctx, font, tab_w, w, ch, &mut buf);
                col_x.push(w as f64);
            }
        }
    }
    col_x
}

/// Draw syntax-colored token runs while keeping tabs aligned to the visual
/// row, even when highlighting splits the text into several draw calls.
fn draw_token_runs(
    ctx: &mut dyn DrawContext,
    font: u64,
    tokens: &[RenderToken],
    x: f64,
    y: f64,
) -> f64 {
    let row_x = x;
    let mut tx = x;
    for token in tokens {
        tx = ctx.draw_text_with_tab_offset(font, &token.text, tx, y, token.color, tx - row_x);
    }
    tx
}

impl DocView {
    /// Rendered pixel offset of buffer column `buffer_col` within visual row
    /// `row_idx`, served from the per-row cache and built on first use. The
    /// column-to-pixel map is the data the selection and cursor geometry need,
    /// so they read it directly instead of allocating and remeasuring a prefix
    /// string each frame.
    fn prefix_pixel_width(
        &self,
        ctx: &dyn DrawContext,
        font: u64,
        tab_w: &mut Option<f32>,
        row_idx: usize,
        tokens: &[RenderToken],
        buffer_col: usize,
    ) -> f64 {
        {
            let mut cache = self.width_cache.borrow_mut();
            if let Some(slot) = cache.col_x.get_mut(row_idx) {
                if slot.is_none() {
                    *slot = Some(build_row_col_x(ctx, font, tab_w, tokens));
                }
                if let Some(v) = slot.as_ref().and_then(|c| c.get(buffer_col)) {
                    return *v;
                }
            }
        }
        // Column past the row's last buffer char (a cursor parked beyond the
        // line end with trailing inlay overlays): measure the exact rendered
        // prefix so the caret still lands on the drawn glyphs.
        ctx.font_width(font, &rendered_prefix_to_buffer_col(tokens, buffer_col))
    }

    /// Draw a document natively. `lines` contains pre-tokenized lines for the
    /// visible range. `selections` contains all active selection ranges.
    /// `indent_size` is the document's indent width, which spaces the guides.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_native(
        &self,
        ctx: &mut dyn DrawContext,
        style: &crate::editor::style_ctx::StyleContext,
        lines: &[RenderLine],
        indent_size: usize,
        selections: &[SelectionRange],
        cursor_line: usize,
        cursor_col: usize,
        cursor_visible: bool,
        git_changes: &std::collections::HashMap<usize, crate::editor::git::LineChange>,
        extra_cursors: &[(usize, usize)],
        occurrence: &str,
    ) {
        // Background
        ctx.draw_rect(
            self.rect.x,
            self.rect.y,
            self.rect.w,
            self.rect.h,
            style.background.to_array(),
        );

        let line_h = style.code_font_height * 1.2; // line_height multiplier
        let gutter_w = self.gutter_width;
        let text_x = self.rect.x + gutter_w;
        let text_w = (self.rect.w - gutter_w).max(0.0);
        // Build per-frame sets for O(1) lookup in the per-line draw loop.
        let fold_starts: std::collections::HashSet<usize> =
            self.folds.iter().map(|&(s, _)| s).collect();
        let bookmark_set: std::collections::HashSet<usize> =
            self.bookmarks.iter().copied().collect();

        // Validate the per-frame measurement cache against the inputs that
        // also rebuild `cached_render`; a mismatch drops stale widths before
        // any are read this frame. `lines` is the Arc-shared render result, so
        // its pointer plus token count detects an inlay re-tokenize that keeps
        // `change_id` unchanged.
        let frame_change_id = self
            .buffer_id
            .and_then(|id| buffer::with_buffer(id, |b| Ok(b.change_id)).ok())
            .unwrap_or(-1);
        let width_key = WidthKey {
            lines_ptr: lines.as_ptr() as usize,
            lines_len: lines.len(),
            total_tokens: lines.iter().map(|l| l.tokens.len()).sum(),
            change_id: frame_change_id,
            scroll_y: self.scroll_y.to_bits(),
            rect_w: self.rect.w.to_bits(),
            rect_h: self.rect.h.to_bits(),
            font: style.code_font,
            font_height: style.code_font_height.to_bits(),
        };
        {
            let mut cache = self.width_cache.borrow_mut();
            if cache.key != Some(width_key) {
                cache.key = Some(width_key);
                cache.max_line_w = None;
                cache.col_x.clear();
                cache.col_x.resize(lines.len(), None);
            }
        }
        // Memoizes the font's tab width across this frame's prefix folds.
        let mut tab_w: Option<f32> = None;

        ctx.set_clip_rect(self.rect.x, self.rect.y, self.rect.w, self.rect.h);

        // `lines[0]` is the first visible row built by `build_render_lines`,
        // which starts at line `first = floor(scroll_y / line_h) + 1` rather
        // than line 1. The local index `i` is therefore not the absolute
        // visual row — it's the offset from `lines[0]`. Compute the y offset
        // for `lines[0]` from its absolute line number so every subsequent
        // row sits at its correct absolute position.
        let first_visual_row = lines
            .first()
            .map(|l| l.line_number.saturating_sub(1) as f64 * line_h)
            .unwrap_or(0.0);

        // Pass 1: gutter-side content drawn under the full clip. Line
        // highlights span the whole row (gutter + text), then line numbers,
        // fold markers, and git markers paint inside the gutter. Gutter
        // decorations only appear on the first visual row of each logical
        // line (wrap_start_col == 0) so they don't repeat on continuation
        // rows when wrapping is enabled.
        for (i, line) in lines.iter().enumerate() {
            let y = self.rect.y + first_visual_row + (i as f64 * line_h) - self.scroll_y;
            if y + line_h < self.rect.y || y > self.rect.y + self.rect.h {
                continue;
            }

            let on_cursor_line = line.line_number == cursor_line
                || extra_cursors.iter().any(|(cl, _)| *cl == line.line_number);
            if on_cursor_line {
                ctx.draw_rect(
                    self.rect.x,
                    y,
                    self.rect.w,
                    line_h,
                    style.line_highlight.to_array(),
                );
            }

            let is_first_row = line.wrap_start_col == 0;
            let text_y = y + (line_h - style.code_font_height) / 2.0;

            if is_first_row {
                // Line number
                let ln_str = line.line_number.to_string();
                let ln_w = ctx.font_width(style.code_font, &ln_str);
                let ln_x = self.rect.x + gutter_w - ln_w - style.padding_x;
                let ln_color = if line.line_number == cursor_line {
                    style.line_number2.to_array()
                } else {
                    style.line_number.to_array()
                };
                ctx.draw_text(style.code_font, &ln_str, ln_x, text_y, ln_color);

                // Fold indicator in gutter
                if fold_starts.contains(&line.line_number) {
                    let fold_x = self.rect.x + 4.0;
                    ctx.draw_text(style.code_font, ">", fold_x, text_y, style.dim.to_array());
                }

                // Bookmark marker
                if bookmark_set.contains(&line.line_number) {
                    let bm_x = self.rect.x + 2.0;
                    let bm_y = y + line_h * 0.3;
                    let bm_size = line_h * 0.4;
                    ctx.draw_rect(bm_x, bm_y, bm_size, bm_size, style.accent.to_array());
                }

                // Git gutter marker
                if let Some(change) = git_changes.get(&line.line_number) {
                    use crate::editor::git::LineChange;
                    let marker_w = 3.0;
                    let marker_color = match change {
                        LineChange::Added => style.good.to_array(),
                        LineChange::Modified => style.warn.to_array(),
                        LineChange::Deleted => style.error.to_array(),
                    };
                    ctx.draw_rect(self.rect.x, y, marker_w, line_h, marker_color);
                }
            }
        }

        // Switch to a tighter clip for the text area so horizontally-scrolled
        // content cannot bleed left into the gutter and overlap line numbers.
        ctx.set_clip_rect(text_x, self.rect.y, text_w, self.rect.h);

        let guide_space_w = ctx.font_width(style.code_font, " ");
        let guide_tab_w = ctx.font_width(style.code_font, "\t");
        let blank_line_guides =
            self.blank_line_guides(lines, indent_size, guide_space_w, guide_tab_w);

        // Pass 2: text-area content. Indent guides, selection highlights,
        // tokens, whitespace markers, the column-80 guide, and cursors all
        // use scroll_x and must be clipped to the text area. With wrap on,
        // each `RenderLine` is one visual row: selection and cursor math
        // adjust for `wrap_start_col` so the coordinates map back to the
        // underlying logical line columns.
        for (i, line) in lines.iter().enumerate() {
            let y = self.rect.y + first_visual_row + (i as f64 * line_h) - self.scroll_y;
            if y + line_h < self.rect.y || y > self.rect.y + self.rect.h {
                continue;
            }
            let text_y = y + (line_h - style.code_font_height) / 2.0;

            let full_text: String = line.tokens.iter().map(|t| t.text.as_str()).collect();
            let row_char_count = row_buffer_char_count(&line.tokens);
            let row_start = line.wrap_start_col; // 0-based char offset in logical line
            let row_end = row_start + row_char_count; // exclusive (buffer chars only)

            // Indent guides: only on the first visual row of a line (leading
            // whitespace only appears there).
            if line.wrap_start_col == 0 {
                let offsets = match blank_line_guides.get(&line.line_number) {
                    Some(offsets) => offsets.clone(),
                    None => indent_guide_offsets(
                        leading_whitespace(&full_text),
                        indent_size,
                        guide_space_w,
                        guide_tab_w,
                    ),
                };
                let guide_color = style.guide_color();
                for offset in offsets {
                    let gx = text_x + style.padding_x - self.scroll_x + offset;
                    ctx.draw_rect(gx, y, 1.0, line_h, guide_color);
                }
            }

            // Selection highlight (drawn before text so text is readable on top).
            for sel in selections {
                let ln = line.line_number;
                if ln < sel.line1 || ln > sel.line2 {
                    continue;
                }
                // Logical-line selection columns (1-based inclusive of start,
                // exclusive of end).
                let line_start_col = if ln == sel.line1 { sel.col1 } else { 1 };
                let line_end_col = if ln == sel.line2 {
                    sel.col2
                } else {
                    usize::MAX
                };
                // Clip to this visual row's [row_start+1, row_end+1) range.
                let row_start_col = row_start + 1;
                let row_end_col = row_end + 1;
                let clipped_start = line_start_col.max(row_start_col);
                let clipped_end = line_end_col.min(row_end_col);
                if clipped_start >= clipped_end {
                    continue;
                }
                // Convert to 0-based buffer-char offsets within the row.
                let start_in_row = clipped_start - row_start_col;
                let end_in_row = clipped_end - row_start_col;
                let base_x = text_x + style.padding_x - self.scroll_x;
                let sel_x = base_x
                    + self.prefix_pixel_width(
                        &*ctx,
                        style.code_font,
                        &mut tab_w,
                        i,
                        &line.tokens,
                        start_in_row,
                    );
                let sel_end_x = base_x
                    + self.prefix_pixel_width(
                        &*ctx,
                        style.code_font,
                        &mut tab_w,
                        i,
                        &line.tokens,
                        end_in_row,
                    );
                let sel_w = (sel_end_x - sel_x).max(0.0);
                ctx.draw_rect(sel_x, y, sel_w, line_h, style.selection.to_array());
            }

            // Highlight other occurrences of the selected word on this row.
            if !occurrence.is_empty() {
                let row_text: String = line
                    .tokens
                    .iter()
                    .filter(|t| !t.is_inlay)
                    .map(|t| t.text.trim_end_matches('\n'))
                    .collect();
                let hay: Vec<char> = row_text.chars().collect();
                let needle: Vec<char> = occurrence.chars().collect();
                if !needle.is_empty() && hay.len() >= needle.len() {
                    let occ_base_x = text_x + style.padding_x - self.scroll_x;
                    let mut ci = 0;
                    while ci + needle.len() <= hay.len() {
                        if hay[ci..ci + needle.len()] == needle[..] {
                            // Skip the active selection's own occurrence.
                            let is_selection = selections.len() == 1 && {
                                let s = &selections[0];
                                s.line1 == s.line2
                                    && s.line1 == line.line_number
                                    && s.col1.min(s.col2) == row_start + ci + 1
                            };
                            if !is_selection {
                                let ox = occ_base_x
                                    + self.prefix_pixel_width(
                                        &*ctx,
                                        style.code_font,
                                        &mut tab_w,
                                        i,
                                        &line.tokens,
                                        ci,
                                    );
                                let oex = occ_base_x
                                    + self.prefix_pixel_width(
                                        &*ctx,
                                        style.code_font,
                                        &mut tab_w,
                                        i,
                                        &line.tokens,
                                        ci + needle.len(),
                                    );
                                // Outline box, not a fill: an accent border stays
                                // visible over the current-line highlight and reads
                                // distinctly from the filled selection.
                                let ow = (oex - ox).max(0.0);
                                let bw = 1.0;
                                let col = style.accent.to_array();
                                ctx.draw_rect(ox, y, ow, bw, col);
                                ctx.draw_rect(ox, y + line_h - bw, ow, bw, col);
                                ctx.draw_rect(ox, y, bw, line_h, col);
                                ctx.draw_rect(ox + ow - bw, y, bw, line_h, col);
                            }
                            ci += needle.len();
                        } else {
                            ci += 1;
                        }
                    }
                }
            }

            // Tokens
            draw_token_runs(
                ctx,
                style.code_font,
                &line.tokens,
                text_x + style.padding_x - self.scroll_x,
                text_y,
            );

            // Whitespace markers
            if self.show_whitespace {
                let ws_color = style.guide_color();
                let marker_x = text_x + style.padding_x - self.scroll_x;
                let mut marker_w = 0.0f32;
                let mut marker_tab_w = None;
                let mut marker_buf = [0u8; 4];
                for tok in &line.tokens {
                    if tok.is_inlay {
                        for ch in tok.text.chars() {
                            marker_w += char_pixel_advance(
                                &*ctx,
                                style.code_font,
                                &mut marker_tab_w,
                                marker_w,
                                ch,
                                &mut marker_buf,
                            );
                        }
                        continue;
                    }
                    for ch in tok.text.chars() {
                        let wx = marker_x + marker_w as f64;
                        let advance = char_pixel_advance(
                            &*ctx,
                            style.code_font,
                            &mut marker_tab_w,
                            marker_w,
                            ch,
                            &mut marker_buf,
                        );
                        match ch {
                            ' ' => {
                                let dot_y = text_y + style.code_font_height / 2.0 - 1.0;
                                ctx.draw_rect(
                                    wx + advance as f64 / 2.0 - 1.0,
                                    dot_y,
                                    2.0,
                                    2.0,
                                    ws_color,
                                );
                            }
                            '\t' => {
                                ctx.draw_text(style.code_font, ">", wx, text_y, ws_color);
                            }
                            '\r' => {
                                ctx.draw_text(style.code_font, "\\r", wx, text_y, ws_color);
                            }
                            '\n' => {
                                ctx.draw_text(style.code_font, "\\n", wx, text_y, ws_color);
                            }
                            _ => {}
                        }
                        marker_w += advance;
                    }
                }
                // Newline marker only after the final visual row of a line.
                let is_last_row_for_line = lines
                    .get(i + 1)
                    .is_none_or(|n| n.line_number != line.line_number);
                if is_last_row_for_line {
                    ctx.draw_text(
                        style.code_font,
                        "\\n",
                        marker_x + marker_w as f64,
                        text_y,
                        ws_color,
                    );
                }
            }
        }

        // Line guide at column 80 (also clipped to the text area).
        {
            let space_w = ctx.font_width(style.code_font, "n");
            let guide_x = text_x + style.padding_x - self.scroll_x + space_w * 80.0;
            if guide_x >= text_x && guide_x <= self.rect.x + self.rect.w {
                let guide_color = style.guide_color();
                ctx.draw_rect(guide_x, self.rect.y, 2.0, self.rect.h, guide_color);
            }
        }

        // Cursors (primary + extras). When wrapping is on, a single logical
        // line may appear across several `RenderLine` entries; locate the
        // specific visual row whose [wrap_start_col, wrap_start_col +
        // row_chars] range contains the cursor column. A cursor past the
        // last char of the logical line pins to the final wrap row so
        // navigating to the end of a wrapped line is always visible.
        if cursor_visible {
            let mut all_cursors = vec![(cursor_line, cursor_col)];
            for &(cl, cc) in extra_cursors {
                if cl != cursor_line || cc != cursor_col {
                    all_cursors.push((cl, cc));
                }
            }
            for &(cl, cc) in &all_cursors {
                let mut target: Option<(usize, &RenderLine, usize)> = None;
                for (i, line) in lines.iter().enumerate() {
                    if line.line_number != cl {
                        continue;
                    }
                    let row_chars: usize = row_buffer_char_count(&line.tokens);
                    let row_start_col = line.wrap_start_col + 1;
                    let row_end_col = line.wrap_start_col + row_chars + 1;
                    // Next row for the same logical line, if any, starts at
                    // row_end_col. A cursor sitting exactly at row_end_col
                    // belongs to the start of the next wrap row rather than
                    // the end of this one.
                    let is_last_row_for_line = lines.get(i + 1).is_none_or(|n| n.line_number != cl);
                    let within = if is_last_row_for_line {
                        cc >= row_start_col
                    } else {
                        cc >= row_start_col && cc < row_end_col
                    };
                    if within {
                        let within_col = cc.saturating_sub(row_start_col);
                        target = Some((i, line, within_col));
                        break;
                    }
                }
                if let Some((i, line, within_col)) = target {
                    let y = self.rect.y + first_visual_row + (i as f64 * line_h) - self.scroll_y;
                    let cx = text_x + style.padding_x - self.scroll_x
                        + self.prefix_pixel_width(
                            &*ctx,
                            style.code_font,
                            &mut tab_w,
                            i,
                            &line.tokens,
                            within_col,
                        );
                    ctx.draw_rect(cx, y, style.caret_width, line_h, style.caret.to_array());
                }
            }
        }

        // Restore full clip so the scrollbars (which sit at the right and
        // bottom edges, partly outside the text area) render correctly.
        ctx.set_clip_rect(self.rect.x, self.rect.y, self.rect.w, self.rect.h);

        // Vertical scrollbar. Thumb length is proportional to the visible
        // fraction of the file (like lite-xl), clamped to a minimum so it
        // stays grabbable in very large files. `lines` only covers the
        // visible rows, so we have to pull the true line count from the
        // buffer or the thumb will morph as the user scrolls.
        let buffer_lines = self
            .buffer_id
            .and_then(|id| buffer::with_buffer(id, |b| Ok(b.lines.len())).ok())
            .unwrap_or(0);
        if buffer_lines > 0 {
            let total_h = buffer_lines as f64 * line_h;
            if total_h > self.rect.h {
                let sb_w = style.scrollbar_size;
                let sb_x = self.rect.x + self.rect.w - sb_w;
                ctx.draw_rect(
                    sb_x,
                    self.rect.y,
                    sb_w,
                    self.rect.h,
                    style.scrollbar_track.to_array(),
                );
                let ratio = self.rect.h / total_h;
                let min_thumb = style.scrollbar_size * 2.0;
                let thumb_h = (self.rect.h * ratio).max(min_thumb).min(self.rect.h);
                let scroll_frac = self.scroll_y / (total_h - self.rect.h).max(1.0);
                let thumb_y = self.rect.y + scroll_frac * (self.rect.h - thumb_h);
                ctx.draw_rect(sb_x, thumb_y, sb_w, thumb_h, style.scrollbar.to_array());
            }
        }

        // Horizontal scrollbar — measure the widest visible rendered line; if it
        // exceeds the text area, draw a track + thumb at the bottom edge.
        if !lines.is_empty() {
            let max_line_w = {
                let mut cache = self.width_cache.borrow_mut();
                if let Some(w) = cache.max_line_w {
                    w
                } else {
                    let mut max_line_w = 0.0_f64;
                    for line in lines {
                        let mut w = 0.0_f64;
                        for token in &line.tokens {
                            w += ctx.font_width_with_tab_offset(style.code_font, &token.text, w);
                        }
                        if w > max_line_w {
                            max_line_w = w;
                        }
                    }
                    cache.max_line_w = Some(max_line_w);
                    max_line_w
                }
            };
            let text_w =
                (self.rect.w - gutter_w - style.padding_x * 2.0 - style.scrollbar_size).max(0.0);
            if max_line_w > text_w && text_w > 0.0 {
                let sb_h = style.scrollbar_size;
                let sb_x = self.rect.x + gutter_w + style.padding_x;
                let sb_y = self.rect.y + self.rect.h - sb_h;
                let track_w = text_w;
                ctx.draw_rect(sb_x, sb_y, track_w, sb_h, style.scrollbar_track.to_array());
                let ratio = (text_w / max_line_w).clamp(0.0, 1.0);
                let min_thumb = style.scrollbar_size * 2.0;
                let thumb_w = (track_w * ratio).max(min_thumb).min(track_w);
                let scroll_frac = self.scroll_x / (max_line_w - text_w).max(1.0);
                let thumb_x = sb_x + scroll_frac * (track_w - thumb_w);
                ctx.draw_rect(thumb_x, sb_y, thumb_w, sb_h, style.scrollbar.to_array());
            }
        }
    }
}

impl View for DocView {
    fn name(&self) -> &str {
        "Document"
    }
    fn update(&mut self, _ctx: &UpdateContext) {}
    fn draw(&self, _ctx: &mut dyn DrawContext) {}
    fn on_event(&mut self, _event: &EditorEvent) -> EventResult {
        EventResult::Ignored
    }
    fn rect(&self) -> Rect {
        self.rect
    }
    fn set_rect(&mut self, rect: Rect) {
        self.rect = rect;
    }
    fn focusable(&self) -> bool {
        true
    }
}

#[cfg(all(test, feature = "sdl"))]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn lines_of(text: &[&str]) -> Vec<String> {
        text.iter().map(|l| format!("{l}\n")).collect()
    }

    #[test]
    fn indent_guides_mark_each_full_indent_level() {
        assert_eq!(
            indent_guide_offsets("        ", 4, 10.0, 20.0),
            vec![0.0, 40.0]
        );
        assert_eq!(indent_guide_offsets("      ", 4, 10.0, 20.0), vec![0.0]);
        assert_eq!(indent_guide_offsets("  ", 4, 10.0, 20.0), Vec::<f64>::new());
    }

    #[test]
    fn indent_guides_follow_rendered_tab_stops() {
        assert_eq!(indent_guide_offsets("\t\t", 4, 10.0, 20.0), vec![0.0, 20.0]);
        assert_eq!(indent_guide_offsets(" \t", 4, 10.0, 20.0), vec![0.0]);
    }

    #[test]
    fn blank_lines_inside_a_block_keep_its_guides() {
        let buf = lines_of(&[
            "fn main() {",
            "    let a = 1",
            "",
            "    if a > 0 {",
            "        run()",
            "",
            "        stop()",
            "    }",
            "}",
            "",
            "fn next() {}",
        ]);
        let guides = blank_line_guides_in(&buf, 1..=11, 4, 10.0, 20.0);
        assert_eq!(guides[&3], vec![0.0]);
        assert_eq!(guides[&6], vec![0.0, 40.0]);
        assert_eq!(guides[&10], Vec::<f64>::new());
        assert!(!guides.contains_key(&2));
    }

    #[test]
    fn blank_line_guides_look_past_the_visible_range() {
        let buf = lines_of(&["fn main() {", "    a()", "", "", "    b()", "}"]);
        let guides = blank_line_guides_in(&buf, 3..=4, 4, 10.0, 20.0);
        assert_eq!(guides[&3], vec![0.0]);
        assert_eq!(guides[&4], vec![0.0]);
    }

    struct TabDrawContext {
        tab_offsets: Vec<f64>,
    }

    impl TabDrawContext {
        fn text_width(text: &str, tab_offset: f64) -> f64 {
            let mut width = 0.0;
            for ch in text.chars() {
                if ch == '\t' {
                    let remainder = (width + tab_offset) % 4.0;
                    width += if remainder == 0.0 {
                        4.0
                    } else {
                        4.0 - remainder
                    };
                } else {
                    width += 1.0;
                }
            }
            width
        }
    }

    impl DrawContext for TabDrawContext {
        fn draw_rect(&mut self, _: f64, _: f64, _: f64, _: f64, _: [u8; 4]) {}

        fn draw_text(&mut self, _: u64, text: &str, x: f64, _: f64, _: [u8; 4]) -> f64 {
            x + Self::text_width(text, 0.0)
        }

        fn draw_text_with_tab_offset(
            &mut self,
            _: u64,
            text: &str,
            x: f64,
            _: f64,
            _: [u8; 4],
            tab_offset: f64,
        ) -> f64 {
            self.tab_offsets.push(tab_offset);
            x + Self::text_width(text, tab_offset)
        }

        fn set_clip_rect(&mut self, _: f64, _: f64, _: f64, _: f64) {}

        fn font_height(&self, _: u64) -> f64 {
            1.0
        }

        fn font_width(&self, _: u64, text: &str) -> f64 {
            Self::text_width(text, 0.0)
        }

        fn font_width_with_tab_offset(&self, _: u64, text: &str, tab_offset: f64) -> f64 {
            Self::text_width(text, tab_offset)
        }

        fn draw_image(&mut self, _: &Arc<Vec<u8>>, _: i32, _: i32, _: f64, _: f64) {}
    }

    #[test]
    fn doc_view_defaults() {
        let v = DocView::new();
        assert_eq!(v.name(), "Document");
        assert!(v.focusable());
        assert!(v.buffer_id.is_none());
    }

    #[test]
    fn tokenized_tab_line_draws_to_same_boundary_as_cursor_geometry() {
        let tokens = vec![
            RenderToken {
                text: "sys".to_string(),
                color: [0; 4],
                is_inlay: false,
            },
            RenderToken {
                text: "\t".to_string(),
                color: [1; 4],
                is_inlay: false,
            },
            RenderToken {
                text: "0m0.001s".to_string(),
                color: [2; 4],
                is_inlay: false,
            },
        ];
        let mut ctx = TabDrawContext {
            tab_offsets: Vec::new(),
        };

        let drawn_end = draw_token_runs(&mut ctx, 0, &tokens, 0.0, 0.0);
        let mut tab_w = None;
        let cursor_end = *build_row_col_x(&ctx, 0, &mut tab_w, &tokens)
            .last()
            .unwrap();

        assert_eq!(drawn_end, 12.0);
        assert_eq!(drawn_end, cursor_end);
        assert_eq!(ctx.tab_offsets, vec![0.0, 3.0, 4.0]);
    }

    use crate::editor::open_doc::TokenCache;
    use crate::editor::syntax::{PatternRule, PatternSpec, SyntaxDefinition, TokenType};
    use crate::editor::types::Rect;

    fn test_syntax() -> crate::editor::tokenizer::CompiledSyntax {
        let def = SyntaxDefinition {
            patterns: vec![
                PatternRule {
                    pattern: Some(PatternSpec::Pair {
                        open: "/%*".to_string(),
                        close: "%*/".to_string(),
                        escape: None,
                    }),
                    regex: None,
                    token_type: TokenType::Single("comment".to_string()),
                    syntax: None,
                },
                PatternRule {
                    pattern: Some(PatternSpec::Single("%a+".to_string())),
                    regex: None,
                    token_type: TokenType::Single("keyword".to_string()),
                    syntax: None,
                },
            ],
            ..Default::default()
        };
        crate::editor::tokenizer::compile_from_definition(&def).unwrap()
    }

    fn test_doc(lines: &[&str]) -> (u64, DocView, StyleContext) {
        let mut state = buffer::default_buffer_state();
        state.lines = lines.iter().map(|s| s.to_string()).collect();
        let buf_id = buffer::insert_buffer(state);
        let mut dv = DocView::new();
        dv.buffer_id = Some(buf_id);
        dv.set_rect(Rect {
            x: 0.0,
            y: 0.0,
            w: 800.0,
            h: 120.0,
        });
        let style = StyleContext {
            code_font_height: 10.0,
            ..Default::default()
        };
        (buf_id, dv, style)
    }

    fn build(
        buf_id: u64,
        dv: &DocView,
        style: &StyleContext,
        syntax: &crate::editor::tokenizer::CompiledSyntax,
        cache: &std::cell::RefCell<TokenCache>,
    ) -> Vec<RenderLine> {
        build_render_lines(buf_id, dv, style, "c", Some(syntax), None, &[], Some(cache))
    }

    #[test]
    fn syntax_resume_restarts_frontier_from_checkpoint_after_reverse_scroll() {
        let mut cache = TokenCache {
            frontier_line: 1_000,
            frontier_state: vec![10],
            ..Default::default()
        };
        cache.checkpoints.insert(768, vec![7]);

        let (start, state) = syntax_resume_start(&mut cache, 900);
        assert_eq!((start, state), (768, vec![7]));
        assert_eq!(cache.frontier_line, 768);
        assert_eq!(cache.frontier_state, vec![7]);

        // A yielded frame advances this new frontier. The next frame must
        // continue from it, rather than returning to checkpoint 768 again.
        cache.frontier_line = 820;
        cache.frontier_state = vec![8];
        let (start, state) = syntax_resume_start(&mut cache, 900);
        assert_eq!((start, state), (820, vec![8]));
    }

    #[test]
    fn token_cache_reuses_unchanged_lines_after_edit() {
        let syntax = test_syntax();
        let (buf_id, dv, style) = test_doc(&["alpha\n", "bravo\n", "charlie\n", "delta\n"]);
        let cache = std::cell::RefCell::new(TokenCache::default());
        build(buf_id, &dv, &style, &syntax, &cache);
        let line1_before = cache
            .borrow()
            .lines
            .get(&1)
            .unwrap()
            .tokens
            .clone()
            .unwrap();
        // Edit line 3 the way every command handler does: push_undo first,
        // then mutate the line in place.
        buffer::with_buffer_mut(buf_id, |b| {
            b.selections = vec![3, 1, 3, 1];
            buffer::push_undo(b);
            b.lines[2] = "changed\n".to_string();
            Ok(())
        })
        .unwrap();
        build(buf_id, &dv, &style, &syntax, &cache);
        let c = cache.borrow();
        assert!(
            std::sync::Arc::ptr_eq(
                &line1_before,
                &c.lines.get(&1).unwrap().tokens.clone().unwrap()
            ),
            "an edit on line 3 must not re-tokenize unchanged line 1"
        );
        assert_eq!(
            c.lines.get(&3).unwrap().tokens.clone().unwrap()[0].text,
            "changed"
        );
        buffer::remove_buffer(buf_id);
    }

    #[test]
    fn token_cache_revalidates_downstream_when_state_changes() {
        let syntax = test_syntax();
        let (buf_id, dv, style) = test_doc(&["alpha\n", "bravo\n", "charlie\n"]);
        let cache = std::cell::RefCell::new(TokenCache::default());
        build(buf_id, &dv, &style, &syntax, &cache);
        assert_eq!(
            cache
                .borrow()
                .lines
                .get(&2)
                .unwrap()
                .tokens
                .clone()
                .unwrap()[0]
                .token_type
                .as_ref(),
            "keyword"
        );
        // Open an unterminated block comment on line 1: every later line's
        // start state changes, so their cached tokens must be recomputed.
        buffer::with_buffer_mut(buf_id, |b| {
            b.selections = vec![1, 1, 1, 1];
            buffer::push_undo(b);
            b.lines[0] = "/* open\n".to_string();
            Ok(())
        })
        .unwrap();
        build(buf_id, &dv, &style, &syntax, &cache);
        let c = cache.borrow();
        assert_eq!(
            c.lines.get(&2).unwrap().tokens.clone().unwrap()[0]
                .token_type
                .as_ref(),
            "comment",
            "line 2 must re-tokenize with the comment carry-over state"
        );
        buffer::remove_buffer(buf_id);
    }

    #[test]
    fn token_cache_survives_line_insertion() {
        let syntax = test_syntax();
        let (buf_id, dv, style) = test_doc(&["alpha\n", "bravo\n", "charlie\n"]);
        let cache = std::cell::RefCell::new(TokenCache::default());
        build(buf_id, &dv, &style, &syntax, &cache);
        let line1_before = cache
            .borrow()
            .lines
            .get(&1)
            .unwrap()
            .tokens
            .clone()
            .unwrap();
        buffer::with_buffer_mut(buf_id, |b| {
            b.selections = vec![2, 1, 2, 1];
            buffer::push_undo(b);
            b.lines.insert(1, "inserted\n".to_string());
            Ok(())
        })
        .unwrap();
        build(buf_id, &dv, &style, &syntax, &cache);
        let c = cache.borrow();
        assert!(
            std::sync::Arc::ptr_eq(
                &line1_before,
                &c.lines.get(&1).unwrap().tokens.clone().unwrap()
            ),
            "inserting a line below must not re-tokenize line 1"
        );
        assert_eq!(
            c.lines.get(&2).unwrap().tokens.clone().unwrap()[0].text,
            "inserted"
        );
        assert_eq!(
            c.lines.get(&3).unwrap().tokens.clone().unwrap()[0].text,
            "bravo"
        );
        buffer::remove_buffer(buf_id);
    }

    /// Load and compile the real bundled Markdown syntax, the same asset the
    /// editor resolves for `.md` files.
    fn md_syntax() -> crate::editor::tokenizer::CompiledSyntax {
        let data_dir = ["data", "../data"]
            .into_iter()
            .find(|d| std::path::Path::new(d).join("assets/syntax").is_dir())
            .expect("syntax assets");
        let defs = crate::editor::syntax::load_syntax_assets(data_dir);
        let def = defs
            .iter()
            .find(|d| d.name == "Markdown")
            .expect("bundled Markdown syntax");
        crate::editor::tokenizer::compile_from_definition(def).unwrap()
    }

    /// Simulate a single-char keystroke exactly the way the editor's typing
    /// path does (main_loop.rs:5834-5902): the mergeable undo record that
    /// stamps the dirty watermark, then the in-place insert.
    fn type_char(buf_id: u64, line: usize, col: usize, ch: &str) {
        buffer::with_buffer_mut(buf_id, |b| {
            b.selections = vec![line, col, line, col];
            buffer::push_undo_mergeable(b, line, col, false);
            let byte_pos = crate::editor::utf8::char_to_byte(
                b.lines[line - 1].trim_end_matches('\n').as_bytes(),
                col - 1,
            )
            .unwrap_or(0);
            b.lines[line - 1].insert_str(byte_pos, ch);
            b.selections = vec![line, col + 1, line, col + 1];
            Ok(())
        })
        .unwrap();
    }

    /// Drive frames until the token cache reaches steady state (no more
    /// `pending` budget yields), like the editor's render loop does.
    fn build_until_steady(
        buf_id: u64,
        dv: &DocView,
        style: &StyleContext,
        syntax: &crate::editor::tokenizer::CompiledSyntax,
        cache: &std::cell::RefCell<TokenCache>,
    ) {
        for _ in 0..5000 {
            build_render_lines(
                buf_id,
                dv,
                style,
                "md",
                Some(syntax),
                None,
                &[],
                Some(cache),
            );
            if !cache.borrow().pending {
                return;
            }
        }
        panic!("never reached steady state");
    }

    /// Regression test: a keystroke in a large markdown file must not render
    /// a plain-text frame before the highlighted one. Pre-fix, every edit
    /// truncated `cache.lines` at the dirty line and rewound the tokenizer
    /// frontier to the previous 128-line checkpoint, so the re-tokenization
    /// walk overran the 4 ms frame budget and visible lines rendered without
    /// syntax tokens (`pending = true`) on the frame right after the keystroke.
    #[test]
    fn keystroke_in_large_md_file_renders_highlighted_on_first_frame() {
        let syntax = md_syntax();

        // A large synthetic document whose lines cost a realistic amount to
        // tokenize (markdown bullets with inline code, matching the shape of
        // a real CHANGELOG.md). 3000 lines at ~200 us/line of tokenization
        // is far beyond one 4 ms frame, so any full re-walk is caught.
        let mut lines = Vec::with_capacity(3000);
        for n in 0..3000usize {
            lines.push(format!(
                "- Fixed the `inline_code_{n}` path in `subsystem_{n}` when the value \
                 passed through `wrapper_{n}` was `None`; it now returns the default \
                 instead of panicking on release builds.\n"
            ));
        }
        let mut state = buffer::default_buffer_state();
        state.lines = lines;
        let buf_id = buffer::insert_buffer(state);
        let mut dv = DocView::new();
        dv.buffer_id = Some(buf_id);
        dv.set_rect(Rect {
            x: 0.0,
            y: 0.0,
            w: 800.0,
            h: 600.0,
        });
        let style = StyleContext {
            code_font_height: 10.0,
            ..Default::default()
        };
        // Viewport starting mid-file, one screen above the edited line.
        dv.scroll_y = 1500.0 * 12.0;

        let cache = std::cell::RefCell::new(TokenCache::default());
        build_until_steady(buf_id, &dv, &style, &syntax, &cache);
        assert!(!cache.borrow().pending);

        // One keystroke in the middle of the viewport.
        let edit_line = 1500 + 3;
        type_char(buf_id, edit_line, 3, "z");

        // The single build right after the keystroke: the frame must come
        // back highlighted, not plain.
        let render = build_render_lines(
            buf_id,
            &dv,
            &style,
            "md",
            Some(&syntax),
            None,
            &[],
            Some(&cache),
        );
        assert!(
            !cache.borrow().pending,
            "post-keystroke build must not overrun the frame budget"
        );
        assert!(
            render.iter().any(|r| r.line_number == edit_line),
            "edited line in render output"
        );
        // Real syntax tokens, not the single plain run (and not a fallback
        // single-coloured token): the line contains inline code so the
        // markdown tokenizer emits multiple runs with distinct token types.
        // Colors are not usable as evidence here (SYNTAX_COLORS is
        // unpopulated in tests, so every run falls back to the text color);
        // the cached tokenizer token types are.
        let edited_tokens: Vec<String> = {
            let cache = cache.borrow();
            cache
                .lines
                .get(&edit_line)
                .and_then(|e| e.tokens.as_ref())
                .map(|toks| toks.iter().map(|t| t.token_type.to_string()).collect())
                .unwrap_or_default()
        };
        assert!(
            edited_tokens.len() > 1,
            "edited line must render with real syntax tokens, got {:?}",
            edited_tokens
        );
        let edited_types: std::collections::HashSet<&String> = edited_tokens.iter().collect();
        assert!(
            edited_types.len() > 1,
            "edited line's tokens must carry more than one syntax token type, got {:?}",
            edited_tokens
        );
        buffer::remove_buffer(buf_id);
    }

    #[test]
    fn window_title_tags_read_only_documents_and_the_empty_editor() {
        assert_eq!(
            super::format_window_title("a.rs", "Lite Anvil", false, false),
            "a.rs - Lite Anvil"
        );
        assert_eq!(
            super::format_window_title("a.rs", "Lite Anvil", false, true),
            "a.rs [Read Only] - Lite Anvil"
        );
        assert_eq!(
            super::format_window_title("a.rs", "Lite Anvil", true, true),
            "* a.rs [Read Only] - Lite Anvil"
        );
        assert_eq!(
            super::format_window_title("", "Nano Anvil", false, true),
            "Nano Anvil [Read Only]"
        );
    }
}

// ── Syntax color lookup and render-line builder ─────────────────────────
//
// These were in `main_loop.rs` purely for historical reasons; they are
// methods of (or helpers for) the doc view and belong next to
// `DocView::draw_native`.

thread_local! {
    pub(crate) static SYNTAX_COLORS: std::cell::RefCell<std::collections::HashMap<String, [u8; 4]>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Get syntax color from loaded theme, with fallback.
pub(crate) fn syntax_color(token_type: &str, style: &StyleContext) -> [u8; 4] {
    SYNTAX_COLORS.with(|s| {
        let colors = s.borrow();
        if let Some(c) = colors.get(token_type) {
            return *c;
        }
        // Markdown emphasis token types fall back to keyword2.
        if token_type.starts_with("markdown_") {
            if let Some(c) = colors.get("keyword2") {
                return *c;
            }
        }
        // Fallback: check "normal" key for symbol/operator.
        if let Some(c) = colors.get("normal") {
            if token_type == "symbol" || token_type == "operator" {
                return *c;
            }
        }
        style.text.to_array()
    })
}

/// Classify a word as a syntax token type based on common keywords.
/// Whether `simple_tokenize` has a keyword / comment rule set for `ext`. If
/// it doesn't, callers should render the line as a single plain-text token
/// instead — otherwise the tokenizer's universal quote-matching would dress
/// up every `'` / `"` in a `.txt` or `.gitignore` as a string literal.
pub(crate) fn fallback_tokenize_supports(ext: &str) -> bool {
    matches!(
        ext,
        "rs" | "lua"
            | "py"
            | "js"
            | "ts"
            | "jsx"
            | "tsx"
            | "c"
            | "h"
            | "cpp"
            | "hpp"
            | "cc"
            | "toml"
            | "sh"
            | "yml"
            | "yaml"
            | "gos"
    )
}

pub(crate) fn classify_word(word: &str, ext: &str) -> &'static str {
    match ext {
        "rs" => match word {
            "fn" | "let" | "mut" | "pub" | "use" | "mod" | "struct" | "enum" | "impl" | "trait"
            | "for" | "while" | "loop" | "if" | "else" | "match" | "return" | "break"
            | "continue" | "where" | "type" | "const" | "static" | "ref" | "self" | "Self"
            | "super" | "crate" | "as" | "in" | "move" | "async" | "await" | "unsafe"
            | "extern" | "dyn" | "true" | "false" => "keyword",
            "bool" | "u8" | "u16" | "u32" | "u64" | "u128" | "usize" | "i8" | "i16" | "i32"
            | "i64" | "i128" | "isize" | "f32" | "f64" | "str" | "String" | "Option" | "Result"
            | "Vec" | "Box" | "Arc" | "Mutex" | "HashMap" | "Ok" | "Err" | "Some" | "None" => {
                "keyword2"
            }
            _ => "normal",
        },
        "gos" => match word {
            "fn" | "let" | "mut" | "pub" | "use" | "mod" | "struct" | "enum" | "impl" | "trait"
            | "for" | "while" | "loop" | "if" | "else" | "match" | "return" | "break"
            | "continue" | "where" | "type" | "const" | "static" | "ref" | "self" | "Self"
            | "super" | "crate" | "as" | "in" | "async" | "await" | "unsafe" | "extern" | "dyn"
            | "true" | "false" | "go" | "defer" | "select" | "yield" => "keyword",
            "bool" | "u8" | "u16" | "u32" | "u64" | "u128" | "usize" | "i8" | "i16" | "i32"
            | "i64" | "i128" | "isize" | "f32" | "f64" | "str" | "String" | "Option" | "Result"
            | "Vec" | "Box" | "Arc" | "Mutex" | "HashMap" | "HashSet" | "BTreeMap" | "BTreeSet"
            | "Array" | "Sender" | "Receiver" | "Ok" | "Err" | "Some" | "None" => "keyword2",
            _ => "normal",
        },
        "lua" => match word {
            "local" | "function" | "end" | "if" | "then" | "else" | "elseif" | "for" | "while"
            | "do" | "repeat" | "until" | "return" | "break" | "in" | "and" | "or" | "not"
            | "true" | "false" | "nil" => "keyword",
            _ => "normal",
        },
        "py" => match word {
            "def" | "class" | "if" | "elif" | "else" | "for" | "while" | "return" | "import"
            | "from" | "as" | "try" | "except" | "finally" | "with" | "yield" | "lambda"
            | "and" | "or" | "not" | "in" | "is" | "True" | "False" | "None" | "pass" | "break"
            | "continue" | "raise" | "global" | "nonlocal" | "async" | "await" => "keyword",
            _ => "normal",
        },
        "js" | "ts" | "jsx" | "tsx" => match word {
            "function" | "var" | "let" | "const" | "if" | "else" | "for" | "while" | "do"
            | "switch" | "case" | "break" | "continue" | "return" | "new" | "delete" | "typeof"
            | "instanceof" | "class" | "extends" | "import" | "export" | "default" | "from"
            | "try" | "catch" | "finally" | "throw" | "async" | "await" | "yield" | "true"
            | "false" | "null" | "undefined" | "this" | "super" => "keyword",
            _ => "normal",
        },
        "c" | "h" | "cpp" | "hpp" | "cc" => match word {
            "if" | "else" | "for" | "while" | "do" | "switch" | "case" | "break" | "continue"
            | "return" | "struct" | "enum" | "union" | "typedef" | "static" | "const"
            | "extern" | "void" | "int" | "char" | "float" | "double" | "long" | "short"
            | "unsigned" | "signed" | "sizeof" | "NULL" | "true" | "false" | "class" | "public"
            | "private" | "protected" | "virtual" | "override" | "template" | "typename"
            | "namespace" | "using" | "new" | "delete" | "throw" | "try" | "catch" | "#include"
            | "#define" => "keyword",
            _ => "normal",
        },
        "toml" => match word {
            "true" | "false" => "keyword",
            _ => "normal",
        },
        _ => "normal",
    }
}

/// Tokenize a line into colored tokens using simple keyword + string/comment detection.
pub(crate) fn simple_tokenize(line: &str, ext: &str, style: &StyleContext) -> Vec<RenderToken> {
    let mut tokens = Vec::new();
    let mut chars = line.chars().peekable();
    let mut current = String::new();
    let mut in_string: Option<char> = None;
    let mut in_line_comment = false;

    while let Some(&ch) = chars.peek() {
        if in_line_comment {
            current.push(ch);
            chars.next();
            continue;
        }

        if let Some(quote) = in_string {
            current.push(ch);
            chars.next();
            if ch == quote {
                tokens.push(RenderToken {
                    text: current.clone(),
                    color: syntax_color("string", style),
                    is_inlay: false,
                });
                current.clear();
                in_string = None;
            }
            continue;
        }

        // Check for line comments.
        if ch == '/' {
            let mut peek = chars.clone();
            peek.next();
            if peek.peek() == Some(&'/') {
                if !current.is_empty() {
                    let tt = classify_word(&current, ext);
                    tokens.push(RenderToken {
                        text: current.clone(),
                        color: syntax_color(tt, style),
                        is_inlay: false,
                    });
                    current.clear();
                }
                in_line_comment = true;
                current.push(ch);
                chars.next();
                continue;
            }
        }
        if ch == '#'
            && (ext == "py" || ext == "toml" || ext == "sh" || ext == "yml" || ext == "yaml")
        {
            if !current.is_empty() {
                let tt = classify_word(&current, ext);
                tokens.push(RenderToken {
                    text: current.clone(),
                    color: syntax_color(tt, style),
                    is_inlay: false,
                });
                current.clear();
            }
            in_line_comment = true;
            current.push(ch);
            chars.next();
            continue;
        }
        if ch == '-' && ext == "lua" {
            let mut peek = chars.clone();
            peek.next();
            if peek.peek() == Some(&'-') {
                if !current.is_empty() {
                    let tt = classify_word(&current, ext);
                    tokens.push(RenderToken {
                        text: current.clone(),
                        color: syntax_color(tt, style),
                        is_inlay: false,
                    });
                    current.clear();
                }
                in_line_comment = true;
                current.push(ch);
                chars.next();
                continue;
            }
        }

        // Strings.
        if ch == '"' || ch == '\'' {
            if !current.is_empty() {
                let tt = classify_word(&current, ext);
                tokens.push(RenderToken {
                    text: current.clone(),
                    color: syntax_color(tt, style),
                    is_inlay: false,
                });
                current.clear();
            }
            in_string = Some(ch);
            current.push(ch);
            chars.next();
            continue;
        }

        // Numbers.
        if ch.is_ascii_digit() && current.is_empty() {
            let mut num = String::new();
            while let Some(&c) = chars.peek() {
                if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == 'x' || c == 'b' {
                    num.push(c);
                    chars.next();
                } else {
                    break;
                }
            }
            tokens.push(RenderToken {
                text: num,
                color: syntax_color("number", style),
                is_inlay: false,
            });
            continue;
        }

        // Word boundary.
        if ch.is_alphanumeric() || ch == '_' {
            current.push(ch);
            chars.next();
        } else {
            if !current.is_empty() {
                let tt = classify_word(&current, ext);
                tokens.push(RenderToken {
                    text: current.clone(),
                    color: syntax_color(tt, style),
                    is_inlay: false,
                });
                current.clear();
            }
            tokens.push(RenderToken {
                text: ch.to_string(),
                color: syntax_color("symbol", style),
                is_inlay: false,
            });
            chars.next();
        }
    }

    // Flush remaining.
    if !current.is_empty() {
        let color = if in_line_comment {
            syntax_color("comment", style)
        } else if in_string.is_some() {
            syntax_color("string", style)
        } else {
            let tt = classify_word(&current, ext);
            syntax_color(tt, style)
        };
        tokens.push(RenderToken {
            text: current,
            color,
            is_inlay: false,
        });
    }

    tokens
}

#[cfg(feature = "sdl")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn click_to_doc_pos(
    dv: &DocView,
    buf_id: u64,
    cached: &[RenderLine],
    x: f64,
    y: f64,
    text_x_start: f64,
    line_h: f64,
    style: &StyleContext,
    draw_ctx: &mut crate::editor::draw_context::NativeDrawContext,
) -> (usize, usize) {
    let rect = dv.rect();
    // Clicked visual row relative to the first rendered row.
    let first_logical = cached.first().map(|l| l.line_number as f64).unwrap_or(1.0);
    let first_row_y = rect.y + (first_logical - 1.0) * line_h - dv.scroll_y;
    let row_f = (y - first_row_y) / line_h;
    let clicked_idx = if row_f < 0.0 {
        0
    } else {
        row_f.floor() as usize
    };

    // Resolve the logical line + wrap offset from the cached render lines.
    if let Some(line) = cached.get(clicked_idx) {
        let line_idx = line.line_number;
        let wrap_offset = line.wrap_start_col;
        let col_within_row = if x > text_x_start {
            // Walk tokens: inlay tokens take pixel space but no buffer
            // columns, so a click that lands on an inlay snaps to the
            // anchor column (cursor sits before the overlay) and a click
            // past the inlay continues counting buffer chars on the other
            // side. This keeps cursor placement aligned with real text
            // even when type-hint overlays are visible.
            let mut col = 0usize;
            let mut row_w = 0.0f32;
            let mut tab_w = None;
            let mut buf = [0u8; 4];
            'walk: for tok in &line.tokens {
                if tok.is_inlay {
                    for ch in tok.text.chars() {
                        row_w += char_pixel_advance(
                            draw_ctx,
                            style.code_font,
                            &mut tab_w,
                            row_w,
                            ch,
                            &mut buf,
                        );
                    }
                    if x < text_x_start + row_w as f64 {
                        break 'walk;
                    }
                    continue;
                }
                for ch in tok.text.chars() {
                    let advance = char_pixel_advance(
                        draw_ctx,
                        style.code_font,
                        &mut tab_w,
                        row_w,
                        ch,
                        &mut buf,
                    );
                    if text_x_start + (row_w + advance / 2.0) as f64 > x {
                        break 'walk;
                    }
                    row_w += advance;
                    col += 1;
                }
            }
            col
        } else {
            0
        };
        return (line_idx, wrap_offset + col_within_row + 1);
    }

    // Cache miss: fall back to the naive mapping (no wrap) so clicks below
    // the rendered area still land somewhere sensible.
    let click_line = ((y - rect.y + dv.scroll_y) / line_h).floor() as usize + 1;
    let click_col = if x > text_x_start {
        buffer::with_buffer(buf_id, |b| {
            let line_idx = click_line.min(b.lines.len()).max(1);
            let text = b.lines[line_idx - 1].trim_end_matches('\n');
            let mut col = 1usize;
            let mut row_w = 0.0f32;
            let mut tab_w = None;
            let mut buf = [0u8; 4];
            for ch in text.chars() {
                let advance =
                    char_pixel_advance(draw_ctx, style.code_font, &mut tab_w, row_w, ch, &mut buf);
                if text_x_start + (row_w + advance / 2.0) as f64 > x {
                    break;
                }
                row_w += advance;
                col += 1;
            }
            Ok(col)
        })
        .unwrap_or(1)
    } else {
        1
    };
    (click_line, click_col)
}

/// Token-cache line-count cap and the viewport margin kept when evicting. Once
/// the cache exceeds the cap, lines outside the viewport plus this margin are
/// dropped so a long scrolling session cannot retain the whole file's tokens.
const TOKEN_CACHE_MAX_LINES: usize = 6000;
const TOKEN_CACHE_MARGIN: usize = 1000;
/// Sparse lexical state checkpoints keep deep-view reconstruction bounded
/// without retaining a heap-backed token record for every source line.
const TOKEN_CHECKPOINT_INTERVAL: usize = 128;
/// Maximum syntax work performed by one render-line build. Cold/deep walks
/// yield after this budget and continue on the next frame while plain text is
/// displayed immediately.
const TOKENIZE_FRAME_BUDGET: std::time::Duration = std::time::Duration::from_millis(4);

/// Select the lexical state from which to walk to `target`. When a viewport
/// moves backwards past the current frontier, make its nearest checkpoint the
/// new frontier before returning it. Otherwise a time-budgeted walk would
/// restart at that checkpoint on every frame and could leave the viewport
/// permanently unhighlighted.
fn syntax_resume_start(
    cache: &mut crate::editor::open_doc::TokenCache,
    target: usize,
) -> (usize, Vec<u8>) {
    if cache.frontier_line <= target {
        return (cache.frontier_line, cache.frontier_state.clone());
    }

    let (line, state) = cache
        .checkpoints
        .range(..=target)
        .next_back()
        .map(|(&line, state)| (line, state.clone()))
        .unwrap_or((0, Vec::new()));
    cache.frontier_line = line;
    cache.frontier_state = state.clone();
    (line, state)
}

/// Build render lines from buffer for the visible range, with syntax highlighting.
#[cfg(feature = "sdl")]
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_render_lines(
    buf_id: u64,
    dv: &DocView,
    style: &StyleContext,
    file_ext: &str,
    compiled: Option<&CompiledSyntax>,
    wrap_width: Option<f64>,
    inlay_hints: &[InlayHint],
    token_cache: Option<&std::cell::RefCell<crate::editor::open_doc::TokenCache>>,
) -> Vec<RenderLine> {
    let _perf = crate::editor::perf::span("build_render_lines");
    // A line above this size renders as plain text however small the file is:
    // one minified or generated line would otherwise consume an entire input
    // frame inside a single regex call, which the frame budget cannot preempt.
    let max_line_bytes = crate::editor::open_doc::syntax_line_limit_bytes();
    let line_h = style.code_font_height * 1.2;
    let visible_lines = ((dv.rect().h / line_h).ceil() as usize).max(1);
    let hint_color = SYNTAX_COLORS.with(|s| {
        s.borrow()
            .get("comment")
            .copied()
            .unwrap_or(style.dim.to_array())
    });

    buffer::with_buffer(buf_id, |b| {
        let first = ((dv.scroll_y / line_h).floor() as usize) + 1;
        let last = (first + visible_lines + 1).min(b.lines.len());
        let mut render = Vec::new();
        let mut i = first;
        // Precompute a flat set of folded line numbers so the per-line check
        // below is O(1) instead of O(folds) per line.
        let folded_lines: std::collections::HashSet<usize> =
            dv.folds.iter().flat_map(|&(fs, fe)| fs + 1..=fe).collect();
        // Synchronize cache identity by comparing compact per-line hashes. This
        // detects insertions, deletions, and edits without trusting every edit
        // command to maintain a dirty watermark. Cached line entries are NOT
        // dropped at the dirty line: every use of an entry is validated lazily
        // against the line's content hash and the tokenizer state entering it,
        // and tokenization is deterministic over `(content, start_state)`, so
        // a validating entry is correct regardless of edit history. Dropping
        // them wholesale forced the walk to re-tokenize from the previous
        // checkpoint on every keystroke, overrunning the frame budget.
        if let Some(cache_cell) = token_cache {
            let mut cache = cache_cell.borrow_mut();
            if cache.change_id != b.change_id {
                let declared_dirty = (b.syntax_dirty_change_id == b.change_id)
                    .then_some(b.syntax_dirty_from.saturating_sub(1));
                let mut replacement_hashes = None;
                let first_diff = if declared_dirty.is_some() {
                    declared_dirty
                } else {
                    let hashes: Vec<u64> = b
                        .lines
                        .iter()
                        .map(|line| crate::editor::open_doc::line_hash(line))
                        .collect();
                    let shared = cache.content_hashes.len().min(hashes.len());
                    let diff = (0..shared)
                        .find(|&idx| cache.content_hashes[idx] != hashes[idx])
                        .or_else(|| (cache.content_hashes.len() != hashes.len()).then_some(shared));
                    replacement_hashes = Some(hashes);
                    diff
                };
                if let Some(dirty_idx) = first_diff {
                    let dirty_line = dirty_idx + 1;
                    cache.checkpoints.retain(|&line, _| line < dirty_line);
                    if cache.frontier_line >= dirty_line {
                        let reset = cache
                            .checkpoints
                            .range(..dirty_line)
                            .next_back()
                            .map(|(&line, state)| (line, state.clone()))
                            .unwrap_or((0, Vec::new()));
                        cache.frontier_line = reset.0;
                        cache.frontier_state = reset.1;
                    }
                }
                if let Some(hashes) = replacement_hashes {
                    cache.content_hashes = hashes;
                }
                cache.change_id = b.change_id;
            }
            cache.pending = false;
            cache.syntax_limited = false;
        }

        // Reconstruct the state entering the viewport from the nearest sparse
        // checkpoint. A cold jump advances for at most four milliseconds in
        // this frame. If it cannot reach the viewport, visible text is emitted
        // without syntax and the next frame resumes from `frontier_state`.
        let mut state: Vec<u8> = Vec::new();
        let syntax_started = std::time::Instant::now();
        let mut prefix_ready = true;
        if let Some(syntax) = compiled {
            let target = first.saturating_sub(1).min(b.lines.len());
            let mut start_line = 0usize;
            if let Some(cache_cell) = token_cache {
                let (line, resume_state) =
                    syntax_resume_start(&mut cache_cell.borrow_mut(), target);
                start_line = line;
                state = resume_state;
            }
            for ln in start_line + 1..=target {
                if token_cache.is_some()
                    && ln > start_line + 1
                    && syntax_started.elapsed() >= TOKENIZE_FRAME_BUDGET
                {
                    prefix_ready = false;
                    if let Some(cache_cell) = token_cache {
                        cache_cell.borrow_mut().pending = true;
                    }
                    break;
                }
                let raw = b.lines.get(ln - 1).map(String::as_str).unwrap_or("");
                // Prefer a cached entry over re-tokenizing: an entry whose
                // content hash and entering state both match is exact, so the
                // walk chains its end-state and skips the regex work. This is
                // what keeps a keystroke cheap — the walk only tokenizes
                // lines whose content or entering state actually changed.
                let mut adopted = false;
                if let Some(cache_cell) = token_cache {
                    let mut cache = cache_cell.borrow_mut();
                    if let Some(entry) = cache.lines.get_mut(&ln) {
                        if relex::entry_validates(
                            entry,
                            crate::editor::open_doc::line_hash(raw),
                            &state,
                        ) {
                            state.clone_from(&entry.end_state);
                            entry.change_id = b.change_id;
                            adopted = true;
                        }
                    }
                    if !adopted && raw.len() <= max_line_bytes {
                        // Record the line's end-state (no tokens — it is
                        // outside the viewport) so later walks can
                        // chain-skip past it too.
                        let start_state = state.clone();
                        let (_, end) = tokenizer::tokenize_line_with_state(syntax, raw, &state);
                        state = end;
                        cache.lines.insert(
                            ln,
                            crate::editor::open_doc::CachedLine {
                                change_id: b.change_id,
                                content_hash: crate::editor::open_doc::line_hash(raw),
                                start_state,
                                tokens: None,
                                end_state: state.clone(),
                            },
                        );
                    }
                } else if raw.len() <= max_line_bytes {
                    let (_, end) = tokenizer::tokenize_line_with_state(syntax, raw, &state);
                    state = end;
                }
                if let Some(cache_cell) = token_cache {
                    let mut cache = cache_cell.borrow_mut();
                    if ln % TOKEN_CHECKPOINT_INTERVAL == 0 {
                        cache.checkpoints.insert(ln, state.clone());
                    }
                    if ln == cache.frontier_line + 1 {
                        cache.frontier_line = ln;
                        cache.frontier_state.clone_from(&state);
                    }
                }
            }
        }
        while i <= last && i <= b.lines.len() {
            let raw_line = &b.lines[i - 1];
            let text = raw_line.trim_end_matches('\n');
            let mut syntax_tokens: Option<std::sync::Arc<Vec<tokenizer::Token>>> = None;
            if prefix_ready && let Some(syntax) = compiled {
                if let Some(cache_cell) = token_cache {
                    let cached = {
                        let mut cache = cache_cell.borrow_mut();
                        cache.lines.get_mut(&i).and_then(|entry| {
                            let valid = relex::entry_validates(
                                entry,
                                crate::editor::open_doc::line_hash(raw_line),
                                &state,
                            );
                            if valid {
                                entry.change_id = b.change_id;
                                state.clone_from(&entry.end_state);
                                entry.tokens.clone()
                            } else {
                                None
                            }
                        })
                    };
                    if let Some(cached) = cached {
                        syntax_tokens = Some(cached);
                    } else if raw_line.len() <= max_line_bytes
                        && syntax_started.elapsed() < TOKENIZE_FRAME_BUDGET
                    {
                        let start_state = state.clone();
                        let (computed, end) =
                            tokenizer::tokenize_line_with_state(syntax, raw_line, &state);
                        let arc = std::sync::Arc::new(computed);
                        state = end.clone();
                        let mut cache = cache_cell.borrow_mut();
                        cache.lines.insert(
                            i,
                            crate::editor::open_doc::CachedLine {
                                change_id: b.change_id,
                                content_hash: crate::editor::open_doc::line_hash(raw_line),
                                start_state,
                                tokens: Some(std::sync::Arc::clone(&arc)),
                                end_state: end,
                            },
                        );
                        if i % TOKEN_CHECKPOINT_INTERVAL == 0 {
                            cache.checkpoints.insert(i, state.clone());
                        }
                        if i == cache.frontier_line + 1 {
                            cache.frontier_line = i;
                            cache.frontier_state.clone_from(&state);
                        }
                        syntax_tokens = Some(arc);
                    } else if raw_line.len() <= max_line_bytes {
                        cache_cell.borrow_mut().pending = true;
                    } else {
                        cache_cell.borrow_mut().syntax_limited = true;
                    }
                } else if raw_line.len() <= max_line_bytes {
                    let (computed, end) =
                        tokenizer::tokenize_line_with_state(syntax, raw_line, &state);
                    state = end;
                    syntax_tokens = Some(std::sync::Arc::new(computed));
                }
            }

            // Folded lines still participate in lexical state propagation, but
            // do not produce a visual row.
            if folded_lines.contains(&i) {
                i += 1;
                continue;
            }

            let mut tokens: Vec<RenderToken> = if let Some(toks_arc) = syntax_tokens {
                toks_arc
                    .iter()
                    .map(|t| {
                        let trimmed = t.text.trim_end_matches('\n').to_string();
                        // Rust attributes (#[...]) should render as normal/white, not keyword blue.
                        let tt = if t.token_type.as_ref() == "keyword" && trimmed.starts_with("#[")
                        {
                            "attribute"
                        } else {
                            t.token_type.as_ref()
                        };
                        RenderToken {
                            text: trimmed,
                            color: syntax_color(tt, style),
                            is_inlay: false,
                        }
                    })
                    .collect()
            } else if fallback_tokenize_supports(file_ext) {
                simple_tokenize(text, file_ext, style)
            } else {
                // No compiled syntax and no fallback keyword set for this
                // extension — render the line as a single plain-coloured run.
                // Previously `simple_tokenize` ran unconditionally and its
                // quote-matching tinted every `'` / `"` in plain-text and
                // dotfiles (e.g. `.gitignore`, `.txt`) as string literals.
                vec![RenderToken {
                    text: text.to_string(),
                    color: style.text.to_array(),
                    is_inlay: false,
                }]
            };

            // Inject inlay hints inline between tokens.
            // Hints use byte_col (0-based byte offset in the line text).
            // Split tokens at each inlay-hint byte position.
            let mut line_hints: Vec<(usize, &str)> = inlay_hints
                .iter()
                .filter(|h| h.line == i - 1)
                .map(|h| {
                    // Convert 0-based char col to 1-based byte col (matching legacy).
                    let byte_col = text
                        .char_indices()
                        .nth(h.col)
                        .map(|(bi, _)| bi + 1)
                        .unwrap_or(text.len() + 1);
                    (byte_col, h.label.as_str())
                })
                .collect();
            line_hints.sort_by_key(|h| h.0);

            if !line_hints.is_empty() {
                let mut new_tokens = Vec::new();
                let mut byte_col = 1usize; // 1-based
                let mut hint_idx = 0;
                for tok in &tokens {
                    let tok_bytes = tok.text.len();
                    let token_end = byte_col + tok_bytes;
                    if hint_idx < line_hints.len() && line_hints[hint_idx].0 < token_end {
                        let mut remaining = tok.text.as_str();
                        let mut cur_col = byte_col;
                        while hint_idx < line_hints.len() && line_hints[hint_idx].0 < token_end {
                            let (hcol, display) = line_hints[hint_idx];
                            if hcol > cur_col && !remaining.is_empty() {
                                let split_at = (hcol - cur_col).min(remaining.len());
                                let (before, after) = remaining.split_at(split_at);
                                new_tokens.push(RenderToken {
                                    text: before.to_string(),
                                    color: tok.color,
                                    is_inlay: false,
                                });
                                cur_col += split_at;
                                remaining = after;
                            }
                            new_tokens.push(RenderToken {
                                text: display.to_string(),
                                color: hint_color,
                                is_inlay: true,
                            });
                            hint_idx += 1;
                        }
                        if !remaining.is_empty() {
                            new_tokens.push(RenderToken {
                                text: remaining.to_string(),
                                color: tok.color,
                                is_inlay: false,
                            });
                        }
                    } else {
                        new_tokens.push(tok.clone());
                    }
                    byte_col = token_end;
                }
                while hint_idx < line_hints.len() {
                    new_tokens.push(RenderToken {
                        text: line_hints[hint_idx].1.to_string(),
                        color: hint_color,
                        is_inlay: true,
                    });
                    hint_idx += 1;
                }
                tokens = new_tokens;
            }

            // If wrapping enabled, split tokens across multiple render lines.
            if let Some(max_w) = wrap_width {
                // Use the measured monospace char width when we have one
                // (populated each frame from the draw context), falling back
                // to a height-based estimate only before the first render.
                let char_w = if dv.code_char_w > 0.0 {
                    dv.code_char_w
                } else {
                    style.code_font_height * 0.6
                };
                let max_chars = (max_w / char_w).floor() as usize;
                if max_chars > 0 && text.chars().count() > max_chars {
                    // Word-aware wrap: prefer breaking at whitespace when a
                    // space is available within the current segment, and
                    // fall back to a hard cut at max_chars otherwise. Each
                    // emitted row shares the logical line_number so cursor
                    // and click math can locate the line; `wrap_start_col`
                    // records the 0-based char offset of the row's first
                    // char in the full line, so `full_col = wrap_start_col
                    // + col_within_row`. Original tokens are sliced at the
                    // wrap boundaries so syntax colors survive the wrap
                    // (otherwise highlighted constructs like markdown image
                    // links collapse to the default text color).
                    let token_chars: Vec<Vec<char>> =
                        tokens.iter().map(|t| t.text.chars().collect()).collect();
                    let total: usize = token_chars.iter().map(|c| c.len()).sum();
                    // Cumulative char offset at the start of each token; last
                    // entry is `total` and acts as a sentinel.
                    let mut token_offsets: Vec<usize> = Vec::with_capacity(tokens.len() + 1);
                    token_offsets.push(0);
                    for cs in &token_chars {
                        token_offsets.push(token_offsets.last().unwrap() + cs.len());
                    }

                    // Flat char view for wrap-break search.
                    let chars: Vec<char> =
                        token_chars.iter().flat_map(|c| c.iter().copied()).collect();
                    let mut offset = 0;
                    while offset < total {
                        let hard_end = (offset + max_chars).min(total);
                        let mut end = hard_end;
                        if hard_end < total {
                            let mut j = hard_end;
                            while j > offset + 1 {
                                j -= 1;
                                if chars[j - 1].is_whitespace() {
                                    end = j;
                                    break;
                                }
                            }
                        }
                        // Slice each original token that overlaps [offset,
                        // end) into the row's token list, preserving colors.
                        let mut row_tokens: Vec<RenderToken> = Vec::with_capacity(tokens.len());
                        for (tidx, tok) in tokens.iter().enumerate() {
                            let tok_start = token_offsets[tidx];
                            let tok_end = token_offsets[tidx + 1];
                            if tok_end <= offset || tok_start >= end {
                                continue;
                            }
                            let clip_start = offset.max(tok_start);
                            let clip_end = end.min(tok_end);
                            let local_start = clip_start - tok_start;
                            let local_end = clip_end - tok_start;
                            let chunk: String =
                                token_chars[tidx][local_start..local_end].iter().collect();
                            if !chunk.is_empty() {
                                row_tokens.push(RenderToken {
                                    text: chunk,
                                    color: tok.color,
                                    is_inlay: tok.is_inlay,
                                });
                            }
                        }
                        render.push(RenderLine {
                            line_number: i,
                            wrap_start_col: offset,
                            tokens: row_tokens,
                        });
                        offset = end;
                    }
                } else {
                    render.push(RenderLine {
                        line_number: i,
                        wrap_start_col: 0,
                        tokens,
                    });
                }
            } else {
                render.push(RenderLine {
                    line_number: i,
                    wrap_start_col: 0,
                    tokens,
                });
            }
            i += 1;
        }
        // Bound token-heavy line entries to the viewport plus a margin. Sparse
        // checkpoints and compact content hashes retain enough information to
        // reconstruct state, so entries can be removed rather than leaving an
        // unbounded per-line skeleton behind.
        if let Some(cache_cell) = token_cache {
            let mut cache = cache_cell.borrow_mut();
            if cache.lines.len() > TOKEN_CACHE_MAX_LINES {
                let lo = first.saturating_sub(TOKEN_CACHE_MARGIN);
                let hi = last + TOKEN_CACHE_MARGIN;
                cache.lines.retain(|&line, _| line >= lo && line <= hi);
            }
        }
        Ok(render)
    })
    .unwrap_or_default()
}

/// Draw the breadcrumb strip above the document area. When the path is
/// wider than `bar_w`, leading segments are dropped one at a time and
/// replaced with `… > `; the filename (the last segment) is always kept
/// and left-ellipsis-truncated if it overflows on its own.
#[cfg(feature = "sdl")]
pub(crate) fn draw_breadcrumb(
    ctx: &mut crate::editor::draw_context::NativeDrawContext,
    path: &str,
    bar_x: f64,
    bar_y: f64,
    bar_w: f64,
    bar_h: f64,
    style: &StyleContext,
) {
    use crate::editor::view::DrawContext as _;

    ctx.draw_rect(bar_x, bar_y, bar_w, bar_h, style.background3.to_array());

    let segments: Vec<&str> = path.split(['/', '\\']).filter(|s| !s.is_empty()).collect();
    if segments.is_empty() {
        return;
    }

    let bx_start = bar_x + style.padding_x;
    let by = bar_y + style.padding_y * 0.25;
    let available = (bar_w - style.padding_x * 2.0).max(0.0);
    let arrow = " > ";
    let arrow_w = ctx.font_width(style.font, arrow);
    let ellipsis_prefix = "… > ";
    let ellipsis_prefix_w = ctx.font_width(style.font, ellipsis_prefix);

    // Start with the last segment (possibly shrunk) and prepend ancestors
    // while they fit.
    let last = *segments.last().unwrap();
    let last_w = ctx.font_width(style.font, last);
    let (mut displayed, mut truncated_first) = if last_w <= available {
        (vec![last.to_string()], false)
    } else {
        (
            vec![crate::editor::cmdview::truncate_left_to_width(
                last, available, style.font, ctx,
            )],
            false,
        )
    };
    let mut used_w = ctx.font_width(style.font, &displayed[0]);
    let mut first_kept_idx = segments.len() - 1;
    for i in (0..segments.len() - 1).rev() {
        let seg = segments[i];
        let seg_w = ctx.font_width(style.font, seg);
        let budget = available - used_w - arrow_w - if i == 0 { 0.0 } else { ellipsis_prefix_w };
        if seg_w > budget {
            truncated_first = true;
            break;
        }
        used_w += seg_w + arrow_w;
        first_kept_idx = i;
        displayed.insert(0, seg.to_string());
    }

    let mut bx = bx_start;
    if truncated_first && first_kept_idx > 0 {
        ctx.draw_text(style.font, ellipsis_prefix, bx, by, style.dim.to_array());
        bx += ellipsis_prefix_w;
    }
    for (i, seg) in displayed.iter().enumerate() {
        let is_last = i == displayed.len() - 1;
        let color = if is_last {
            style.text.to_array()
        } else {
            style.dim.to_array()
        };
        ctx.draw_text(style.font, seg, bx, by, color);
        bx += ctx.font_width(style.font, seg);
        if !is_last {
            ctx.draw_text(style.font, arrow, bx, by, style.dim.to_array());
            bx += arrow_w;
        }
    }
}

/// Format the window title from the active document's `name`. Empty name
/// collapses to just `app_name`; anything else becomes `"name - app_name"`.
/// A dirty (unsaved) document gets a leading `*` marker and a read-only one a
/// `[Read Only]` tag, so the OS window title and taskbar surface both states
/// even while focus mode hides the status bar.
pub(crate) fn format_window_title(
    doc_name: &str,
    app_name: &str,
    dirty: bool,
    read_only: bool,
) -> String {
    let tag = if read_only { " [Read Only]" } else { "" };
    if doc_name.is_empty() {
        format!("{app_name}{tag}")
    } else if dirty {
        format!("* {doc_name}{tag} - {app_name}")
    } else {
        format!("{doc_name}{tag} - {app_name}")
    }
}
