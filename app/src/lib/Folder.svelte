<script lang="ts">
  // One folder: which way it syncs, rules for its sub-folders, pause, what happened lately,
  // and removing it from Kosha (the files stay).
  import { api, why, ago, size, modeText, type FolderView, type Mode, type Need } from './api'
  import RuleNode from './RuleNode.svelte'
  import Activity from './Activity.svelte'

  let { f, needs, back }: { f: FolderView; needs: Need[]; back: () => void } = $props()

  let error = $state('')
  let busy = $state(false)
  let removing = $state(false)
  let allowing = $state(false)
  const held = $derived(needs.find((n) => n.kind === 'held'))

  async function save(change: Partial<FolderView>) {
    error = ''
    busy = true
    try {
      await api.folderSave({ ...f, ...change })
    } catch (e) {
      error = why(e)
    } finally {
      busy = false
    }
  }

  /** Set the rule for sub-folder `path`; `null` drops it, so the folder's way applies. */
  function setRule(path: string, mode: Mode | null) {
    const rules = (f.rules ?? []).filter((r) => r.path !== path)
    if (mode !== null) rules.push({ path, mode })
    rules.sort((a, b) => a.path.localeCompare(b.path))
    save({ rules })
  }

  async function allow() {
    busy = true
    try {
      await api.allowDeletions(f.root)
      allowing = false
    } catch (e) {
      error = why(e)
    } finally {
      busy = false
    }
  }

  async function remove() {
    try {
      await api.folderRemove(f.root)
      back()
    } catch (e) {
      error = why(e)
    }
  }
</script>

<button onclick={back}>← Folders</button>
<h1 style="margin-top:12px">{f.root}</h1>
<p class="soft path">{f.path} · {f.files} files, {size(f.bytes)} · synced {ago(f.lastSynced)}</p>
{#if !f.exists}<p class="error">This folder is not on this computer right now.</p>{/if}
{#if f.waiting}<p class="soft">Waiting: {f.waiting.replace(/^waiting /, '')}.</p>{/if}

{#each needs as n (n.text)}
  <div class="need" role="alert"><span>{n.text}</span></div>
{/each}

{#if held}
  <div class="card">
    <h2 style="margin-top:0">Held deletions</h2>
    <p>
      Many files that were in {f.root} at the last sync are gone, on this computer or on another device. Kosha has not
      carried those deletions anywhere else yet. If you meant to delete them, allow it. If not, put them back (from the
      Restore page or the device that still has them) and they sync again as usual.
    </p>
    <div class="row">
      {#if allowing}
        <span class="soft">Deleted files stay in each device's .kosha-trash for 30 days.</span>
        <button class="danger" disabled={busy} onclick={allow}>Delete them everywhere</button>
        <button onclick={() => (allowing = false)}>Not now</button>
      {:else}
        <button class="danger" onclick={() => (allowing = true)}>Allow the deletions</button>
      {/if}
    </div>
  </div>
{/if}

<h2>Which way changes go</h2>
<div class="row">
  <div class="seg">
    {#each ['both', 'send', 'receive', 'upload'] as const as m (m)}
      <button class:on={f.mode === m} disabled={busy} onclick={() => save({ mode: m })}>{modeText[m]}</button>
    {/each}
  </div>
  <button disabled={busy} onclick={() => save({ paused: !f.paused })}>
    {f.paused ? 'Resume this folder' : 'Pause this folder'}
  </button>
</div>
{#if f.mode === 'upload'}
  <p class="soft">
    New and changed files go up. Deleting one here leaves it in Kosha, and nothing comes down to this folder.
  </p>
{/if}

<h2>When it syncs</h2>
<label class="check"
  ><input type="checkbox" checked={!!f.wifiOnly} disabled={busy} onchange={() => save({ wifiOnly: !f.wifiOnly })} /> Only
  on Wi-Fi</label
>
<label class="check"
  ><input type="checkbox" checked={!!f.chargingOnly} disabled={busy} onchange={() => save({ chargingOnly: !f.chargingOnly })} />
  Only while charging</label
>
{#if f.since}
  <p class="soft">
    Files from before {new Date(f.since * 1000).toLocaleDateString()} stay out.
    <button disabled={busy} onclick={() => save({ since: undefined })}>Send the older ones too</button>
  </p>
{/if}

<h2>Rules for sub-folders</h2>
<p class="soft">A rule covers a sub-folder and everything in it. The deepest rule wins.</p>
<div class="card tree">
  <RuleNode root={f.root} rel="" rules={f.rules ?? []} {setRule} {busy} />
</div>

{#if error}<p class="error">{error}</p>{/if}

<h2>Lately</h2>
<Activity root={f.root} />

<h2>Remove</h2>
{#if removing}
  <p>Kosha stops syncing {f.root} on this computer. The files stay where they are, and other devices are not touched.</p>
  <div class="row">
    <button class="danger" onclick={remove}>Remove {f.root} from Kosha</button>
    <button onclick={() => (removing = false)}>Cancel</button>
  </div>
{:else}
  <button onclick={() => (removing = true)}>Remove from Kosha…</button>
{/if}

<style>
  .tree {
    padding: 8px 10px;
    max-height: 360px;
    overflow: auto;
  }
</style>
