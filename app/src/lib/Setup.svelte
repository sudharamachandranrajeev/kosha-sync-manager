<script lang="ts">
  // First run, step by step: sign in to Brahma, connect storage, add the first folder.
  // Storage is already connected when another device did it, so that step is skipped.
  import { onDestroy } from 'svelte'
  import { api, why, size, modeText, type Dirs, type Mode, type Overview, type Preview, type QrView, type Rule } from './api'
  import Choose from './Choose.svelte'

  let { o, refresh, done, cancel }: { o: Overview; refresh: () => Promise<void>; done: () => void; cancel: (() => void) | null } =
    $props()

  let error = $state('')
  let busy = $state(false)

  // Brahma
  let server = $state('')
  let email = $state('')
  let password = $state('')
  let recovery = $state(false)
  let recoveryKey = $state('')

  // Storage
  let url = $state('')
  let byKey = $state(false)
  let apiKey = $state('')
  let qr = $state<QrView | null>(null)
  let tgPassword = $state('')
  let timer: ReturnType<typeof setTimeout> | undefined

  // Folder
  let root = $state('')
  let path = $state('')
  let mode = $state<Mode>('both')
  let fromNow = $state(false)
  let wifiOnly = $state(false)
  let chargingOnly = $state(false)
  // A phone has no folder dialog: folders are chosen here, one level at a time.
  let dirs = $state<Dirs | null>(null)

  const step = $derived(!o.signedIn ? 'brahma' : o.storage === null ? 'storage' : 'folder')

  async function go(f: () => Promise<unknown>) {
    error = ''
    busy = true
    try {
      await f()
    } catch (e) {
      error = why(e)
    } finally {
      busy = false
    }
  }

  const signIn = () =>
    go(async () => {
      if ((await api.signIn(server, email, password)) === 'recovery') recovery = true
      password = ''
      await refresh()
    })

  const unlock = () =>
    go(async () => {
      await api.unlock(recoveryKey)
      recovery = false
      recoveryKey = ''
      await refresh()
    })

  function showQr(v: QrView) {
    qr = v
    clearTimeout(timer)
    if (v.state === 'scan') timer = setTimeout(poll, 2000)
    if (v.state === 'done') refresh()
  }

  async function poll() {
    if (!qr) return
    try {
      showQr(await api.qrPoll(url, qr.flow))
    } catch (e) {
      error = why(e)
      qr = null
    }
  }

  const startQr = () => go(async () => showQr(await api.qrStart(url)))
  const sendTgPassword = () =>
    go(async () => {
      if (qr) showQr(await api.qrPassword(url, qr.flow, tgPassword))
      tgPassword = ''
    })
  const connectKey = () =>
    go(async () => {
      await api.connectKey(url, apiKey)
      apiKey = ''
      await refresh()
    })

  // Folders are matched by name across devices, so a new one is named after this device
  // ("Work (Dell)"); sharing is a deliberate pick from the names other devices already have.
  let info = $state<{ device: string; shared: string[] } | null>(null)
  let named = $state(false) // the user typed or picked the name
  let confirm = $state<Preview | null>(null)
  $effect(() => {
    if (step === 'folder' && !info) api.newFolderInfo().then((i) => (info = i), (e) => (error = why(e)))
  })

  const own = (base: string) => (info?.device ? `${base} (${info.device})` : base)

  const base = (p: string) => p.split(/[\\/]/).filter(Boolean).pop() ?? ''

  function chosen(p: string) {
    path = p
    confirm = null
    if (!named) root = own(base(p))
  }

  function share(name: string) {
    named = name !== ''
    root = name || own(base(path))
  }

  async function pick() {
    if (o.phone) return go(async () => (dirs = await api.listDirs(path || null)))
    const p = await api.pickFolder()
    if (p) chosen(p)
  }

  const into = (p: string | null) => go(async () => (dirs = await api.listDirs(p)))

  function camera(p: string) {
    chosen(p)
    root = own('Camera')
    named = false
    mode = 'upload'
    fromNow = true
    wifiOnly = true
    dirs = null
  }

  // A folder that takes changes from elsewhere gets the checkbox screen: everything is backed up,
  // the ticks say what syncs here. One that only sends is counted, so a folder far bigger than
  // expected can be stopped before anything goes up.
  let choosing = $state(false)
  let choice = $state<{ skip: string[]; rules: Rule[] } | null>(null)
  const check = () => {
    if (mode === 'both' || mode === 'receive') {
      choice = null
      choosing = true
    } else go(async () => (confirm = await api.folderSize(path)))
  }

  function stopChoosing() {
    choosing = false
    choice = null
    api.chooseClose()
  }

  const addFolder = () =>
    go(async () => {
      confirm = null
      await api.folderAdd(root, path, mode, { fromNow, wifiOnly, chargingOnly }, choosing ? choice : null)
      choosing = false
      await refresh()
      done()
    })

  onDestroy(() => clearTimeout(timer))
</script>

<div class="setup" class:wide={choosing}>
  <h1>Set up Kosha</h1>
  <ol class="steps soft">
    <li class:on={step === 'brahma'}>Your Brahma account</li>
    <li class:on={step === 'storage'}>Storage</li>
    <li class:on={step === 'folder'}>A folder</li>
  </ol>

  <div class="card">
    {#if step === 'brahma' && !recovery}
      <h2>Sign in to your Brahma server</h2>
      <p class="soft">Your folders and their index live there, end-to-end encrypted.</p>
      <form onsubmit={(e) => (e.preventDefault(), signIn())}>
        <label class="field">Server address <input bind:value={server} placeholder="https://…" required /></label>
        <label class="field">E-mail <input type="email" bind:value={email} autocomplete="username" required /></label>
        <label class="field"
          >Password <input type="password" bind:value={password} autocomplete="current-password" required /></label
        >
        <button class="main" disabled={busy}>{busy ? 'Signing in…' : 'Sign in'}</button>
      </form>
    {:else if recovery}
      <h2>Unlock with your recovery key</h2>
      <p class="soft">This computer is new to your account. Type the recovery key you saved when you made it.</p>
      <form onsubmit={(e) => (e.preventDefault(), unlock())}>
        <label class="field">Recovery key <input bind:value={recoveryKey} required /></label>
        <button class="main" disabled={busy}>Unlock</button>
      </form>
    {:else if step === 'storage'}
      <h2>Connect your storage</h2>
      <p class="soft">
        Kosha keeps the encrypted bytes in Telegram, through your teldrive server. You do this once; your other
        devices find it in your account.
      </p>
      <label class="field">teldrive address <input bind:value={url} placeholder="https://…" /></label>
      {#if !byKey}
        {#if qr === null || qr.state === 'expired'}
          {#if qr?.state === 'expired'}<p class="error">The code expired. Make a new one.</p>{/if}
          <div class="row">
            <button class="main" disabled={busy || !url} onclick={startQr}>Sign in with Telegram</button>
            <button disabled={busy} onclick={() => (byKey = true)}>Paste an API key instead</button>
          </div>
        {:else if qr.state === 'scan'}
          <p>In Telegram on your phone: Settings → Devices → Link Desktop Device, then scan this.</p>
          <div class="qr">{#if qr.svg}<img src={`data:image/svg+xml;utf8,${encodeURIComponent(qr.svg)}`} alt="Telegram QR code" />{/if}</div>
          <button onclick={() => (clearTimeout(timer), (qr = null))}>Cancel</button>
        {:else if qr.state === 'password'}
          <p>Your Telegram account has a cloud password. Type it to finish.</p>
          <form onsubmit={(e) => (e.preventDefault(), sendTgPassword())}>
            <label class="field">Telegram password <input type="password" bind:value={tgPassword} required /></label>
            <button class="main" disabled={busy}>Continue</button>
          </form>
        {:else}
          <p>Connected.</p>
        {/if}
      {:else}
        <form onsubmit={(e) => (e.preventDefault(), connectKey())}>
          <label class="field">API key <input type="password" bind:value={apiKey} required /></label>
          <div class="row">
            <button class="main" disabled={busy || !url}>Connect</button>
            <button type="button" onclick={() => (byKey = false)}>Use Telegram sign-in</button>
          </div>
        </form>
      {/if}
    {:else}
      <h2>Add a folder</h2>
      <p class="soft">
        Pick a folder on this {o.phone ? 'phone' : 'computer'}. It gets its own name in Kosha, so it never mixes with
        another device's folder by accident.
      </p>
      <div class="row">
        <button disabled={busy} onclick={pick}>Choose folder…</button>
        <span class="path">{path || 'none chosen'}</span>
      </div>
      {#if dirs}
        <div class="chooser card">
          {#if dirs.camera}
            <button class="main" onclick={() => camera(dirs!.camera!)}>Use the camera folder</button>
          {/if}
          <p class="path">{dirs.path}</p>
          <ul>
            {#if dirs.parent}<li><button class="link" onclick={() => into(dirs!.parent)}>↑ Up</button></li>{/if}
            {#each dirs.dirs as d (d)}
              <li><button class="link" onclick={() => into(`${dirs!.path}/${d}`)}>{d}</button></li>
            {/each}
            {#if dirs.dirs.length === 0}<li class="soft">No folders in here.</li>{/if}
          </ul>
          <div class="row">
            <button class="main" onclick={() => (chosen(dirs!.path), (dirs = null))}>Use this folder</button>
            <button onclick={() => (dirs = null)}>Cancel</button>
          </div>
        </div>
      {/if}
      <label class="field"
        >Name in Kosha <input bind:value={root} oninput={() => (named = true)} placeholder={own('Documents')} /></label
      >
      {#if info?.shared.length}
        <label class="field"
          >Or share with a folder your other devices have
          <select value={info.shared.includes(root) ? root : ''} onchange={(e) => share(e.currentTarget.value)}>
            <option value="">Don't share (keep it separate)</option>
            {#each info.shared as n (n)}<option value={n}>{n}</option>{/each}
          </select></label
        >
        {#if info.shared.includes(root)}
          <p class="soft">Files in this folder and in "{root}" on your other devices will be kept the same.</p>
        {/if}
      {/if}
      <span class="soft">Which way changes go</span>
      <div class="seg">
        {#each ['both', 'send', 'receive', 'upload'] as const as m (m)}
          <button class:on={mode === m} onclick={() => (mode = m)}>{modeText[m]}</button>
        {/each}
      </div>
      {#if mode === 'upload'}
        <p class="soft">For a camera: new photos go up; deleting one here leaves it in Kosha.</p>
      {/if}
      <label class="check"><input type="checkbox" bind:checked={fromNow} /> Only files from now on</label>
      <label class="check"><input type="checkbox" bind:checked={wifiOnly} /> Only on Wi-Fi</label>
      <label class="check"><input type="checkbox" bind:checked={chargingOnly} /> Only while charging</label>
      {#if choosing}
        <h3>What syncs to this computer</h3>
        <Choose {path} {root} {mode} bind:choice />
        <div class="row" style="margin-top:14px">
          <button class="main" disabled={busy || !choice} onclick={addFolder}>Back up and sync</button>
          <button onclick={stopChoosing}>Cancel</button>
        </div>
      {:else if confirm}
        <div class="card confirm">
          <h3>Sync "{root}"?</h3>
          <p>
            {confirm.files.toLocaleString()}{confirm.more ? '+' : ''} files, {size(confirm.bytes)}.
            {#if fromNow}Only files from now on are sent; these stay where they are.{/if}
          </p>
          <div class="row">
            <button class="main" disabled={busy} onclick={addFolder}>Sync</button>
            <button onclick={() => (confirm = null)}>Cancel</button>
          </div>
        </div>
      {:else}
        <div class="row" style="margin-top:14px">
          <button class="main" disabled={busy || !path || !root} onclick={check}>Add folder</button>
          {#if cancel}<button onclick={cancel}>Cancel</button>{/if}
        </div>
      {/if}
    {/if}
    {#if error}<p class="error">{error}</p>{/if}
  </div>
</div>

<style>
  .chooser ul {
    list-style: none;
    padding: 0;
    margin: 8px 0;
    max-height: 50vh;
    overflow-y: auto;
  }
  .chooser .link {
    width: 100%;
    text-align: left;
    background: none;
    border: none;
    border-bottom: 1px solid var(--line);
    border-radius: 0;
    padding: 12px 4px;
  }
  .setup {
    max-width: 520px;
    margin: 40px auto;
    padding: 0 16px;
  }
  .setup.wide {
    max-width: 820px;
  }
  .steps {
    display: flex;
    flex-wrap: wrap;
    gap: 6px 18px;
    padding: 0;
    list-style-position: inside;
  }
  .steps .on {
    color: var(--text);
    font-weight: 600;
  }
  form {
    display: flex;
    flex-direction: column;
    align-items: stretch;
  }
  form button {
    align-self: flex-start;
    margin-top: 6px;
  }
  .qr {
    background: white;
    width: 260px;
    padding: 6px;
    border-radius: 8px;
    margin: 10px 0;
  }
</style>
