<script lang="ts">
  // Two ways back: the trash (files deleted or replaced on this computer, kept 30 days), and a
  // file's history (every version Kosha stored). Restoring never overwrites a file.
  import { onMount } from 'svelte'
  import { api, why, when, size, type FolderView, type Trashed, type Version } from './api'

  let { folders }: { folders: FolderView[] } = $props()

  let items = $state<Trashed[] | null>(null)
  let filter = $state('')
  let error = $state('')
  let note = $state('')

  let hRoot = $state('')
  let hPath = $state('')
  let versions = $state<Version[] | null>(null)

  const shown = $derived(
    (items ?? []).filter((t) => !filter || `${t.root}/${t.path}`.toLowerCase().includes(filter.toLowerCase())),
  )

  async function load() {
    try {
      items = await api.trash()
    } catch (e) {
      error = why(e)
    }
  }

  async function untrash(t: Trashed) {
    error = note = ''
    try {
      note = `Put back as ${t.root}/${await api.untrash(t)}.`
      await load()
    } catch (e) {
      error = why(e)
    }
  }

  async function lookUp(e: Event) {
    e.preventDefault()
    error = note = ''
    try {
      versions = await api.history(hRoot, hPath)
    } catch (e) {
      error = why(e)
    }
  }

  async function restore(v: Version) {
    error = note = ''
    try {
      note = `Saved beside it as ${await api.restoreVersion(hRoot, hPath, v.n)}.`
    } catch (e) {
      error = why(e)
    }
  }

  onMount(() => {
    hRoot = folders[0]?.root ?? ''
    load()
  })
</script>

<h1>Restore</h1>
{#if note}<p class="note">{note}</p>{/if}
{#if error}<p class="error">{error}</p>{/if}

<h2>A file's history</h2>
<form class="row" onsubmit={lookUp}>
  <select bind:value={hRoot} aria-label="Folder">
    {#each folders as f (f.root)}<option value={f.root}>{f.root}</option>{/each}
  </select>
  <input bind:value={hPath} placeholder="path/in/the/folder.txt" aria-label="File" style="flex:1" required />
  <button>Show versions</button>
</form>
{#if versions}
  {#if versions.length === 0}
    <p class="soft">Kosha has no versions of that file.</p>
  {:else}
    <table>
      <thead><tr><th>Saved</th><th>Size</th><th>Device</th><th></th></tr></thead>
      <tbody>
        {#each versions as v (v.n)}
          <tr>
            <td>{when(v.at)}{#if v.current} (now){:else if v.deleted} (deleted){/if}</td>
            <td>{v.deleted ? '' : size(v.size)}</td>
            <td class="soft">{v.device}</td>
            <td>{#if !v.deleted}<button onclick={() => restore(v)}>Save a copy</button>{/if}</td>
          </tr>
        {/each}
      </tbody>
    </table>
  {/if}
{/if}

<h2>Trash</h2>
<p class="soft">Files deleted or replaced on this computer by a sync or a conflict, kept for 30 days.</p>
<input bind:value={filter} placeholder="Filter" aria-label="Filter the trash" />
{#if items === null}
  <p class="soft">Looking…</p>
{:else if shown.length === 0}
  <p class="soft">Nothing here.</p>
{:else}
  <table style="margin-top:8px">
    <thead><tr><th>File</th><th>Moved to trash (UTC)</th><th>Size</th><th></th></tr></thead>
    <tbody>
      {#each shown.slice(0, 500) as t (t.root + t.when + t.path)}
        <tr>
          <td class="path">{t.root}/{t.path}</td>
          <td>{t.when}</td>
          <td>{size(t.size)}</td>
          <td><button onclick={() => untrash(t)}>Put back</button></td>
        </tr>
      {/each}
    </tbody>
  </table>
  {#if shown.length > 500}<p class="soft">Showing 500 of {shown.length}. Filter to find the rest.</p>{/if}
{/if}

<style>
  .note {
    color: var(--ok);
  }
</style>
