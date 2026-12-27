//! "Who's playing?": with several Steam accounts on the computer, a Steam
//! game first asks which one plays, the way a console asks for a profile.
//! The signed-in account starts the game at once; another one is signed in
//! first (Steam restarts), then the game starts by itself.

use std::path::PathBuf;
use std::time::Instant;

use gpui::{
    div, prelude::*, px, rgb, AnyElement, Context, ObjectFit, SharedString, StyledImage, Window,
};
use moonglass_core::Game;

use super::gamepad::NavAction;
use super::theme::{black, crop_marks, keycap, label, on, white, INK, LINE, TEXT_2, TEXT_3};
use super::{LauncherView, Modal, Overlay};
use crate::steam_accounts::{SteamAccounts, SIGN_IN_TO_PLAY_TIMEOUT};

const COLUMNS: usize = 5;
/// Rows shown at once; the list follows the selection past that.
const ROWS: usize = 2;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Player {
    steam_id: String,
    name: String,
    avatar: Option<PathBuf>,
    /// Signed in, or the account Steam signs in with when it starts.
    current: bool,
    /// What to know before choosing it, if anything.
    status: Option<&'static str>,
}

pub struct WhoPlays {
    game: Game,
    players: Vec<Player>,
    selected: usize,
}

impl WhoPlays {
    pub fn new(game: Game, steam: &SteamAccounts) -> Self {
        let mut can_play = Vec::new();
        let players: Vec<Player> = steam
            .accounts
            .iter()
            .map(|a| {
                let current = steam.active.as_deref() == Some(a.steam_id.as_str());
                let able = steam.account_can_play(&a.steam_id, &game);
                can_play.push(able);
                Player {
                    steam_id: a.steam_id.clone(),
                    name: a.persona_name.clone(),
                    avatar: a.avatar.clone(),
                    current,
                    status: if !able {
                        Some("May not own this game")
                    } else if current {
                        Some(if steam.live {
                            "Signed in"
                        } else {
                            "Last signed in"
                        })
                    } else if !a.remembers_password {
                        Some("Password needed")
                    } else {
                        None
                    },
                }
            })
            .collect();
        // The signed-in account, unless only another one has the game.
        let selected = (0..players.len())
            .find(|&i| players[i].current && can_play[i])
            .or_else(|| can_play.iter().position(|&able| able))
            .or_else(|| players.iter().position(|p| p.current))
            .unwrap_or(0);
        Self {
            game,
            players,
            selected,
        }
    }

    /// Returns true when the selected account was chosen.
    pub fn nav(&mut self, a: NavAction) -> bool {
        let last = self.players.len().saturating_sub(1);
        match a {
            NavAction::Left => self.selected = self.selected.saturating_sub(1),
            NavAction::Right => self.selected = (self.selected + 1).min(last),
            NavAction::Up if self.selected >= COLUMNS => self.selected -= COLUMNS,
            // Also from above a gap in the last row.
            NavAction::Down if self.selected / COLUMNS < last / COLUMNS => {
                self.selected = (self.selected + COLUMNS).min(last)
            }
            NavAction::Confirm => return !self.players.is_empty(),
            _ => {}
        }
        false
    }

    fn chosen(&self) -> Option<&Player> {
        self.players.get(self.selected)
    }

    /// The first account shown.
    fn first_shown(&self) -> usize {
        (self.selected / COLUMNS).saturating_sub(ROWS - 1) * COLUMNS
    }
}

impl LauncherView {
    pub(super) fn ask_who(&mut self, game: Game) {
        self.search_focused = false;
        self.set_modal(Modal::Who(Box::new(WhoPlays::new(game, &self.steam))));
    }

    /// The accounts changed while the question is open.
    pub(super) fn refresh_who(&mut self, cx: &mut Context<Self>) {
        let Modal::Who(p) = &self.modal else { return };
        if !self.steam.can_switch() {
            return self.close_modal(cx);
        }
        let mut fresh = WhoPlays::new(p.game.clone(), &self.steam);
        let keep = p.chosen().map(|c| c.steam_id.as_str());
        if let Some(i) = fresh
            .players
            .iter()
            .position(|c| Some(c.steam_id.as_str()) == keep)
        {
            fresh.selected = i;
        }
        self.modal = Modal::Who(Box::new(fresh));
    }

    fn who_click(&mut self, i: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.set_input(super::InputMode::Mouse, cx);
        if let Modal::Who(p) = &mut self.modal {
            p.selected = i;
            self.who_chosen(window, cx);
        }
    }

    /// Starts the game as the chosen account, signing it in first if needed.
    pub(super) fn who_chosen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Modal::Who(p) = &self.modal else { return };
        let Some(id) = p.chosen().map(|c| c.steam_id.clone()) else {
            return;
        };
        let game = p.game.clone();
        self.set_modal(Modal::None);
        // Asked again now: `self.steam` can be a few seconds old.
        let signed_in = moonglass_platform::steam_active_account()
            .map(moonglass_scan::steam_accounts::steam_id64);
        if signed_in.as_deref() == Some(id.as_str()) {
            return self.launch_game(game, None, window, cx);
        }
        let account = self.steam.accounts.iter().find(|a| a.steam_id == id);
        let Some(account) = account.cloned() else {
            return;
        };
        self.overlay = Overlay::SigningIn {
            name: account.persona_name.clone(),
            password: !account.remembers_password,
            since: Instant::now(),
        };
        self.sign_in_to_play = Some(game);
        self.begin_steam_switch(account, SIGN_IN_TO_PLAY_TIMEOUT);
        cx.notify();
    }

    pub(super) fn render_who(
        &self,
        p: &WhoPlays,
        w: f32,
        u: f32,
        shown: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let first = p.first_shown();
        let mut rows = div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(18.0 * u))
            .py(px(14.0 * u));
        for (r, row) in p.players[first..].chunks(COLUMNS).take(ROWS).enumerate() {
            let mut line = div().flex().justify_center().gap(px(10.0 * u));
            for (c, player) in row.iter().enumerate() {
                let i = first + r * COLUMNS + c;
                line = line.child(self.render_player(player, i, i == p.selected, u, cx));
            }
            rows = rows.child(line);
        }

        let (k_ok, k_back) = if self.input == super::InputMode::Gamepad {
            ("A", "B")
        } else {
            ("Enter", "Esc")
        };
        let hint = |k: &str, l: &str| {
            div()
                .flex()
                .items_center()
                .gap(px(8.0 * u))
                .child(keycap(k, u))
                .child(label(l, 14.0, u).text_color(white(TEXT_2)))
        };
        let restarts = p.chosen().is_some_and(|c| !c.current);
        let panel = div()
            .id("who")
            .occlude()
            .relative()
            .top(px((1.0 - shown) * 30.0 * u))
            .min_w(px(620.0 * u))
            .max_w(px(w * 0.92))
            .p(px(34.0 * u))
            .bg(rgb(0x000000))
            .border_1()
            .border_color(white(LINE))
            .children(crop_marks(18.0 * u, white(0.4)))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(10.0 * u))
            // Clicks inside must not close it.
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .text_size(px(38.0 * u))
                    .font_weight(gpui::FontWeight::LIGHT)
                    .child("Who's playing?"),
            )
            .child(
                div()
                    .max_w(px(760.0 * u))
                    .truncate()
                    .text_size(px(18.0 * u))
                    .text_color(white(TEXT_2))
                    .child(SharedString::from(p.game.title.clone())),
            )
            .child(rows)
            // Keeps its place, so the panel does not jump.
            .child(
                div()
                    .h(px(24.0 * u))
                    .text_size(px(16.0 * u))
                    .text_color(white(TEXT_2))
                    .child(if restarts {
                        "Steam restarts to sign in with this account"
                    } else {
                        ""
                    }),
            )
            .child(
                div()
                    .mt(px(8.0 * u))
                    .flex()
                    .gap(px(26.0 * u))
                    .child(hint(k_ok, "Play"))
                    .child(hint(k_back, "Cancel")),
            );

        div()
            .id("who-scrim")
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

    fn render_player(
        &self,
        player: &Player,
        i: usize,
        sel: bool,
        u: f32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let lit = self.glide(("who", i), on(sel));
        let side = 116.0 * u;
        let picture = match &player.avatar {
            Some(path) => self
                .image(path.clone())
                .size(px(side))
                .object_fit(ObjectFit::Cover)
                .into_any_element(),
            // No picture kept: the name's first letter.
            None => div()
                .size(px(side))
                .bg(white(0.12))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(48.0 * u))
                .font_weight(gpui::FontWeight::LIGHT)
                .child(SharedString::from(initial(&player.name)))
                .into_any_element(),
        };
        div()
            .id(("who", i))
            .w(px(236.0 * u))
            .px(px(10.0 * u))
            .py(px(14.0 * u))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(10.0 * u))
            .cursor_pointer()
            .when(!sel, |d| d.hover(|s| s.bg(white(0.06))))
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                this.who_click(i, window, cx)
            }))
            .child(
                // The ring is always there, so nothing moves when it lights.
                div()
                    .p(px(5.0 * u))
                    .border_2()
                    .border_color(white(lit))
                    .child(picture),
            )
            .child(
                div()
                    .max_w(px(216.0 * u))
                    .px(px(14.0 * u))
                    .py(px(3.0 * u))
                    .rounded_full()
                    .bg(white(lit))
                    .text_color(super::theme::mix(white(0.85), rgb(INK).into(), lit))
                    .text_size(px(19.0 * u))
                    .whitespace_nowrap()
                    .overflow_hidden()
                    .child(SharedString::from(short(&player.name))),
            )
            .child(
                div()
                    .h(px(20.0 * u))
                    .text_size(px(14.0 * u))
                    .text_color(white(if player.current { 0.85 } else { TEXT_3 }))
                    .child(player.status.unwrap_or_default()),
            )
    }
}

/// A name that fits under a picture. Cut by letters: in a centered column
/// GPUI has no width to cut the text to.
fn short(name: &str) -> String {
    const MOST: usize = 22;
    if name.chars().count() <= MOST {
        return name.to_string();
    }
    let cut: String = name.chars().take(MOST - 1).collect();
    format!("{}…", cut.trim_end())
}

fn initial(name: &str) -> String {
    name.chars()
        .find(|c| c.is_alphanumeric())
        .or_else(|| name.chars().next())
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn who(n: usize, selected: usize) -> WhoPlays {
        WhoPlays {
            game: crate::steam_accounts::tests::steam_game("620"),
            players: (0..n)
                .map(|i| Player {
                    steam_id: i.to_string(),
                    name: "P".into(),
                    avatar: None,
                    current: false,
                    status: None,
                })
                .collect(),
            selected,
        }
    }

    #[test]
    fn starts_on_the_account_that_can_play() {
        let steam = crate::steam_accounts::tests::two_accounts();
        let new = |app| WhoPlays::new(crate::steam_accounts::tests::steam_game(app), &steam);

        // The signed-in account owns it.
        let p = new("620");
        assert_eq!(p.selected, 0);
        assert_eq!(p.players[0].status, Some("Signed in"));
        assert_eq!(p.players[1].status, Some("May not own this game"));
        // Only the other one does.
        assert_eq!(new("400").selected, 1);
        assert_eq!(new("400").players[1].status, None);
        // Neither, as far as Steam's files say: the signed-in one.
        assert_eq!(new("500").selected, 0);
    }

    #[test]
    fn moves_through_rows() {
        let mut p = who(7, 0);
        p.nav(NavAction::Left);
        assert_eq!(p.selected, 0);
        p.nav(NavAction::Up);
        assert_eq!(p.selected, 0);
        p.selected = 4;
        p.nav(NavAction::Down);
        assert_eq!(p.selected, 6, "the last row is shorter");
        p.nav(NavAction::Right);
        p.nav(NavAction::Down);
        assert_eq!(p.selected, 6);
        assert!(p.nav(NavAction::Confirm));

        assert_eq!(who(7, 6).first_shown(), 0);
        assert_eq!(who(12, 11).first_shown(), 5);
    }

    #[test]
    fn long_names_are_cut() {
        assert_eq!(short("Asian Limited Edition"), "Asian Limited Edition");
        assert_eq!(
            short("A very long name for a player"),
            "A very long name for…"
        );
    }

    #[test]
    fn initials() {
        assert_eq!(initial("élodie"), "É");
        assert_eq!(initial("[TAG] x"), "T");
        assert_eq!(initial(""), "");
    }
}
