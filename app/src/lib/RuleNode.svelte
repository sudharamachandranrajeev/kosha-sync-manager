<script lang="ts">
  // The sub-folders of one level of a folder, each with its way of syncing. Opening one loads
  // its own sub-folders; choosing a way shows how many files that covers before it is saved.
  import RuleNode from './RuleNode.svelte'
  import { api, why, size, modeText, type Mode, type Preview, type Rule, type Sub } from './api'

  let {
    root,
    rel,
    rules,
    setRule,
    busy,
  }: { root: string; rel: string; rules: Rule[]; setRule: (path: string, mode: Mode | null) => void; busy: boolean } =
    $props()

  let subs = $state<Sub[] | null>(null)
  let error = $state('')
  let opened = $state<Record<string, boolean>>({})
  // Bumped on cancel, so a select shows the saved way again.
  let gen = $state(0)
  let pending = $state<{ path: string; mode: Mode | null; preview: Preview | null } | null>(null)

  $effect(() => {
    // Reload when the rules change, so each line shows the way it now syncs.
    void rules
    api
      .subfolders(root, rel)
      .then((s) => (subs = s))
      .catch((e) => (error = why(e)))
  })

  async function choose(s: Sub, value: string) {
    const mode = value === 'inherit' ? null : (value as Mode)
    pending = { path: s.path, mode, preview: null }
    try {
      const p = await api.preview(root, s.path)
      if (pending?.path === s.path) pending.preview = p
    } catch (e) {
      error = why(e)
    }
  }

  function preview(p: NonNullable<typeof pending>): string {
    if (!p.preview) return 'Counting files…'
    const n = `${p.preview.more ? 'over ' : ''}${p.preview.files} files (${size(p.preview.bytes)})`
    if (p.mode === null) return `${n} go back to the folder's way.`
    if (p.mode === 'off') return `${n} stay on this computer only and are left alone.`
    return `${n} become: ${modeText[p.mode].toLowerCase()}.`
  }
</script>

{#if error}
  <p class="error">{error}</p>
{:else if subs === null}
  <p class="soft">Loading…</p>
{:else if subs.length === 0 && rel === ''}
  <p class="soft">No sub-folders.</p>
{:else}
  <ul>
    {#each subs as s (s.path)}
      <li>
        <div class="line">
          <button class="open" aria-label="Show sub-folders of {s.name}" onclick={() => (opened[s.path] = !opened[s.path])}
            >{opened[s.path] ? '▾' : '▸'}</button
          >
          <span class="name" class:off={s.mode === 'off'}>{s.name}</span>
          {#key gen}<select
            aria-label="How {s.name} syncs"
            disabled={busy}
            value={s.ruled ? s.mode : 'inherit'}
            onchange={(e) => choose(s, e.currentTarget.value)}
          >
            <option value="inherit">As above ({modeText[s.mode].toLowerCase()})</option>
            <option value="both">Both ways</option>
            <option value="send">Send only</option>
            <option value="receive">Receive only</option>
            <option value="off">Not synced</option>
          </select>{/key}
        </div>
        {#if pending?.path === s.path}
          <div class="confirm">
            <span>{preview(pending)}</span>
            <button class="main" disabled={busy} onclick={() => (setRule(s.path, pending!.mode), (pending = null))}
              >Save rule</button
            >
            <button onclick={() => ((pending = null), gen++)}>Cancel</button>
          </div>
        {/if}
        {#if opened[s.path]}
          <RuleNode {root} rel={s.path} {rules} {setRule} {busy} />
        {/if}
      </li>
    {/each}
  </ul>
{/if}

<style>
  ul {
    list-style: none;
    margin: 0;
    padding-left: 16px;
  }
  .line {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 2px 0;
  }
  .open {
    border: 0;
    padding: 0 4px;
    background: none;
    width: 22px;
  }
  .name {
    flex: 1;
  }
  .name.off {
    color: var(--soft);
    text-decoration: line-through;
  }
  select {
    padding: 2px 6px;
  }
  .confirm {
    display: flex;
    gap: 8px;
    align-items: center;
    flex-wrap: wrap;
    margin: 4px 0 8px 28px;
    font-size: 13px;
  }
</style>
