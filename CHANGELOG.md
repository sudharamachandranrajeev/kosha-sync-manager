# Changelog

All notable changes to Kosha. Versions with `alpha` or `beta` are test versions.

## [Unreleased]

## [0.1.0-alpha.7] - 2026-12-21

Test version: built for 1.5 million files and 500 GB folders, and for two laptops that change
the same folder.

> **Update all your computers together.** Older versions cannot read the new file lists. Quit
> Kosha on each computer until it has this version.

### Changed

- **New file list:** Instead of one Brahma record per file, each device publishes an encrypted,
  compressed list of its files (a full list, then only the changes), stored in packs like the
  files themselves. A small record in Brahma says which lists are current, and every device keeps
  the combined list in a local database. Tested with 1,500,000 made-up files: the full list is
  86 MiB, a second computer took it in within about two minutes on a busy PC, and a change to one
  file adds about 170 bytes.
- **Parallel part uploads & faster skip matching:** 16 MiB pack parts upload up to 4 concurrently,
  `skip` pattern matching uses a zero-allocation fast path and linear-time globber, and the folder
  preview counter now handles up to 2,000,000 files (skipping `.kosha-trash`).
- **Backup-only deletions:** Deleting build output (such as `cargo clean` in `target/`) moves files
  to 30-day trash without asking, and another computer no longer uploads them again. Many other
  files gone at once from a backup-only part are held until you say so.

### Fixed

- **Two laptops, one folder:** an edit is no longer lost when both change a file, whatever their
  clocks say, when a sync is cut short, when the other laptop publishes during a long upload, or
  after signing out and in again. Both versions are kept. A file edited while a sync runs is
  looked at again straight after it.
- A stored pack or file list that is damaged or missing is noticed, and sent again by a device
  that still has it. It no longer stops the other devices for ever.
- An error of this computer's disk while a pack is being stored stops the sync. Before, other
  files in that pack could be listed as backed up although they were not.
- One file or folder that cannot be read no longer holds back every deletion, only those inside it.
- A storage server that is in trouble, a slow connection, or a key that was withdrawn does not
  make intact packs count as damaged. A pack that does not get through whole is fetched in pieces.
- A folder that is suddenly empty is treated as a missing disk, not as a wish to delete
  everything.
- A rename that only changes capitals reaches Windows without leaving copies behind.
- **Security:** Remote `teldrive` servers now require `https://`; hardened path validation against
  Windows backslash traversal, reserved names, and symlink escapes; capped HTTP download and zstd
  decompression sizes; locked Unix DB permissions to `0700`/`0600`; disabled Android Auto Backup
  (`android:allowBackup="false"`); restricted Android `ShareActivity` to `content://` URIs; added
  ProGuard `-keep` rules for JNI callbacks; pinned `brahma-sync` to an exact commit revision and
  added `--locked` + `npm audit` to CI.
- **Sync & UI reliability:** Trash runs before receive (fixing file-to-folder swaps and Windows
  case-only renames on the first sync); added Windows `\\?\` long-path handling; removed mid-sync
  pull race and duplicate version-row explosion; capped resumed pack retries; surfaced Linux
  `inotify` watch-limit warnings; fixed `Home` success notice styling and made `status` async.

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
