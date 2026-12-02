<script lang="ts">
  // First run, step by step: sign in to Brahma, connect storage, add the first folder.
  // Storage is already connected when another device did it, so that step is skipped.
  import { onDestroy } from 'svelte'
  import { api, why, modeText, type Mode, type Overview, type QrView } from './api'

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

  async function pick() {
    const p = await api.pickFolder()
    if (p) {
      path = p
      if (!root) root = p.split(/[\\/]/).filter(Boolean).pop() ?? ''
    }
  }

  const addFolder = () =>
    go(async () => {
      await api.folderAdd(root, path, mode)
      await refresh()
      done()
    })

  onDestroy(() => clearTimeout(timer))
</script>

<div class="setup">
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
          <div class="qr">{@html qr.svg}</div>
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
        Pick a folder on this computer. If another device already has a folder with this name, the two are kept in
        step.
      </p>
      <div class="row">
        <button onclick={pick}>Choose folder…</button>
        <span class="path">{path || 'none chosen'}</span>
      </div>
      <label class="field">Name in Kosha <input bind:value={root} placeholder="Documents" /></label>
      <span class="soft">Which way changes go</span>
      <div class="seg">
        {#each ['both', 'send', 'receive'] as const as m (m)}
          <button class:on={mode === m} onclick={() => (mode = m)}>{modeText[m]}</button>
        {/each}
      </div>
      <div class="row" style="margin-top:14px">
        <button class="main" disabled={busy || !path || !root} onclick={addFolder}>Add folder</button>
        {#if cancel}<button onclick={cancel}>Cancel</button>{/if}
      </div>
    {/if}
    {#if error}<p class="error">{error}</p>{/if}
  </div>
</div>

<style>
  .setup {
    max-width: 520px;
    margin: 40px auto;
    padding: 0 16px;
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
