# Changelog

What changed in each version of Moonglass, newest first. Moonglass has this
file built in: it shows the new version's part after an update, and all of it
in **Settings → System → What's new**.

Write changes for players, one line each, under `Unreleased`. When releasing,
rename that heading to the version and date (`## 0.2.0 (2027-01-31)`): the
tests fail for a version that has no part here.

## 0.1.0-beta.5 (2026-12-27)

- New: with several Steam accounts on the computer, Moonglass asks who's playing before a Steam game starts, shows who is signed in, and switches account for you. Turn it off in Settings → Library.
- New: Cemu preset for Wii U games, including games dumped as folders.
- New: Battle.net and Microsoft Store games get their covers without a SteamGridDB key.
- New: Settings → System → Programs that are not the game, for a helper that keeps running after a game closes.
- Changed: GOG, Battle.net and Microsoft Store games installed or removed while Moonglass is open show up at once.
- Changed: Epic games start with the same link Epic's own shortcuts use, which more games accept.
- Changed: with several Steam accounts, the library shows the games any of them can play.
- Fixed: switching Steam account no longer closes Steam while one of its games is running.
- Fixed: a crash reporter or updater left running by a GOG game, an added program or an emulator no longer counts as playing.
- Fixed: long error messages ran off the screen.

## 0.1.0-beta.4 (2026-12-27)

- New: after an update, Moonglass shows what changed. Settings → System → What's new shows it again.
- New: softer, modern interface sounds.
- New: long lists scroll with the mouse wheel or a touchpad.
- Changed: a ROM folder is watched for new games as soon as you add it, without a restart.
- Changed: an update whose checksum can't be verified is refused.
- Changed: much less processor use while music plays, and smoother library reloads.
- Fixed: a damaged, missing or empty library file is now restored from its backup in every case.
- Fixed: games no longer disappear because of a playlist or cue sheet the emulator can't open.
- Fixed: refreshing artwork while offline keeps the artwork you have.
- Fixed: a cover you choose also replaces the game's background.

## 0.1.0-beta.3 (2026-11-20)

- New: a Windows installer, with a Start menu entry and an uninstaller.
- New: a message explains what went wrong when Moonglass can't start.
- Fixed: Moonglass quit at once with a library made by a development build.
- Fixed: a console window opened next to Moonglass.

## 0.1.0-beta.2 (2026-11-20)

- Changed: Moonglass is under the Apache 2.0 license, and downloads include the licenses of the libraries it uses.

## 0.1.0-beta.1 (2026-11-20)

- The first public beta.
