<script lang="ts">
  import { listen } from '@tauri-apps/api/event'
  import { onMount } from 'svelte'
  import { api, type Overview } from './lib/api'
  import Setup from './lib/Setup.svelte'
  import Home from './lib/Home.svelte'
  import Folder from './lib/Folder.svelte'
  import Conflicts from './lib/Conflicts.svelte'
  import Restore from './lib/Restore.svelte'
  import Activity from './lib/Activity.svelte'
  import Settings from './lib/Settings.svelte'
  import Browse from './lib/Browse.svelte'

  type Page = 'home' | 'folder' | 'browse' | 'conflicts' | 'restore' | 'activity' | 'settings'

  let o = $state<Overview | null>(null)
  let page = $state<Page>('home')
  let folder = $state('')
  let adding = $state(false)

  // A phone can browse and keep files without syncing any folder of its own.
  const ready = $derived(
    o !== null && o.signedIn && o.storage !== null && (o.folders.length > 0 || o.phone) && !adding,
  )
  const conflictCount = $derived(o?.folders.reduce((n, f) => n + f.conflicts, 0) ?? 0)

  async function refresh() {
    o = await api.status()
  }

  function open(p: Page, root = '') {
    page = p
    folder = root
  }

  onMount(() => {
    refresh()
    const un = [
      listen<Overview>('status', (e) => (o = e.payload)),
      listen<string>('open-page', (e) => open(e.payload as Page)),
    ]
    return () => un.forEach((p) => p.then((f) => f()))
  })
</script>

{#if o === null}
  <p class="soft pad">Starting…</p>
{:else if !ready}
  <Setup {o} {refresh} done={() => ((adding = false), open('home'))} cancel={adding ? () => (adding = false) : null} />
{:else}
  <div class="shell">
    <nav>
      <div class="state">
        <span class="dot {o.look}"></span>
        <strong>Kosha</strong>
      </div>
      <button class:on={page === 'home' || page === 'folder'} onclick={() => open('home')}>Folders</button>
      <button class:on={page === 'browse'} onclick={() => open('browse')}>Browse</button>
      <button class:on={page === 'conflicts'} onclick={() => open('conflicts')}>
        Conflicts {#if conflictCount}<span class="badge">{conflictCount}</span>{/if}
      </button>
      <button class:on={page === 'restore'} onclick={() => open('restore')}>Restore</button>
      <button class:on={page === 'activity'} onclick={() => open('activity')}>Activity</button>
      <button class:on={page === 'settings'} onclick={() => open('settings')}>Settings</button>
    </nav>
    <main>
      {#if page === 'home'}
        <Home {o} {open} add={() => (adding = true)} />
      {:else if page === 'folder'}
        {@const f = o.folders.find((f) => f.root === folder)}
        {#if f}
          <Folder {f} needs={o.needs.filter((n) => n.root === f.root)} back={() => open('home')} />
        {:else}
          <p class="soft">That folder is gone. <button onclick={() => open('home')}>Back</button></p>
        {/if}
      {:else if page === 'browse'}
        <Browse phone={o.phone} />
      {:else if page === 'conflicts'}
        <Conflicts />
      {:else if page === 'restore'}
        <Restore folders={o.folders} />
      {:else if page === 'activity'}
        <Activity root={null} />
      {:else}
        <Settings {o} />
      {/if}
    </main>
  </div>
{/if}

<style>
  .pad {
    padding: 24px;
  }
  .shell {
    display: grid;
    grid-template-columns: 180px 1fr;
    min-height: 100vh;
  }
  nav {
    border-right: 1px solid var(--line);
    background: var(--panel);
    padding: 14px 10px;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }
  .state {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 4px 8px 14px;
  }
  nav button {
    text-align: left;
    border: 0;
    display: flex;
    justify-content: space-between;
  }
  nav button.on {
    background: var(--bg);
    font-weight: 600;
  }
  .badge {
    background: var(--needs);
    color: white;
    border-radius: 9px;
    padding: 0 7px;
    font-size: 12px;
  }
  main {
    padding: 20px 24px;
    max-width: 900px;
    min-width: 0;
  }
  /* A phone: the page list becomes a bar along the bottom, within thumb reach. */
  @media (max-width: 640px) {
    .shell {
      grid-template-columns: 1fr;
      min-height: 100dvh;
      padding-bottom: calc(56px + env(safe-area-inset-bottom));
    }
    nav {
      position: fixed;
      inset: auto 0 0 0;
      z-index: 10;
      flex-direction: row;
      gap: 0;
      padding: 4px 4px env(safe-area-inset-bottom);
      border-right: 0;
      border-top: 1px solid var(--line);
      overflow-x: auto;
    }
    .state {
      display: none;
    }
    nav button {
      flex: 1 1 0;
      min-width: 0;
      justify-content: center;
      gap: 2px;
      min-height: 48px;
      padding: 0 2px;
      font-size: 12px;
    }
    main {
      padding: 14px;
    }
  }
</style>
