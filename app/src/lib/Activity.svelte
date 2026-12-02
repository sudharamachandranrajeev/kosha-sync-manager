<script lang="ts">
  // What syncs on this computer did lately: the newest 200 changes, for one folder or all.
  import { listen } from '@tauri-apps/api/event'
  import { onMount } from 'svelte'
  import { api, why, when, type Activity } from './api'

  let { root }: { root: string | null } = $props()

  let list = $state<Activity[] | null>(null)
  let error = $state('')

  const words: Record<Activity['kind'], string> = {
    sent: 'Sent',
    deleted: 'Deleted elsewhere',
    received: 'Received',
    trashed: 'Moved to trash',
    conflict: 'Conflict',
    failed: 'Failed',
  }

  async function load() {
    try {
      list = await api.activity(root)
    } catch (e) {
      error = why(e)
    }
  }

  onMount(() => {
    load()
    const un = listen('status', load)
    return () => un.then((f) => f())
  })
</script>

{#if root === null}<h1>Activity</h1>{/if}
{#if error}
  <p class="error">{error}</p>
{:else if list === null}
  <p class="soft">Loading…</p>
{:else if list.length === 0}
  <p class="soft">Nothing yet.</p>
{:else}
  <table>
    <tbody>
      {#each list as a, i (i)}
        <tr>
          <td class="soft nowrap">{when(a.at)}</td>
          <td class:bad={a.kind === 'failed' || a.kind === 'conflict'} class="nowrap">{words[a.kind]}</td>
          <td class="path">{root === null ? `${a.root}/` : ''}{a.path}</td>
        </tr>
      {/each}
    </tbody>
  </table>
{/if}

<style>
  .nowrap {
    white-space: nowrap;
  }
  .bad {
    color: var(--needs);
  }
</style>
