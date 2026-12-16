<script lang="ts">
  // One folder: which way it syncs, rules for its sub-folders, pause, what happened lately,
  // and removing it from Kosha (the files stay).
  import { api, why, ago, size, modeText, type FolderView, type Mode, type Need, type Rule } from './api'
  import RuleNode from './RuleNode.svelte'
  import Choose from './Choose.svelte'
  import Activity from './Activity.svelte'

  let { f, needs, back }: { f: FolderView; needs: Need[]; back: () => void } = $props()

  let error = $state('')
  let busy = $state(false)
  let removing = $state(false)
  let allowing = $state(false)
  const held = $derived(needs.find((n) => n.kind === 'held'))
  let pattern = $state('')
  let keep = $state('')
  let choosing = $state(false)
  let choice = $state<{ skip: string[]; rules: Rule[] } | null>(null)

  function stopChoosing() {
    choosing = false
    choice = null
    api.chooseClose()
  }

  async function saveChoice() {
    if (!choice) return
    await save({ skip: choice.skip, rules: choice.rules })
    if (!error) stopChoosing()
  }

  function addSkip() {
    const p = pattern.trim()
    if (p && !(f.skip ?? []).includes(p)) save({ skip: [...(f.skip ?? []), p] })
    pattern = ''
  }

  /** Sync one file or sub-folder that a pattern leaves out, the folder's way. */
  function addKeep() {
    const p = keep.trim().replace(/\\/g, '/').replace(/^\/+|\/+$/g, '')
    if (p) setRule(p, f.mode)
    keep = ''
  }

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
<p class="soft path">{f.place ?? f.path} · {f.files} files, {size(f.bytes)} · synced {ago(f.lastSynced)}</p>
{#if !f.exists}<p class="error">This folder is not on this computer right now.</p>{/if}
{#if f.waiting}<p class="soft">This folder is {f.waiting}.</p>{/if}

{#each needs as n (n.text)}
  <div class="need" role="alert"><span>{n.text}</span></div>
{/each}

{#if f.refused?.length}
  <div class="card">
    <h2 style="margin-top:0">Files this computer cannot keep</h2>
    <p>
      These came from another device, but this computer cannot hold them under their names. Kosha leaves them as they
      are in storage and on the other device. Rename them there and they arrive here at the next sync.
    </p>
    <ul class="refused">
      {#each f.refused as r (r)}<li>{r}</li>{/each}
    </ul>
  </div>
{/if}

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

<h2>What syncs to this computer</h2>
<p class="soft">
  Everything in {f.root} is backed up. Here you choose which parts this computer also keeps a working copy of. Each
  computer chooses for itself.
</p>
{#if choosing}
  <Choose path={f.path} root={f.root} mode={f.mode} bind:choice />
  <div class="row" style="margin-top:10px">
    <button class="main" disabled={busy || !choice} onclick={saveChoice}>Save</button>
    <button onclick={stopChoosing}>Cancel</button>
  </div>
{:else}
  <button disabled={busy || !f.exists} onclick={() => (choosing = true)}>Choose what syncs here…</button>
{/if}

<details class="advanced">
<summary class="soft">Advanced: name patterns</summary>
<p class="soft">
  Files and folders matching these are backed up but not synced to this computer, wherever they are in {f.root}. *
  stands for any letters; a pattern starting with / counts from the top of the folder.
</p>
<div class="chips">
  {#each f.skip ?? [] as p (p)}
    <span class="chip"
      >{p}
      <button
        class="x"
        aria-label="Stop leaving out {p}"
        disabled={busy}
        onclick={() => save({ skip: (f.skip ?? []).filter((x) => x !== p) })}>×</button
      ></span
    >
  {:else}
    <span class="soft">Nothing is left out.</span>
  {/each}
</div>
<form class="row" onsubmit={(e) => (e.preventDefault(), addSkip())}>
  <input bind:value={pattern} placeholder="A name, like node_modules or *.log" aria-label="Pattern not to sync here" />
  <button disabled={busy || !pattern.trim()}>Don't sync here</button>
</form>
<form class="row" style="margin-top:8px" onsubmit={(e) => (e.preventDefault(), addKeep())}>
  <input bind:value={keep} placeholder="A path inside {f.root}, like site/node_modules" aria-label="Path to sync anyway" />
  <button disabled={busy || !keep.trim()}>Sync this one anyway</button>
</form>
</details>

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
  .advanced {
    margin-top: 14px;
  }
  .advanced summary {
    cursor: pointer;
    margin-bottom: 8px;
  }
  .chips {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-bottom: 10px;
  }
  .chip {
    display: inline-flex;
    align-items: center;
    gap: 2px;
    padding: 2px 4px 2px 10px;
    border-radius: 999px;
    background: var(--card, rgba(127, 127, 127, 0.12));
    font-family: ui-monospace, monospace;
    font-size: 0.9em;
  }
  .chip .x {
    border: none;
    background: none;
    padding: 0 6px;
    min-width: 0;
  }
  .refused {
    margin: 0;
    padding-left: 20px;
    font-family: ui-monospace, monospace;
    font-size: 0.9em;
    max-height: 200px;
    overflow: auto;
  }
</style>
