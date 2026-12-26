//! Which rows a list too long for its panel shows.

use std::cell::Cell;

/// The first row to show of a list of `len` rows, `shown` at a time, so
/// that `selected` is on screen. The list keeps its place (`top`) while the
/// selection is on screen; past an edge it scrolls just far enough to show
/// the selection on that edge, as file explorers do.
pub(super) fn scroll_to_show(top: usize, selected: usize, shown: usize, len: usize) -> usize {
    let shown = shown.max(1);
    let top = if selected < top {
        selected
    } else if selected >= top + shown {
        selected + 1 - shown
    } else {
        top
    };
    top.min(len.saturating_sub(shown))
}

/// A list's place, for lists whose number of shown rows is known only when
/// drawing. It follows the selection, until the wheel scrolls it away; the
/// next move of the selection brings it back.
#[derive(Debug, Default, Clone)]
pub(super) struct ListScroll {
    top: Cell<usize>,
    by_wheel: bool,
}

impl ListScroll {
    /// Scrolls by `rows` (down is positive), leaving the selection where it
    /// is. Drawing stops it at the last page.
    pub fn wheel(&mut self, rows: isize) {
        self.by_wheel = true;
        self.top.set(self.top.get().saturating_add_signed(rows));
    }

    /// The selection moved: it must be on screen again.
    pub fn follow(&mut self) {
        self.by_wheel = false;
    }

    /// The first row to draw.
    pub fn first(&self, selected: usize, shown: usize, len: usize) -> usize {
        let top = if self.by_wheel {
            self.top.get().min(len.saturating_sub(shown))
        } else {
            scroll_to_show(self.top.get(), selected, shown, len)
        };
        self.top.set(top);
        top
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wheel_reaches_every_row_and_keeps_its_place() {
        let mut s = ListScroll::default();
        assert_eq!(s.first(0, 9, 16), 0);
        s.wheel(3);
        assert_eq!(s.first(0, 9, 16), 3);
        // Redrawing does not jump back to the selection.
        assert_eq!(s.first(0, 9, 16), 3);
        // Turning on past the end is not saved up.
        s.wheel(100);
        assert_eq!(s.first(0, 9, 16), 7);
        s.wheel(-1);
        assert_eq!(s.first(0, 9, 16), 6);
        s.wheel(-100);
        assert_eq!(s.first(0, 9, 16), 0);
    }

    #[test]
    fn moving_the_selection_brings_it_back() {
        let mut s = ListScroll::default();
        s.wheel(7);
        assert_eq!(s.first(1, 9, 16), 7);
        s.follow();
        assert_eq!(s.first(1, 9, 16), 1);
    }

    #[test]
    fn a_list_that_fits_stays_put() {
        let mut s = ListScroll::default();
        s.wheel(3);
        assert_eq!(s.first(0, 9, 5), 0);
    }
}
