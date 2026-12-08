<script lang="ts">
  import { onMount } from 'svelte'
  import { api, why, ago, type Overview, type Settings, type UpdateSettings } from './api'

  let { o }: { o: Overview } = $props()

  let s = $state<Settings | null>(null)
  let error = $state('')
  let note = $state('')
  let busy = $state(false)
  let leaving = $state(false)

  async function save() {
    if (!s) return
    error = note = ''
    try {
      await api.saveSettings(s)
      note = 'Saved.'
    } catch (e) {
      error = why(e)
      s = await api.settings()
    }
  }

  async function run(f: () => Promise<string | void>) {
    error = note = ''
    busy = true
    try {
      note = (await f()) ?? ''
    } catch (e) {
      error = why(e)
    } finally {
      busy = false
    }
  }

  const check = () =>
    run(async () => {
      const r = await api.checkNow()
      return r.packsBad.length
        ? `${r.packsBad.length} of ${r.packsChecked} packs could not be read back.`
        : `Read back ${r.packsChecked} packs: all fine.`
    })

  let up = $state<UpdateSettings | null>(null)

  async function saveUpdates() {
    if (!up) return
    error = note = ''
    try {
      await api.saveUpdateSettings(up.check, up.tests)
      note = 'Saved.'
    } catch (e) {
      error = why(e)
    }
  }

  let name = $state('')
  let bg = $state<{ phone: boolean; exempt: boolean; lastPass: number | null } | null>(null)

  async function lookAtBackground() {
    try {
      bg = await api.background()
    } catch (e) {
      error = why(e)
    }
  }

  const rename = () =>
    run(async () => {
      await api.renameDevice(name)
      if (s) s.deviceName = name.trim()
      return 'Renamed. Other devices see the new name after their next sync.'
    })

  onMount(() => {
    api.settings().then((v) => ((s = v), (name = v.deviceName)))
    api.updateSettings().then((v) => (up = v))
    lookAtBackground()
    // Coming back from Android's battery question: look again.
    const again = () => document.visibilityState === 'visible' && lookAtBackground()
    document.addEventListener('visibilitychange', again)
    return () => document.removeEventListener('visibilitychange', again)
  })
</script>

<h1>Settings</h1>
{#if note}<p class="note">{note}</p>{/if}
{#if error}<p class="error">{error}</p>{/if}

<h2>Pausing</h2>
<div class="row">
  <button onclick={() => run(() => api.pause(60))}>Pause for 1 hour</button>
  <button
    onclick={() =>
      run(() => {
        const t = new Date()
        t.setDate(t.getDate() + 1)
        t.setHours(8, 0, 0, 0)
        return api.pause(Math.ceil((t.getTime() - Date.now()) / 60000))
      })}>Pause until tomorrow</button
  >
  {#if o.pausedUntil}<button onclick={() => run(() => api.pause(0))}>Resume now</button>{/if}
</div>
{#if o.pausedUntil}<p class="soft">Paused until {new Date(o.pausedUntil * 1000).toLocaleString()}.</p>{/if}
{#if s}
  {#if o.phone}
    <label class="check"
      ><input type="checkbox" bind:checked={s.pauseOnMetered} onchange={save} /> Sync only on Wi-Fi (not on mobile data)</label
    >
    <label class="check"
      ><input type="checkbox" bind:checked={s.pauseOnBattery} onchange={save} /> Sync only while charging</label
    >
  {:else}
    <label class="check"
      ><input type="checkbox" bind:checked={s.pauseOnMetered} onchange={save} /> Wait while on a metered connection (a
      phone hotspot)</label
    >
    <label class="check"
      ><input type="checkbox" bind:checked={s.pauseOnBattery} onchange={save} /> Wait while on battery</label
    >
  {/if}

  {#if bg?.phone}
    <h2>In the background</h2>
    <p>
      Kosha syncs about every 15 minutes, with the app closed.
      {#if bg.lastPass}Last time: {ago(bg.lastPass)}.{:else}It has not run in the background yet.{/if}
    </p>
    {#if bg.exempt}
      <p class="soft">Android's battery saving leaves Kosha alone.</p>
    {:else}
      <p>Android may delay or stop Kosha to save battery. Allowing it keeps syncing on time.</p>
      <button onclick={() => run(() => api.askBackground())}>Allow Kosha in the background</button>
    {/if}
    <p class="soft">
      Some phones (Xiaomi, Samsung, Huawei, OnePlus and others) have battery settings of their own. If syncing stops while
      the app is closed, set Kosha to "No restrictions" or "Don't optimise" there too.
    </p>
  {/if}

  <h2>This device</h2>
  <p class="soft">Other devices use this name when they show where a change came from.</p>
  <div class="row">
    <input bind:value={name} maxlength="60" aria-label="This device's name" />
    <button disabled={busy || !name.trim() || name.trim() === s.deviceName} onclick={rename}>Rename</button>
  </div>

  {#if !o.phone}
    <h2>Starting</h2>
    <label class="check"
      ><input type="checkbox" bind:checked={s.autostart} onchange={save} /> Start Kosha when I log in, in the tray</label
    >
    <p class="soft">Closing the window leaves Kosha running in the tray. Quit stops it.</p>
    <button onclick={() => api.quit()}>Quit Kosha</button>
  {/if}
{/if}

{#if up}
  <h2>New versions</h2>
  <p class="soft">This is Kosha {up.current}.</p>
  <label class="check"
    ><input type="checkbox" bind:checked={up.check} onchange={saveUpdates} /> Tell me when a new version is out</label
  >
  <label class="check"
    ><input type="checkbox" bind:checked={up.tests} disabled={!up.check} onchange={saveUpdates} /> Include test versions</label
  >
  <p class="soft">
    Kosha asks GitHub once a day and sends nothing about you. It never installs without asking.
    {#if !up.canInstall}This copy does not replace itself: you download new versions from the release page.{/if}
  </p>
{/if}

<h2>Account</h2>
<p>{o.email} on {o.server}</p>
<p class="soft">Last reached the server {ago(o.lastContact)}.</p>
{#if leaving}
  <p>This device stops syncing until you sign in again. Your files stay where they are.</p>
  <div class="row">
    <button class="danger" disabled={busy} onclick={() => run(() => api.signOut())}>Sign out</button>
    <button onclick={() => (leaving = false)}>Cancel</button>
  </div>
{:else}
  <button onclick={() => (leaving = true)}>Sign out…</button>
{/if}

<h2>Storage</h2>
<p class="path">{o.storage}</p>
<button disabled={busy} onclick={check}>{busy ? 'Checking…' : 'Check stored data now'}</button>

<style>
  .note {
    color: var(--ok);
  }
</style>
