//! UI: editor rendering.
//!
//! Paints the slice of the document the tab's viewport points at, and puts the
//! terminal's own cursor where the document's cursor is. Read-only over `&App`
//! like the rest of `ui/`: the scrolling that makes the cursor visible has
//! already happened in `execute_command`.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Frame;

use crate::app::focus::FocusTarget;
use crate::app::{App, EditorView, TextView};
use crate::editor::coords::{self, VisualCol};
use crate::editor::search::Match;
use crate::editor::selection::Selection;
use crate::editor::viewport::{gutter_width, VisibleRow};
use crate::editor::wrap;
use crate::syntax::highlighter::{self, StyleKind, Token};
use crate::ui::scrollbar;
use crate::ui::theme::Theme;

/// How the document is laid out in `area`: the rows it shows, and where a line
/// breaks when wrapping is on.
///
/// Taken from the rect being drawn rather than from `App::editor_view`, which
/// is the *last* frame's geometry: the renderer and the mouse both go through
/// here, so what is drawn and what a click resolves to cannot disagree about
/// the pane they are in.
pub fn pane_layout(app: &App, area: Rect, line_count: usize) -> wrap::Layout {
    TextView {
        view: EditorView {
            width: area.width,
            height: area.height,
        },
        wrap: app.settings.word_wrap,
    }
    .layout(line_count)
}

pub fn render(frame: &mut Frame, app: &App, area: Rect, theme: &Theme) {
    let Some(tab) = app.active() else {
        let empty = Paragraph::new(Line::from(Span::styled(
            "  No file open",
            Style::new().fg(theme.dim),
        )));
        frame.render_widget(empty, area);
        return;
    };

    let document = &tab.document;
    let tab_width = document.tab_width();
    let gutter = gutter_width(document.line_count());
    let text_width = (area.width as usize).saturating_sub(gutter);
    let layout = pane_layout(app, area, document.line_count());
    let left = tab.viewport.left_col;

    let selection = document.selection();
    // The gutter marks the line the caret is on: the caret itself is one cell
    // wide and easy to lose in a full pane, and the number is where the eye
    // goes to answer "where am I".
    let cursor_line = document.cursor().line;
    let hits = app.search.open.then_some(app.search.matches.as_slice());
    let mut columns = Vec::new();
    let rows = tab.viewport.visible(document, layout);
    // The ground under the caret's line is marked too, the way the table marks
    // the record the cursor is in (SPEC §65, ADR-067).
    let cursor_rows = rows_of(&rows, cursor_line);
    let lines: Vec<Line> = rows
        .iter()
        .map(|visible| {
            let text = document.line(visible.line);
            // Only the first row of a line is numbered: a continuation row is
            // the same line, and a gutter that repeated the number would say
            // the file has more lines in it than it does.
            let mut spans = vec![if visible.is_first() {
                let style = if visible.line == cursor_line {
                    Style::new()
                        .fg(theme.foreground)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::new().fg(theme.line_number)
                };
                Span::styled(
                    format!("{:>width$}  ", visible.line + 1, width = gutter - 2),
                    style,
                )
            } else {
                Span::raw(" ".repeat(gutter))
            }];
            match_columns(hits, visible.line, &text, tab_width, &mut columns);
            spans.extend(visible_spans(
                &text,
                VisualCol(visible.row.start_col.0 + left.0),
                row_width(&text, visible.row, layout, text_width),
                tab_width,
                selected_columns(selection, visible.line, &text, tab_width),
                &columns,
                theme,
                tab.highlights.tokens(visible.line),
            ));
            Line::from(spans)
        })
        .collect();
    // Painted before the text and not into it: the ground has to reach the
    // gutter and the empty cells past the end of the line, which the spans of
    // a row do not cover. The spans set a foreground and — for a selection or
    // a search hit — a background of their own, and a style with no background
    // leaves whatever is underneath it, so the text lands on this rather than
    // wiping it.
    if let (Some(style), Some((first, last))) = (theme.current_line, cursor_rows) {
        let top = area.y + first as u16;
        let height = (last - first + 1) as u16;
        frame.render_widget(
            Block::new().style(style),
            Rect::new(area.x, top, area.width, height.min(area.height)),
        );
    }
    frame.render_widget(Paragraph::new(lines), area);

    // The terminal's real cursor is the caret: it blinks the way the user's
    // terminal is configured to blink, and screen readers follow it. It is only
    // shown while the editor has focus, so the focused pane is unambiguous.
    if app.focus != FocusTarget::Editor {
        return;
    }
    if let Some((x, y)) = cursor_cell(app, area) {
        frame.set_cursor_position((x, y));
    }
}

/// The screen cell the caret is drawn in, or `None` when it is scrolled out of
/// the pane.
///
/// The one answer to "where on screen is the caret": the terminal cursor is
/// put here, and the selection bar is anchored to it (ADR-088).
pub fn cursor_cell(app: &App, area: Rect) -> Option<(u16, u16)> {
    let tab = app.active()?;
    let document = &tab.document;
    let tab_width = document.tab_width();
    let gutter = gutter_width(document.line_count());
    let text_width = (area.width as usize).saturating_sub(gutter);
    let layout = pane_layout(app, area, document.line_count());
    let left = tab.viewport.left_col;
    let rows = tab.viewport.visible(document, layout);
    let cursor = document.cursor();
    let col = document.cursor_visual_col();
    let index = layout
        .row_at_col(&document.line(cursor.line), tab_width, col)
        .0;
    let screen_row = rows
        .iter()
        .position(|row| row.line == cursor.line && row.index == index)?;
    let cell = col
        .0
        .checked_sub(rows[screen_row].row.start_col.0 + left.0)?;
    // A wrapped row that is full to the edge puts the caret one cell past its
    // last character — there is no column beyond it to move to, and hiding the
    // caret at the end of such a row would be worse than drawing it against the
    // scrollbar. An unwrapped pane has that column: it scrolls sideways.
    let limit = if layout.wraps() {
        text_width
    } else {
        text_width.saturating_sub(1)
    };
    if cell > limit {
        return None;
    }
    let x = (gutter + cell).min(area.width.saturating_sub(1) as usize);
    Some((area.x + x as u16, area.y + screen_row as u16))
}

/// The screen rows `line` is drawn on, as the first and the last of them.
///
/// A wrapped line is several rows and they are contiguous, so the ground under
/// it is one rect: a highlight that marked only the row the caret is on would
/// say a wrapped line is two lines, which is the one thing the gutter is
/// careful not to say.
fn rows_of(rows: &[VisibleRow], line: usize) -> Option<(usize, usize)> {
    let first = rows.iter().position(|row| row.line == line)?;
    let last = rows[first..]
        .iter()
        .take_while(|row| row.line == line)
        .count()
        + first
        - 1;
    Some((first, last))
}

/// How many cells of a line one row draws.
///
/// Unwrapped it is the whole pane — the line runs under the right edge and the
/// window is moved sideways to read the rest. Wrapped it is the row's own
/// columns, plus the one cell a selected line break is drawn in, which only
/// the last row of a line has.
fn row_width(
    text: &str,
    row: crate::editor::wrap::Row,
    layout: wrap::Layout,
    text_width: usize,
) -> usize {
    if !layout.wraps() {
        return text_width;
    }
    let last = row.end >= coords::char_len(text);
    let width = if last { row.width() + 1 } else { row.width() };
    width.min(text_width)
}

/// The editor's scrollbar, in the column `ui::layout` keeps beside the text
/// (ADR-052).
///
/// Measured in document lines rather than in drawn rows, wrapping or not: the
/// thumb is then the viewport's `top_line` with nothing to convert, and a
/// wrapped file's bar is off by however many rows the lines above the window
/// took — which is a thumb a few cells out of place on a bar the user reads as
/// "roughly here", and not a wrong answer to a question anybody asks of it.
pub fn render_scrollbar(frame: &mut Frame, app: &App, area: Rect, theme: &Theme) {
    let Some(tab) = app.active() else {
        return;
    };
    scrollbar::render(
        frame,
        area,
        theme,
        app.focus == FocusTarget::Editor,
        tab.document.line_count(),
        area.height as usize,
        tab.viewport.top_line,
    );
}

/// The display columns of `line` covered by the selection, if any.
///
/// A line whose newline is inside the selection is highlighted one cell past
/// its last character: that empty cell is how the user sees that the line break
/// itself was taken, which is what makes a multi-line selection look like one
/// block rather than a set of ragged fragments.
fn selected_columns(
    selection: Option<Selection>,
    line_index: usize,
    line: &str,
    tab_width: usize,
) -> Option<(VisualCol, VisualCol)> {
    let span = selection?.line_span(line_index, coords::char_len(line))?;
    let start = coords::visual_col(line, span.start, tab_width);
    let end = if span.to_line_end {
        VisualCol(coords::line_width(line, tab_width).0 + 1)
    } else {
        coords::visual_col(line, span.end, tab_width)
    };
    (end > start).then_some((start, end))
}

/// What is drawn behind a cell.
///
/// Ordered by which wins: the current hit *is* the selection, so a cell that is
/// both is drawn as selected, and the other hits stay distinguishable from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Behind {
    Nothing,
    /// A search hit that is not the current one.
    Hit,
    Selected,
}

/// What decides a run's colour: the syntax kind under it, and what is behind
/// it. Two adjacent cells that agree on both are one span.
type Paint = (StyleKind, Behind);

/// The display columns of `line` covered by search hits.
///
/// Written into a buffer the caller reuses: this runs once per visible row per
/// frame, and a fresh vector for each of them would be forty allocations a
/// keystroke for a list that is almost always empty.
fn match_columns(
    hits: Option<&[Match]>,
    line_index: usize,
    line: &str,
    tab_width: usize,
    out: &mut Vec<(VisualCol, VisualCol)>,
) {
    out.clear();
    let Some(hits) = hits else { return };
    // The hits are in reading order, so the ones on this line are a contiguous
    // run and a binary search finds its start — a five-megabyte file can have
    // ten thousand of them, and the viewport is forty rows.
    let from = hits.partition_point(|hit| hit.line < line_index);
    for hit in hits[from..].iter().take_while(|hit| hit.line == line_index) {
        let start = coords::visual_col(line, hit.start, tab_width);
        let end = coords::visual_col(line, hit.end, tab_width);
        if end > start {
            out.push((start, end));
        }
    }
}

/// The part of a line that falls inside the horizontal viewport, with tabs
/// expanded, split into a styled span per run of same-looking cells.
///
/// Clusters are the unit throughout: a wide character or a tab straddling
/// either edge of the window contributes spaces for the cells that are inside
/// it, so the text after it stays in the column it belongs in instead of
/// sliding by a cell. Selection is decided per *cell* rather than per cluster,
/// so a selection that ends inside a tab highlights only the cells it reaches.
///
/// `tokens` are the highlighter's runs for this line, in byte offsets — empty
/// when the line is not being highlighted, which paints everything as `Text`.
fn visible_spans(
    line: &str,
    left: VisualCol,
    width: usize,
    tab_width: usize,
    selected: Option<(VisualCol, VisualCol)>,
    hits: &[(VisualCol, VisualCol)],
    theme: &Theme,
    tokens: &[Token],
) -> Vec<Span<'static>> {
    let mut runs: Vec<(String, Paint)> = Vec::new();
    let mut push = |text: &str, paint: Paint| {
        if text.is_empty() {
            return;
        }
        match runs.last_mut() {
            Some((run, last)) if *last == paint => run.push_str(text),
            _ => runs.push((text.to_string(), paint)),
        }
    };

    let right = left.0 + width;
    let mut col = 0;
    // Byte offset of the current cluster, which is how the highlighter's runs
    // are indexed — char and byte indices part company on the first non-ASCII
    // character, and syntect counts bytes.
    let mut byte = 0;
    for (_, cluster) in coords::clusters(line) {
        if col >= right {
            break;
        }
        let kind = highlighter::kind_at(tokens, byte);
        byte += cluster.len();
        let cluster_width = coords::cluster_width(cluster, VisualCol(col), tab_width);
        let end = col + cluster_width;
        if end > left.0 {
            let from = col.max(left.0);
            let to = end.min(right);
            let behind = |at: usize| {
                if selected.is_some_and(|(s, e)| at >= s.0 && at < e.0) {
                    Behind::Selected
                } else if hits.iter().any(|(s, e)| at >= s.0 && at < e.0) {
                    Behind::Hit
                } else {
                    Behind::Nothing
                }
            };
            if cluster == "\t" || col < left.0 || end > right {
                // Partially visible, or elastic: draw its cells, not its text —
                // and each cell can fall on a different side of the selection.
                for cell in from..to {
                    push(" ", (kind, behind(cell)));
                }
            } else {
                push(cluster, (kind, behind(col)));
            }
        }
        col = end;
    }

    // The cell standing in for a selected newline sits past the text.
    if let Some((_, end)) = selected {
        for _ in col.max(left.0)..end.0.min(right) {
            push(" ", (StyleKind::Text, Behind::Selected));
        }
    }

    runs.into_iter()
        .map(|(text, paint)| Span::styled(text, paint_style(theme, paint)))
        .collect()
}

/// The style of one run.
///
/// The background is patched *over* the syntax colour and sets only a
/// background (Phase 3), so highlighted code keeps its own colours instead of
/// flattening into one block — which is what makes both a selection and a
/// search hit readable.
fn paint_style(theme: &Theme, (kind, behind): Paint) -> Style {
    let style = theme.syntax_style(kind);
    match behind {
        Behind::Nothing => style,
        Behind::Hit => style.patch(theme.search_match),
        Behind::Selected => style.patch(theme.editor_selection),
    }
}

/// The visible text of a line as one string — what the spans add up to.
#[cfg(test)]
fn visible_slice(line: &str, left: VisualCol, width: usize, tab_width: usize) -> String {
    visible_spans(
        line,
        left,
        width,
        tab_width,
        None,
        &[],
        &Theme::default(),
        &[],
    )
    .into_iter()
    .map(|span| span.content.into_owned())
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ThemeKind;
    use crate::editor::coords::DEFAULT_TAB_WIDTH as TAB;
    use crate::ui::layout;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::style::Color;
    use ratatui::Terminal;

    /// The whole frame drawn with `theme`, plus the rect the editor took.
    fn draw(app: &App, kind: ThemeKind) -> (Buffer, Rect) {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        let theme = Theme::new(kind);
        let mut editor = Rect::default();
        terminal
            .draw(|frame| {
                let rects = layout::compute(frame.area(), app);
                crate::ui::render(frame, app, &rects, &theme);
                editor = rects.editor;
            })
            .unwrap();
        (terminal.backend().buffer().clone(), editor)
    }

    /// The backgrounds of one row of the editor pane, left to right.
    fn row_grounds(buffer: &Buffer, editor: Rect, row: u16) -> Vec<Color> {
        (editor.x..editor.right())
            .map(|x| buffer[(x, editor.y + row)].style().bg.unwrap())
            .collect()
    }

    /// An app on the second line of the fixture's first tab.
    fn on_second_line() -> App {
        let mut app = App::fixture();
        app.focus = FocusTarget::Editor;
        let tab = app.active_mut().expect("the fixture has a tab");
        tab.document.move_cursor(
            crate::editor::cursor::Motion::Down,
            crate::editor::wrap::Layout::plain(24, 80),
        );
        app
    }

    /// The caret's line is marked on its ground as well as in the gutter: a
    /// caret is one cell and a full pane is a lot of text (ADR-067).
    #[test]
    fn the_line_the_caret_is_on_is_drawn_on_its_own_ground() {
        let app = on_second_line();
        let theme = Theme::new(ThemeKind::Dark);
        let ground = theme.current_line.and_then(|s| s.bg).expect("a ground");
        let (buffer, editor) = draw(&app, ThemeKind::Dark);

        // Every cell of it, from the gutter to the right edge of the pane.
        assert!(
            row_grounds(&buffer, editor, 1)
                .iter()
                .all(|bg| *bg == ground),
            "{:?}",
            row_grounds(&buffer, editor, 1)
        );
        // And no other line.
        for row in [0, 2] {
            assert!(
                row_grounds(&buffer, editor, row)
                    .iter()
                    .all(|bg| *bg != ground),
                "row {row} is marked too"
            );
        }
    }

    /// The text is drawn *on* that ground rather than punching holes in it:
    /// the syntax colours set a foreground and nothing else.
    #[test]
    fn the_text_of_the_marked_line_keeps_the_ground_under_it() {
        let app = on_second_line();
        let theme = Theme::new(ThemeKind::Dark);
        let ground = theme.current_line.and_then(|s| s.bg).expect("a ground");
        let (buffer, editor) = draw(&app, ThemeKind::Dark);

        let row: String = (editor.x..editor.right())
            .map(|x| buffer[(x, editor.y + 1)].symbol())
            .collect();
        assert!(row.contains("println!"), "{row}");
        let cell = (editor.x..editor.right())
            .find(|x| buffer[(*x, editor.y + 1)].symbol() == "p")
            .expect("the text of the line");
        assert_eq!(buffer[(cell, editor.y + 1)].style().bg, Some(ground));
    }

    /// A wrapped line is one line: every row it takes is marked, or the
    /// ground would say the file has more lines in it than it does.
    #[test]
    fn every_row_of_a_wrapped_line_is_marked() {
        let mut app = App::fixture();
        app.focus = FocusTarget::Editor;
        app.settings.word_wrap = true;
        {
            let tab = app.active_mut().unwrap();
            let long = "x".repeat(200);
            tab.document = crate::editor::document::Document::from_text(
                &format!("first\n{long}\nlast\n"),
                None,
            );
            tab.document.move_cursor(
                crate::editor::cursor::Motion::Down,
                crate::editor::wrap::Layout::plain(24, 80),
            );
        }
        let theme = Theme::new(ThemeKind::Dark);
        let ground = theme.current_line.and_then(|s| s.bg).expect("a ground");
        let (buffer, editor) = draw(&app, ThemeKind::Dark);

        let marked: Vec<u16> = (0..editor.height)
            .filter(|row| {
                row_grounds(&buffer, editor, *row)
                    .iter()
                    .all(|bg| *bg == ground)
            })
            .collect();
        // Three rows of two hundred cells in a pane this wide, and they are
        // the rows under the first line rather than a set scattered down it.
        assert!(marked.len() > 1, "{marked:?}");
        assert_eq!(marked[0], 1);
        assert!(
            marked.windows(2).all(|pair| pair[1] == pair[0] + 1),
            "{marked:?}"
        );
    }

    /// A selection is a ground of its own and wins where it reaches, so the
    /// mark can never hide what is selected.
    #[test]
    fn a_selection_is_drawn_over_the_mark() {
        let mut app = on_second_line();
        {
            let tab = app.active_mut().unwrap();
            tab.document.select_all();
        }
        let theme = Theme::new(ThemeKind::Dark);
        let ground = theme.current_line.and_then(|s| s.bg).expect("a ground");
        let selection = theme.editor_selection.bg.expect("a selection ground");
        let (buffer, editor) = draw(&app, ThemeKind::Dark);

        // Select All leaves the caret at the end of the document, so the mark
        // is on the line it ended on.
        let row = app.active().unwrap().document.cursor().line as u16;
        let grounds = row_grounds(&buffer, editor, row);
        assert!(grounds.contains(&selection), "{grounds:?}");
        // The gutter is not selected text, so it keeps the mark.
        assert_eq!(grounds[0], ground);
    }

    /// A theme with no tone close to its ground says so, and the pane is drawn
    /// without the mark rather than with a grey bar through it (ADR-067).
    #[test]
    fn a_theme_without_a_ground_for_it_draws_no_mark() {
        let app = on_second_line();
        assert!(Theme::new(ThemeKind::DarkSimple).current_line.is_none());
        let (buffer, editor) = draw(&app, ThemeKind::DarkSimple);
        let background = Theme::new(ThemeKind::DarkSimple).background;
        assert!(
            row_grounds(&buffer, editor, 1)
                .iter()
                .all(|bg| *bg == background),
            "{:?}",
            row_grounds(&buffer, editor, 1)
        );
    }

    #[test]
    fn a_line_shorter_than_the_window_is_drawn_whole() {
        assert_eq!(
            visible_slice("fn main() {", VisualCol(0), 40, TAB),
            "fn main() {"
        );
    }

    #[test]
    fn the_window_clips_at_both_edges() {
        assert_eq!(visible_slice("abcdefgh", VisualCol(2), 3, TAB), "cde");
        assert_eq!(visible_slice("abcdefgh", VisualCol(6), 10, TAB), "gh");
        assert_eq!(visible_slice("abcdefgh", VisualCol(99), 10, TAB), "");
    }

    #[test]
    fn tabs_are_drawn_as_the_cells_they_occupy() {
        assert_eq!(visible_slice("\tx", VisualCol(0), 10, TAB), "    x");
        // Scrolled into the middle of the tab: only its remaining cells show.
        assert_eq!(visible_slice("\tx", VisualCol(2), 10, TAB), "  x");
    }

    #[test]
    fn a_wide_character_split_by_an_edge_keeps_the_columns_aligned() {
        // 日 spans columns 0..2, so scrolling to column 1 leaves one cell of it.
        assert_eq!(visible_slice("日本", VisualCol(1), 10, TAB), " 本");
        // Clipped at the right edge instead.
        assert_eq!(visible_slice("日本", VisualCol(0), 3, TAB), "日 ");
    }

    #[test]
    fn combining_marks_travel_with_their_base_character() {
        assert_eq!(
            visible_slice("e\u{301}x", VisualCol(0), 10, TAB),
            "e\u{301}x"
        );
        assert_eq!(visible_slice("e\u{301}x", VisualCol(1), 10, TAB), "x");
    }

    /// The visible spans as `(text, selected)` pairs, which is what the
    /// selection tests are actually about.
    fn runs(
        line: &str,
        left: VisualCol,
        width: usize,
        selected: Option<(usize, usize)>,
    ) -> Vec<(String, bool)> {
        let theme = Theme::default();
        visible_spans(
            line,
            left,
            width,
            TAB,
            selected.map(|(a, b)| (VisualCol(a), VisualCol(b))),
            &[],
            &theme,
            &[],
        )
        .into_iter()
        .map(|span| {
            let is_selected = span.style.bg == theme.editor_selection.bg;
            (span.content.into_owned(), is_selected)
        })
        .collect()
    }

    #[test]
    fn an_unselected_line_is_one_span() {
        assert_eq!(
            runs("fn main()", VisualCol(0), 40, None),
            vec![("fn main()".to_string(), false)]
        );
    }

    #[test]
    fn a_selection_splits_the_line_into_styled_runs() {
        assert_eq!(
            runs("fn main()", VisualCol(0), 40, Some((3, 7))),
            vec![
                ("fn ".to_string(), false),
                ("main".to_string(), true),
                ("()".to_string(), false),
            ]
        );
    }

    #[test]
    fn a_selected_wide_character_is_highlighted_whole() {
        // 日 spans columns 0..2 and 本 columns 2..4: selecting 2..4 must take
        // 本 and nothing of its neighbour.
        assert_eq!(
            runs("日本語", VisualCol(0), 40, Some((2, 4))),
            vec![
                ("日".to_string(), false),
                ("本".to_string(), true),
                ("語".to_string(), false),
            ]
        );
    }

    #[test]
    fn a_selection_ending_inside_a_tab_highlights_only_the_cells_it_reaches() {
        // The tab occupies four cells; the selection stops after two of them.
        assert_eq!(
            runs("\tx", VisualCol(0), 10, Some((0, 2))),
            vec![("  ".to_string(), true), ("  x".to_string(), false),]
        );
    }

    #[test]
    fn a_selected_newline_shows_as_one_cell_past_the_text() {
        assert_eq!(
            runs("ab", VisualCol(0), 10, Some((0, 3))),
            vec![("ab ".to_string(), true)],
            "the trailing cell is the line break itself"
        );
    }

    #[test]
    fn a_selection_scrolled_off_the_left_edge_keeps_its_columns() {
        assert_eq!(
            runs("abcdefgh", VisualCol(3), 3, Some((2, 5))),
            vec![("de".to_string(), true), ("f".to_string(), false)]
        );
    }

    #[test]
    fn selected_columns_cover_a_whole_middle_line_and_its_break() {
        let selection = Selection::new(
            crate::editor::selection::Position::new(0, coords::CharIdx(1)),
            crate::editor::selection::Position::new(2, coords::CharIdx(1)),
        );
        // The middle line is selected end to end, plus a cell for the newline.
        assert_eq!(
            selected_columns(Some(selection), 1, "middle", TAB),
            Some((VisualCol(0), VisualCol(7)))
        );
        // The last line stops at the head, with no extra cell.
        assert_eq!(
            selected_columns(Some(selection), 2, "last", TAB),
            Some((VisualCol(0), VisualCol(1)))
        );
        assert_eq!(selected_columns(Some(selection), 3, "after", TAB), None);
        assert_eq!(selected_columns(None, 1, "middle", TAB), None);
    }

    /// The visible runs as `(text, kind)` — what a highlighted line looks like.
    fn painted(line: &str, tokens: &[Token]) -> Vec<(String, StyleKind)> {
        let theme = Theme::default();
        visible_spans(line, VisualCol(0), 80, TAB, None, &[], &theme, tokens)
            .into_iter()
            .map(|span| {
                let kind = [
                    StyleKind::Text,
                    StyleKind::Comment,
                    StyleKind::String,
                    StyleKind::Keyword,
                    StyleKind::Number,
                ]
                .into_iter()
                .find(|kind| theme.syntax_style(*kind).fg == span.style.fg)
                .expect("the span's colour is one of the kinds this test uses");
                (span.content.into_owned(), kind)
            })
            .collect()
    }

    #[test]
    fn a_run_that_ends_inside_a_multibyte_line_splits_on_the_right_character() {
        // The highlighter counts bytes and the renderer walks clusters, so a
        // line where the two disagree is the case that catches a mix-up: each
        // Cyrillic character here is two bytes wide.
        let line = "let s = \"Привіт\";";
        let string_start = line.find('"').unwrap();
        let string_end = line.rfind('"').unwrap() + 1;
        let tokens = [
            Token {
                end: 3,
                kind: StyleKind::Keyword,
            },
            Token {
                end: string_start,
                kind: StyleKind::Text,
            },
            Token {
                end: string_end,
                kind: StyleKind::String,
            },
            Token {
                end: line.len(),
                kind: StyleKind::Text,
            },
        ];
        assert_eq!(
            painted(line, &tokens),
            vec![
                ("let".into(), StyleKind::Keyword),
                (" s = ".into(), StyleKind::Text),
                ("\"Привіт\"".into(), StyleKind::String),
                (";".into(), StyleKind::Text),
            ]
        );
    }

    #[test]
    fn a_wide_character_takes_the_colour_of_the_run_it_starts_in() {
        // 日 is three bytes and two cells; 本 starts at byte 3.
        let line = "日本";
        let tokens = [
            Token {
                end: 3,
                kind: StyleKind::Keyword,
            },
            Token {
                end: 6,
                kind: StyleKind::Number,
            },
        ];
        assert_eq!(
            painted(line, &tokens),
            vec![
                ("日".into(), StyleKind::Keyword),
                ("本".into(), StyleKind::Number),
            ]
        );
    }

    #[test]
    fn a_line_with_no_tokens_is_drawn_as_plain_text() {
        assert_eq!(
            painted("fn main()", &[]),
            vec![("fn main()".into(), StyleKind::Text)]
        );
    }

    #[test]
    fn a_zero_width_window_draws_nothing() {
        assert_eq!(visible_slice("abc", VisualCol(0), 0, TAB), "");
    }
}
