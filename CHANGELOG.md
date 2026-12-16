# Changelog

All notable changes to Kosha. Versions with `alpha` or `beta` are test versions.

## [Unreleased]

## [0.1.0-alpha.6] - 2026-12-16

Test version: back up everything, sync what each computer needs.

### Added

- A checkbox screen, **What syncs to this computer**, when you add a folder and on each folder's
  page. It sorts the folder by project and by kind (code and notes, git history, keys and
  secrets, recordings, AI models, packages, build output, tools, caches, disk images) with
  sizes, file counts and a plain reason. Kosha ticks what a project needs to build; the rest is
  unticked. Plain rules, no AI.

### Changed

- Every file in a folder is backed up, including parts that are not synced to this computer.
  Before, those parts were left out completely. Files that only exist while a program runs
  (git lock files, Office's `~$` files, `*.swp`) are still never sent.
- Keys and secrets (`.env`, key files, keystores) sync like other files unless you untick them.
- A part that is not synced here is backed up from this computer: new and changed files are
  sent, a deletion here leaves the backup, and if another device has its own copy at the same
  path, the one changed last is kept. Nothing is ever written to or deleted from a part that is
  not synced here.
- A pattern starting with `/` counts from the top of the folder (`/Project/models`).

## [0.1.0-alpha.5] - 2026-12-15

Test version: one work folder kept the same on Linux and Windows.

### Added

- Names left out wherever they are in a folder: build output each computer makes for itself
  (`node_modules`, `target`, `.venv`, `__pycache__`, `.gradle`), system clutter, git lock files,
  and secrets (`.env`, `*.pem`, `*.key`, SSH keys, keystores). On by default for new folders;
  change the list on the folder's page, or sync one file anyway. `.git` itself syncs.
- Files from another device that this computer cannot hold under their names (Windows-reserved
  names or characters, or two names that differ only in capitals) are left alone, and Kosha
  lists them so you can rename them on the device that has them.

### Fixed

- On Windows the window's browser cache is kept in Kosha's own data folder, not in a separate
  `dev.kosha.app` folder under AppData.

## [0.1.0-alpha.4] - 2026-12-14

Test version: folders keep to their own device unless you share them.

### Changed

- A new folder is named after the device by default, for example "Work (Dell)", so two devices'
  folders with the same name no longer mix by accident. Sharing a folder with your other devices
  is now a choice from a list of the folders they have.

### Added

- Before a folder's first sync, Kosha shows how many files and how much data it holds and asks
  you to confirm.

## [0.1.0-alpha.3] - 2026-12-13

A test version to check that updates reach installed copies.

### Changed

- Release builds try the Android build again when the package server is busy.

## [0.1.0-alpha.2] - 2026-12-08

The first release with ready-made downloads. It is a test version.

### Added

- Downloads for Windows (installer and portable zip), Linux (AppImage, Arch package and
  tarball) and Android (one APK for every phone), each with a SHA-256 in `SHA256SUMS.txt`.
- New versions: Kosha asks GitHub once a day and shows **Update**, **Later** and **Skip this
  version**. The Windows installer and the AppImage update themselves after you say yes, never
  in the middle of a sync. You can turn this off in Settings.
- Android app: folders on the phone, a one-tap camera folder that sends new photos only, Share
  to Kosha from any app (photos keep their location), browsing and downloading files on demand,
  and syncing in the background with the app closed, including after a restart.
- Per-folder rules: only on Wi-Fi, only while charging.
- "Sending 3 of 40" while a big transfer runs: in the window on the desktop, as a notification
  on the phone.
- "Kosha needs you" notifications on the phone for held deletions, files changed on two
  devices, and failures.

### Fixed

- Kosha signed in to Brahma again on every sync and could hit the server's limit of 10
  sign-ins a minute ("Too many attempts").
- On Windows, files received from Linux were read again on the next sync.

## [0.1.0-alpha.1] - 2026-12-02

The first test version, built from source: the sync engine and the `kosha` command, two-way
sync with per-path rules, trash and versions, and the desktop app for Linux and Windows.
