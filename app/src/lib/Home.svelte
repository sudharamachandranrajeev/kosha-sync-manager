<script lang="ts">
  // The state in one sentence, what needs you (each with one button), and a card per folder.
  import { api, why, ago, size, modeText, type Need, type Overview } from './api'

  type Page = 'home' | 'folder' | 'conflicts' | 'restore' | 'activity' | 'settings'
  let { o, open, add }: { o: Overview; open: (p: Page, root?: string) => void; add: () => void } = $props()

  let error = $state('')
  let notice = $state('')
  let busy = $state('')

  let arming = $state('')

  async function allow(n: Need) {
    arming = ''
    busy = n.root
    error = ''
    try {
      await api.allowDeletions(n.root)
    } catch (e) {
      error = why(e)
    } finally {
      busy = ''
    }
  }

  async function check() {
    busy = 'check'
    error = ''
    notice = ''
    try {
      const r = await api.checkNow()
      notice = r.packsBad.length ? '' : `Checked ${r.packsChecked} packs again: all readable now.`
    } catch (e) {
      error = why(e)
    } finally {
      busy = ''
    }
  }

  let showNotes = $state(false)

  async function update() {
    const u = o.update
    if (!u) return
    error = ''
    busy = 'update'
    try {
      await (u.canInstall ? api.installUpdate() : api.openRelease())
    } catch (e) {
      error = why(e)
    } finally {
      busy = ''
    }
  }

  async function pause(f: Overview['folders'][number]) {
    try {
      await api.folderSave({ ...f, paused: !f.paused })
    } catch (e) {
      error = why(e)
    }
  }
</script>

<h1>{o.sentence}</h1>
<p class="soft">
  Last reached your server: {ago(o.lastContact)}
  {#if o.pausedUntil}· paused until {new Date(o.pausedUntil * 1000).toLocaleString()}{/if}
</p>

<div style="margin-top:16px">
  {#each o.needs as n (n.text)}
    <div class="need" role="alert">
      <span>{n.text}</span>
      <span class="row">
        {#if n.kind === 'held'}
          {#if arming === n.root}
            <span>Deleted files stay in each device's .kosha-trash for 30 days.</span>
            <button class="danger" disabled={busy === n.root} onclick={() => allow(n)}>Delete them</button>
            <button onclick={() => (arming = '')}>Not now</button>
          {:else}
            <button onclick={() => open('folder', n.root)}>Review</button>
            <button class="danger" onclick={() => (arming = n.root)}>Allow</button>
          {/if}
        {:else if n.kind === 'conflicts'}
          <button onclick={() => open('conflicts')}>Settle</button>
        {:else if n.kind === 'damaged'}
          <button disabled={busy === 'check'} onclick={check}>Check again</button>
        {:else if n.kind === 'refused'}
          <button onclick={() => open('folder', n.root)}>See which</button>
        {:else if n.kind === 'missing' || n.kind === 'failed'}
          {#if n.root}<button onclick={() => open('folder', n.root)}>Open folder</button>{/if}
          <button onclick={() => api.syncNow()}>Try again</button>
        {:else}
          <button onclick={() => api.syncNow()}>Try again</button>
        {/if}
      </span>
    </div>
  {/each}
  {#if o.update}
    <div class="card update">
      <div class="row" style="justify-content:space-between">
        <span>
          Kosha {o.update.version} is out{o.update.test ? ' (a test version)' : ''}.
          {#if o.update.notes}<button class="link" onclick={() => (showNotes = !showNotes)}
              >{showNotes ? 'Hide' : "What's new"}</button
            >{/if}
        </span>
        <span class="row">
          <button disabled={busy === 'update'} onclick={update}
            >{busy === 'update' ? 'Updating…' : o.update.canInstall ? 'Update' : 'Get it'}</button
          >
          <button onclick={() => api.dismissUpdate(false)}>Later</button>
          <button onclick={() => api.dismissUpdate(true)}>Skip this version</button>
        </span>
      </div>
      {#if showNotes && o.update.notes}<pre class="notes">{o.update.notes}</pre>{/if}
      {#if o.update.canInstall}
        <p class="soft">Kosha restarts to finish. It waits if a sync is running.</p>
      {:else if o.phone}
        <p class="soft">Opens the release page: download the APK there, or let Obtainium update Kosha for you.</p>
      {:else}
        <p class="soft">This copy does not replace itself: Get it opens the release page.</p>
      {/if}
    </div>
  {/if}
  {#if notice}<p class="soft">{notice} <button onclick={() => (notice = '')}>Clear</button></p>{/if}
  {#if error}<p class="error">{error} <button onclick={() => (error = '')}>Clear</button></p>{/if}
</div>

<div class="row" style="justify-content:space-between;margin-top:18px">
  <h2 style="margin:0">Folders</h2>
  <span class="row">
    <button onclick={() => api.syncNow()}>Sync now</button>
    <button onclick={add}>Add folder</button>
  </span>
</div>

<div class="grid">
  {#each o.folders as f (f.root)}
    <div class="card folder">
      <button class="title" onclick={() => open('folder', f.root)}>
        <strong>{f.root}</strong>
        <span class="path soft">{f.place ?? f.path}</span>
      </button>
      <p class="soft">
        {modeText[f.mode]}{#if f.rules?.length}, {f.rules.length} rule{f.rules.length === 1 ? '' : 's'}{/if} · {f.files}
        files, {size(f.bytes)}
      </p>
      <p class="soft">
        {#if f.paused}Paused{:else if f.waiting}Synced {ago(f.lastSynced)}, now {f.waiting}{:else}Synced {ago(f.lastSynced)}{/if}
        {#if f.conflicts}<span class="conf"> · {f.conflicts} conflict{f.conflicts === 1 ? '' : 's'}</span>{/if}
      </p>
      <div class="row">
        <button onclick={() => pause(f)}>{f.paused ? 'Resume' : 'Pause'}</button>
        <button onclick={() => open('folder', f.root)}>Rules and activity</button>
      </div>
    </div>
  {/each}
</div>

<style>
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(260px, 1fr));
    gap: 12px;
    margin-top: 10px;
  }
  .title {
    border: 0;
    padding: 0;
    background: none;
    text-align: left;
    display: flex;
    flex-direction: column;
    gap: 2px;
    width: 100%;
  }
  .folder p {
    margin: 6px 0;
  }
  .conf {
    color: var(--needs);
  }
</style>
