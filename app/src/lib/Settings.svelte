<script lang="ts">
  import { onMount } from 'svelte'
  import { api, why, ago, type Overview, type Settings } from './api'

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

  let name = $state('')

  const rename = () =>
    run(async () => {
      await api.renameDevice(name)
      if (s) s.deviceName = name.trim()
      return 'Renamed. Other devices see the new name after their next sync.'
    })

  onMount(async () => {
    s = await api.settings()
    name = s.deviceName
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
  <label class="check"
    ><input type="checkbox" bind:checked={s.pauseOnMetered} onchange={save} /> Wait while on a metered connection (a phone
    hotspot)</label
  >
  <label class="check"
    ><input type="checkbox" bind:checked={s.pauseOnBattery} onchange={save} /> Wait while on battery</label
  >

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
  .check {
    display: flex;
    gap: 8px;
    align-items: center;
    margin: 8px 0;
  }
  .note {
    color: var(--ok);
  }
</style>
