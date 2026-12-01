//! UI: the floating bar of actions over a text selection (ADR-088).
//!
//! It is there for as long as text is selected in the focused editor, on the
//! row above the caret — below it when the caret is on the pane's top row —
//! and gone the moment the selection is. A right-click would have been the
//! desktop gesture, but most terminals keep the right button for their own
//! menu, so the actions come to the selection instead.

use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

use crate::app::focus::FocusTarget;
use crate::app::App;
use crate::commands::SELECTION_ACTIONS as ACTIONS;
use crate::ui::layout::LayoutRects;
use crate::ui::theme::Theme;

/// The divider drawn between two buttons.
const DIVIDER: &str = "│";

/// The bar and its buttons, as indices into `ACTIONS` with their rects.
pub struct Placement {
    pub bar: Rect,
    pub buttons: Vec<(usize, Rect)>,
    /// The button that was just clicked, drawn pressed for a moment so the
    /// click is seen to have landed (ADR-088).
    pub pressed: Option<usize>,
}

/// Where the bar goes this frame, or `None` when it is not shown.
///
/// `covered` is whether anything is drawn over the editor's text — a table, a
/// preview, a viewer, the help screen, a menu or a dialog — any of which hides
/// the bar along with the text it belongs to.
///
/// A button that was just clicked keeps the bar where it was for as long as it
/// is drawn pressed, selection or no selection: Cut and Delete take the
/// selection away, and with it the bar the user was looking at to see that
/// the click did something.
pub fn place(app: &App, editor: Rect, covered: bool) -> Option<Placement> {
    if covered {
        return None;
    }
    let document = &app.active()?.document;
    let read_only = document.is_read_only();
    let shown: Vec<usize> = ACTIONS
        .iter()
        .enumerate()
        .filter(|(_, action)| !(read_only && action.edits))
        .map(|(index, _)| index)
        .collect();
    // " Label " per button, with a divider between each two.
    let width: u16 = shown
        .iter()
        .map(|&index| ACTIONS[index].label.len() as u16 + 2)
        .sum::<u16>()
        + shown.len().saturating_sub(1) as u16;
    if width > editor.width {
        return None;
    }

    let flash = app.selection_flash.filter(|flash| flash.is_live());
    let (x, y) = match flash {
        Some(flash) => flash.at,
        None => {
            if app.focus != FocusTarget::Editor {
                return None;
            }
            document.selection()?;
            let (cx, cy) = crate::ui::editor::cursor_cell(app, editor)?;
            let y = if cy > editor.y {
                cy - 1
            } else if cy + 1 < editor.bottom() {
                cy + 1
            } else {
                return None;
            };
            (cx, y)
        }
    };
    if !editor.contains(ratatui::layout::Position::new(editor.x, y)) {
        return None;
    }
    let x = x.min(editor.right() - width).max(editor.x);

    let mut at = x;
    let buttons = shown
        .into_iter()
        .map(|index| {
            let w = ACTIONS[index].label.len() as u16 + 2;
            let rect = Rect::new(at, y, w, 1);
            at += w + 1;
            (index, rect)
        })
        .collect();
    Some(Placement {
        bar: Rect::new(x, y, width, 1),
        buttons,
        pressed: flash.map(|flash| flash.index),
    })
}

pub fn render(frame: &mut Frame, rects: &LayoutRects, theme: &Theme) {
    let Some(bar) = rects.selection_bar else {
        return;
    };
    frame.render_widget(Clear, bar);
    let divider = theme.menu_popup.fg(theme.popup_border);
    let mut spans = Vec::new();
    for (i, (index, _)) in rects.selection_buttons.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled(DIVIDER, divider));
        }
        // The pressed button in the menu's selection colours: the same bar
        // the keyboard's walk down a drop-down draws, so it reads as "this
        // one" in every theme.
        let style = if rects.selection_pressed == Some(*index) {
            theme.menu_item_selected
        } else {
            theme.menu_popup
        };
        spans.push(Span::styled(format!(" {} ", ACTIONS[*index].label), style));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default()),
        bar,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::execute::execute_command;
    use crate::commands::Command;
    use crate::editor::cursor::Motion;
    use crate::ui::layout;

    fn rects(app: &App) -> LayoutRects {
        layout::compute(Rect::new(0, 0, 100, 30), app)
    }

    /// The fixture with `main` selected on its first line, in a focused
    /// editor, the caret at the end of the word.
    fn selected() -> App {
        let mut app = App::fixture();
        app.focus = FocusTarget::Editor;
        execute_command(&mut app, Command::SelectWordAt { line: 0, col: 4 });
        app
    }

    fn labels(rects: &LayoutRects) -> Vec<&'static str> {
        rects
            .selection_buttons
            .iter()
            .map(|(index, _)| ACTIONS[*index].label)
            .collect()
    }

    #[test]
    fn the_bar_is_there_only_while_text_is_selected() {
        let mut app = selected();
        let r = rects(&app);
        assert!(r.selection_bar.is_some());
        assert_eq!(labels(&r), ["Cut", "Copy", "Paste", "Delete", "Find"]);

        execute_command(&mut app, Command::MoveCursor(Motion::Right));
        let r = rects(&app);
        assert_eq!(
            r.selection_bar, None,
            "the selection is gone, so is the bar"
        );
        assert!(r.selection_buttons.is_empty());
    }

    #[test]
    fn the_bar_belongs_to_the_focused_editor() {
        let mut app = selected();
        app.focus = FocusTarget::Explorer;
        assert_eq!(rects(&app).selection_bar, None);

        let mut app = selected();
        app.menu.open = Some(0);
        assert_eq!(rects(&app).selection_bar, None, "a menu covers it");
    }

    /// On the row above the caret, unless the caret is on the pane's top row,
    /// and inside the pane either way.
    #[test]
    fn the_bar_sits_next_to_the_caret_and_inside_the_pane() {
        let app = selected();
        let r = rects(&app);
        let bar = r.selection_bar.unwrap();
        // The selection is on the first line, which is the pane's top row.
        assert_eq!(bar.y, r.editor.y + 1);
        assert!(bar.x >= r.editor.x && bar.right() <= r.editor.right());

        let mut app = App::fixture();
        app.focus = FocusTarget::Editor;
        execute_command(&mut app, Command::SelectWordAt { line: 1, col: 6 });
        let r = rects(&app);
        assert_eq!(r.selection_bar.unwrap().y, r.editor.y, "above line 1");
    }

    #[test]
    fn a_read_only_buffer_is_offered_only_what_does_not_edit() {
        let mut app = selected();
        app.editor_at_mut(0).unwrap().document.pretend_truncated();
        assert_eq!(labels(&rects(&app)), ["Copy", "Find"]);
    }

    /// A click on a button runs it rather than placing the caret under the
    /// bar, and the button is drawn pressed — in the bar's old place — even
    /// though the cut took the selection the bar belonged to (ADR-088).
    #[test]
    fn a_clicked_button_runs_and_stays_lit_for_a_moment() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let mut app = selected();
        let r = rects(&app);
        let bar = r.selection_bar.unwrap();
        let (_, cut) = r.selection_buttons[0];
        let command = crate::event::mouse::hit_test(
            &app,
            &r,
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: cut.x + 1,
                row: cut.y,
                modifiers: KeyModifiers::NONE,
            },
        )
        .expect("a command");
        assert_eq!(
            command,
            Command::SelectionAction {
                index: 0,
                at: (bar.x, bar.y)
            }
        );

        execute_command(&mut app, command);
        assert_eq!(app.clipboard.get().unwrap(), "main");
        assert!(app.active().unwrap().document.selection().is_none());
        let r = rects(&app);
        assert_eq!(r.selection_bar, Some(bar), "still there, where it was");
        assert_eq!(r.selection_pressed, Some(0));

        // Once the moment is over the bar goes with the selection.
        app.selection_flash.as_mut().unwrap().until = std::time::Instant::now();
        let r = rects(&app);
        assert_eq!(r.selection_bar, None);
        assert_eq!(r.selection_pressed, None);
    }

    /// A button that leaves the selection alone stays lit on the live bar.
    #[test]
    fn the_pressed_button_is_drawn_in_the_selection_colours() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let mut app = selected();
        let bar = rects(&app).selection_bar.unwrap();
        execute_command(
            &mut app,
            Command::SelectionAction {
                index: 1,
                at: (bar.x, bar.y),
            },
        );
        assert!(app.active().unwrap().document.selection().is_some());

        let theme = Theme::default();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let mut buttons = Vec::new();
        terminal
            .draw(|frame| {
                let r = layout::compute(frame.area(), &app);
                crate::ui::render(frame, &app, &r, &theme);
                buttons = r.selection_buttons.clone();
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let bg = |index: usize| {
            let (_, rect) = buttons.iter().find(|(i, _)| *i == index).unwrap();
            buffer[(rect.x + 1, rect.y)].bg
        };
        assert_eq!(Some(bg(1)), theme.menu_item_selected.bg, "Copy is lit");
        assert_eq!(Some(bg(0)), theme.menu_popup.bg, "Cut is not");
    }

    #[test]
    fn the_bar_is_drawn_where_it_was_placed() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let app = selected();
        let theme = Theme::default();
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        let mut bar = None;
        terminal
            .draw(|frame| {
                let r = layout::compute(frame.area(), &app);
                crate::ui::render(frame, &app, &r, &theme);
                bar = r.selection_bar;
            })
            .unwrap();
        let bar = bar.unwrap();
        let buffer = terminal.backend().buffer().clone();
        let row: String = (bar.x..bar.right())
            .map(|x| buffer[(x, bar.y)].symbol())
            .collect();
        assert_eq!(row, " Cut │ Copy │ Paste │ Delete │ Find ");
    }
}
