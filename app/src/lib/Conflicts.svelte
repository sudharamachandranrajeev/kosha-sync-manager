<script lang="ts">
  // Files changed on two devices before they could sync. Kosha kept both: the other device's
  // version sits beside yours as a conflict copy. Nothing chosen here deletes anything; the
  // version not kept goes to the folder's .kosha-trash.
  import { onMount } from 'svelte'
  import { api, why, when, type Conflict } from './api'

  type Keep = 'mine' | 'theirs' | 'both'
  let list = $state<Conflict[] | null>(null)
  let error = $state('')
  let busy = $state(false)

  async function load() {
    try {
      list = await api.conflicts()
    } catch (e) {
      error = why(e)
    }
  }

  async function settle(cs: Conflict[], keep: Keep) {
    error = ''
    busy = true
    for (const c of cs) {
      try {
        await api.resolve(c, keep)
      } catch (e) {
        error = `${c.path}: ${why(e)}`
        break
      }
    }
    busy = false
    await load()
  }

  onMount(load)
</script>

<h1>Conflicts</h1>
<p class="soft">
  These files changed on two devices at once. Choose which version to keep. The other goes to the folder's
  .kosha-trash, so you can still get it back.
</p>
{#if error}<p class="error">{error}</p>{/if}

{#if list === null}
  <p class="soft">Looking…</p>
{:else if list.length === 0}
  <p>No conflicts.</p>
{:else}
  <div class="row" style="margin:12px 0">
    <span class="soft">All {list.length}:</span>
    <button disabled={busy} onclick={() => settle(list!, 'mine')}>Keep mine</button>
    <button disabled={busy} onclick={() => settle(list!, 'theirs')}>Keep theirs</button>
    <button disabled={busy} onclick={() => settle(list!, 'both')}>Keep both</button>
  </div>
  {#each list as c (c.root + c.copy)}
    <div class="card item">
      <strong class="path">{c.root}/{c.path}</strong>
      <p class="soft">The other version came from device {c.device} at {when(c.at)}: <span class="path">{c.copy}</span></p>
      <div class="row">
        <button disabled={busy} onclick={() => settle([c], 'mine')}>Keep mine</button>
        <button disabled={busy} onclick={() => settle([c], 'theirs')}>Keep theirs</button>
        <button disabled={busy} onclick={() => settle([c], 'both')}>Keep both</button>
      </div>
    </div>
  {/each}
{/if}

<style>
  .item {
    margin-bottom: 8px;
  }
</style>
