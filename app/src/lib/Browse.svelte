<script lang="ts">
  // Every folder in the account, read from the index: nothing is downloaded to look. "Keep" saves
  // a copy into Download/Kosha/<folder>/…; on a phone, "Open" hands one file to another app.
  import { onMount } from 'svelte'
  import { api, why, when, size, type BrowseFolder, type Entry } from './api'

  let { phone }: { phone: boolean } = $props()

  let folders = $state<BrowseFolder[] | null>(null)
  let root = $state<string | null>(null)
  let dir = $state('')
  let entries = $state<Entry[] | null>(null)
  let error = $state('')
  let note = $state('')
  let busy = $state('')
  let granted = $state(true)

  const crumbs = $derived(dir ? dir.split('/') : [])
  const join = (name: string) => (dir ? `${dir}/${name}` : name)

  async function check() {
    try {
      granted = (await api.storageAccess()).granted
    } catch (e) {
      error = why(e)
    }
  }

  async function go(r: string | null, d = '') {
    error = note = ''
    root = r
    dir = d
    entries = null
    try {
      if (r === null) folders = await api.browseFolders()
      else entries = await api.browse(r, d)
    } catch (e) {
      error = why(e)
    }
  }

  async function act(label: string, f: () => Promise<string | void>) {
    error = note = ''
    busy = label
    try {
      note = (await f()) ?? ''
    } catch (e) {
      error = why(e)
    } finally {
      busy = ''
    }
  }

  const keep = (path: string) =>
    act(`keep:${path}`, async () => {
      const k = await api.keep(root!, path)
      const done = k.written === 1 ? '1 file' : `${k.written} files`
      const had = k.already ? ` (${k.already} already there)` : ''
      return `Saved ${done}${had} to ${k.place}.`
    })

  const open = (path: string) => act(`open:${path}`, () => api.openFile(root!, path))

  onMount(() => {
    go(null)
    check()
    // Coming back from Android's settings page: look again.
    const again = () => document.visibilityState === 'visible' && check()
    document.addEventListener('visibilitychange', again)
    return () => document.removeEventListener('visibilitychange', again)
  })
</script>

<h1>Browse</h1>
<p class="soft">Everything in your account, including folders this device does not sync. Nothing downloads until you ask.</p>

{#if !granted}
  <div class="card warn">
    <p>To save files into Download, Kosha needs <strong>All files access</strong>. Android asks you once.</p>
    <button onclick={() => act('ask', () => api.askStorageAccess())}>Open the setting</button>
  </div>
{/if}
{#if note}<p class="note">{note}</p>{/if}
{#if error}<p class="error">{error}</p>{/if}

{#if root === null}
  {#if folders === null}
    <p class="soft">Loading…</p>
  {:else if folders.length === 0}
    <p class="soft">No files in your account yet.</p>
  {:else}
    <ul class="list">
      {#each folders as f (f.root)}
        <li>
          <button class="item" onclick={() => go(f.root)}>
            <span class="name">{f.root}</span>
            <span class="soft">{f.files} files · {size(f.size)}{f.here ? ' · synced here' : ''}</span>
          </button>
        </li>
      {/each}
    </ul>
  {/if}
{:else}
  <nav class="crumbs" aria-label="Where you are">
    <button onclick={() => go(null)}>All folders</button>
    <span>/</span>
    <button onclick={() => go(root)}>{root}</button>
    {#each crumbs as c, i (i)}
      <span>/</span>
      <button onclick={() => go(root, crumbs.slice(0, i + 1).join('/'))}>{c}</button>
    {/each}
  </nav>
  <div class="row">
    <button disabled={!!busy || !granted} onclick={() => keep(dir)}>
      {busy === `keep:${dir}` ? 'Saving…' : `Keep all of ${crumbs.at(-1) ?? root}`}
    </button>
  </div>
  {#if entries === null}
    <p class="soft">Loading…</p>
  {:else if entries.length === 0}
    <p class="soft">Empty.</p>
  {:else}
    <ul class="list">
      {#each entries as e (e.name + e.dir)}
        <li>
          {#if e.dir}
            <button class="item" onclick={() => go(root, join(e.name))}>
              <span class="name">{e.name}/</span>
              <span class="soft">{e.files} files · {size(e.size)}</span>
            </button>
          {:else}
            <div class="item file">
              <span class="name">{e.name}</span>
              <span class="soft">{size(e.size)} · {when(e.changed)} · from {e.from}</span>
              <span class="row">
                {#if phone}
                  <button disabled={!!busy} onclick={() => open(join(e.name))}>
                    {busy === `open:${join(e.name)}` ? 'Fetching…' : 'Open'}
                  </button>
                {/if}
                <button disabled={!!busy || !granted} onclick={() => keep(join(e.name))}>
                  {busy === `keep:${join(e.name)}` ? 'Saving…' : 'Keep'}
                </button>
              </span>
            </div>
          {/if}
        </li>
      {/each}
    </ul>
  {/if}
{/if}

<style>
  .list {
    list-style: none;
    padding: 0;
    margin: 8px 0;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--panel);
  }
  .list li + li {
    border-top: 1px solid var(--line);
  }
  .item {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 2px;
    width: 100%;
    border: 0;
    border-radius: 0;
    background: none;
    padding: 10px 14px;
    min-height: 48px;
    text-align: left;
  }
  .file .row {
    margin-top: 4px;
  }
  .name {
    font-weight: 600;
    overflow-wrap: anywhere;
  }
  .crumbs {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 2px 4px;
    margin: 8px 0;
  }
  .crumbs button {
    border: 0;
    background: none;
    color: var(--accent);
    padding: 4px 2px;
    min-height: 40px;
  }
  .warn {
    border-color: var(--needs);
    background: var(--needs-bg);
    margin: 8px 0;
  }
  .note {
    color: var(--ok);
    overflow-wrap: anywhere;
  }
</style>
