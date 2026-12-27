//! "What's new": the changelog, shown once after an update and any time from
//! Settings → System. Text to read rather than a list to choose from, so
//! up and down scroll it.

use gpui::{div, point, prelude::*, px, rgb, AnyElement, Context, ScrollHandle, SharedString};

use super::gamepad::NavAction;
use super::icons::{icon, Icon};
use super::theme::{black, keycap, white};
use super::LauncherView;
use crate::changelog::Entry;

/// How far one press scrolls.
const STEP: f32 = 90.0;

pub struct WhatsNew {
    title: String,
    entries: Vec<Entry>,
    scroll: ScrollHandle,
}

impl WhatsNew {
    pub fn new(title: impl Into<String>, entries: Vec<Entry>) -> Self {
        Self {
            title: title.into(),
            entries,
            scroll: ScrollHandle::new(),
        }
    }

    /// Scrolls by `by` pixels (down is positive), stopping at the ends.
    fn scroll_by(&self, by: f32) {
        let at = self.scroll.offset();
        let end = self.scroll.max_offset().height;
        // GPUI's offset is how far the content moved up: 0 down to -end.
        let y = (at.y - px(by)).clamp(-end, px(0.0));
        self.scroll.set_offset(point(at.x, y));
    }

    /// True when the player is done reading.
    pub fn nav(&self, a: NavAction, u: f32) -> bool {
        match a {
            NavAction::Up => self.scroll_by(-STEP * u),
            NavAction::Down => self.scroll_by(STEP * u),
            NavAction::Confirm | NavAction::Back => return true,
            _ => {}
        }
        false
    }

    /// Whether there is more text above and below.
    fn more(&self) -> (bool, bool) {
        let y = self.scroll.offset().y;
        (y < px(-1.0), y > px(1.0) - self.scroll.max_offset().height)
    }
}

impl LauncherView {
    pub(super) fn render_whats_new(
        &self,
        n: &WhatsNew,
        (w, h): (f32, f32),
        u: f32,
        shown: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (above, below) = n.more();
        // The arrows keep their place, so the text does not jump.
        let arrow = |on: bool, i: Icon| {
            div()
                .h(px(16.0 * u))
                .flex()
                .justify_center()
                .opacity(if on { 1.0 } else { 0.0 })
                .child(icon(i, 16.0 * u, white(0.45)))
        };
        let mut text = div()
            .id("whats-new-text")
            .max_h(px(h * 0.52))
            .overflow_y_scroll()
            .track_scroll(&n.scroll)
            .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.notify()))
            .flex()
            .flex_col()
            .gap(px(22.0 * u));
        for e in &n.entries {
            let mut part =
                div()
                    .flex_none()
                    .flex()
                    .flex_col()
                    .gap(px(10.0 * u))
                    .child(super::theme::label(
                        if e.date.is_empty() {
                            e.version.clone()
                        } else {
                            format!("{} · {}", e.version, e.date)
                        },
                        14.0,
                        u,
                    ));
            for change in &e.changes {
                part = part.child(
                    div()
                        .flex()
                        .gap(px(12.0 * u))
                        .text_size(px(18.0 * u))
                        .line_height(px(26.0 * u))
                        .child(
                            div()
                                .flex_none()
                                .mt(px(11.0 * u))
                                .size(px(4.0 * u))
                                .rounded_full()
                                .bg(white(0.6)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(SharedString::from(change.clone())),
                        ),
                );
            }
            text = text.child(part);
        }

        let k_close = if self.input == super::InputMode::Gamepad {
            "B"
        } else {
            "Esc"
        };
        let hint = |k: &str, l: &str| {
            div()
                .flex()
                .items_center()
                .gap(px(8.0 * u))
                .child(keycap(k, u))
                .child(super::theme::label(l, 14.0, u).text_color(white(super::theme::TEXT_2)))
        };
        let panel = div()
            .id("whats-new")
            .occlude()
            .relative()
            .top(px((1.0 - shown) * 30.0 * u))
            .w(px((w * 0.5).clamp(560.0 * u, 900.0 * u)))
            .p(px(30.0 * u))
            .bg(rgb(0x000000))
            .border_1()
            .border_color(white(super::theme::LINE))
            .children(super::theme::crop_marks(18.0 * u, white(0.4)))
            .flex()
            .flex_col()
            .gap(px(12.0 * u))
            // Clicks inside must not close it.
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(px(34.0 * u))
                    .font_weight(gpui::FontWeight::LIGHT)
                    .child(SharedString::from(n.title.clone())),
            )
            .child(arrow(above, Icon::ChevronUp))
            .child(text)
            .child(arrow(below, Icon::ChevronDown))
            .child(
                div()
                    .flex()
                    .gap(px(26.0 * u))
                    .when(above || below, |d| d.child(hint("↑↓", "Scroll")))
                    .child(hint(k_close, "Close")),
            );

        div()
            .id("whats-new-scrim")
            .occlude()
            .absolute()
            .size_full()
            .bg(black(0.6))
            .opacity(shown)
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _, _, cx| this.close_modal(cx)))
            .child(panel)
            .into_any_element()
    }
}
