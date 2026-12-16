<script lang="ts">
  // What syncs to this computer, by project and by kind. Everything in the folder is backed up
  // either way; the ticks only say what this computer also keeps a working copy of.
  import { onDestroy, onMount } from 'svelte'
  import { listen } from '@tauri-apps/api/event'
  import { api, why, size, type Choices, type ChoiceGroup, type ChoiceProject, type Mode } from './api'

  let {
    path,
    root,
    mode,
    choice = $bindable(null),
  }: {
    path: string
    root: string
    mode: Mode
    /** The chosen ticks, as the folder stores them; null until the folder has been looked through. */
    choice?: { skip: string[]; rules: { path: string; mode: Mode }[] } | null
  } = $props()

  let c = $state<Choices | null>(null)
  let counted = $state({ files: 0, bytes: 0 })
  let error = $state('')
  let busy = $state(false)
  let open = $state<Record<string, boolean>>({})
  let unlisten: (() => void) | null = null

  onMount(async () => {
    unlisten = await listen<{ files: number; bytes: number }>('choose-progress', (e) => (counted = e.payload))
    try {
      show(await api.chooseScan(path, root))
    } catch (e) {
      error = why(e)
    }
  })
  onDestroy(() => unlisten?.())

  function show(next: Choices) {
    c = next
    choice = { skip: next.skip, rules: next.rules }
  }

  async function set(parts: [string, string][], on: boolean) {
    if (!c) return
    busy = true
    error = ''
    try {
      show(await api.chooseSet(mode, c.skip, c.rules, parts, on))
    } catch (e) {
      error = why(e)
    } finally {
      busy = false
    }
  }

  async function recommended() {
    if (!c) return
    busy = true
    try {
      show(await api.chooseRecommended(mode, c.rules))
    } catch (e) {
      error = why(e)
    } finally {
      busy = false
    }
  }

  const all = (g: ChoiceGroup) => g.items.every((i) => i.synced)
  const some = (g: ChoiceGroup) => g.items.some((i) => i.synced)
  const groupSynced = (p: ChoiceProject, g: ChoiceGroup) =>
    p.synced ? (g.items.length ? g.items.filter((i) => i.synced).reduce((n, i) => n + i.size, 0) : g.size) : 0
  const projectSynced = (p: ChoiceProject) => p.groups.reduce((n, g) => n + groupSynced(p, g), 0)
  const name = (p: ChoiceProject) => p.name || 'Files at the top'
  const shown = (pattern: string) => pattern.replace(/^\//, '')
  const files = (n: number) => `${n.toLocaleString()} ${n === 1 ? 'file' : 'files'}`
</script>

{#if !c}
  <div class="card">
    {#if error}
      <p class="error">{error}</p>
    {:else}
      <p>Looking through {root}…</p>
      <p class="soft">{files(counted.files)} so far, {size(counted.bytes)}.</p>
      <progress></progress>
    {/if}
  </div>
{:else}
  <div class="sum card">
    <div>
      <b>Backed up:</b> everything, {size(c.totals.bytes)} in {files(c.totals.files)}.
    </div>
    <div>
      <b>Syncs to this computer:</b> {size(c.totals.syncedBytes)} in {files(c.totals.syncedFiles)}.
    </div>
    <p class="soft">
      Ticked parts are kept the same on this computer and your other devices. Unticked parts stay safe in the backup but
      are not copied here. Kosha has ticked what a project needs to build.
    </p>
    <button disabled={busy} onclick={recommended}>Use Kosha's picks</button>
  </div>

  <ul class="projects">
    {#each c.projects as p (p.name)}
      <li class="project">
        <div class="line">
          {#if p.name}
            <input
              type="checkbox"
              checked={p.synced}
              disabled={busy}
              aria-label="Sync {name(p)} to this computer"
              onchange={() => set([[p.pattern, p.sample]], !p.synced)}
            />
          {:else}
            <input type="checkbox" checked disabled aria-label="Files at the top always sync" />
          {/if}
          <button class="open" onclick={() => (open[p.name] = !open[p.name])} aria-expanded={!!open[p.name]}>
            <span class="arrow">{open[p.name] ? '▾' : '▸'}</span>
            <span class="name">{name(p)}</span>
          </button>
          <span class="size">{size(projectSynced(p))} of {size(p.size)}</span>
        </div>
        {#if open[p.name]}
          <ul class="groups">
            {#each p.groups as g (g.kind)}
              <li>
                <div class="line">
                  {#if g.items.length}
                    <input
                      type="checkbox"
                      checked={p.synced && all(g)}
                      indeterminate={p.synced && some(g) && !all(g)}
                      disabled={busy || !p.synced}
                      aria-label="Sync {g.label} in {name(p)}"
                      onchange={() => set(g.items.map((i) => [i.pattern, i.sample]), !all(g))}
                    />
                  {:else}
                    <input type="checkbox" checked={p.synced} disabled aria-label="{g.label} follow the project" />
                  {/if}
                  <span class="name">{g.label}</span>
                  <span class="size">{size(g.size)} · {files(g.files)}</span>
                </div>
                <p class="soft reason">
                  {g.reason}{#if !g.syncedByDefault}&nbsp;Backed up, not synced unless you tick it.{/if}
                </p>
                {#if g.items.length > 1}
                  <details class="items">
                    <summary class="soft">{g.items.length} parts</summary>
                    <ul>
                      {#each g.items as i (i.pattern)}
                        <li class="line">
                          <input
                            type="checkbox"
                            checked={p.synced && i.synced}
                            disabled={busy || !p.synced}
                            aria-label="Sync {shown(i.pattern)}"
                            onchange={() => set([[i.pattern, i.sample]], !i.synced)}
                          />
                          <span class="name path">{shown(i.pattern)}</span>
                          <span class="size">{size(i.size)}</span>
                        </li>
                      {/each}
                    </ul>
                  </details>
                {:else if g.items.length === 1}
                  <p class="soft reason path">{shown(g.items[0].pattern)}</p>
                {/if}
              </li>
            {/each}
          </ul>
        {/if}
      </li>
    {/each}
  </ul>
  {#if error}<p class="error">{error}</p>{/if}
{/if}

<style>
  .sum div {
    margin-bottom: 4px;
  }
  .projects,
  .groups,
  .items ul {
    list-style: none;
    padding: 0;
    margin: 0;
  }
  .projects {
    max-height: 55vh;
    overflow-y: auto;
    border: 1px solid var(--line);
    border-radius: 10px;
    background: var(--panel);
  }
  .project {
    border-bottom: 1px solid var(--line);
    padding: 6px 10px;
  }
  .project:last-child {
    border-bottom: none;
  }
  .groups {
    padding: 4px 0 6px 28px;
  }
  .groups > li {
    padding: 4px 0;
  }
  .items ul {
    padding-left: 24px;
    max-height: 220px;
    overflow-y: auto;
  }
  .line {
    display: flex;
    align-items: center;
    gap: 8px;
    min-height: 32px;
  }
  .line input {
    flex: none;
  }
  .open {
    display: flex;
    align-items: center;
    gap: 6px;
    background: none;
    border: none;
    padding: 4px 0;
    flex: 1;
    min-width: 0;
    text-align: left;
    font-weight: 600;
  }
  .arrow {
    width: 1em;
    color: var(--soft);
  }
  .name {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .size {
    flex: none;
    color: var(--soft);
    font-variant-numeric: tabular-nums;
  }
  .reason {
    margin: 0 0 2px 28px;
    font-size: 0.9em;
  }
  .items summary {
    margin-left: 28px;
    cursor: pointer;
    font-size: 0.9em;
  }
  progress {
    width: 100%;
  }
</style>
