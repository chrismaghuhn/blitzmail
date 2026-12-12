//! A text field: single line (search bar, recipients, subject), masked
//! (password) or multi-line with soft wrap (message body).
//!
//! GPUI ships no ready-made text field (Zed uses its full editor), so this one
//! is built on `EntityInputHandler`: typed text arrives through the platform's
//! text input system, so IME composition, dead keys and AltGr combinations
//! work. All kinds share one layout model, a list of visual rows, which serves
//! the cursor, selection, mouse clicks, IME placement and up/down movement.
//! Text that doesn't fit scrolls: sideways on a single line, down otherwise.

use std::borrow::Cow;
use std::ops::Range;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, ElementInputHandler, Entity,
    EntityInputHandler, EventEmitter, FocusHandle, Focusable, KeyBinding, MouseButton,
    MouseDownEvent, Pixels, Point, ScrollEvent, SharedString, TextAlign, TextRun, UTF16Selection,
    UnderlineStyle, Window, WrappedLine, actions, canvas, div, fill, point, prelude::*, px, size,
};

use super::theme;

/// Stands in for each character of a masked text.
const MASK: char = '•';

actions!(
    text_input,
    [
        Backspace,
        Delete,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        SelectAll,
        Home,
        End,
        Newline,
        Paste,
        Copy,
        Cut,
    ]
);

pub fn bind_keys(cx: &mut App) {
    let any = Some("TextInput");
    let multi_line = Some("TextInput && multiline");
    let mac = cfg!(target_os = "macos");
    cx.bind_keys([
        KeyBinding::new("backspace", Backspace, any),
        KeyBinding::new("delete", Delete, any),
        KeyBinding::new("left", Left, any),
        KeyBinding::new("right", Right, any),
        KeyBinding::new("shift-left", SelectLeft, any),
        KeyBinding::new("shift-right", SelectRight, any),
        KeyBinding::new("home", Home, any),
        KeyBinding::new("end", End, any),
        KeyBinding::new(if mac { "cmd-a" } else { "ctrl-a" }, SelectAll, any),
        KeyBinding::new(if mac { "cmd-v" } else { "ctrl-v" }, Paste, any),
        KeyBinding::new(if mac { "cmd-c" } else { "ctrl-c" }, Copy, any),
        KeyBinding::new(if mac { "cmd-x" } else { "ctrl-x" }, Cut, any),
        KeyBinding::new("up", Up, multi_line),
        KeyBinding::new("down", Down, multi_line),
        KeyBinding::new("shift-up", SelectUp, multi_line),
        KeyBinding::new("shift-down", SelectDown, multi_line),
        KeyBinding::new("enter", Newline, multi_line),
    ]);
}

pub enum TextInputEvent {
    /// The text changed; read it with [`TextInput::text`].
    Changed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    SingleLine,
    Masked,
    MultiLine,
}

pub struct TextInput {
    focus_handle: FocusHandle,
    placeholder: SharedString,
    kind: Kind,
    text: String,
    /// Byte range into `text`; empty means a plain cursor.
    selected_range: Range<usize>,
    selection_reversed: bool,
    /// Uncommitted IME composition.
    marked_range: Option<Range<usize>>,
    /// The last painted layout, for mouse, IME and vertical movement.
    layout: Option<Layout>,
    /// The x position up/down movement aims for, kept across short rows.
    goal_x: Option<Pixels>,
    /// How far the text is scrolled: sideways on a single line, down for
    /// multi-line text, and how far it could scroll at the last paint.
    scroll: Pixels,
    max_scroll: Pixels,
    /// Scroll the cursor into view at the next paint.
    reveal_cursor: bool,
}

impl EventEmitter<TextInputEvent> for TextInput {}

impl Focusable for TextInput {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextInput {
    fn with_kind(kind: Kind, placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self {
            focus_handle: cx.focus_handle(),
            placeholder: placeholder.into(),
            kind,
            text: String::new(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            layout: None,
            goal_x: None,
            scroll: px(0.),
            max_scroll: px(0.),
            reveal_cursor: false,
        }
    }

    pub fn new(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self::with_kind(Kind::SingleLine, placeholder, cx)
    }

    /// A field that shows bullets instead of its text and won't copy it.
    pub fn masked(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self::with_kind(Kind::Masked, placeholder, cx)
    }

    /// A multi-line field: Enter starts a new line, long lines wrap, and the
    /// text scrolls when it outgrows the field.
    pub fn multi_line(placeholder: impl Into<SharedString>, cx: &mut Context<Self>) -> Self {
        Self::with_kind(Kind::MultiLine, placeholder, cx)
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Replaces the whole text and puts the cursor at the end.
    pub fn set_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.sanitize(text);
        if self.text == text {
            return;
        }
        self.text = text.into_owned();
        self.selected_range = self.text.len()..self.text.len();
        self.selection_reversed = false;
        self.marked_range = None;
        self.text_changed(window, cx);
    }

    /// Puts the cursor before the first character.
    pub fn move_to_start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
    }

    pub fn select_all_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, window, cx);
        self.select_to(self.text.len(), window, cx);
    }

    fn text_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.goal_x = None;
        self.reveal_cursor = true;
        window.notify_text_input_changed(&self.focus_handle);
        cx.emit(TextInputEvent::Changed);
        cx.notify();
    }

    /// Line breaks fit for this field: kept (as `\n`) when it has several
    /// lines; on a single line, inner ones become spaces and the rest go, so
    /// a typed Enter adds nothing.
    fn sanitize<'a>(&self, text: &'a str) -> Cow<'a, str> {
        if !text.contains(['\r', '\n']) {
            return Cow::Borrowed(text);
        }
        let unified = text.replace("\r\n", "\n").replace('\r', "\n");
        Cow::Owned(if self.kind == Kind::MultiLine {
            unified
        } else {
            unified.trim_matches('\n').replace('\n', " ")
        })
    }

    /// What is on screen: the text, or one bullet per character.
    fn display_text(&self) -> Cow<'_, str> {
        if self.kind == Kind::Masked {
            Cow::Owned(MASK.to_string().repeat(self.text.chars().count()))
        } else {
            Cow::Borrowed(&self.text)
        }
    }

    /// A byte offset into the text, as a byte offset into the display text.
    fn display_offset(&self, offset: usize) -> usize {
        if self.kind == Kind::Masked {
            self.text[..offset].chars().count() * MASK.len_utf8()
        } else {
            offset
        }
    }

    /// A byte offset into the display text, as a byte offset into the text.
    fn text_offset(&self, offset: usize) -> usize {
        if self.kind == Kind::Masked {
            let chars = offset / MASK.len_utf8();
            self.text
                .char_indices()
                .nth(chars)
                .map_or(self.text.len(), |(ix, _)| ix)
        } else {
            offset
        }
    }

    /// The last layout, if it still shows the current text.
    fn current_layout(&self) -> Option<&Layout> {
        self.layout
            .as_ref()
            .filter(|layout| layout.text == self.display_text())
    }

    fn left(&mut self, _: &Left, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.previous_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.start, window, cx);
        }
    }

    fn right(&mut self, _: &Right, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            self.move_to(self.next_boundary(self.cursor_offset()), window, cx);
        } else {
            self.move_to(self.selected_range.end, window, cx);
        }
    }

    fn up(&mut self, _: &Up, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(-1, false, window, cx);
    }

    fn down(&mut self, _: &Down, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(1, false, window, cx);
    }

    fn select_up(&mut self, _: &SelectUp, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(-1, true, window, cx);
    }

    fn select_down(&mut self, _: &SelectDown, window: &mut Window, cx: &mut Context<Self>) {
        self.move_vertically(1, true, window, cx);
    }

    /// Moves the cursor one row up (`-1`) or down (`1`), aiming for the same
    /// x position; past the first or last row it goes to the start or end.
    fn move_vertically(
        &mut self,
        rows: isize,
        select: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let cursor = self.display_offset(self.cursor_offset());
        let Some(layout) = self.current_layout() else {
            return;
        };
        let row = layout.row_of(cursor);
        let goal_x = self.goal_x.unwrap_or_else(|| layout.x_in_row(row, cursor));
        let offset = match row.checked_add_signed(rows) {
            Some(target) if target < layout.rows.len() => layout.offset_at(target, goal_x),
            _ if rows < 0 => 0,
            _ => layout.text.len(),
        };
        let offset = self.text_offset(offset);
        if select {
            self.select_to(offset, window, cx);
        } else {
            self.move_to(offset, window, cx);
        }
        self.goal_x = Some(goal_x);
    }

    fn select_left(&mut self, _: &SelectLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.previous_boundary(self.cursor_offset()), window, cx);
    }

    fn select_right(&mut self, _: &SelectRight, window: &mut Window, cx: &mut Context<Self>) {
        self.select_to(self.next_boundary(self.cursor_offset()), window, cx);
    }

    fn select_all(&mut self, _: &SelectAll, window: &mut Window, cx: &mut Context<Self>) {
        self.select_all_text(window, cx);
    }

    /// Start of the current line (of the whole text, on a single line).
    fn home(&mut self, _: &Home, window: &mut Window, cx: &mut Context<Self>) {
        let cursor = self.cursor_offset();
        let start = self.text[..cursor].rfind('\n').map_or(0, |ix| ix + 1);
        self.move_to(start, window, cx);
    }

    /// End of the current line (of the whole text, on a single line).
    fn end(&mut self, _: &End, window: &mut Window, cx: &mut Context<Self>) {
        let cursor = self.cursor_offset();
        let end = self.text[cursor..]
            .find('\n')
            .map_or(self.text.len(), |ix| cursor + ix);
        self.move_to(end, window, cx);
    }

    fn newline(&mut self, _: &Newline, window: &mut Window, cx: &mut Context<Self>) {
        self.replace_text_in_range(None, "\n", window, cx);
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let previous = self.previous_boundary(self.cursor_offset());
            if previous == self.cursor_offset() {
                return;
            }
            self.select_to(previous, window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn delete(&mut self, _: &Delete, window: &mut Window, cx: &mut Context<Self>) {
        if self.selected_range.is_empty() {
            let next = self.next_boundary(self.cursor_offset());
            if next == self.cursor_offset() {
                return;
            }
            self.select_to(next, window, cx);
        }
        self.replace_text_in_range(None, "", window, cx);
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            self.replace_text_in_range(None, &text, window, cx);
        }
    }

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if self.kind != Kind::Masked && !self.selected_range.is_empty() {
            let selected = self.text[self.selected_range.clone()].to_string();
            cx.write_to_clipboard(ClipboardItem::new_string(selected));
        }
    }

    fn cut(&mut self, _: &Cut, window: &mut Window, cx: &mut Context<Self>) {
        if self.kind != Kind::Masked && !self.selected_range.is_empty() {
            let selected = self.text[self.selected_range.clone()].to_string();
            cx.write_to_clipboard(ClipboardItem::new_string(selected));
            self.replace_text_in_range(None, "", window, cx);
        }
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let offset = self.index_for_position(event.position);
        if event.modifiers.shift {
            self.select_to(offset, window, cx);
        } else {
            self.move_to(offset, window, cx);
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        if self.kind != Kind::MultiLine {
            return;
        }
        let delta = event.delta.pixel_delta(window.line_height());
        let scroll = (self.scroll - delta.y).clamp(px(0.), self.max_scroll);
        if scroll != self.scroll {
            self.scroll = scroll;
            cx.stop_propagation();
            cx.notify();
        }
    }

    fn move_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        self.selected_range = offset..offset;
        self.selection_reversed = false;
        self.selection_moved(window, cx);
    }

    fn select_to(&mut self, offset: usize, window: &Window, cx: &mut Context<Self>) {
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        self.selection_moved(window, cx);
    }

    fn selection_moved(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.goal_x = None;
        self.reveal_cursor = true;
        window.notify_text_selection_changed(&self.focus_handle);
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn previous_boundary(&self, offset: usize) -> usize {
        self.text[..offset]
            .char_indices()
            .next_back()
            .map_or(0, |(ix, _)| ix)
    }

    fn next_boundary(&self, offset: usize) -> usize {
        self.text[offset..]
            .chars()
            .next()
            .map_or(self.text.len(), |ch| offset + ch.len_utf8())
    }

    fn index_for_position(&self, position: Point<Pixels>) -> usize {
        match self.current_layout() {
            Some(layout) => self.text_offset(layout.offset_for_point(position - layout.origin)),
            None => self.text.len(),
        }
    }

    fn offset_from_utf16(&self, offset: usize) -> usize {
        let mut utf8_offset = 0;
        let mut utf16_count = 0;
        for ch in self.text.chars() {
            if utf16_count >= offset {
                break;
            }
            utf16_count += ch.len_utf16();
            utf8_offset += ch.len_utf8();
        }
        utf8_offset
    }

    fn offset_to_utf16(&self, offset: usize) -> usize {
        let mut utf16_offset = 0;
        let mut utf8_count = 0;
        for ch in self.text.chars() {
            if utf8_count >= offset {
                break;
            }
            utf8_count += ch.len_utf8();
            utf16_offset += ch.len_utf16();
        }
        utf16_offset
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        adjusted_range.replace(self.range_to_utf16(&range));
        Some(self.text[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range
            .as_ref()
            .map(|range| self.range_to_utf16(range))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.marked_range = None;
        window.notify_text_input_changed(&self.focus_handle);
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        let typed = new_text;
        let new_text = self.sanitize(typed).into_owned();
        if new_text.is_empty() && !typed.is_empty() {
            // Only line breaks, in a single-line field.
            return;
        }

        self.text.replace_range(range.clone(), &new_text);
        let cursor = range.start + new_text.len();
        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.text_changed(window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|range_utf16| self.range_from_utf16(range_utf16))
            .or(self.marked_range.clone())
            .unwrap_or(self.selected_range.clone());
        let new_text = self.sanitize(new_text).into_owned();

        self.text.replace_range(range.clone(), &new_text);
        self.marked_range =
            (!new_text.is_empty()).then(|| range.start..range.start + new_text.len());

        let insertion_start_utf16 = self.offset_to_utf16(range.start);
        let inserted_len_utf16 = new_text.encode_utf16().count();
        self.selected_range = new_selected_range_utf16
            .map(|selected| {
                self.range_from_utf16(
                    &(insertion_start_utf16 + selected.start.min(inserted_len_utf16)
                        ..insertion_start_utf16 + selected.end.min(inserted_len_utf16)),
                )
            })
            .unwrap_or_else(|| {
                let cursor = range.start + new_text.len();
                cursor..cursor
            });
        self.selection_reversed = false;
        self.text_changed(window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let range = self.range_from_utf16(&range_utf16);
        let (start, end) = (
            self.display_offset(range.start),
            self.display_offset(range.end),
        );
        let layout = self.current_layout()?;
        let start = layout.origin + layout.position(start);
        let end = layout.origin + layout.position(end);
        let end = point(end.x.max(start.x), start.y + layout.line_height);
        Some(Bounds::from_corners(start, end))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let layout = self.current_layout()?;
        let offset = layout.offset_for_point(point - layout.origin);
        Some(self.offset_to_utf16(self.text_offset(offset)))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        self.selection_moved(window, cx);
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.text.encode_utf16().count())
    }
}

impl Render for TextInput {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .key_context(if self.kind == Kind::MultiLine {
                "TextInput multiline"
            } else {
                "TextInput"
            })
            .track_focus(&self.focus_handle)
            .cursor(CursorStyle::IBeam)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .on_action(cx.listener(Self::up))
            .on_action(cx.listener(Self::down))
            .on_action(cx.listener(Self::select_left))
            .on_action(cx.listener(Self::select_right))
            .on_action(cx.listener(Self::select_up))
            .on_action(cx.listener(Self::select_down))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::newline))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_scroll(cx.listener(Self::on_scroll))
            .size_full()
            // Clips text scrolled out of view.
            .overflow_hidden()
            .child(text_canvas(cx.entity()))
    }
}

/// Shapes the text in prepaint, then registers the input handler and paints
/// selection, text and cursor.
fn text_canvas(input: Entity<TextInput>) -> impl IntoElement {
    let paint_input = input.clone();
    canvas(
        move |bounds, window, cx| shape(input.read(cx), bounds, window),
        move |bounds, layout, window, cx| paint(&paint_input, bounds, layout, window, cx),
    )
    .size_full()
}

fn shape(input: &TextInput, bounds: Bounds<Pixels>, window: &Window) -> Layout {
    let style = window.text_style();
    let line_height = window.line_height();
    let display = input.display_text().into_owned();
    let (text, color) = if input.text.is_empty() {
        (input.placeholder.clone(), theme::TEXT_FAINT.into())
    } else {
        (SharedString::from(display.clone()), style.color)
    };

    let base = TextRun {
        len: text.len(),
        font: style.font(),
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let marked = input
        .marked_range
        .as_ref()
        .filter(|_| !input.text.is_empty())
        .map(|range| input.display_offset(range.start)..input.display_offset(range.end));
    let runs = match marked {
        Some(marked) => [
            TextRun {
                len: marked.start,
                ..base.clone()
            },
            TextRun {
                len: marked.end - marked.start,
                underline: Some(UnderlineStyle {
                    color: Some(color),
                    thickness: px(1.),
                    wavy: false,
                }),
                ..base.clone()
            },
            TextRun {
                len: text.len() - marked.end,
                ..base
            },
        ]
        .into_iter()
        .filter(|run| run.len > 0)
        .collect(),
        None => vec![base],
    };

    let font_size = style.font_size.to_pixels(window.rem_size());
    let wrap_width = (input.kind == Kind::MultiLine).then_some(bounds.size.width);
    let lines = window
        .text_system()
        .shape_text(text, font_size, &runs, wrap_width, None)
        .unwrap_or_default();

    // A single line sits in the vertical middle; multi-line text starts at the top.
    let origin = if input.kind == Kind::MultiLine {
        bounds.origin
    } else {
        point(
            bounds.left(),
            bounds.top() + (bounds.size.height - line_height) / 2.,
        )
    };
    // The layout describes the text itself; with the placeholder shown, that
    // is the empty text.
    let shown = if input.text.is_empty() {
        String::new()
    } else {
        display
    };
    Layout::new(lines, shown, origin, line_height)
}

fn paint(
    input: &Entity<TextInput>,
    bounds: Bounds<Pixels>,
    mut layout: Layout,
    window: &mut Window,
    cx: &mut App,
) {
    let (focus_handle, selection, cursor, multi_line, reveal, scroll) = {
        let input = input.read(cx);
        let selection = input.display_offset(input.selected_range.start)
            ..input.display_offset(input.selected_range.end);
        (
            input.focus_handle.clone(),
            selection,
            input.display_offset(input.cursor_offset()),
            input.kind == Kind::MultiLine,
            input.reveal_cursor,
            input.scroll,
        )
    };
    window.handle_input(
        &focus_handle,
        ElementInputHandler::new(bounds, input.clone()),
        cx,
    );

    // Scroll as far as needed to show the cursor (after an edit or a move),
    // and never past the text.
    let line_height = layout.line_height;
    let cursor_at = layout.position(cursor);
    let (scroll, max_scroll) = if multi_line {
        let visible = bounds.size.height;
        let max = (layout.height() - visible).max(px(0.));
        let mut scroll = scroll;
        if reveal {
            if cursor_at.y < scroll {
                scroll = cursor_at.y;
            } else if cursor_at.y + line_height > scroll + visible {
                scroll = cursor_at.y + line_height - visible;
            }
        }
        (scroll.clamp(px(0.), max), max)
    } else {
        // Leave room for the cursor at the end.
        let visible = (bounds.size.width - px(2.)).max(px(0.));
        let max = (layout.width() - visible).max(px(0.));
        let mut scroll = scroll;
        if reveal {
            if cursor_at.x < scroll {
                scroll = cursor_at.x;
            } else if cursor_at.x > scroll + visible {
                scroll = cursor_at.x - visible;
            }
        }
        (scroll.clamp(px(0.), max), max)
    };
    if multi_line {
        layout.origin.y -= scroll;
    } else {
        layout.origin.x -= scroll;
    }

    if !layout.text.is_empty() && !selection.is_empty() {
        for (ix, row) in layout.rows.iter().enumerate() {
            let start = selection.start.max(row.start);
            let end = selection.end.min(row.end);
            let past_row = selection.end > row.end;
            if start > end || (start == end && !past_row) {
                continue;
            }
            let left = layout.x_in_row(ix, start);
            let mut right = layout.x_in_row(ix, end);
            // A selected line break shows as a little extra width.
            if past_row && !layout.continues(ix) {
                right += px(4.);
            }
            let top = layout.origin.y + row.top;
            window.paint_quad(fill(
                Bounds::from_corners(
                    point(layout.origin.x + left, top),
                    point(layout.origin.x + right, top + line_height),
                ),
                theme::TEXT_SELECTION,
            ));
        }
    }

    // Paint only the paragraphs in view: a long quoted message has thousands.
    for paragraph in &layout.paragraphs {
        let top = layout.origin.y + paragraph.top;
        let bottom = top + paragraph.line.size(line_height).height;
        if bottom < bounds.top() || top > bounds.bottom() {
            continue;
        }
        let _ = paragraph.line.paint(
            point(layout.origin.x, top),
            line_height,
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }

    if focus_handle.is_focused(window) && selection.is_empty() {
        window.paint_quad(fill(
            Bounds::new(layout.origin + cursor_at, size(px(1.5), line_height)),
            theme::ACCENT,
        ));
    }

    input.update(cx, |input, _| {
        input.scroll = scroll;
        input.max_scroll = max_scroll;
        input.reveal_cursor = false;
        input.layout = Some(layout);
    });
}

/// The painted text as visual rows (soft-wrapped lines), for geometry.
struct Layout {
    /// One per line of the text (between line breaks).
    paragraphs: Vec<Paragraph>,
    rows: Vec<Row>,
    /// Top left of the text, scrolled, in window coordinates.
    origin: Point<Pixels>,
    line_height: Pixels,
    /// The display text this layout shows.
    text: String,
}

struct Paragraph {
    line: WrappedLine,
    /// Byte offset of the paragraph in the display text.
    start: usize,
    /// Relative to the layout origin.
    top: Pixels,
}

#[derive(Clone, Copy, Debug)]
struct Row {
    paragraph: usize,
    /// Byte range of the row in the display text.
    start: usize,
    end: usize,
    /// Relative to the layout origin.
    top: Pixels,
}

impl Layout {
    fn new(
        lines: impl IntoIterator<Item = WrappedLine>,
        text: String,
        origin: Point<Pixels>,
        line_height: Pixels,
    ) -> Self {
        let (mut paragraphs, mut rows) = (Vec::new(), Vec::new());
        let (mut start, mut top) = (0, px(0.));
        for (paragraph, line) in lines.into_iter().enumerate() {
            // With the placeholder shown, the rows describe the empty text.
            let len = if text.is_empty() { 0 } else { line.len() };
            let paragraph_top = top;
            let mut row_start = start;
            if !text.is_empty() {
                for boundary in line.wrap_boundaries() {
                    let run = &line.unwrapped_layout.runs[boundary.run_ix];
                    let row_end = start + run.glyphs[boundary.glyph_ix].index;
                    rows.push(Row {
                        paragraph,
                        start: row_start,
                        end: row_end,
                        top,
                    });
                    row_start = row_end;
                    top += line_height;
                }
            }
            rows.push(Row {
                paragraph,
                start: row_start,
                end: start + len,
                top,
            });
            top += line_height;
            paragraphs.push(Paragraph {
                line,
                start,
                top: paragraph_top,
            });
            // Step over the line break.
            start += len + 1;
        }
        Self {
            paragraphs,
            rows,
            origin,
            line_height,
            text,
        }
    }

    fn height(&self) -> Pixels {
        self.line_height * self.rows.len().max(1) as f32
    }

    /// The widest line, unwrapped.
    fn width(&self) -> Pixels {
        self.paragraphs
            .iter()
            .map(|paragraph| paragraph.line.unwrapped_layout.width)
            .max()
            .unwrap_or_default()
    }

    /// Whether row `row` wraps into the next one.
    fn continues(&self, row: usize) -> bool {
        self.rows
            .get(row + 1)
            .is_some_and(|next| next.paragraph == self.rows[row].paragraph)
    }

    /// The row showing `offset`. Where a line wraps, the offset belongs to the
    /// start of the next row, as in other editors.
    fn row_of(&self, offset: usize) -> usize {
        self.rows
            .iter()
            .enumerate()
            .position(|(ix, row)| {
                offset >= row.start
                    && (offset < row.end || (offset == row.end && !self.continues(ix)))
            })
            .unwrap_or(self.rows.len().saturating_sub(1))
    }

    /// The x of `offset` within row `row`.
    fn x_in_row(&self, row: usize, offset: usize) -> Pixels {
        let Some(row) = self.rows.get(row) else {
            return px(0.);
        };
        if self.text.is_empty() {
            return px(0.);
        }
        let paragraph = &self.paragraphs[row.paragraph];
        let line = &paragraph.line.unwrapped_layout;
        line.x_for_index(offset - paragraph.start) - line.x_for_index(row.start - paragraph.start)
    }

    /// Where `offset` is drawn, relative to the origin.
    fn position(&self, offset: usize) -> Point<Pixels> {
        if self.rows.is_empty() {
            return point(px(0.), px(0.));
        }
        let row = self.row_of(offset);
        point(self.x_in_row(row, offset), self.rows[row].top)
    }

    /// The offset in row `row` closest to `x`.
    fn offset_at(&self, row: usize, x: Pixels) -> usize {
        let row = self.rows[row];
        if self.text.is_empty() {
            return 0;
        }
        let paragraph = &self.paragraphs[row.paragraph];
        let line = &paragraph.line.unwrapped_layout;
        let row_x = line.x_for_index(row.start - paragraph.start);
        let offset = paragraph.start + line.closest_index_for_x(row_x + x.max(px(0.)));
        offset.clamp(row.start, row.end)
    }

    /// The offset closest to a position relative to the origin.
    fn offset_for_point(&self, position: Point<Pixels>) -> usize {
        if self.rows.is_empty() {
            return 0;
        }
        let row = (position.y / self.line_height).floor().max(0.) as usize;
        self.offset_at(row.min(self.rows.len() - 1), position.x)
    }
}

#[cfg(test)]
mod tests {
    use gpui::{TestAppContext, VisualTestContext};

    use super::*;

    /// Holds a field at a fixed size, like a dialog would.
    struct Host {
        input: Entity<TextInput>,
        width: Pixels,
    }

    impl Render for Host {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().w(self.width).h(px(200.)).child(self.input.clone())
        }
    }

    /// A window with one focused field of the given kind and width.
    fn field(
        cx: &mut TestAppContext,
        width: f32,
        make: fn(&mut Context<TextInput>) -> TextInput,
    ) -> (Entity<TextInput>, &mut VisualTestContext) {
        cx.update(bind_keys);
        let (host, cx) = cx.add_window_view(|window, cx| {
            let input = cx.new(make);
            window.focus(&input.focus_handle(cx), cx);
            Host {
                input,
                width: px(width),
            }
        });
        let input = host.read_with(cx, |host, _| host.input.clone());
        cx.run_until_parked();
        (input, cx)
    }

    fn body(cx: &mut Context<TextInput>) -> TextInput {
        TextInput::multi_line("Message", cx)
    }

    fn state(input: &Entity<TextInput>, cx: &mut VisualTestContext) -> (String, usize) {
        input.read_with(cx, |input, _| (input.text.clone(), input.cursor_offset()))
    }

    #[gpui::test]
    fn enter_starts_new_lines_and_arrows_move_between_them(cx: &mut TestAppContext) {
        let (input, cx) = field(cx, 400., body);
        cx.simulate_input("first");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("second line");
        assert_eq!(state(&input, cx).0, "first\nsecond line");

        // Up keeps the column as far as the shorter line allows ...
        cx.simulate_keystrokes("up");
        assert_eq!(state(&input, cx).1, "first".len());
        // ... and down returns to the remembered column.
        cx.simulate_keystrokes("down");
        assert_eq!(state(&input, cx).1, "first\nsecond line".len());
        cx.simulate_keystrokes("home");
        assert_eq!(state(&input, cx).1, "first\n".len());
        cx.simulate_keystrokes("backspace");
        assert_eq!(state(&input, cx).0, "firstsecond line");
        // Past the first row, up goes to the very start.
        cx.simulate_keystrokes("up up");
        assert_eq!(state(&input, cx).1, 0);
    }

    #[gpui::test]
    fn long_lines_wrap_into_rows_the_cursor_can_walk(cx: &mut TestAppContext) {
        let (input, cx) = field(cx, 120., body);
        cx.simulate_input("one two three four five six seven eight nine ten");
        let rows = input.read_with(cx, |input, _| input.layout.as_ref().unwrap().rows.len());
        assert!(rows > 2, "a narrow field wraps the line, got {rows} rows");

        let end = state(&input, cx).1;
        cx.simulate_keystrokes("up");
        let above = state(&input, cx).1;
        assert!(above < end, "up moves within the wrapped line");
        cx.simulate_keystrokes("shift-down");
        let selected = input.read_with(cx, |input, _| input.selected_range.clone());
        assert_eq!(selected, above..end);
    }

    #[gpui::test]
    fn the_view_follows_the_cursor_through_long_text(cx: &mut TestAppContext) {
        let (input, cx) = field(cx, 400., body);
        let text = (1..=40).map(|n| format!("line {n}")).collect::<Vec<_>>();
        input.update_in(cx, |input, window, cx| {
            input.set_text(&text.join("\n"), window, cx)
        });
        cx.run_until_parked();
        let scrolled = input.read_with(cx, |input, _| input.scroll);
        assert!(scrolled > px(0.), "the end of the text is in view");

        input.update_in(cx, |input, window, cx| input.move_to_start(window, cx));
        cx.run_until_parked();
        assert_eq!(input.read_with(cx, |input, _| input.scroll), px(0.));
    }

    #[gpui::test]
    fn single_line_fields_flatten_line_breaks(cx: &mut TestAppContext) {
        let (input, cx) = field(cx, 400., |cx| TextInput::new("To", cx));
        input.update_in(cx, |input, window, cx| {
            input.set_text("a\r\nb\nc", window, cx)
        });
        assert_eq!(state(&input, cx).0, "a b c");
        // Enter has no meaning in a single-line field.
        cx.simulate_keystrokes("enter");
        assert_eq!(state(&input, cx).0, "a b c");
    }
}
