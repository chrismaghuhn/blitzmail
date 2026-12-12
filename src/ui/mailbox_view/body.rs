//! The reading pane's mail body: the document of an HTML or plain-text mail
//! in the app's dark theme (or in the mail's own colors on white), with
//! clickable links (misleading ones warned about first), images (attached
//! ones shown, remote ones only on request, trackers never) and text
//! selection across paragraphs with copying.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, ClipboardItem, Context, CursorStyle, ElementId, FontStyle, FontWeight,
    HighlightStyle, Hsla, ImageFormat, InteractiveText, MouseButton, MouseDownEvent,
    MouseMoveEvent, Rgba, SharedString, StrikethroughStyle, StyledText, TextLayout, UnderlineStyle,
    Window, div, img, prelude::*, px, relative, rems,
};

use super::MailboxView;
use crate::html::{
    self, Align, Block, Cell, Color, Document, Image, ImageSource, TextBlock, TextKind,
};
use crate::models::MailId;
use crate::models::draft::{Draft, DraftKind};
use crate::ui::theme;
use crate::web::{CachedImage, image_size};

/// A place in the body's text: the text block (in reading order, see
/// [`Document::text_blocks`]) and a byte offset into it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct TextPoint {
    pub block: usize,
    pub offset: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Selection {
    pub anchor: TextPoint,
    pub head: TextPoint,
}

impl Selection {
    fn ordered(&self) -> (TextPoint, TextPoint) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    /// The selected part of text block `block` (of length `len`).
    fn within(&self, block: usize, len: usize) -> Option<Range<usize>> {
        let (start, end) = self.ordered();
        if self.is_empty() || block < start.block || block > end.block {
            return None;
        }
        let from = if block == start.block {
            start.offset
        } else {
            0
        };
        let to = if block == end.block { end.offset } else { len };
        (from < to).then(|| from.min(len)..to.min(len))
    }
}

/// What the reading pane remembers about the mail on screen; reset when
/// another mail is shown.
#[derive(Default)]
pub(super) struct Reader {
    pub mail: Option<MailId>,
    pub selection: Option<Selection>,
    selecting: bool,
    /// The link the mouse went down on: opened if it comes up there.
    pressed_link: Option<usize>,
    /// (text block, link) under the mouse.
    pub hovered_link: Option<(usize, usize)>,
    /// A misleading link the user was warned about (document, link): the
    /// next click opens it.
    confirm_link: Option<(usize, usize)>,
    /// The user asked for this mail's remote images.
    pub load_images: bool,
    /// The mail's own colors on white instead of the dark theme.
    pub original_colors: bool,
}

pub(super) enum RemoteImage {
    Loading,
    Loaded(CachedImage),
    Failed,
}

/// Inline (`data:`) images, ready for GPUI, by mail and their place in it.
pub(super) type InlineImages = HashMap<(MailId, usize), (Arc<gpui::Image>, Option<(u32, u32)>)>;

/// Inline images of mails other than the one shown are dropped past this.
const INLINE_IMAGE_LIMIT: usize = 64;

#[cfg(target_os = "macos")]
const MONOSPACE: &str = "Menlo";
#[cfg(target_os = "windows")]
const MONOSPACE: &str = "Consolas";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const MONOSPACE: &str = "DejaVu Sans Mono";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Palette {
    /// The app's dark theme: the mail's colors adapted.
    Dark,
    /// The mail's own colors, on white paper.
    Paper,
}

impl Palette {
    fn text(self, color: Option<Color>) -> Option<Hsla> {
        let color = color?;
        Some(hsla(match self {
            Palette::Dark => color.for_dark_text(),
            Palette::Paper => color,
        }))
    }

    fn background(self, color: Color) -> Option<Hsla> {
        match self {
            Palette::Dark => color.for_dark_background().map(hsla),
            Palette::Paper => Some(hsla(color)),
        }
    }

    fn link(self) -> Hsla {
        match self {
            Palette::Dark => theme::ACCENT.into(),
            Palette::Paper => hsla(Color::rgb(0x0b, 0x57, 0xd0)),
        }
    }

    fn muted(self) -> Rgba {
        match self {
            Palette::Dark => theme::TEXT_MUTED,
            Palette::Paper => rgba(Color::rgb(0x59, 0x63, 0x6e)),
        }
    }

    fn quote(self) -> Rgba {
        match self {
            Palette::Dark => theme::QUOTE_BORDER,
            Palette::Paper => rgba(Color::rgb(0xd0, 0xd7, 0xde)),
        }
    }

    fn rule(self) -> Rgba {
        match self {
            Palette::Dark => theme::BORDER,
            Palette::Paper => rgba(Color::rgb(0xd0, 0xd7, 0xde)),
        }
    }
}

fn rgba(color: Color) -> Rgba {
    Rgba {
        r: f32::from(color.r) / 255.0,
        g: f32::from(color.g) / 255.0,
        b: f32::from(color.b) / 255.0,
        a: 1.0,
    }
}

fn hsla(color: Color) -> Hsla {
    rgba(color).into()
}

/// Walks the document in reading order, numbering text blocks and inline
/// images the same way every time.
pub(super) struct Walk {
    palette: Palette,
    images_on: bool,
    mail: MailId,
    /// A conversation message's document: shown read-only (links work, no
    /// selection). `None` for the selected mail.
    other: Option<Arc<Document>>,
    text_blocks: usize,
    inline_images: usize,
    images: usize,
}

impl Walk {
    /// For another message of the conversation.
    pub(super) fn read_only(mail: MailId, document: Arc<Document>, images_on: bool) -> Self {
        Self {
            palette: Palette::Dark,
            images_on,
            mail,
            other: Some(document),
            text_blocks: 0,
            inline_images: 0,
            images: 0,
        }
    }
}

impl MailboxView {
    /// Starts what the selected mail's body needs, once per mail: its HTML
    /// part from the server (mail cached before BlitzMail kept HTML), its
    /// inline images, its remote images if they may load.
    pub(super) fn prepare_body(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.state.selected_id() else {
            return;
        };
        if self.reader.mail != Some(id) {
            self.reader = Reader {
                mail: Some(id),
                ..Reader::default()
            };
        }
        let Some(body) = self.state.selected_body() else {
            return;
        };
        let (document, html_unknown, images_allowed) = (
            body.document.clone(),
            body.html_unknown,
            body.images_allowed,
        );
        if html_unknown && self.html_lookups.insert(id) {
            self.lookup_html(id, cx);
        }
        self.cache_inline_images(id, &document);
        if images_allowed || self.reader.load_images {
            self.load_remote_images(&document, cx);
        }
    }

    fn lookup_html(&mut self, id: MailId, cx: &mut Context<Self>) {
        let lookup = self.session.downloads.html(id);
        let storage = self.storage.clone();
        cx.spawn(async move |this, cx| {
            // Failures are logged by the download worker; the text stays.
            let Ok(Some(html)) = lookup.result().await else {
                return;
            };
            if html::too_complex(&html) {
                return;
            }
            let Ok(document) = storage.compute(move || html::parse(&html)).result().await else {
                return;
            };
            this.update(cx, |view, cx| {
                view.state.update_body(id, |body| {
                    body.document = Arc::new(document);
                    body.html = true;
                    body.html_unknown = false;
                });
                view.prepare_body(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn cache_inline_images(&mut self, mail: MailId, document: &Document) {
        fn collect<'a>(blocks: &'a [Block], out: &mut Vec<&'a Arc<[u8]>>) {
            for block in blocks {
                match block {
                    Block::Image(Image {
                        source: ImageSource::Data(bytes),
                        ..
                    }) => out.push(bytes),
                    Block::List { items, .. } => items.iter().for_each(|item| collect(item, out)),
                    Block::Quote(blocks) | Block::Box { blocks, .. } => collect(blocks, out),
                    Block::Table(rows) => rows
                        .iter()
                        .flatten()
                        .for_each(|cell| collect(&cell.blocks, out)),
                    _ => {}
                }
            }
        }
        let mut found = Vec::new();
        collect(&document.blocks, &mut found);
        if found.is_empty() || self.inline_images.contains_key(&(mail, 0)) {
            return;
        }
        if self.inline_images.len() > INLINE_IMAGE_LIMIT {
            self.inline_images.retain(|(owner, _), _| *owner == mail);
        }
        for (index, bytes) in found.into_iter().enumerate() {
            let Some(format) = image_format(bytes) else {
                continue;
            };
            let image = Arc::new(gpui::Image::from_bytes(format, bytes.to_vec()));
            self.inline_images
                .insert((mail, index), (image, image_size(bytes)));
        }
    }

    pub(super) fn load_remote_images(&mut self, document: &Document, cx: &mut Context<Self>) {
        for url in &document.remote_images {
            if self.remote_images.contains_key(url) {
                continue;
            }
            self.remote_images.insert(url.clone(), RemoteImage::Loading);
            let fetch = self.session.web.image(url);
            let url = url.clone();
            cx.spawn(async move |this, cx| {
                let result = fetch.await;
                this.update(cx, |view, cx| {
                    let image = match result {
                        Ok(image) => RemoteImage::Loaded(image),
                        Err(error) => {
                            log::info!("remote image not loaded: {error:#}");
                            RemoteImage::Failed
                        }
                    };
                    view.remote_images.insert(url, image);
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
    }

    /// "Load images": this mail's remote images, now.
    pub(super) fn load_images(&mut self, cx: &mut Context<Self>) {
        let Some(body) = self.state.selected_body() else {
            return;
        };
        if body.document.remote_images.is_empty() {
            self.status = Some("This mail has no remote images".into());
            cx.notify();
            return;
        }
        self.reader.load_images = true;
        self.prepare_body(cx);
        self.load_conversation_images(cx);
        cx.notify();
    }

    /// "Always load images from this sender".
    pub(super) fn allow_images(&mut self, cx: &mut Context<Self>) {
        let (Some(id), Some(mail)) = (self.state.selected_id(), self.state.selected_mail()) else {
            return;
        };
        let sender = mail.from.email.clone();
        let note = format!("Images from {sender} load from now on");
        self.run(
            cx,
            move |db| async move { db.allow_images(&sender).await },
            move |view, result, cx| {
                match result {
                    Ok(()) => {
                        view.status = Some(note.into());
                        view.state
                            .update_body(id, |body| body.images_allowed = true);
                        view.prepare_body(cx);
                    }
                    Err(error) => view.show_error("Couldn't save that", &error),
                }
                cx.notify();
            },
        );
    }

    pub(super) fn toggle_original_colors(&mut self, cx: &mut Context<Self>) {
        self.reader.original_colors = !self.reader.original_colors;
        cx.notify();
    }

    /// Opens the mail's HTML in the browser, with scripts, remote content and
    /// forms blocked.
    pub(super) fn show_original(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.state.selected_id() else {
            return;
        };
        let folder = self.session.originals.clone();
        let pending = self.storage.run(move |db| async move {
            let content = db.contents(&[id]).await?.pop();
            let html = content.and_then(|content| content.html);
            match html {
                Some(html) => {
                    crate::web::safe_original(&html, &folder, &id.0.to_string()).map(Some)
                }
                None => Ok(None),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = pending.result().await;
            this.update(cx, |view, cx| {
                match result {
                    Ok(Some(path)) => {
                        (view.open_file)(&path, cx);
                        view.status =
                            Some("Opened the original in your browser (scripts and remote content blocked)".into());
                    }
                    Ok(None) => view.status = Some("This mail has no HTML version".into()),
                    Err(error) => view.show_error("Couldn't open the original", &error),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Copies the selected text (or all of it, if nothing is selected).
    pub(super) fn copy_selection(&mut self, cx: &mut Context<Self>) {
        let Some(body) = self.state.selected_body() else {
            return;
        };
        let text = match self
            .reader
            .selection
            .filter(|selection| !selection.is_empty())
        {
            Some(selection) => selected_text(&body.document, &selection),
            None => body.document.text(),
        };
        if text.is_empty() {
            return;
        }
        let what = if self.reader.selection.is_some_and(|s| !s.is_empty()) {
            "Copied the selected text"
        } else {
            "Copied the whole text"
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.status = Some(what.into());
        cx.notify();
    }

    pub(super) fn select_all_text(&mut self, cx: &mut Context<Self>) {
        let Some(body) = self.state.selected_body() else {
            return;
        };
        let blocks = body.document.text_blocks();
        let Some(last) = blocks.len().checked_sub(1) else {
            return;
        };
        self.reader.selection = Some(Selection {
            anchor: TextPoint {
                block: 0,
                offset: 0,
            },
            head: TextPoint {
                block: last,
                offset: blocks[last].text.len(),
            },
        });
        cx.notify();
    }

    pub(super) fn press_text(
        &mut self,
        point: TextPoint,
        clicks: usize,
        text: &str,
        link: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let block = point.block;
        let (selection, selecting) = match clicks {
            2 => {
                let word = word_at(text, point.offset);
                let at = |offset| TextPoint { block, offset };
                (
                    Selection {
                        anchor: at(word.start),
                        head: at(word.end),
                    },
                    false,
                )
            }
            n if n >= 3 => {
                let at = |offset| TextPoint { block, offset };
                (
                    Selection {
                        anchor: at(0),
                        head: at(text.len()),
                    },
                    false,
                )
            }
            _ => (
                Selection {
                    anchor: point,
                    head: point,
                },
                true,
            ),
        };
        self.reader.selection = Some(selection);
        self.reader.selecting = selecting;
        self.reader.pressed_link = if selecting { link } else { None };
        cx.notify();
    }

    pub(super) fn move_over_text(
        &mut self,
        point: TextPoint,
        dragging: bool,
        link: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if self.reader.selecting && dragging {
            if let Some(selection) = &mut self.reader.selection
                && selection.head != point
            {
                selection.head = point;
                // A drag is no click on a link.
                self.reader.pressed_link = None;
                cx.notify();
            }
            return;
        }
        let hovered = link.map(|link| (point.block, link));
        if self.reader.hovered_link != hovered {
            self.reader.hovered_link = hovered;
            cx.notify();
        }
    }

    fn leave_text(&mut self, block: usize, cx: &mut Context<Self>) {
        if self
            .reader
            .hovered_link
            .is_some_and(|(hovered, _)| hovered == block)
        {
            self.reader.hovered_link = None;
            cx.notify();
        }
    }

    pub(super) fn release_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.reader.selecting {
            return;
        }
        self.reader.selecting = false;
        if self.reader.selection.is_some_and(|s| s.is_empty()) {
            self.reader.selection = None;
            if let Some(link) = self.reader.pressed_link.take() {
                self.open_link(link, window, cx);
            }
        }
        cx.notify();
    }

    /// Opens a link of the selected mail: web addresses in the browser (a
    /// link whose text names another site only on the second click), mail
    /// addresses in a new message.
    pub(super) fn open_link(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(document) = self.state.selected_body().map(|body| body.document.clone()) else {
            return;
        };
        self.open_link_in(&document, index, window, cx);
    }

    /// Opens a link of `document` (see [`Self::open_link`]).
    pub(super) fn open_link_in(
        &mut self,
        document: &Arc<Document>,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(link) = document.links.get(index).cloned() else {
            return;
        };
        let key = (Arc::as_ptr(document) as usize, index);
        if let Some(address) = strip_prefix_ignore_case(&link.href, "mailto:") {
            let draft = mailto_draft(address);
            self.open_compose(DraftKind::New, draft, window, cx);
            return;
        }
        let host = link.host().unwrap_or_else(|| link.href.clone());
        if let Some(named) = link.misleading()
            && self.reader.confirm_link != Some(key)
        {
            self.reader.confirm_link = Some(key);
            self.status = Some(
                format!(
                    "Careful: this link says “{named}” but goes to {host}. Click it again to open it anyway"
                )
                .into(),
            );
            cx.notify();
            return;
        }
        self.reader.confirm_link = None;
        (self.open_url)(&link.href, cx);
        self.status = Some(format!("Opened {host} in your browser").into());
        cx.notify();
    }

    /// Where the hovered link goes, for the corner of the reading pane.
    pub(super) fn link_hint(&self) -> Option<(SharedString, bool)> {
        let (_, index) = self.reader.hovered_link?;
        let link = self.state.selected_body()?.document.links.get(index)?;
        if let Some(named) = link.misleading() {
            let host = link.host().unwrap_or_default();
            return Some((format!("⚠ Says {named}, goes to {host}").into(), true));
        }
        let shown = link
            .href
            .strip_prefix("https://")
            .or_else(|| link.href.strip_prefix("http://"))
            .unwrap_or(&link.href);
        let shown: String = shown.chars().take(90).collect();
        Some((shown.into(), false))
    }

    /// The selected mail's body, ready for the reading pane.
    pub(super) fn render_body(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let mail = self.state.selected_id()?;
        let body = self.state.selected_body()?;
        let images_on = self.reader.load_images || body.images_allowed;
        let palette = if self.reader.original_colors && body.html {
            Palette::Paper
        } else {
            Palette::Dark
        };
        let mut walk = Walk {
            palette,
            images_on,
            mail,
            other: None,
            text_blocks: 0,
            inline_images: 0,
            images: 0,
        };
        let document = body.document.clone();
        let blocks = self.render_blocks(&document.blocks, &mut walk, cx);
        let content = div()
            .flex()
            .flex_col()
            .gap_3()
            .line_height(relative(1.55))
            .children(blocks)
            .when(palette == Palette::Paper, |content| {
                content
                    .p_5()
                    .rounded_md()
                    .bg(rgba(Color::WHITE))
                    .text_color(rgba(Color::rgb(0x1f, 0x23, 0x28)))
            });
        Some(
            div()
                .id("mail-body")
                .flex()
                .flex_col()
                .gap_4()
                .on_mouse_up(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.release_text(window, cx)),
                )
                .on_mouse_up_out(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.release_text(window, cx)),
                )
                .children(self.render_privacy_bar(&document, images_on, cx))
                .child(content)
                .into_any_element(),
        )
    }

    /// Remote images blocked, trackers removed, and what to do about it.
    fn render_privacy_bar(
        &self,
        document: &Document,
        images_on: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let blocked = if images_on {
            0
        } else {
            document.remote_images.len()
        };
        let trackers = document.trackers;
        if blocked == 0 && trackers == 0 {
            return None;
        }
        let mut parts = Vec::new();
        if blocked > 0 {
            parts.push(match blocked {
                1 => "1 remote image blocked".to_string(),
                n => format!("{n} remote images blocked"),
            });
        }
        if trackers > 0 {
            parts.push(match trackers {
                1 => "1 tracker removed".to_string(),
                n => format!("{n} trackers removed"),
            });
        }
        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .flex_none()
                .cursor_pointer()
                .text_color(theme::ACCENT)
                .hover(|style| style.text_color(theme::TEXT_STRONG))
                .child(label)
        };
        Some(
            div()
                .px_3()
                .py_2()
                .rounded_md()
                .bg(theme::INPUT_BG)
                .border_1()
                .border_color(theme::BORDER)
                .flex()
                .flex_col()
                .gap_1()
                .text_xs()
                .text_color(theme::TEXT_MUTED)
                .child(format!("🛡 {}", parts.join(" · ")))
                .when(blocked > 0, |bar| {
                    bar.child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_x_3()
                            .child(
                                button("load-images", "Load images (i)")
                                    .on_click(cx.listener(|this, _, _, cx| this.load_images(cx))),
                            )
                            .child(
                                button("allow-images", "Always for this sender")
                                    .on_click(cx.listener(|this, _, _, cx| this.allow_images(cx))),
                            ),
                    )
                })
                .into_any_element(),
        )
    }

    pub(super) fn render_blocks(
        &self,
        blocks: &[Block],
        walk: &mut Walk,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let mut out = Vec::new();
        let mut images: Vec<AnyElement> = Vec::new();
        for block in blocks {
            if let Block::Image(image) = block {
                if let Some(element) = self.render_image(image, walk, cx) {
                    images.push(element);
                }
                continue;
            }
            if !images.is_empty() {
                out.push(image_row(std::mem::take(&mut images)));
            }
            if let Some(element) = self.render_block(block, walk, cx) {
                out.push(element);
            }
        }
        if !images.is_empty() {
            out.push(image_row(images));
        }
        out
    }

    fn render_block(
        &self,
        block: &Block,
        walk: &mut Walk,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let palette = walk.palette;
        Some(match block {
            Block::Text(text) => self.render_text(text, walk, cx),
            Block::List {
                ordered,
                start,
                items,
            } => div()
                .flex()
                .flex_col()
                .gap_1()
                .children(items.iter().enumerate().map(|(index, item)| {
                    let marker = if *ordered {
                        format!("{}.", *start as usize + index)
                    } else {
                        "•".to_string()
                    };
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            div()
                                .flex_none()
                                .min_w(px(18.))
                                .text_color(palette.muted())
                                .child(marker),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .children(self.render_blocks(item, walk, cx)),
                        )
                }))
                .into_any_element(),
            Block::Quote(blocks) => div()
                .pl_3()
                .border_l_2()
                .border_color(palette.quote())
                .text_color(palette.muted())
                .flex()
                .flex_col()
                .gap_3()
                .children(self.render_blocks(blocks, walk, cx))
                .into_any_element(),
            Block::Rule => div().h(px(1.)).bg(palette.rule()).into_any_element(),
            Block::Image(image) => self.render_image(image, walk, cx)?,
            Block::Table(rows) => div()
                .flex()
                .flex_col()
                .rounded_md()
                .border_1()
                .border_color(palette.rule())
                .overflow_hidden()
                .children(rows.iter().enumerate().map(|(index, row)| {
                    div()
                        .flex()
                        .when(index > 0, |row| {
                            row.border_t_1().border_color(palette.rule())
                        })
                        .children(row.iter().map(|cell| self.render_cell(cell, walk, cx)))
                }))
                .into_any_element(),
            Block::Box { background, blocks } => div()
                .p_3()
                .rounded_md()
                .when_some(palette.background(*background), |div, color| div.bg(color))
                .when(palette.background(*background).is_none(), |div| {
                    div.border_1().border_color(palette.rule())
                })
                .flex()
                .flex_col()
                .gap_3()
                .children(self.render_blocks(blocks, walk, cx))
                .into_any_element(),
        })
    }

    fn render_cell(&self, cell: &Cell, walk: &mut Walk, cx: &mut Context<Self>) -> AnyElement {
        let palette = walk.palette;
        div()
            .flex_1()
            .min_w_0()
            .px_2()
            .py_1()
            .flex()
            .flex_col()
            .gap_1()
            .when(cell.header, |cell| cell.font_weight(FontWeight::SEMIBOLD))
            .when_some(
                cell.background.and_then(|color| palette.background(color)),
                |div, color| div.bg(color),
            )
            .children(self.render_blocks(&cell.blocks, walk, cx))
            .into_any_element()
    }

    fn render_text(
        &self,
        block: &TextBlock,
        walk: &mut Walk,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let index = walk.text_blocks;
        walk.text_blocks += 1;
        let palette = walk.palette;
        if let Some(document) = walk.other.clone() {
            return self.render_read_only_text(block, index, walk.mail, document, cx);
        }
        let selected = self
            .reader
            .selection
            .and_then(|selection| selection.within(index, block.text.len()));
        let mut text = StyledText::new(SharedString::from(block.text.clone()))
            .with_highlights(highlights(block, selected, palette));
        let monospace: Vec<(Range<usize>, SharedString)> = block
            .runs
            .iter()
            .filter(|run| run.style.mono)
            .map(|run| (run.range.clone(), SharedString::from(MONOSPACE)))
            .collect();
        if !monospace.is_empty() && block.kind != TextKind::Preformatted {
            text = text.with_font_family_overrides(monospace);
        }
        let layout = text.layout().clone();
        let links: Rc<[(Range<usize>, usize)]> = block
            .runs
            .iter()
            .filter_map(|run| Some((run.range.clone(), run.style.link?)))
            .collect();
        let content: SharedString = block.text.clone().into();
        let on_link = self
            .reader
            .hovered_link
            .is_some_and(|(hovered, _)| hovered == index);

        let (down_layout, move_layout) = (layout.clone(), layout);
        let (down_links, move_links) = (links.clone(), links);
        div()
            .id(ElementId::NamedInteger("text".into(), index as u64))
            .cursor(if on_link {
                CursorStyle::PointingHand
            } else {
                CursorStyle::IBeam
            })
            .when(block.size != 1.0, |div| {
                div.text_size(rems(0.875 * block.size))
            })
            .when(matches!(block.kind, TextKind::Heading(_)), |div| {
                div.font_weight(FontWeight::SEMIBOLD)
                    .when(palette == Palette::Dark, |div| {
                        div.text_color(theme::TEXT_STRONG)
                    })
            })
            .when(block.kind == TextKind::Preformatted, |div| {
                div.font_family(MONOSPACE).text_size(rems(0.8))
            })
            .when(block.align == Align::Center, |div| div.text_center())
            .when(block.align == Align::End, |div| div.text_right())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    let offset = offset_at(&down_layout, event.position, &content);
                    let link = link_at(&down_links, offset);
                    let point = TextPoint {
                        block: index,
                        offset,
                    };
                    this.press_text(point, event.click_count, &content, link, cx);
                }),
            )
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                let offset = offset_at(&move_layout, event.position, "");
                let link = link_at(&move_links, offset);
                let point = TextPoint {
                    block: index,
                    offset,
                };
                this.move_over_text(point, event.dragging(), link, cx);
            }))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                if !hovered {
                    this.leave_text(index, cx);
                }
            }))
            .child(text)
            .into_any_element()
    }

    /// Text of another message of the conversation: styled, links clickable.
    fn render_read_only_text(
        &self,
        block: &TextBlock,
        index: usize,
        mail: MailId,
        document: Arc<Document>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut text = StyledText::new(SharedString::from(block.text.clone()))
            .with_highlights(highlights(block, None, Palette::Dark));
        let monospace: Vec<(Range<usize>, SharedString)> = block
            .runs
            .iter()
            .filter(|run| run.style.mono)
            .map(|run| (run.range.clone(), SharedString::from(MONOSPACE)))
            .collect();
        if !monospace.is_empty() && block.kind != TextKind::Preformatted {
            text = text.with_font_family_overrides(monospace);
        }
        let links: Vec<(Range<usize>, usize)> = block
            .runs
            .iter()
            .filter_map(|run| Some((run.range.clone(), run.style.link?)))
            .collect();
        let ranges: Vec<Range<usize>> = links.iter().map(|(range, _)| range.clone()).collect();
        let targets: Vec<usize> = links.iter().map(|(_, link)| *link).collect();
        let view = cx.entity().downgrade();
        let id = ElementId::NamedInteger(format!("message-{}", mail.0).into(), index as u64);
        div()
            .when(block.size != 1.0, |div| {
                div.text_size(rems(0.875 * block.size))
            })
            .when(matches!(block.kind, TextKind::Heading(_)), |div| {
                div.font_weight(FontWeight::SEMIBOLD)
            })
            .when(block.kind == TextKind::Preformatted, |div| {
                div.font_family(MONOSPACE).text_size(rems(0.8))
            })
            .when(block.align == Align::Center, |div| div.text_center())
            .when(block.align == Align::End, |div| div.text_right())
            .child(
                InteractiveText::new(id, text).on_click(ranges, move |clicked, window, app| {
                    let Some(&link) = targets.get(clicked) else {
                        return;
                    };
                    let document = document.clone();
                    view.update(app, |view, cx| {
                        view.open_link_in(&document, link, window, cx)
                    })
                    .ok();
                }),
            )
            .into_any_element()
    }

    fn render_image(
        &self,
        image: &Image,
        walk: &mut Walk,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let number = walk.images;
        walk.images += 1;
        let element = match &image.source {
            ImageSource::Data(_) => {
                let index = walk.inline_images;
                walk.inline_images += 1;
                let (data, size) = self.inline_images.get(&(walk.mail, index))?;
                sized(img(data.clone()), image, *size)
            }
            ImageSource::Cid(cid) => {
                let attachment = self
                    .state
                    .selected_attachments()
                    .iter()
                    .find(|attachment| {
                        attachment
                            .content_id
                            .as_deref()
                            .is_some_and(|id| id.eq_ignore_ascii_case(cid))
                    })?;
                let path = self.previews.get(&attachment.id)?;
                let size = self.preview_sizes.get(&attachment.id).copied();
                sized(img(path.clone()), image, size)
            }
            ImageSource::Remote(url) => match (walk.images_on, self.remote_images.get(url)) {
                (true, Some(RemoteImage::Loaded(cached))) => {
                    sized(img(cached.path.clone()), image, cached.size)
                }
                (true, Some(RemoteImage::Loading) | None) => {
                    placeholder(&image.alt, "Loading image…")?
                }
                _ => placeholder(&image.alt, "")?,
            },
        };
        let Some(link) = image.link else {
            return Some(element);
        };
        let other = walk.other.clone();
        let id = format!("image-link-{}", walk.mail.0);
        Some(
            div()
                .id(ElementId::NamedInteger(id.into(), number as u64))
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, window, cx| match &other {
                    Some(document) => this.open_link_in(document, link, window, cx),
                    None => this.open_link(link, window, cx),
                }))
                .child(element)
                .into_any_element(),
        )
    }
}

/// Consecutive images side by side, wrapping.
fn image_row(images: Vec<AnyElement>) -> AnyElement {
    if images.len() == 1 {
        return images.into_iter().next().expect("one image");
    }
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .children(images)
        .into_any_element()
}

/// An image at its size, never wider than the pane, keeping its shape.
fn sized(image: gpui::Img, spec: &Image, natural: Option<(u32, u32)>) -> AnyElement {
    let (width, height) = match natural {
        Some((w, h)) => (Some(w as f32), Some(h as f32)),
        None => (spec.width, spec.height),
    };
    match (width, height) {
        (Some(w), Some(h)) if w > 0.0 && h > 0.0 => {
            let shown = spec.width.unwrap_or(w).max(1.0);
            div()
                .w_full()
                .max_w(px(shown))
                .aspect_ratio(w / h)
                .child(image.size_full())
                .into_any_element()
        }
        _ => image.max_w_full().into_any_element(),
    }
}

/// What stands in for an image that isn't shown: its description, if any.
fn placeholder(alt: &str, fallback: &str) -> Option<AnyElement> {
    let text = if alt.trim().is_empty() {
        fallback
    } else {
        alt.trim()
    };
    if text.is_empty() {
        return None;
    }
    Some(
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .border_1()
            .border_color(theme::BORDER)
            .text_xs()
            .text_color(theme::TEXT_FAINT)
            .child(format!("[{text}]"))
            .into_any_element(),
    )
}

/// The highlights of a text block: its styled runs, plus the selection.
fn highlights(
    block: &TextBlock,
    selected: Option<Range<usize>>,
    palette: Palette,
) -> Vec<(Range<usize>, HighlightStyle)> {
    let mut cuts = vec![0, block.text.len()];
    for run in &block.runs {
        cuts.extend([run.range.start, run.range.end]);
    }
    if let Some(selected) = &selected {
        cuts.extend([selected.start, selected.end]);
    }
    cuts.sort_unstable();
    cuts.dedup();
    let mut out = Vec::new();
    for pair in cuts.windows(2) {
        let range = pair[0]..pair[1];
        if range.is_empty()
            || !block.text.is_char_boundary(range.start)
            || !block.text.is_char_boundary(range.end)
        {
            continue;
        }
        let mut style = block
            .runs
            .iter()
            .find(|run| run.range.start <= range.start && range.end <= run.range.end)
            .map(|run| run_style(&run.style, palette))
            .unwrap_or_default();
        if selected
            .as_ref()
            .is_some_and(|selected| selected.start <= range.start && range.end <= selected.end)
        {
            style.background_color = Some(theme::TEXT_SELECTION.into());
        }
        if style != HighlightStyle::default() {
            out.push((range, style));
        }
    }
    out
}

fn run_style(style: &html::Style, palette: Palette) -> HighlightStyle {
    let color = palette
        .text(style.color)
        .or_else(|| style.link.map(|_| palette.link()));
    HighlightStyle {
        color,
        font_weight: style.bold.then_some(FontWeight::BOLD),
        font_style: style.italic.then_some(FontStyle::Italic),
        background_color: style.background.and_then(|color| palette.background(color)),
        underline: style.underline.then_some(UnderlineStyle {
            thickness: px(1.),
            color,
            wavy: false,
        }),
        strikethrough: style.strike.then_some(StrikethroughStyle {
            thickness: px(1.),
            color,
        }),
        fade_out: None,
    }
}

/// The byte offset under `position` in a laid-out text, on a character
/// boundary of `text` (when given).
fn offset_at(layout: &TextLayout, position: gpui::Point<gpui::Pixels>, text: &str) -> usize {
    let offset = layout
        .index_for_position(position)
        .unwrap_or_else(|nearest| nearest);
    if text.is_empty() {
        return offset;
    }
    let mut offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

fn link_at(links: &[(Range<usize>, usize)], offset: usize) -> Option<usize> {
    links
        .iter()
        .find(|(range, _)| range.contains(&offset))
        .map(|(_, link)| *link)
}

/// The word around `offset`.
fn word_at(text: &str, offset: usize) -> Range<usize> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let offset = offset.min(text.len());
    let start = text[..offset]
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_word(*c))
        .last()
        .map_or(offset, |(at, _)| at);
    let end = text[offset..]
        .char_indices()
        .find(|(_, c)| !is_word(*c))
        .map_or(text.len(), |(at, _)| offset + at);
    start..end
}

/// The text of a selection: the selected parts of its blocks, a line each.
pub(super) fn selected_text(document: &Document, selection: &Selection) -> String {
    let blocks = document.text_blocks();
    let (start, end) = selection.ordered();
    (start.block..=end.block.min(blocks.len().saturating_sub(1)))
        .filter_map(|index| {
            let block = blocks.get(index)?;
            let range = selection.within(index, block.text.len())?;
            block.text.get(range)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn image_format(bytes: &[u8]) -> Option<ImageFormat> {
    Some(if bytes.starts_with(b"\x89PNG") {
        ImageFormat::Png
    } else if bytes.starts_with(&[0xff, 0xd8]) {
        ImageFormat::Jpeg
    } else if bytes.starts_with(b"GIF8") {
        ImageFormat::Gif
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        ImageFormat::Webp
    } else if bytes.starts_with(b"BM") {
        ImageFormat::Bmp
    } else {
        return None;
    })
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// A new message from a `mailto:` address (`to?subject=…&body=…`).
fn mailto_draft(address: &str) -> Draft {
    let (to, query) = address.split_once('?').unwrap_or((address, ""));
    let mut draft = Draft {
        to: percent_decode(to),
        ..Draft::default()
    };
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let value = percent_decode(&value.replace('+', " "));
        match key.to_ascii_lowercase().as_str() {
            "subject" => draft.subject = value,
            "body" => draft.body = value,
            "cc" => draft.cc = value,
            _ => {}
        }
    }
    draft
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = text.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(block: usize, offset: usize) -> TextPoint {
        TextPoint { block, offset }
    }

    #[test]
    fn selections_span_blocks_in_either_direction() {
        let document = html::plain("Erster Absatz\n\nZweiter Absatz\n\nDritter");
        let backwards = Selection {
            anchor: point(2, 3),
            head: point(0, 7),
        };
        assert_eq!(
            selected_text(&document, &backwards),
            "Absatz\nZweiter Absatz\nDri"
        );
        assert_eq!(backwards.within(1, 14), Some(0..14));
        assert_eq!(backwards.within(3, 5), None);
        let empty = Selection {
            anchor: point(1, 2),
            head: point(1, 2),
        };
        assert_eq!(empty.within(1, 14), None);
    }

    #[test]
    fn words_and_mailto_links() {
        assert_eq!(word_at("Hallo Welt!", 7), 6..10);
        assert_eq!(word_at("Grüße, Max", 2), 0..7);
        let draft = mailto_draft("anna@example.com?subject=Hallo%20du&body=Zeile+1");
        assert_eq!(draft.to, "anna@example.com");
        assert_eq!(draft.subject, "Hallo du");
        assert_eq!(draft.body, "Zeile 1");
    }

    #[test]
    fn selection_and_styles_merge_into_highlights() {
        let document = html::parse("<p>ab<b>cd</b>ef</p>");
        let block = document.text_blocks()[0].clone();
        let highlights = highlights(&block, Some(1..3), Palette::Dark);
        let ranges: Vec<Range<usize>> = highlights.iter().map(|(r, _)| r.clone()).collect();
        assert_eq!(ranges, [1..2, 2..3, 3..4]);
        assert!(
            highlights[1].1.font_weight.is_some() && highlights[1].1.background_color.is_some()
        );
        assert!(highlights[2].1.background_color.is_none());
    }
}
