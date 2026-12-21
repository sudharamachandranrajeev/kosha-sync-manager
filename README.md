<div align="center">
  <h1>Kosha</h1>
  <h4>Keep your folders in step on every device, through your own small server, with Telegram holding the encrypted bytes.</h4>

  <p>
    <img src="https://img.shields.io/badge/status-early%20alpha-red" alt="Status: early alpha">
    <img src="https://img.shields.io/badge/platforms-Linux%20%7C%20Windows%20%7C%20Android-blue" alt="Platforms">
    <img src="https://img.shields.io/badge/licence-MIT-green" alt="Licence: MIT">
  </p>

  <p>
    <a href="#-what-it-does">What it does</a> •
    <a href="#-get-started">Get started</a> •
    <a href="#-how-it-works">How it works</a> •
    <a href="#-faq">FAQ</a> •
    <a href="#-for-developers">For developers</a>
  </p>
</div>

Kosha is for people whose laptop, work computer and phone are rarely switched on at the same
time. Each device sends its changes to one small server and picks up the others' changes from
there. The file contents are kept in Telegram, so storage costs nothing. Everything, names
included, is encrypted on your device before it leaves.

> [!WARNING]
> Kosha is **early alpha**. Ready-made test downloads are available for Windows, Linux, and
> Android on the Releases page. Keep another copy of anything you cannot lose.

## ✨ What it does

- 🔒 **Encrypted on your device.** Telegram and the storage server only ever hold scrambled
  bytes. Neither can see your file names or contents.
- 🗂️ **Every device keeps the whole file list.** Devices pass each other encrypted lists of what
  changed, stored like your files, and your Brahma account says which list is the newest. If a
  stored list is lost or damaged, the device that made it sends a new one.
- 📦 **Small files packed together, big files cut up.** Thousands of small files become a few
  large packs, and files bigger than Telegram's 2 GB limit work too. A file that is saved twice
  is stored once.
- ✅ **Checked, not trusted.** Every file is checked against its fingerprint when it comes down.
  `kosha verify` reads back what is stored and tells you if anything is damaged. A damaged
  file is sent again from any device that still has an intact copy.
- 🔁 **Both ways, or one way, per path.** Each folder syncs both ways, send only or receive
  only, and any part of it can have its own rule, or be left out.
- 🛟 **Backs up everything.** Every file in a folder goes to the backup, with the same folder
  tree and names. A new file is backed up; a deleted file leaves the backup too, and can still
  be restored for 30 days.
- ☑️ **You choose what syncs to each computer.** A checkbox screen sorts the folder by project
  and by kind (code, git history, keys, recordings, AI models, packages, build output, tools,
  caches) with sizes and a plain reason for each. Kosha ticks what a project needs to build;
  what can be downloaded or made again stays in the backup only, unless you tick it.
- 🪟 **Safe between Linux and Windows.** A file named in a way Windows cannot hold (`a:b.txt`,
  `CON`, a name ending in a dot) or that differs from another only in capitals is left where it
  is, and Kosha tells you which ones to rename. Nothing is broken or deleted.
- 🗑️ **Nothing overwritten in place.** A file a sync replaces or deletes moves to the folder's
  `.kosha-trash` for 30 days, and Kosha keeps its earlier versions for 30 days too.
- 🛑 **Careful with deletions.** If a sync would delete a large part of a folder at once, in
  either direction, Kosha holds the deletions and asks you first.
- 🤝 **Both copies kept on a clash.** If a file was changed on two devices, the one on your
  device stays and the other is saved beside it.
- 🔴 **Tells you when you are needed, and only then.** The tray icon shows one of four states
  by its shape: up to date, syncing, waiting, or needs you. It notifies you only about
  something you must act on: a clash, held deletions, a folder that failed, or damaged storage.
  Being offline for a while is a state, not an alarm.
- 🔋 **Light on battery and data.** Kosha waits on a metered connection (a phone hotspot), and
  on battery if you want. You can also pause it for an hour or until tomorrow.
- ⏯️ **Picks up where it stopped.** If an upload is interrupted, the next run carries on from
  the last finished part instead of starting again.

## 🚀 Get started

You need three things:

1. **A Brahma account**, on your own Brahma sync server.
2. **A storage server**: [teldrive](https://github.com/tgdrive/teldrive), run on your own
   server and signed in to a Telegram account. A separate Telegram account just for storage is
   best.
3. **Kosha** on each device.

### Install Kosha

Download from the [releases page](https://github.com/sudharamachandranrajeev/kosha-sync-manager/releases).
Versions with `alpha` or `beta` in the name are test versions.

**Windows**

1. Download `Kosha_<version>_x64-setup.exe` and run it. It installs for you only, without
   asking for an administrator.
2. Windows may say the program is from an **unknown publisher**: Kosha is not code-signed yet.
   Choose **More info**, then **Run anyway**.

No installer wanted? Download `Kosha_<version>_x64_portable.zip`, unzip it anywhere and run
`kosha-app.exe`.

**Linux**

- **AppImage** (any distribution): download `Kosha_<version>_amd64.AppImage`, make it runnable
  with `chmod +x Kosha_*.AppImage`, and start it. If it will not start, your system may lack
  FUSE 2: run it with `--appimage-extract-and-run`.
- **Arch Linux**: download `kosha-<version>-1-x86_64.pkg.tar.zst` and install it with
  `sudo pacman -U kosha-*.pkg.tar.zst`.
- **Tarball**: download `Kosha_<version>_x86_64.tar.gz`, unpack it, and follow its
  `README.txt`.

If the window stays blank, start Kosha with `WEBKIT_DISABLE_DMABUF_RENDERER=1 kosha-app`.

**Android** (11 or newer)

1. Download `Kosha_<version>_universal.apk` on the phone and open it.
2. Allow your browser or file app to install apps when Android asks.

To get updates without checking by hand, use [Obtainium](https://github.com/ImranR98/Obtainium):
add the app with this repository's address,
`https://github.com/sudharamachandranrajeev/kosha-sync-manager`. Turn on **Include
prereleases** only if you want test versions.

Every APK is signed with the same key. Its SHA-256 certificate fingerprint is:

```
DB:25:33:8B:EA:65:3D:04:B1:13:78:F1:83:E7:B5:4D:39:02:5C:94:F6:E7:F7:1B:8C:23:7C:73:68:FF:3E:73
```

Android refuses an update signed with any other key, so an APK from somewhere else cannot
replace yours.

**Check a download** (optional): compare its SHA-256 with the line in `SHA256SUMS.txt` on the
same release page.

- Linux: `sha256sum Kosha_*`
- Windows: `certutil -hashfile <file> SHA256`

**New versions.** Kosha asks GitHub once a day whether a new version is out, and sends nothing
about you. When one is, the home screen shows **Update**, **Later** and **Skip this version**.
The Windows installer and the AppImage update themselves after you say yes, never in the middle
of a sync. The other downloads open the release page instead. You can turn the check off in
Settings.

You can also build Kosha from source (see [For developers](#-for-developers)).

### With the desktop app

1. **Start Kosha.** It opens a short setup.
2. **Sign in to your Brahma account.** On a new computer it may ask for your recovery key.
3. **Connect storage.** Type your teldrive address and choose **Sign in with Telegram**. Then in
   Telegram on your phone open **Settings → Devices → Link Desktop Device** and scan the code.
   Kosha makes its own teldrive key and saves it in your Brahma account, so your other devices
   skip this step. You can paste a teldrive API key instead.
4. **Add a folder.** Choose a folder and which way changes go. Kosha names it after this device,
   for example "Work (Dell)", so it never mixes with another device's folder by accident. To keep
   it in step with a folder on your other devices, pick that folder under **Or share with a
   folder your other devices have**. Choose **Add folder**: Kosha looks through the folder and
   shows **What syncs to this computer**, project by project, with the backup size and the sync
   size at the top. Change any tick, or choose **Use Kosha's picks**. Choose **Back up and sync**
   to start, or **Cancel**. (A send-only folder just shows its size and **Sync**.)

After that Kosha lives in the tray. Closing the window does not stop it; **Quit Kosha** in the
tray menu does. In the window you can:

- set rules for sub-folders, with a count of how many files each rule covers before you save it;
- change what syncs here (open the folder, choose **Choose what syncs here…**, then **Save**);
- settle clashes: keep yours, keep theirs, or keep both;
- put back files from the trash, or save an earlier version of a file beside it;
- see the latest changes, pause, and choose whether Kosha starts when you log in.

If your desktop has no tray (GNOME without an extension), start Kosha again from your app menu
to bring its window back.

### With the `kosha` command

1. **Sign in to Brahma** on each device:

   ```sh
   kosha signin https://your-brahma-server you@example.com
   ```

2. **Connect the storage server** on one device only. It asks for a teldrive API key and saves
   it in your Brahma account, so your other devices pick it up by themselves:

   ```sh
   kosha connect https://your-teldrive-server
   ```

3. **Add a folder** on each device, under the same name everywhere:

   ```sh
   kosha folder add documents ~/Documents
   ```

   Add `send` or `receive` at the end for a one-way folder.

4. **Keep it in step.** Leave this running, or start it when you log in:

   ```sh
   kosha run
   ```

   It syncs when a file changes, when another device has changes, and every half hour anyway.
   Use `kosha sync` instead to sync once and stop.

5. **Set rules for parts of a folder** if you need them:

   ```sh
   kosha folder rule documents scans receive   # scans only come in to this device
   kosha folder rule documents private off     # private stays on this device
   ```

6. **Get an old version back:**

   ```sh
   kosha history documents notes/plan.txt          # lists versions: 0 is the current one
   kosha restore documents notes/plan.txt 1 ~/plan-old.txt
   ```

7. **Check what is stored** whenever you like:

   ```sh
   kosha verify            # every pack is still intact
   kosha verify --deep     # every file can be rebuilt
   ```

`kosha status` shows who you are signed in as and which folders Kosha knows about.
`kosha run` also cleans up once a day and checks a sample of stored packs once a week.
`kosha push` and `kosha pull` still copy a folder one way, once.

## 🧩 How it works

```mermaid
flowchart LR
  subgraph Device
    A[Your folder] --> B[Cut into chunks<br/>compress, encrypt]
    B --> C[Packs of about 64 MB]
  end
  C -- encrypted packs --> D[teldrive on your server]
  D --> E[(Telegram)]
  B -- encrypted file lists --> C
  B -- which list is newest --> F[Brahma sync server]
  F --> G[Other devices]
  D -- packs --> G
```

- Files are cut into chunks at points chosen by their content, so editing part of a big file
  only sends the chunks that changed.
- Each chunk is compressed when that helps, then encrypted with XChaCha20-Poly1305. The key
  comes from your Brahma account, so all your devices can read it and nobody else can.
- Chunks are collected into packs. Each pack is uploaded once under a random name and never
  renamed, moved or overwritten.
- The list of files, and where each one's chunks are, goes into packs too, compressed and
  encrypted. Each device publishes one full list per folder and then only what changed. Your
  Brahma account holds small end-to-end encrypted records: where the packs are, which lists are
  current, earlier versions, and your settings. Every device keeps the combined list in a local
  database.
- Each device remembers what every file looked like when it last synced. A file that changed
  only here is sent; one that changed only elsewhere comes in; one that changed on both sides
  is a clash, and both versions are kept.
- A file moved or copied on another device is copied from the one already here, not
  downloaded again.
- Packs nothing needs any more are removed in two steps, days apart, so a device that is
  using one at that moment never loses it.

## ❓ FAQ

<details>
<summary><b>Is it safe to keep my files in Telegram?</b></summary>

Kosha encrypts everything first, so Telegram cannot read your files. But Telegram can still
close an account or remove content, and its terms are not written for use as a backup drive.
Use a separate Telegram account for storage and keep a second copy of anything precious.
</details>

<details>
<summary><b>What if the file list stored in Telegram breaks?</b></summary>

Every device that syncs a folder has the whole list on its own disk and publishes its own copy,
so no single stored list is the only one. A list that cannot be read is marked as damaged and
its device sends a new one at its next sync. Until then the other devices wait rather than
guess; after a week without a sign of that device they carry on without it.

If you have only one device and lose both it and its stored list, the backup cannot be put back
together. Keep a second copy of anything precious.
</details>

<details>
<summary><b>Can my computers run different versions of Kosha?</b></summary>

Not across `0.1.0-alpha.7`: it stores the file list in a new way that older versions cannot
read. Update all your computers together, and quit Kosha on one until it is updated too.
</details>

<details>
<summary><b>Does the server see my files?</b></summary>

No. The Brahma server stores only encrypted records. teldrive and Telegram store only encrypted
packs with random names.
</details>

<details>
<summary><b>Can I sync a code folder with git repositories in it?</b></summary>

Yes. `.git` folders sync like everything else, so commits and branches reach your other
computer. Git's lock files are never sent. Build folders like `node_modules` and `target` are
backed up but, unless you tick them, not synced, since each computer makes its own. If two
computers have their own copy of the same build file, the backup keeps the one changed last;
neither computer's copy is touched. Commit or stop working on one computer before
you switch to the other: if both change the same repository between syncs, Kosha keeps both
copies of the changed files and git may need tidying.
</details>

## 🛠️ For developers

<details>
<summary><b>Build and test</b></summary>

Needs a current stable Rust. The desktop app also needs Node 24+ and
[Tauri's system packages](https://tauri.app/start/prerequisites/).

```sh
cargo build --release -p kosha-cli   # the `kosha` command is in ../target/release/
cargo test                           # unit tests

cd app
npm install
npm run tauri build -- --no-bundle   # the app is ../target/release/kosha-app
npm run check                        # type-check the window's code
```

The end-to-end tests need podman or docker, Node 24+ and the Brahma sync server:

```sh
eval "$(scripts/test-teldrive.sh up | sed 's/^/export /')"   # a throwaway teldrive on this computer
cargo test -p kosha-core --test round_trip -- --ignored --nocapture
cargo test -p kosha-core --test two_way -- --ignored --nocapture     # two-way sync and a random soak
cargo test -p kosha-core --test two_laptops -- --ignored --nocapture # clashes, crashes, wrong clocks, damage
cargo build --release && cargo test --release -p kosha-core --test kill_resume -- --ignored --nocapture
scripts/test-teldrive.sh down
```

The throwaway teldrive uses teldrive's built-in local stand-in for Telegram, so the tests never
touch a real Telegram account.

Builds go to `../target`, outside the repository folder.
</details>

<details>
<summary><b>Layout</b></summary>

- `core/`: the engine: chunking, encryption, packs, the teldrive client, the Brahma index,
  sync, clean-up and verify. `core/src/run.rs` is the background loop.
- `cli/`: the `kosha` command.
- `app/`: the desktop app. `app/src-tauri/` is its Rust side (the tray, the background loop,
  and the commands the window calls); `app/src/` is the window, in Svelte.
- `scripts/test-teldrive.sh`: the throwaway test server.
</details>

## Licence

MIT. teldrive is a separate project. Kosha talks to it only over its HTTP API and contains none
of its code.
