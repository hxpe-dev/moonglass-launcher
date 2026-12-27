//! The Steam account switcher: the accounts remembered on this computer,
//! the one Steam is signed in with, and which installed Steam games each can
//! play (see [`moonglass_scan::steam_accounts`]).

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use moonglass_core::{Game, Source};
use moonglass_scan::steam_accounts::{self, Access, SteamAccount};

/// How long Steam gets to sign in after it restarts.
pub const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(90);
/// The same with a game waiting for it: the player is there, may have to
/// type a password in Steam's window, and can cancel.
pub const SIGN_IN_TO_PLAY_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SteamAccounts {
    /// Most recently used first.
    pub accounts: Vec<SteamAccount>,
    /// SteamID64 of the account Steam is signed in with, or, while Steam
    /// is closed, the one it will sign in with.
    pub active: Option<String>,
    /// Steam is running and signed in with `active` right now.
    pub live: bool,
    /// What each account can play, by SteamID64.
    access: HashMap<String, Access>,
    /// Whose license each installed app uses, by AppID.
    owners: HashMap<String, String>,
}

/// SteamID64 of the account Steam is signed in with right now, or, while
/// Steam is closed, the one it will sign in with. Blocking.
pub fn signed_in(steam_root: &Path) -> Option<String> {
    moonglass_platform::steam_active_account()
        .map(steam_accounts::steam_id64)
        .or_else(|| moonglass_scan::steam::current_user(steam_root))
}

impl SteamAccounts {
    /// Reads Steam's files. Blocking.
    pub fn load(steam_root: &Path) -> Self {
        let accounts = steam_accounts::accounts(steam_root);
        let live = moonglass_platform::steam_active_account().is_some();
        let active = signed_in(steam_root);
        let access = accounts
            .iter()
            .map(|a| &a.steam_id)
            .chain(&active)
            .map(|id| (id.clone(), Access::load(steam_root, id)))
            .collect();
        Self {
            accounts,
            active,
            live,
            access,
            owners: moonglass_scan::steam::app_owners(steam_root),
        }
    }

    pub fn active_account(&self) -> Option<&SteamAccount> {
        let id = self.active.as_deref()?;
        self.accounts.iter().find(|a| a.steam_id == id)
    }

    /// Whether there is anything to choose between. With one account, the
    /// library is never filtered: nothing could be gained, and a game
    /// whose license Steam's files do not show would be hidden for nothing.
    pub fn can_switch(&self) -> bool {
        self.accounts.len() > 1
    }

    /// Whether the signed-in account can play `game`. Games from other
    /// stores, and every game when there is no choice of account, count as
    /// playable.
    pub fn can_play(&self, game: &Game) -> bool {
        match &self.active {
            Some(id) if self.can_switch() => self.account_can_play(id, game),
            _ => true,
        }
    }

    /// Whether any account on this computer can play `game`: what the
    /// library shows when Moonglass asks who is playing.
    pub fn anyone_can_play(&self, game: &Game) -> bool {
        !self.can_switch()
            || self.can_play(game)
            || self
                .accounts
                .iter()
                .any(|a| self.account_can_play(&a.steam_id, game))
    }

    /// Whether Steam's files say that `steam_id` can play `game`. They miss
    /// some cases (a free-to-play game the account never ran here), so a
    /// "no" is a hint, not a reason to refuse.
    pub fn account_can_play(&self, steam_id: &str, game: &Game) -> bool {
        let (Source::Steam, Some(app)) = (game.source, game.source_id.as_deref()) else {
            return true;
        };
        let owner = self.owners.get(app).map(String::as_str);
        match self.access.get(steam_id) {
            Some(access) => access.can_play(app, owner),
            None => owner == Some(steam_id),
        }
    }
}

/// Signs Steam in as `account` and reads the result. Blocking: Steam is
/// closed and started again. Setting `cancel` stops waiting for the sign-in
/// (Steam is never left closed).
pub fn switch(
    steam_root: &Path,
    account: &SteamAccount,
    timeout: Duration,
    cancel: &AtomicBool,
) -> (Result<(), String>, SteamAccounts) {
    let result = match steam_accounts::account_id(&account.steam_id) {
        Some(id) => {
            moonglass_platform::switch_steam_account(&account.account_name, id, timeout, cancel)
                .map_err(|e| e.to_string())
        }
        None => Err("not a Steam account".into()),
    };
    (result, SteamAccounts::load(steam_root))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use moonglass_core::GameId;

    fn game(source: Source, app: &str) -> Game {
        Game {
            id: GameId::steam(app),
            title: "G".into(),
            sort_title: "g".into(),
            search_title: "g".into(),
            source,
            source_id: Some(app.into()),
            launch_target: None,
            launch_args: None,
            working_dir: None,
            rom_directory_id: None,
            platform: None,
            install_dir: None,
            watch_process: None,
            track_by_folder: false,
            cover_path: None,
            hero_path: None,
            logo_path: None,
            dominant_color: None,
            accent_color: None,
            artwork_locked: false,
            date_added: 0,
            last_played: None,
            playtime_seconds: 0,
            store_playtime_seconds: 0,
            is_favorite: false,
            is_hidden: false,
            is_installed: true,
        }
    }

    pub fn steam_game(app: &str) -> Game {
        game(Source::Steam, app)
    }

    fn account(id: &str) -> SteamAccount {
        SteamAccount {
            steam_id: id.into(),
            account_name: "a".into(),
            persona_name: "A".into(),
            remembers_password: true,
            last_login: 0,
            avatar: None,
        }
    }

    #[test]
    fn one_account_never_filters() {
        let s = SteamAccounts {
            accounts: vec![account("76561197960265729")],
            active: Some("76561197960265729".into()),
            ..Default::default()
        };
        assert!(s.can_play(&steam_game("620")));
    }

    /// The first is signed in and owns 620; the second owns 400; 500 is
    /// neither's.
    pub fn two_accounts() -> SteamAccounts {
        let me = "76561197960265729";
        let other = "76561197960265730";
        SteamAccounts {
            accounts: vec![account(me), account(other)],
            active: Some(me.into()),
            live: true,
            access: [me, other]
                .map(|id| (id.to_string(), Access::own_only(id)))
                .into(),
            owners: HashMap::from([
                ("620".into(), me.into()),
                ("400".into(), other.into()),
                ("500".into(), "76561197960265731".into()),
            ]),
        }
    }

    #[test]
    fn other_accounts_copies_are_filtered() {
        let other = "76561197960265730";
        let s = two_accounts();
        assert!(s.can_play(&steam_game("620")));
        assert!(!s.can_play(&steam_game("400")));
        // Not a Steam game: never filtered.
        assert!(s.can_play(&game(Source::Exe, "400")));

        // With the choice made at launch, the other account's games count.
        assert!(s.account_can_play(other, &steam_game("400")));
        assert!(!s.account_can_play(other, &steam_game("620")));
        assert!(s.anyone_can_play(&steam_game("400")));
        assert!(!s.anyone_can_play(&steam_game("500")));
    }
}
