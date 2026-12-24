//! Overlay readers keep the place the renderer actually drew, not a distance
//! from a document whose height changes when the side panel opens. Navigation
//! requests a reveal; only the next complete layout knows where that choice is.

use std::ops::Range;

use super::draw::Sink;
use super::Panel;

#[derive(Default)]
pub struct Document {
    pub sink: Sink,
    spans: Vec<Span>,
    pub focus: Option<Range<usize>>,
    pub from_top: bool,
    pub follow_tail: bool,
    /// The draft overlay follows the caret's visual row while typing.
    pub follow_cursor: bool,
    /// Last content row (before the panel's hint footer) for the one
    /// "jump to latest" rule shared by reader panels and the main chat.
    pub latest_row: Option<usize>,
    /// A revealed focus is set mid-screen, the rows scrolling under it, and
    /// stops when the document's end is drawn — the way Settings › Models
    /// moves. Otherwise a reveal scrolls only as far as the focus needs.
    pub centre: bool,
}

struct Span {
    key: String,
    rows: Range<usize>,
}

impl Document {
    pub fn reader() -> Self {
        Self {
            from_top: true,
            ..Self::default()
        }
    }

    pub fn append(&mut self, key: impl Into<String>, lines: Vec<String>) -> Range<usize> {
        let mut sink = Sink::default();
        sink.extend(lines);
        self.append_sink(key, sink)
    }

    pub fn append_sink(&mut self, key: impl Into<String>, sink: Sink) -> Range<usize> {
        let start = self.sink.lines.len();
        self.sink.append(&sink);
        let rows = start..self.sink.lines.len();
        if !rows.is_empty() {
            self.spans.push(Span {
                key: key.into(),
                rows: rows.clone(),
            });
        }
        rows
    }

    /// Like [`Document::append`], each row answering the pointer with
    /// `hit(row within the lines)`.
    pub fn append_at(
        &mut self,
        key: impl Into<String>,
        lines: Vec<String>,
        hit: impl Fn(usize) -> super::draw::Hit,
    ) -> Range<usize> {
        let start = self.sink.lines.len();
        for (k, line) in lines.into_iter().enumerate() {
            self.sink.push_at(line, hit(k));
        }
        let rows = start..self.sink.lines.len();
        if !rows.is_empty() {
            self.spans.push(Span {
                key: key.into(),
                rows: rows.clone(),
            });
        }
        rows
    }

    pub fn plain(sink: Sink) -> Self {
        let rows = 0..sink.lines.len();
        Self {
            sink,
            spans: vec![Span {
                key: "body".into(),
                rows,
            }],
            from_top: true,
            ..Self::default()
        }
    }

    /// The rows a keyed part of the document occupies — for a reader that has
    /// to know where what it is showing sits on screen, such as the Shells
    /// wheel's 70% line.
    pub fn span_rows(&self, key: &str) -> Option<Range<usize>> {
        self.spans
            .iter()
            .find(|span| span.key == key)
            .map(|span| span.rows.clone())
    }

    fn anchor(&self, top: usize, width: usize) -> Option<Anchor> {
        self.spans
            .iter()
            .find(|span| span.rows.contains(&top))
            .map(|span| Anchor {
                key: span.key.clone(),
                row: top - span.rows.start,
                rows: span.rows.len(),
                width,
            })
    }

    fn anchored_top(&self, anchor: &Anchor, width: usize) -> Option<usize> {
        let span = self.spans.iter().find(|span| span.key == anchor.key)?;
        let row = if anchor.width == width {
            anchor.row
        } else {
            anchor.row.saturating_mul(span.rows.len()) / anchor.rows.max(1)
        };
        Some(span.rows.start + row.min(span.rows.len().saturating_sub(1)))
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Anchor {
    key: String,
    row: usize,
    rows: usize,
    width: usize,
}

/// The overlay's own reader state; it never borrows the transcript's anchor.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelView {
    /// Rows above the document's end, retained for wheel/page compatibility.
    pub scroll: usize,
    pub drawn_rows: usize,
    pub drawn_viewport: usize,
    pub shown: Option<Panel>,
    anchor: Option<Anchor>,
    width: usize,
    reveal: bool,
    focus_visible: bool,
    scrolled_up: bool,
    follow_cursor: bool,
    at_latest: bool,
}

impl PanelView {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn reveal(&mut self) {
        self.reveal = true;
    }

    /// Jump the active reader/draft panel to its latest/bottom row and keep
    /// following the bottom when the document grows. Never touches the chat.
    pub fn jump_to_latest(&mut self) {
        self.scroll = 0;
        self.scrolled_up = false;
        self.anchor = None;
        self.follow_cursor = false;
        self.reveal = false;
    }

    #[cfg(test)]
    pub fn focus_visible(&self) -> bool {
        self.focus_visible
    }

    pub fn at_latest(&self) -> bool {
        self.at_latest
    }

    /// The width the panel was last drawn at: a reader that must know where
    /// what it shows sits on screen builds the same document again with it.
    pub fn width(&self) -> usize {
        self.width
    }

    pub fn scroll_by(&mut self, up: bool, rows: usize) {
        let max = self.drawn_rows.saturating_sub(self.drawn_viewport);
        let next = if up {
            self.scroll.saturating_add(rows).min(max)
        } else {
            self.scroll.saturating_sub(rows)
        };
        if up && rows > 0 {
            self.scrolled_up = true;
        } else if !up && next == 0 {
            self.scrolled_up = false;
        }
        if rows > 0 {
            self.follow_cursor = false;
        }
        if next != self.scroll {
            self.scroll = next;
            self.anchor = None;
        }
        self.reveal = false;
    }

    pub fn page(&self) -> usize {
        self.drawn_viewport.max(1) / 2 + 1
    }

    pub fn top(&mut self, panel: Panel, doc: &Document, width: usize, viewport: usize) -> usize {
        let auto_scroll = super::runtime_configuration().flag("ui.auto_scroll");
        self.top_with_auto_scroll(panel, doc, width, viewport, auto_scroll)
    }

    fn top_with_auto_scroll(
        &mut self,
        panel: Panel,
        doc: &Document,
        width: usize,
        viewport: usize,
        auto_scroll: bool,
    ) -> usize {
        let viewport = viewport.max(1);
        let max = doc.sink.lines.len().saturating_sub(viewport);
        let opening = self.shown != Some(panel);
        let was_focus_visible = self.focus_visible;
        let mut top = if opening {
            self.anchor = None;
            self.scrolled_up = false;
            self.follow_cursor = doc.follow_cursor;
            if doc.from_top {
                0
            } else {
                max
            }
        } else {
            if !doc.follow_cursor {
                self.follow_cursor = false;
            }
            self.anchor
                .as_ref()
                .and_then(|anchor| doc.anchored_top(anchor, width))
                .unwrap_or_else(|| max.saturating_sub(self.scroll))
                .min(max)
        };
        let reflow = self.width != width || self.drawn_viewport != viewport;
        if !doc.follow_cursor && (opening || self.reveal || (reflow && self.focus_visible)) {
            if let (Some(focus), true) = (&doc.focus, doc.centre) {
                top = focus.start.saturating_sub(viewport / 2).min(max);
            } else if let Some(focus) = &doc.focus {
                let margin = usize::from(viewport >= 4);
                if focus.start < top + margin {
                    top = focus.start.saturating_sub(margin);
                } else if focus.end > top + viewport - margin {
                    top = if focus.len() + 2 * margin <= viewport {
                        focus.end.saturating_sub(viewport - margin)
                    } else {
                        focus.start.saturating_sub(margin)
                    };
                }
                top = top.min(max);
            }
        }
        if doc.follow_cursor && self.follow_cursor {
            if let Some(focus) = &doc.focus {
                if focus.end > top + viewport {
                    top = focus.end.saturating_sub(viewport);
                }
                if focus.start < top {
                    top = focus.start;
                }
                top = top.min(max);
            }
        }
        self.focus_visible = doc
            .focus
            .as_ref()
            .is_some_and(|focus| focus.start >= top && focus.start < top + viewport);
        self.at_latest = match doc.latest_row {
            Some(last) => last < top + viewport,
            None => doc.sink.lines.len() <= top + viewport,
        };
        // A manual scroll releases follow; returning until the caret row is
        // visible arms it again, exactly as the main chat's live edge does.
        if doc.follow_cursor && !self.follow_cursor && !was_focus_visible && self.focus_visible {
            self.follow_cursor = true;
        }
        self.shown = Some(panel);
        self.width = width;
        self.drawn_rows = doc.sink.lines.len();
        self.drawn_viewport = viewport;
        self.scroll = max.saturating_sub(top);
        // Logs still follow their newest row when at the end, and detail docs
        // with `follow_tail` follow when the reader reaches the bottom (while
        // `ui.auto_scroll` is on). Moving selection off the last item or
        // explicitly scrolling up must keep an anchor even when `top == max`, so
        // new rows never drag the reader back down.
        let focus_not_last = !doc.follow_tail
            && doc.focus.as_ref().is_some_and(|focus| {
                doc.spans.iter().any(|span| {
                    span.rows.start >= focus.end && span.key != "hint" && span.key != "hint:body"
                })
            });
        if self.reveal && top == max && !focus_not_last {
            self.scrolled_up = false;
        }
        let following_allowed = auto_scroll && (!doc.from_top || doc.follow_tail);
        self.anchor = if following_allowed && top == max && !self.scrolled_up && !focus_not_last {
            None
        } else {
            doc.anchor(top, width)
        };
        self.reveal = false;
        top
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(width: usize) -> Document {
        let mut doc = Document {
            from_top: true,
            ..Document::default()
        };
        for i in 0..30 {
            doc.append(
                format!("item:{i}"),
                vec![format!("item {i}"); if width < 80 { 4 } else { 2 }],
            );
        }
        doc
    }

    #[test]
    fn a_manual_reader_keeps_the_same_item_after_split_reflow() {
        let mut view = PanelView::default();
        let wide = document(100);
        assert_eq!(view.top(Panel::Context, &wide, 100, 10), 0);
        view.scroll_by(false, 16);
        assert_eq!(view.top(Panel::Context, &wide, 100, 10), 16);
        assert_eq!(view.top(Panel::Context, &document(60), 60, 10), 32);
        assert_eq!(view.top(Panel::Context, &wide, 100, 10), 16);
    }

    #[test]
    fn navigation_reveals_the_choice_but_pages_do_not_snap_back() {
        let mut view = PanelView::default();
        let mut doc = document(100);
        doc.focus = Some(40..42);
        view.top(Panel::Undo, &doc, 100, 10);
        view.scroll_by(true, 15);
        let reading = view.top(Panel::Undo, &doc, 100, 10);
        assert!(reading < 30);
        assert_eq!(view.top(Panel::Undo, &doc, 100, 10), reading);
        view.reveal();
        let top = view.top(Panel::Undo, &doc, 100, 10);
        assert!(top <= 40 && top + 10 >= 42);
        doc.focus = Some(2..4);
        view.reveal();
        assert!(view.top(Panel::Undo, &doc, 100, 10) <= 2);
    }

    /// Settings › Models' motion (owner, 2026-10-09): a revealed choice sits
    /// mid-screen, and the document stops scrolling once its end is drawn.
    #[test]
    fn a_centred_document_keeps_its_choice_mid_screen_until_the_end() {
        let mut view = PanelView::default();
        let mut doc = document(100);
        doc.centre = true;
        doc.focus = Some(30..32);
        view.reveal();
        assert_eq!(view.top(Panel::Undo, &doc, 100, 10), 25);
        doc.focus = Some(2..4);
        view.reveal();
        assert_eq!(view.top(Panel::Undo, &doc, 100, 10), 0);
        doc.focus = Some(58..60);
        view.reveal();
        assert_eq!(view.top(Panel::Undo, &doc, 100, 10), 50, "stops at the end");
    }

    #[test]
    fn plain_document_starts_from_top() {
        let mut sink = Sink::default();
        for i in 0..30 {
            sink.push(format!("row {i}"));
        }
        let doc = Document::plain(sink);
        assert!(doc.from_top);
        assert!(!doc.follow_tail);
        let mut view = PanelView::default();
        assert_eq!(view.top(Panel::Help, &doc, 80, 10), 0);
    }

    #[test]
    fn non_last_focus_or_upward_scroll_keeps_anchor_even_when_top_equals_max() {
        let mut doc = Document::default();
        for i in 0..8 {
            let range = doc.append(format!("log:{i}"), vec![format!("log {i}")]);
            if i == 6 {
                doc.focus = Some(range);
            }
        }
        doc.append("hint", vec![String::new()]);
        doc.append("hint:body", vec!["hint".into()]);

        let mut view = PanelView::default();
        let top1 = view.top(Panel::Logs, &doc, 80, 20);
        assert_eq!(top1, 0);
        assert!(view.anchor.is_some());

        // Growing document must keep anchored at the top rather than jumping to max.
        let mut grown = Document::default();
        for i in 0..30 {
            let range = grown.append(format!("log:{i}"), vec![format!("log {i}")]);
            if i == 6 {
                grown.focus = Some(range);
            }
        }
        grown.append("hint", vec![String::new()]);
        grown.append("hint:body", vec!["hint".into()]);
        let top2 = view.top(Panel::Logs, &grown, 80, 20);
        assert_eq!(top2, 0);

        // Even when focused on the last item, explicit scroll_by(true, ...) while top == max pauses tail follow.
        let mut short_tail = Document::default();
        for i in 0..5 {
            let range = short_tail.append(format!("log:{i}"), vec![format!("log {i}")]);
            if i == 4 {
                short_tail.focus = Some(range);
            }
        }
        let mut view2 = PanelView::default();
        assert_eq!(view2.top(Panel::Logs, &short_tail, 80, 20), 0);
        view2.scroll_by(true, 1);
        assert_eq!(view2.top(Panel::Logs, &short_tail, 80, 20), 0);
        assert!(view2.anchor.is_some());
        let mut long_tail = Document::default();
        for i in 0..30 {
            let range = long_tail.append(format!("log:{i}"), vec![format!("log {i}")]);
            if i == 29 {
                long_tail.focus = Some(range);
            }
        }
        assert_eq!(view2.top(Panel::Logs, &long_tail, 80, 20), 0);
    }

    #[test]
    fn follow_tail_tracks_bottom_when_auto_scroll_enabled_and_pauses_on_scroll_up_or_disabled() {
        let make_doc = |n: usize| {
            let mut doc = Document::reader();
            doc.follow_tail = true;
            for i in 0..n {
                doc.append(format!("line:{i}"), vec![format!("line {i}")]);
            }
            doc
        };

        let mut view = PanelView::default();
        let doc1 = make_doc(20);
        assert_eq!(
            view.top_with_auto_scroll(Panel::Shells, &doc1, 80, 10, true),
            0
        );

        // Scroll to bottom: follow_tail activates when at max.
        view.scroll_by(false, 10);
        assert_eq!(
            view.top_with_auto_scroll(Panel::Shells, &doc1, 80, 10, true),
            10
        );

        let doc2 = make_doc(25);
        assert_eq!(
            view.top_with_auto_scroll(Panel::Shells, &doc2, 80, 10, true),
            15
        );

        // Scroll up: pauses following new lines.
        view.scroll_by(true, 3);
        assert_eq!(
            view.top_with_auto_scroll(Panel::Shells, &doc2, 80, 10, true),
            12
        );
        let doc3 = make_doc(30);
        assert_eq!(
            view.top_with_auto_scroll(Panel::Shells, &doc3, 80, 10, true),
            12
        );

        // When auto_scroll is false, reaching bottom does not auto-follow new output.
        let mut view_off = PanelView::default();
        assert_eq!(
            view_off.top_with_auto_scroll(Panel::Shells, &doc1, 80, 10, false),
            0
        );
        view_off.scroll_by(false, 10);
        assert_eq!(
            view_off.top_with_auto_scroll(Panel::Shells, &doc1, 80, 10, false),
            10
        );
        assert_eq!(
            view_off.top_with_auto_scroll(Panel::Shells, &doc2, 80, 10, false),
            10
        );
    }
}
