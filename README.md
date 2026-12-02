<div align="center">
  <h1>Kosha</h1>
  <h4>Keep your folders in step on every device, through your own small server, with Telegram holding the encrypted bytes.</h4>

  <p>
    <img src="https://img.shields.io/badge/status-early%20alpha-red" alt="Status: early alpha">
    <img src="https://img.shields.io/badge/platforms-Linux%20%7C%20Windows%20%7C%20Android%20(planned)-blue" alt="Platforms">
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
there. The server keeps only the list of files. The file contents are kept in Telegram, so
storage costs nothing. Everything is encrypted on your device before it leaves.

> [!WARNING]
> Kosha is **early alpha**. Today it is a command-line tool that keeps folders in step both
> ways while `kosha run` is running. The desktop app, the Android app and ready-made downloads
> are still being built. Keep another copy of anything you cannot lose.

## ✨ What it does

- 🔒 **Encrypted on your device.** Telegram and the storage server only ever hold scrambled
  bytes. Neither can see your file names or contents.
- 🗂️ **The file list never lives in Telegram.** It is kept in your Brahma account as encrypted
  records, so losing a Telegram message can never scramble your folder.
- 📦 **Small files packed together, big files cut up.** Thousands of small files become a few
  large packs, and files bigger than Telegram's 2 GB limit work too. A file that is saved twice
  is stored once.
- ✅ **Checked, not trusted.** Every file is checked against its fingerprint when it comes down.
  `kosha verify` reads back what is stored and tells you if anything is damaged.
- 🔁 **Both ways, or one way, per path.** Each folder syncs both ways, send only or receive
  only, and any part of it can have its own rule, or be left out.
- 🗑️ **Nothing overwritten in place.** A file a sync replaces or deletes moves to the folder's
  `.kosha-trash` for 30 days, and Kosha keeps its earlier versions for 30 days too.
- 🛑 **Careful with deletions.** If a sync would delete a large part of a folder at once, in
  either direction, Kosha holds the deletions and asks you first.
- 🤝 **Both copies kept on a clash.** If a file was changed on two devices, the one on your
  device stays and the other is saved beside it.
- ⏯️ **Picks up where it stopped.** If an upload is interrupted, the next run carries on from
  the last finished part instead of starting again.

## 🚀 Get started

You need three things:

1. **A Brahma account**, on your own Brahma sync server.
2. **A storage server**: [teldrive](https://github.com/tgdrive/teldrive), run on your own
   server and signed in to a Telegram account. A separate Telegram account just for storage is
   best.
3. **Kosha** on each device.

Ready-made downloads come later. For now, build Kosha from source (see
[For developers](#-for-developers)), then:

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
  B -- encrypted file list --> F[Brahma sync server]
  F -- file list --> G[Other devices]
  D -- packs --> G
```

- Files are cut into chunks at points chosen by their content, so editing part of a big file
  only sends the chunks that changed.
- Each chunk is compressed when that helps, then encrypted with XChaCha20-Poly1305. The key
  comes from your Brahma account, so all your devices can read it and nobody else can.
- Chunks are collected into packs. Each pack is uploaded once under a random name and never
  renamed, moved or overwritten.
- The list of files, and where each one's chunks are, is stored as end-to-end encrypted
  records in your Brahma account.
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
<summary><b>Why not let Telegram or teldrive keep the file list?</b></summary>

Tools that keep their index inside Telegram have lost people's folders when that index broke.
Kosha keeps the list in your Brahma account instead. Your Brahma server backs it up with
everything else.
</details>

<details>
<summary><b>Does the server see my files?</b></summary>

No. The Brahma server stores only encrypted records. teldrive and Telegram store only encrypted
packs with random names.
</details>

## 🛠️ For developers

<details>
<summary><b>Build and test</b></summary>

Needs a current stable Rust.

```sh
cargo build --release          # the `kosha` command is in ../target/release/
cargo test                     # unit tests
```

The end-to-end tests need podman or docker, Node 24+ and the Brahma sync server:

```sh
eval "$(scripts/test-teldrive.sh up | sed 's/^/export /')"   # a throwaway teldrive on this computer
cargo test -p kosha-core --test round_trip -- --ignored --nocapture
cargo test -p kosha-core --test two_way -- --ignored --nocapture     # two-way sync and a random soak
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
- `scripts/test-teldrive.sh`: the throwaway test server.
</details>

## Licence

MIT. teldrive is a separate project. Kosha talks to it only over its HTTP API and contains none
of its code.
