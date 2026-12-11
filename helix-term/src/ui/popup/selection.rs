use std::{iter, ops::Range};

use crate::{
    alt,
    compositor::{Compositor, Context},
    ctrl, key,
    keymap::canonicalize_key,
    ui::EditorView,
};
use helix_core::{unicode::width::UnicodeWidthStr, Rope, Selection as BufferSelection};
use helix_view::current;
use helix_view::{
    document::Mode,
    editor::Action,
    graphics::{Rect, Style},
    input::{Event, KeyEvent},
    Editor,
};
use tui::{
    buffer::Buffer,
    text::{StyledGrapheme, Text},
    widgets::{LineComposer, WordWrapper},
};

#[derive(Clone, Copy)]
struct Selection {
    anchor: usize,
    head: usize,
}

impl Selection {
    fn contains(self, offset: usize) -> bool {
        (self.anchor.min(self.head)..=self.anchor.max(self.head)).contains(&offset)
    }
}

struct Cell {
    bytes: Range<usize>,
    column: u16,
}

#[derive(Default)]
struct PopupText {
    text: String,
    rows: Vec<Vec<Cell>>,
}

impl PopupText {
    pub fn new(contents: &Text, width: u16) -> Self {
        let mut layout = Self::default();
        if width == 0 {
            return layout;
        }

        for line in &contents.lines {
            let line_start = layout.text.len();
            let graphemes: Vec<_> = line
                .0
                .iter()
                .flat_map(|span| span.styled_graphemes(Style::default()))
                .filter(|grapheme| !grapheme.symbol.chars().any(char::is_control))
                .map(|grapheme| {
                    let start = layout.text.len();
                    layout.text.push_str(grapheme.symbol);
                    start..layout.text.len()
                })
                .collect();
            let mut symbols = graphemes
                .iter()
                .map(|bytes| StyledGrapheme {
                    symbol: &layout.text[bytes.clone()],
                    style: Style::default(),
                })
                .chain(iter::once(StyledGrapheme {
                    symbol: "\n",
                    style: Style::default(),
                }));
            let mut wrapper = WordWrapper::new(&mut symbols, width, false);
            let mut last_end = line_start;
            while let Some((line, _)) = wrapper.next_line() {
                let mut column = 0;
                let mut row: Vec<_> = line
                    .iter()
                    .map(|grapheme| {
                        // The wrapper returns slices of the original text, omitting line breaks.
                        let start =
                            grapheme.symbol.as_ptr() as usize - layout.text.as_ptr() as usize;
                        let cell = Cell {
                            bytes: start..start + grapheme.symbol.len(),
                            column,
                        };
                        column += grapheme.symbol.width() as u16;
                        cell
                    })
                    .collect();
                if row.is_empty() {
                    row.push(Cell {
                        bytes: last_end..last_end,
                        column: 0,
                    });
                }
                last_end = row.last().unwrap().bytes.end;
                layout.rows.push(row);
            }
            layout.text.push('\n');
        }
        layout.text.pop();
        layout
    }

    pub fn height(&self) -> usize {
        self.rows.len()
    }

    pub fn offset_at(&self, row: usize, column: usize) -> Option<usize> {
        let row = self.rows.get(row)?;
        Some(row[column.min(row.len() - 1)].bytes.start)
    }

    fn first_visible_offset(&self, scroll: usize, height: usize) -> Option<usize> {
        self.rows
            .iter()
            .skip(scroll)
            .take(height)
            .flatten()
            .find(|cell| !self.text[cell.bytes.clone()].trim().is_empty())
            .map(|cell| cell.bytes.start)
    }

    pub fn position_of(&self, offset: usize) -> (usize, usize) {
        let row = self
            .rows
            .partition_point(|row| row[0].bytes.start <= offset)
            .saturating_sub(1);
        let column = self.rows.get(row).map_or(0, |row| {
            row.partition_point(|cell| cell.bytes.start <= offset)
                .saturating_sub(1)
        });
        (row, column)
    }

    pub fn selected_text(&self, selection: Selection) -> Option<&str> {
        let start = selection.anchor.min(selection.head);
        let (row, column) = self.position_of(selection.anchor.max(selection.head));
        let end = self.rows.get(row)?[column].bytes.end;
        self.text.get(start..end).filter(|text| !text.is_empty())
    }

    fn from_surface(area: Rect, surface: &Buffer, regions: &[Rect], trim_leading: bool) -> Self {
        let area = area.intersection(surface.area);
        let mut layout = Self::default();
        for y in area.top()..area.bottom() {
            let mut cells = Vec::new();
            let region = regions
                .iter()
                .find(|region| (region.top()..region.bottom()).contains(&y))
                .map_or_else(Rect::default, |region| region.intersection(area));
            let mut x = region.left();
            while x < region.right() {
                let cell = &surface[(x, y)];
                let symbol = cell.symbol.as_str();
                cells.push((x - area.left(), symbol));
                x += cell.width().max(1) as u16;
            }
            while cells
                .last()
                .is_some_and(|(_, symbol)| symbol.trim().is_empty())
            {
                cells.pop();
            }

            let first = if trim_leading {
                cells
                    .iter()
                    .position(|(_, symbol)| !symbol.trim().is_empty())
                    .unwrap_or(cells.len())
            } else {
                0
            };
            let line_start = layout.text.len();
            let mut row: Vec<_> = cells
                .into_iter()
                .skip(first)
                .map(|(column, symbol)| {
                    let start = layout.text.len();
                    layout.text.push_str(symbol);
                    Cell {
                        bytes: start..layout.text.len(),
                        column,
                    }
                })
                .collect();
            if row.is_empty() {
                row.push(Cell {
                    bytes: line_start..line_start,
                    column: 0,
                });
            }
            layout.rows.push(row);
            layout.text.push('\n');
        }
        while layout
            .rows
            .last()
            .is_some_and(|row| row[0].bytes.is_empty())
        {
            let row = layout.rows.pop().unwrap();
            layout.text.truncate(row[0].bytes.start);
        }
        layout.text.pop();
        layout
    }
}

#[derive(Default)]
pub struct PopupSelection {
    text: PopupText,
    selection: Option<Selection>,
    scroll: usize,
    visible_rows: usize,
}

pub struct PopupBuffer {
    text: String,
    cursor: usize,
}

impl PopupBuffer {
    pub fn open(self, compositor: &mut Compositor, cx: &mut Context) {
        if let Some(editor_view) = compositor.find::<EditorView>() {
            for callback in editor_view.prepare_popup_buffer(cx) {
                callback(compositor, cx);
            }
        }

        cx.editor
            .new_file_with_text(Rope::from(self.text.as_str()), Action::HorizontalSplit);
        let scrolloff = cx.editor.config().scrolloff;
        let (view, doc) = current!(cx.editor);
        doc.set_selection(view.id, BufferSelection::point(self.cursor));
        view.ensure_cursor_in_view(doc, scrolloff);
    }
}

impl PopupSelection {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn is_active(&self) -> bool {
        self.selection.is_some()
    }

    pub fn scratch_buffer(&self) -> Option<PopupBuffer> {
        if self.text.text.is_empty() {
            return None;
        }
        let offset = self.selection.map(|selection| selection.head).or_else(|| {
            self.text
                .first_visible_offset(self.scroll, self.visible_rows)
        });
        let cursor = offset
            .and_then(|offset| self.text.text.get(..offset))
            .map_or(0, |prefix| prefix.chars().count());
        Some(PopupBuffer {
            text: self.text.text.clone(),
            cursor,
        })
    }

    pub fn handle_event(
        &mut self,
        event: &Event,
        editor: &mut Editor,
        allow_plain_v: bool,
    ) -> bool {
        let Event::Key(mut event) = *event else {
            return false;
        };
        canonicalize_key(&mut event);

        if let Some(selection) = self.selection {
            return self.handle_selection_key(event, editor, selection);
        }

        let activate = event == alt!('v')
            || (allow_plain_v && editor.mode() != Mode::Insert && event == key!('v'));
        activate && self.start()
    }

    pub fn start(&mut self) -> bool {
        let Some(start) = self
            .text
            .first_visible_offset(self.scroll, self.visible_rows)
        else {
            return false;
        };
        self.selection = Some(Selection {
            anchor: start,
            head: start,
        });
        true
    }

    pub fn prepare_text(&mut self, text: &Text, area: Rect, requested_scroll: usize) -> usize {
        let text = PopupText::new(text, area.width);
        if self.is_active() && self.text.text != text.text {
            self.selection = None;
        }
        self.text = text;
        self.visible_rows = area.height.into();
        let max_scroll = self.text.height().saturating_sub(self.visible_rows);
        self.scroll = if let Some(selection) = self.selection {
            let (row, _) = self.text.position_of(selection.head);
            let first_visible = row.saturating_sub(self.visible_rows.saturating_sub(1));
            self.scroll.clamp(first_visible, row)
        } else {
            requested_scroll
        }
        .min(max_scroll);
        self.scroll
    }

    pub fn capture(&mut self, area: Rect, surface: &Buffer) {
        self.capture_regions(area, surface, &[area]);
    }

    pub fn capture_regions(&mut self, area: Rect, surface: &Buffer, regions: &[Rect]) {
        self.capture_surface(area, surface, regions, false);
    }

    pub fn capture_right_aligned(&mut self, surface: &Buffer) {
        self.capture_surface(surface.area, surface, &[surface.area], true);
    }

    fn capture_surface(
        &mut self,
        area: Rect,
        surface: &Buffer,
        regions: &[Rect],
        trim_leading: bool,
    ) {
        let text = PopupText::from_surface(area, surface, regions, trim_leading);
        if self.is_active() && self.text.text != text.text {
            self.selection = None;
        }
        self.text = text;
        self.scroll = 0;
        self.visible_rows = area.height.into();
    }

    pub fn highlight(&self, area: Rect, surface: &mut Buffer, editor: &Editor) {
        let Some(selection) = self.selection else {
            return;
        };
        let selection_style = editor.theme.get("ui.selection.primary");
        let cursor_style = editor.theme.get("ui.cursor.select");
        let (head_row, head_column) = self.text.position_of(selection.head);
        for (row, cells) in self
            .text
            .rows
            .iter()
            .enumerate()
            .skip(self.scroll)
            .take(area.height.into())
        {
            let y = area.top() + (row - self.scroll) as u16;
            for (column, cell) in cells.iter().enumerate() {
                if cell.column >= area.width {
                    break;
                }
                if selection.contains(cell.bytes.start) || (row, column) == (head_row, head_column)
                {
                    if let Some(target) = surface.get_mut(area.left() + cell.column, y) {
                        target.set_style(selection_style);
                        if (row, column) == (head_row, head_column) {
                            target.set_style(cursor_style);
                        }
                    }
                }
            }
        }
    }

    fn handle_selection_key(
        &mut self,
        key: KeyEvent,
        editor: &mut Editor,
        selection: Selection,
    ) -> bool {
        let (row, column) = self.text.position_of(selection.head);
        let next = match key {
            key!(Esc) => {
                self.selection = None;
                return true;
            }
            key!('y') | key!('Y') => {
                let register = if key == key!('Y') {
                    '+'
                } else {
                    editor.config().default_yank_register
                };
                if let Some(text) = self.text.selected_text(selection) {
                    match editor.registers.write(register, vec![text.to_owned()]) {
                        Ok(()) => {
                            editor.set_status(format!("yanked 1 selection to register {register}"));
                            self.selection = None;
                        }
                        Err(err) => editor.set_error(err.to_string()),
                    }
                }
                return true;
            }
            key!('h') | key!(Left) => {
                if column == 0 {
                    row.checked_sub(1)
                        .and_then(|row| self.text.offset_at(row, usize::MAX))
                } else {
                    self.text.offset_at(row, column - 1)
                }
            }
            key!('l') | key!(Right) => self
                .text
                .offset_at(row, column + 1)
                .filter(|&offset| offset != selection.head)
                .or_else(|| self.text.offset_at(row + 1, 0)),
            key!('k') | key!(Up) => self.text.offset_at(row.saturating_sub(1), column),
            key!('j') | key!(Down) => self.text.offset_at(row + 1, column),
            key!('0') | key!(Home) => self.text.offset_at(row, 0),
            key!('$') | key!(End) => self.text.offset_at(row, usize::MAX),
            key!('v') => {
                self.selection = Some(Selection {
                    anchor: selection.head,
                    head: selection.head,
                });
                return true;
            }
            ctrl!('u') | key!(PageUp) => self
                .text
                .offset_at(row.saturating_sub((self.visible_rows / 2).max(1)), column),
            ctrl!('d') | key!(PageDown) => self.text.offset_at(
                (row + (self.visible_rows / 2).max(1)).min(self.text.height().saturating_sub(1)),
                column,
            ),
            ctrl!('c') => {
                self.selection = None;
                return false;
            }
            _ => None,
        };
        if let Some(head) = next {
            self.selection = Some(Selection { head, ..selection });
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_popup_rows_exclude_padding_and_wide_cell_continuations() {
        let area = Rect::new(1, 1, 6, 2);
        let mut surface = Buffer::empty(Rect::new(0, 0, 8, 4));
        surface[(0, 1)].set_symbol("│");
        surface[(1, 1)].set_symbol("界");
        surface[(2, 1)].set_symbol("x");
        surface[(3, 1)].set_symbol("a");
        surface[(1, 2)].set_symbol("b");

        let layout = PopupText::from_surface(area, &surface, &[area], false);
        assert_eq!(
            layout.selected_text(Selection {
                anchor: layout.offset_at(0, 0).unwrap(),
                head: layout.offset_at(1, 0).unwrap(),
            }),
            Some("界a\nb")
        );
    }

    #[test]
    fn yank_keeps_logical_whitespace_across_wrapped_rows() {
        let contents = Text::from("a e\u{301}界\nnext");
        let layout = PopupText::new(&contents, 3);
        let first = layout.offset_at(0, 0).unwrap();
        let accent = layout.offset_at(1, 0).unwrap();
        let wide = layout.offset_at(1, 1).unwrap();
        let next_line = layout.offset_at(2, 0).unwrap();

        assert_eq!(
            layout.selected_text(Selection {
                anchor: next_line,
                head: first,
            }),
            Some("a e\u{301}界\nn")
        );
        assert_eq!(
            layout.selected_text(Selection {
                anchor: accent,
                head: accent,
            }),
            Some("e\u{301}")
        );
        assert_eq!(
            layout.selected_text(Selection {
                anchor: wide,
                head: wide,
            }),
            Some("界")
        );
    }

    #[test]
    fn empty_wrapped_row_does_not_hide_the_preceding_grapheme() {
        let layout = PopupText::new(&Text::from("a   "), 3);
        let first = layout.offset_at(0, 0).unwrap();
        assert_eq!(layout.position_of(first), (0, 0));
        assert_eq!(
            layout.selected_text(Selection {
                anchor: first,
                head: first,
            }),
            Some("a")
        );
    }
}
