//! HTML → [`Document`]: one walk over the parsed tree with the CSS that
//! matters for mail (hidden parts, colors, weights, alignment, sizes).

use std::sync::Arc;

use base64::Engine as _;
use scraper::{ElementRef, Html, Node};

use super::color::{Color, ColorValue};
use super::css::{self, Declaration, Sheet};
use super::{
    Align, Block, Cell, Document, Image, ImageSource, Link, Run, Style, TextBlock, TextKind,
};

/// Longer HTML is cut before parsing (the rest of a mail that size is
/// tracking markup and spacers anyway).
const MAX_HTML: usize = 2 * 1024 * 1024;
/// Deeper elements are dropped: some mail nests tables dozens of levels,
/// nothing sane nests hundreds.
const MAX_DEPTH: usize = 200;
/// Inline `data:` images above this are left out.
const MAX_DATA_IMAGE: usize = 2 * 1024 * 1024;
/// The pane's text size in CSS pixels.
const BASE_SIZE: f32 = 16.0;

/// Elements whose content never shows.
const SKIPPED: &[&str] = &[
    "head", "script", "style", "title", "meta", "link", "noscript", "template", "svg", "math",
    "object", "embed", "iframe", "frame", "frameset", "input", "select", "textarea", "option",
    "canvas", "video", "audio", "map", "area", "base", "applet", "button", "head", "xml",
];

/// Elements that start and end a block of their own.
const BLOCKS: &[&str] = &[
    "address",
    "article",
    "aside",
    "body",
    "caption",
    "center",
    "dd",
    "details",
    "dialog",
    "div",
    "dl",
    "dt",
    "fieldset",
    "figcaption",
    "figure",
    "footer",
    "form",
    "header",
    "hgroup",
    "html",
    "li",
    "main",
    "nav",
    "p",
    "section",
    "summary",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "tr",
    "legend",
    "pre",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "blockquote",
    "ul",
    "ol",
    "hr",
];

pub fn parse(html: &str) -> Document {
    let dom = Html::parse_document(cut(html, MAX_HTML));
    let sheet = Sheet::for_document(&dom);
    let mut converter = Converter {
        sheet: &sheet,
        document: Document::default(),
        stack: vec![Frame::default()],
    };
    converter.element(dom.root_element(), &Inherited::default(), 0);
    converter.finish()
}

fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// What an element passes on to its content.
#[derive(Clone)]
struct Inherited {
    style: Style,
    align: Align,
    pre: bool,
    heading: Option<u8>,
    /// Font size in CSS pixels.
    size: f32,
}

impl Default for Inherited {
    fn default() -> Self {
        Self {
            style: Style::default(),
            align: Align::Start,
            pre: false,
            heading: None,
            size: BASE_SIZE,
        }
    }
}

/// A container being filled: the blocks so far and the open paragraph.
#[derive(Default)]
struct Frame {
    blocks: Vec<Block>,
    paragraph: Paragraph,
}

#[derive(Default)]
struct Paragraph {
    block: TextBlock,
    /// A collapsed space waiting for the next visible character, with the
    /// style it was written in.
    space: Option<Style>,
}

struct Converter<'a> {
    sheet: &'a Sheet,
    document: Document,
    stack: Vec<Frame>,
}

/// The CSS properties (and attributes) of one element that matter here.
#[derive(Default)]
struct Computed {
    hidden: bool,
    color: Option<ColorValue>,
    background: Option<ColorValue>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strike: Option<bool>,
    mono: bool,
    align: Option<Align>,
    size: Option<f32>,
    pre: Option<bool>,
    width: Option<f32>,
    height: Option<f32>,
}

impl Computed {
    fn of(element: &ElementRef, declarations: &[Declaration]) -> Self {
        let mut computed = Computed::default();
        let attr = |name: &str| element.value().attr(name).map(str::trim);
        if attr("hidden").is_some() {
            computed.hidden = true;
        }
        if let Some(color) = attr("color").and_then(Color::parse) {
            computed.color = Some(color);
        }
        if let Some(background) = attr("bgcolor").and_then(Color::parse) {
            computed.background = Some(background);
        }
        if let Some(align) = attr("align").and_then(align) {
            computed.align = Some(align);
        }
        if attr("face").is_some_and(is_monospace) {
            computed.mono = true;
        }
        computed.width = attr("width").and_then(css::px);
        computed.height = attr("height").and_then(css::px);

        let mut display_none = false;
        let mut invisible = false;
        let mut zero_height = false;
        let mut overflow_hidden = false;
        for declaration in declarations {
            let value = declaration.value.trim();
            let lower = value.to_ascii_lowercase();
            match declaration.property.as_str() {
                "display" => display_none = lower == "none",
                "visibility" => invisible = lower == "hidden" || lower == "collapse",
                "opacity" => invisible = value.parse::<f32>().is_ok_and(|o| o <= 0.01),
                "font-size" => match css::font_size(value) {
                    Some(size) if size <= 1.0 => invisible = true,
                    Some(size) => {
                        invisible = false;
                        computed.size = Some(size);
                    }
                    None => {}
                },
                "max-height" | "height" => {
                    zero_height = css::px(value).is_some_and(|h| h <= 0.0);
                    if declaration.property == "height" {
                        computed.height = css::px(value).or(computed.height);
                    }
                }
                "width" => computed.width = css::px(value).or(computed.width),
                "overflow" | "overflow-y" => overflow_hidden = lower == "hidden",
                "color" => computed.color = Color::parse(value).or(computed.color),
                "background-color" => {
                    computed.background = Color::parse(value).or(computed.background);
                }
                "background" => {
                    if let Some(color) = value.split_whitespace().find_map(Color::parse) {
                        computed.background = Some(color);
                    }
                }
                "font-weight" => {
                    computed.bold = match lower.as_str() {
                        "bold" | "bolder" => Some(true),
                        "normal" | "lighter" => Some(false),
                        number => number.parse::<u32>().ok().map(|weight| weight >= 600),
                    }
                    .or(computed.bold);
                }
                "font-style" => computed.italic = Some(lower == "italic" || lower == "oblique"),
                "text-decoration" | "text-decoration-line" => {
                    computed.underline = Some(lower.contains("underline"));
                    computed.strike = Some(lower.contains("line-through"));
                }
                "text-align" => computed.align = align(&lower).or(computed.align),
                "font-family" => computed.mono = is_monospace(&lower),
                "white-space" => computed.pre = Some(lower.starts_with("pre")),
                _ => {}
            }
        }
        computed.hidden |= display_none || invisible || (zero_height && overflow_hidden);
        computed
    }
}

fn align(value: &str) -> Option<Align> {
    match value.to_ascii_lowercase().as_str() {
        "left" | "start" | "justify" => Some(Align::Start),
        "center" | "middle" => Some(Align::Center),
        "right" | "end" => Some(Align::End),
        _ => None,
    }
}

fn is_monospace(family: &str) -> bool {
    let family = family.to_ascii_lowercase();
    ["monospace", "courier", "consolas", "menlo", "monaco"]
        .iter()
        .any(|name| family.contains(name))
}

/// Characters that only pad or join (preheader filler, soft hyphens).
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{200b}' | '\u{200c}' | '\u{200d}' | '\u{2060}' | '\u{feff}' | '\u{034f}' | '\u{00ad}'
    )
}

impl Converter<'_> {
    fn finish(mut self) -> Document {
        self.end_paragraph();
        let frame = self.stack.pop().expect("the root frame");
        self.document.blocks = frame.blocks;
        self.document
    }

    fn frame(&mut self) -> &mut Frame {
        self.stack.last_mut().expect("a frame")
    }

    fn push_block(&mut self, block: Block) {
        self.end_paragraph();
        self.frame().blocks.push(block);
    }

    /// Collects what `fill` adds into blocks of their own.
    fn collect(&mut self, fill: impl FnOnce(&mut Self)) -> Vec<Block> {
        self.stack.push(Frame::default());
        fill(self);
        self.end_paragraph();
        self.stack.pop().expect("the pushed frame").blocks
    }

    fn end_paragraph(&mut self) {
        let paragraph = std::mem::take(&mut self.frame().paragraph);
        let mut block = paragraph.block;
        let end = block.text.trim_end().len();
        if end == 0 {
            return;
        }
        block.text.truncate(end);
        block.runs.retain_mut(|run| {
            run.range.end = run.range.end.min(end);
            run.range.start < run.range.end
        });
        self.frame().blocks.push(Block::Text(block));
    }

    fn line_break(&mut self) {
        let paragraph = &mut self.frame().paragraph;
        paragraph.space = None;
        // Leading breaks are padding.
        if !paragraph.block.text.is_empty() {
            // At most one empty line in a row.
            if !paragraph.block.text.ends_with("\n\n") {
                paragraph.block.text.push('\n');
            }
        }
    }

    fn text(&mut self, text: &str, inherited: &Inherited) {
        let style = inherited.style;
        let mut visible = String::with_capacity(text.len());
        let paragraph = &mut self.stack.last_mut().expect("a frame").paragraph;
        if inherited.pre {
            for c in text.chars().filter(|c| !is_invisible(*c) && *c != '\r') {
                visible.push(if c == '\t' { ' ' } else { c });
            }
            if !visible.is_empty() {
                Self::append(paragraph, &visible, style, inherited);
            }
        } else {
            for c in text.chars() {
                if is_invisible(c) {
                    continue;
                }
                if c.is_whitespace() || c == '\u{a0}' {
                    let has_text = !paragraph.block.text.is_empty() || !visible.is_empty();
                    let after_break = visible.is_empty() && paragraph.block.text.ends_with('\n');
                    if has_text && !after_break && paragraph.space.is_none() {
                        paragraph.space = Some(style);
                    }
                    continue;
                }
                if let Some(space_style) = paragraph.space.take() {
                    if !visible.is_empty() {
                        visible.push(' ');
                    } else {
                        Self::append(paragraph, " ", space_style, inherited);
                    }
                }
                visible.push(c);
            }
            if !visible.is_empty() {
                Self::append(paragraph, &visible, style, inherited);
            }
        }
        if let Some(link) = style.link
            && let Some(link) = self.document.links.get_mut(link)
        {
            if !link.text.is_empty() && !visible.is_empty() {
                link.text.push(' ');
            }
            link.text.push_str(visible.trim());
        }
    }

    fn append(paragraph: &mut Paragraph, text: &str, style: Style, inherited: &Inherited) {
        let block = &mut paragraph.block;
        if block.text.is_empty() {
            block.kind = match inherited.heading {
                Some(level) => TextKind::Heading(level),
                None if inherited.pre => TextKind::Preformatted,
                None => TextKind::Paragraph,
            };
            block.align = inherited.align;
            block.size = (inherited.size / BASE_SIZE).clamp(0.75, 2.0);
        }
        let start = block.text.len();
        block.text.push_str(text);
        if style.is_plain() {
            return;
        }
        let end = block.text.len();
        match block.runs.last_mut() {
            Some(run) if run.range.end == start && run.style == style => run.range.end = end,
            _ => block.runs.push(Run {
                range: start..end,
                style,
            }),
        }
    }

    fn children(&mut self, element: ElementRef, inherited: &Inherited, depth: usize) {
        for child in element.children() {
            match child.value() {
                Node::Text(text) => self.text(text, inherited),
                Node::Element(_) => {
                    if let Some(child) = ElementRef::wrap(child) {
                        self.element(child, inherited, depth + 1);
                    }
                }
                _ => {}
            }
        }
    }

    fn element(&mut self, element: ElementRef, inherited: &Inherited, depth: usize) {
        let name = element.value().name();
        if depth > MAX_DEPTH || SKIPPED.contains(&name) {
            return;
        }
        let declarations = self
            .sheet
            .declarations_for(element.id(), element.value().attr("style"));
        let computed = Computed::of(&element, &declarations);
        if computed.hidden {
            if name == "img" && remote(element.value().attr("src")).is_some() {
                self.document.trackers += 1;
            }
            return;
        }
        let mut own = inherited.clone();
        self.apply(name, &element, &computed, &mut own);

        match name {
            "br" => self.line_break(),
            "img" => self.image(&element, &computed, &own),
            "hr" => self.push_block(Block::Rule),
            "ul" | "ol" => self.list(element, &own, depth, name == "ol"),
            "blockquote" => {
                let blocks = self.collect(|this| this.children(element, &own, depth));
                if !blocks.is_empty() {
                    self.push_block(Block::Quote(blocks));
                }
            }
            "table" if is_data_table(&element) => self.table(element, &own, depth),
            "pre" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.block(element, &computed, &own, depth);
            }
            _ if BLOCKS.contains(&name) => self.block(element, &computed, &own, depth),
            _ => self.children(element, &own, depth),
        }
    }

    /// Tag defaults, then CSS, onto what the element passes on.
    fn apply(
        &mut self,
        name: &str,
        element: &ElementRef,
        computed: &Computed,
        own: &mut Inherited,
    ) {
        let style = &mut own.style;
        match name {
            "b" | "strong" | "th" => style.bold = true,
            "i" | "em" | "cite" | "var" | "dfn" => style.italic = true,
            "u" | "ins" => style.underline = true,
            "s" | "strike" | "del" => style.strike = true,
            "code" | "tt" | "kbd" | "samp" => style.mono = true,
            "mark" => style.background = Some(Color::rgb(0xff, 0xe0, 0x66)),
            "small" => own.size *= 0.85,
            "big" => own.size *= 1.2,
            "center" => own.align = Align::Center,
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                let level = name.as_bytes()[1] - b'0';
                own.heading = Some(level);
                style.bold = true;
                own.size = match level {
                    1 => 24.0,
                    2 => 20.0,
                    3 => 18.0,
                    _ => BASE_SIZE,
                };
            }
            "pre" => {
                own.pre = true;
                style.mono = true;
            }
            "a" => {
                let href = element.value().attr("href").map(str::trim);
                if let Some(href) = href.filter(|href| allowed_link(href)) {
                    let index = self.document.links.len();
                    self.document.links.push(Link {
                        href: href.to_string(),
                        text: String::new(),
                    });
                    style.link = Some(index);
                    style.underline = true;
                    // Like a browser: links have their own color unless the
                    // link itself sets one (below), not the text's around them.
                    style.color = None;
                }
            }
            _ => {}
        }
        if let Some(bold) = computed.bold {
            style.bold = bold;
        }
        if let Some(italic) = computed.italic {
            style.italic = italic;
        }
        if let Some(underline) = computed.underline {
            style.underline = underline;
        }
        if let Some(strike) = computed.strike {
            style.strike = strike;
        }
        if computed.mono {
            style.mono = true;
        }
        match computed.color {
            Some(ColorValue::Color(color)) => style.color = Some(color),
            Some(ColorValue::Transparent) | None => {}
        }
        // A background on inline text highlights it; blocks get a box.
        if !BLOCKS.contains(&name) {
            match computed.background {
                Some(ColorValue::Color(color)) if !color.is_paper() => {
                    style.background = Some(color);
                }
                _ => {}
            }
        } else {
            style.background = None;
        }
        if let Some(align) = computed.align {
            own.align = align;
        }
        if let Some(size) = computed.size {
            own.size = size;
        }
        if let Some(pre) = computed.pre {
            own.pre = pre;
        }
    }

    /// An element of its own block, in a box if it has a background.
    fn block(&mut self, element: ElementRef, computed: &Computed, own: &Inherited, depth: usize) {
        self.end_paragraph();
        let background = match computed.background {
            Some(ColorValue::Color(color)) if !color.is_paper() => Some(color),
            _ => None,
        };
        match background {
            Some(background) => {
                let blocks = self.collect(|this| this.children(element, own, depth));
                if !blocks.is_empty() {
                    self.push_block(Block::Box { background, blocks });
                }
            }
            None => {
                self.children(element, own, depth);
                self.end_paragraph();
            }
        }
    }

    fn list(&mut self, element: ElementRef, own: &Inherited, depth: usize, ordered: bool) {
        let start = element
            .value()
            .attr("start")
            .and_then(|start| start.trim().parse().ok())
            .unwrap_or(1);
        let mut items = Vec::new();
        for child in element.children().filter_map(ElementRef::wrap) {
            let item = self.collect(|this| {
                if child.value().name() == "li" {
                    this.children(child, own, depth + 1);
                } else {
                    this.element(child, own, depth + 1);
                }
            });
            if !item.is_empty() {
                items.push(item);
            }
        }
        if !items.is_empty() {
            self.push_block(Block::List {
                ordered,
                start,
                items,
            });
        }
    }

    fn table(&mut self, element: ElementRef, own: &Inherited, depth: usize) {
        let mut grid: Vec<Vec<Cell>> = Vec::new();
        for row in rows(&element) {
            let mut cells = Vec::new();
            for cell in row {
                let declarations = self
                    .sheet
                    .declarations_for(cell.id(), cell.value().attr("style"));
                let computed = Computed::of(&cell, &declarations);
                if computed.hidden {
                    continue;
                }
                let mut inner = own.clone();
                let header = cell.value().name() == "th";
                self.apply(cell.value().name(), &cell, &computed, &mut inner);
                let blocks = self.collect(|this| this.children(cell, &inner, depth + 2));
                let background = match computed.background {
                    Some(ColorValue::Color(color)) if !color.is_paper() => Some(color),
                    _ => None,
                };
                cells.push(Cell {
                    blocks,
                    header,
                    background,
                });
            }
            if cells.iter().any(|cell| !cell.blocks.is_empty()) {
                grid.push(cells);
            }
        }
        // Columns that are empty in every row were spacers.
        let columns = grid.iter().map(Vec::len).max().unwrap_or(0);
        let empty: Vec<usize> = (0..columns)
            .filter(|&column| {
                grid.iter()
                    .all(|row| row.get(column).is_none_or(|cell| cell.blocks.is_empty()))
            })
            .collect();
        for row in &mut grid {
            for &column in empty.iter().rev() {
                if column < row.len() {
                    row.remove(column);
                }
            }
        }
        if !grid.is_empty() {
            self.push_block(Block::Table(grid));
        }
    }

    fn image(&mut self, element: &ElementRef, computed: &Computed, own: &Inherited) {
        let attr = |name: &str| element.value().attr(name).map(str::trim);
        let Some(src) = attr("src").filter(|src| !src.is_empty()) else {
            return;
        };
        let (width, height) = (computed.width, computed.height);
        let source = if let Some(id) = strip_prefix_ignore_case(src, "cid:") {
            ImageSource::Cid(id.trim_matches(['<', '>']).to_string())
        } else if let Some(url) = remote(Some(src)) {
            if is_tracker(url, width, height) {
                self.document.trackers += 1;
                return;
            }
            if !self.document.remote_images.iter().any(|known| known == url) {
                self.document.remote_images.push(url.to_string());
            }
            ImageSource::Remote(url.to_string())
        } else if let Some(bytes) = data_image(src) {
            ImageSource::Data(bytes)
        } else {
            return;
        };
        self.push_block(Block::Image(Image {
            source,
            alt: attr("alt").unwrap_or_default().to_string(),
            width,
            height,
            link: own.style.link,
        }));
    }
}

fn strip_prefix_ignore_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let head = text.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// The address of a remote (http/https) image.
fn remote(src: Option<&str>) -> Option<&str> {
    // Relative and protocol-relative addresses have no page to be relative
    // to in a mail, so they never load.
    let src = src?.trim();
    let lower = src.get(..8).unwrap_or(src).to_ascii_lowercase();
    (lower.starts_with("https://") || lower.starts_with("http://")).then_some(src)
}

fn allowed_link(href: &str) -> bool {
    let lower = href.get(..8).unwrap_or(href).to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

/// Tiny or typical open-tracking images: counted, never shown or loaded.
fn is_tracker(url: &str, width: Option<f32>, height: Option<f32>) -> bool {
    if width.is_some_and(|w| w <= 3.0) || height.is_some_and(|h| h <= 3.0) {
        return true;
    }
    let lower = url.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        "/track/open",
        "/open.aspx",
        "/wf/open",
        "/e/o/",
        "/o.gif",
        "/t.gif",
        "/pixel",
        "pixel.gif",
        "beacon",
        "/open?",
        "/open/",
        "tracking.",
        "/trk/",
        "openrate",
    ];
    PATTERNS.iter().any(|pattern| lower.contains(pattern))
}

/// The bytes of a `data:image/…;base64,…` address.
fn data_image(src: &str) -> Option<Arc<[u8]>> {
    let rest = strip_prefix_ignore_case(src, "data:")?;
    let (header, data) = rest.split_once(',')?;
    let header = header.to_ascii_lowercase();
    if !header.starts_with("image/") || !header.ends_with(";base64") || header.contains("svg") {
        return None;
    }
    if data.len() > MAX_DATA_IMAGE * 4 / 3 + 4 {
        return None;
    }
    let compact: String = data.chars().filter(|c| !c.is_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD_NO_PAD
        .decode(compact.trim_end_matches('='))
        .ok()?;
    Some(bytes.into())
}

/// The rows of a table, with their cells (`td`/`th`), skipping nested tables.
fn rows<'a>(table: &ElementRef<'a>) -> Vec<Vec<ElementRef<'a>>> {
    let mut rows = Vec::new();
    for child in table.children().filter_map(ElementRef::wrap) {
        match child.value().name() {
            "tr" => rows.push(cells(&child)),
            "thead" | "tbody" | "tfoot" => {
                for row in child.children().filter_map(ElementRef::wrap) {
                    if row.value().name() == "tr" {
                        rows.push(cells(&row));
                    }
                }
            }
            _ => {}
        }
    }
    rows
}

fn cells<'a>(row: &ElementRef<'a>) -> Vec<ElementRef<'a>> {
    row.children()
        .filter_map(ElementRef::wrap)
        .filter(|cell| matches!(cell.value().name(), "td" | "th"))
        .collect()
}

/// Whether a table holds data (shown as a grid) rather than layout (read
/// cell by cell): header cells, a border, or a small grid of short text.
fn is_data_table(table: &ElementRef) -> bool {
    let attr = |name: &str| table.value().attr(name).map(str::trim);
    if attr("role").is_some_and(|role| role.eq_ignore_ascii_case("presentation")) {
        return false;
    }
    let rows = rows(table);
    let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
    if rows.len() < 2 || columns < 2 {
        return false;
    }
    let mut header = false;
    let mut longest = 0;
    for cell in rows.iter().flatten() {
        // Images or nested tables: layout.
        if cell
            .descendants()
            .filter_map(ElementRef::wrap)
            .any(|inner| matches!(inner.value().name(), "table" | "img" | "p" | "div"))
        {
            return false;
        }
        header |= cell.value().name() == "th";
        longest = longest.max(cell.text().map(str::len).sum::<usize>());
    }
    let bordered = attr("border")
        .and_then(|border| border.parse::<u32>().ok())
        .is_some_and(|border| border > 0);
    (header || bordered || columns <= 6) && longest <= 200
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(document: &Document) -> Vec<String> {
        document
            .text_blocks()
            .iter()
            .map(|block| block.text.clone())
            .collect()
    }

    #[test]
    fn paragraphs_collapse_whitespace_and_keep_breaks() {
        let document = parse(
            "<html><head><title>x</title><style>p{color:#333}</style></head><body>\
             <p>  Hallo   <b>Welt</b>,\n  wie geht's?  </p>\
             <div>Zeile 1<br>Zeile 2<br><br><br>Zeile 3</div>\
             <p>&nbsp;</p><script>alert(1)</script></body></html>",
        );
        assert_eq!(
            texts(&document),
            ["Hallo Welt, wie geht's?", "Zeile 1\nZeile 2\n\nZeile 3"]
        );
        let Block::Text(first) = &document.blocks[0] else {
            panic!("{document:?}")
        };
        // "Welt" bold, every run colored by the sheet.
        let bold: Vec<&str> = first
            .runs
            .iter()
            .filter(|run| run.style.bold)
            .map(|run| &first.text[run.range.clone()])
            .collect();
        assert_eq!(bold, ["Welt"]);
        assert!(
            first
                .runs
                .iter()
                .all(|run| run.style.color == Some(Color::rgb(0x33, 0x33, 0x33)))
        );
    }

    #[test]
    fn hidden_preheaders_and_trackers_disappear() {
        let document = parse(
            "<style>.pre { display:none !important }</style>\
             <div class=pre>Preheader text &zwnj;&nbsp;&zwnj;</div>\
             <div style='max-height:0;overflow:hidden'>also hidden</div>\
             <span style='font-size:0'>tiny</span>\
             <p>Sichtbar\u{200c}\u{034f}</p>\
             <img src='https://t.example/open?id=1' width=1 height=1>\
             <img src='https://t.example/x.png' style='display:none'>\
             <img src='https://cdn.example/logo.png' alt='Logo' width=120>\
             <img src='https://cdn.example/logo.png'>\
             <img src='cid:part1@example.com' alt=Bild>",
        );
        assert_eq!(texts(&document), ["Sichtbar"]);
        assert_eq!(document.trackers, 2);
        assert_eq!(document.remote_images, ["https://cdn.example/logo.png"]);
        let images: Vec<&ImageSource> = document
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::Image(image) => Some(&image.source),
                _ => None,
            })
            .collect();
        assert_eq!(images.len(), 3);
        assert_eq!(images[2], &ImageSource::Cid("part1@example.com".into()));
    }

    #[test]
    fn links_lists_quotes_and_headings() {
        let document = parse(
            "<h2>Neuigkeiten</h2>\
             <ul><li>Eins <a href='https://example.com/a'>mehr</a></li><li>Zwei</li></ul>\
             <ol start=3><li>Drei</li></ol>\
             <blockquote>Zitat</blockquote>\
             <a href='javascript:alert(1)'>kein Link</a> <a href='mailto:a@b.c'>Mail</a>",
        );
        assert!(matches!(
            &document.blocks[0],
            Block::Text(TextBlock {
                kind: TextKind::Heading(2),
                ..
            })
        ));
        assert!(
            matches!(&document.blocks[1], Block::List { ordered: false, items, .. } if items.len() == 2)
        );
        assert!(matches!(
            &document.blocks[2],
            Block::List {
                ordered: true,
                start: 3,
                ..
            }
        ));
        assert!(matches!(&document.blocks[3], Block::Quote(_)));
        assert_eq!(
            document
                .links
                .iter()
                .map(|link| (link.href.as_str(), link.text.as_str()))
                .collect::<Vec<_>>(),
            [("https://example.com/a", "mehr"), ("mailto:a@b.c", "Mail")]
        );
        assert_eq!(texts(&document).last().unwrap(), "kein Link Mail");

        // Links don't take the text color around them, only their own.
        let colored = parse(
            "<p style='color:#333'>a <a href='https://x.example'>b</a> \
             <a href='https://y.example' style='color:#fff'>c</a></p>",
        );
        let Block::Text(block) = &colored.blocks[0] else {
            panic!()
        };
        let link_colors: Vec<Option<Color>> = block
            .runs
            .iter()
            .filter(|run| run.style.link.is_some())
            .map(|run| run.style.color)
            .collect();
        assert_eq!(link_colors, [None, Some(Color::WHITE)]);
    }

    #[test]
    fn layout_tables_read_cell_by_cell_data_tables_stay_grids() {
        let document = parse(
            "<table role=presentation><tr><td><img src='https://x.example/a.png'></td>\
             <td bgcolor='#fff3cd'><p>Hinweis</p></td></tr></table>\
             <table><tr><th>Artikel</th><th></th><th>Preis</th></tr>\
             <tr><td>Buch</td><td></td><td>12 €</td></tr></table>",
        );
        assert!(matches!(&document.blocks[0], Block::Image(_)));
        assert!(matches!(&document.blocks[1], Block::Box { blocks, .. } if blocks.len() == 1));
        let Block::Table(rows) = &document.blocks[2] else {
            panic!("{:?}", document.blocks)
        };
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].len(), 2, "the empty spacer column is gone");
        assert!(rows[0][0].header);
    }

    #[test]
    fn preformatted_text_keeps_its_spaces() {
        let document = parse("<pre>a  b\n\tc</pre>");
        let Block::Text(block) = &document.blocks[0] else {
            panic!()
        };
        assert_eq!(block.text, "a  b\n c");
        assert_eq!(block.kind, TextKind::Preformatted);
    }

    #[test]
    fn data_images_decode_and_hostile_input_is_survived() {
        let document = parse("<img src='data:image/png;base64,iVBORw0KGgo='>");
        assert!(
            matches!(&document.blocks[0], Block::Image(Image { source: ImageSource::Data(bytes), .. }) if bytes.len() == 8)
        );
        let deep = "<div>".repeat(5000) + "tief" + &"</div>".repeat(5000);
        let _ = parse(&deep);
        let _ = parse("<table><tr><td><table><tr><td>x");
        let _ = parse("");
    }
}
