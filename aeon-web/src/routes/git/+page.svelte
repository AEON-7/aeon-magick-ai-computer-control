<script lang="ts">
  // Git Share — a self-hosted git forge on this Orb, and public repositories
  // preserved on IPFS. Two independent parts: the forge (Forgejo in a container
  // with a memory limit) and the index (signed snapshots, gossiped like models).
  // The Orb only ever asks the forge what an anonymous visitor may see, so a
  // private repository cannot be listed or shared from here.
  import PageHeader from '$lib/components/PageHeader.svelte';
  import { onMount, onDestroy } from 'svelte';

  type Forge = {
    installed?: boolean; runtime?: boolean; state?: string; image?: string; memory_mb?: number;
    http_port?: number; root_url?: string; mem_usage?: string; admins?: number; memory_controller?: boolean;
  };
  type Status = {
    ok: boolean; available: boolean; ipfs: boolean; forge: Forge;
    share: { active: boolean; shared: number; mirrors: number }; phases: Record<string, string>;
  };
  type Repo = {
    name: string; description?: string; default_branch?: string; empty?: boolean; updated_at?: string;
    shared: boolean; cid: string; published_ms: number; checked_ms: number; error: string;
  };
  type Entry = {
    cid: string; name: string; description?: string; default_branch?: string; head?: string;
    refs_count?: number; size_bytes?: number; updated_ms?: number; pub_name?: string;
  };
  type NetRepo = {
    entry: Entry; identity: string; fp: string; delegated: boolean; hosts: number;
    mine: boolean; mirrored: boolean; mirror_error: string; held_here: boolean;
  };

  let status: Status | null = null;
  let repos: Repo[] = [];
  let reposErr = '';
  let net: NetRepo[] = [];
  let phases: Record<string, string> = {};
  let err = '';
  let busy = '';
  let copied = '';
  let poll: ReturnType<typeof setInterval>;

  let memoryMb = 768;
  let rootUrl = '';
  let adminUser = '';
  let adminMail = '';
  let oneTime: { username: string; password: string } | null = null;
  let onion = '';
  let onionAsAddress = true;

  const api = (path: string, opts: RequestInit = {}) =>
    fetch(`/api/git${path}`, { credentials: 'same-origin', ...opts }).then((r) => r.json());
  const post = (path: string, body: unknown = {}) =>
    api(path, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body) });

  $: forge = status?.forge ?? {};
  $: forgeOn = forge.state === 'active';
  $: forgeUrl = typeof location !== 'undefined' ? `http://${location.hostname}:${forge.http_port ?? 3300}/` : '';
  const gateway = (cid: string) => (typeof location !== 'undefined' ? `http://${location.hostname}:8080/ipfs/${cid}` : '');

  async function load() {
    try {
      const s = await api('/status');
      if (s?.ok) {
        status = s;
        phases = s.phases ?? {};
        if (!busy && s.forge?.memory_mb) memoryMb = s.forge.memory_mb;
      }
      if (s?.forge?.state === 'active') {
        const r = await api('/repos');
        if (r?.ok) { repos = r.repos ?? []; reposErr = r.err ?? ''; phases = { ...phases, ...(r.phases ?? {}) }; }
      } else repos = [];
      const n = await api('/network');
      if (n?.ok) { net = n.repos ?? []; phases = { ...phases, ...(n.phases ?? {}) }; }
    } catch (e: any) { err = e?.message ?? 'could not reach the Orb'; }
  }

  async function act(label: string, fn: () => Promise<any>) {
    busy = label; err = '';
    try {
      const r = await fn();
      if (r && r.ok === false) err = r.err || 'that did not work';
      return r;
    } catch (e: any) { err = e?.message ?? 'that did not work'; }
    finally { busy = ''; await load(); }
  }

  const startForge = () => act('forge', () => post('/forge/enable', { memory_mb: memoryMb }));
  const stopForge = () => {
    if (!confirm('Stop the git forge? Repositories stay on this Orb, and snapshots already shared stay on IPFS.')) return;
    return act('forge', () => post('/forge/disable'));
  };
  const saveSettings = () =>
    act('settings', () => post('/forge/settings', { memory_mb: memoryMb, ...(rootUrl.trim() ? { root_url: rootUrl.trim() } : {}) }));

  async function createAdmin() {
    const r = await act('admin', () => post('/forge/admin', { username: adminUser.trim(), email: adminMail.trim() }));
    if (r?.ok) { oneTime = { username: r.username, password: r.one_time_password }; adminUser = ''; adminMail = ''; }
  }

  async function publishOnion() {
    const r = await act('onion', () => api(`/forge/onion?set_root_url=${onionAsAddress}`, { method: 'POST' }));
    if (r?.ok) onion = r.onion;
  }

  const share = (r: Repo) => act(r.name, () => post('/repos/share', { name: r.name }));
  const unshare = (r: Repo) => {
    if (!confirm(`Stop sharing ${r.name}? This Orb stops announcing and holding its snapshots; the data is cleared when IPFS next tidies up. Copies other Orbs mirrored stay with them.`)) return;
    return act(r.name, () => post('/repos/unshare', { name: r.name }));
  };
  const sync = (r: Repo) => act(r.name, () => post('/repos/sync', { name: r.name }));
  const mirror = (n: NetRepo) => act(n.entry.name, () => post('/mirror', { identity: n.identity, name: n.entry.name }));
  const unmirror = (n: NetRepo) => act(n.entry.name, () => post('/unmirror', { identity: n.identity, name: n.entry.name }));
  const toggleIndex = () => act('index', () => post(status?.share.active ? '/share/disable' : '/share/enable'));

  async function copy(text: string, key: string) {
    try { await navigator.clipboard.writeText(text); copied = key; setTimeout(() => (copied = ''), 1500); } catch { /* clipboard unavailable */ }
  }

  function when(ms: number): string {
    if (!ms) return 'never';
    const s = Math.max(0, Math.round((Date.now() - ms) / 1000));
    if (s < 90) return 'just now';
    if (s < 5400) return `${Math.round(s / 60)} min ago`;
    if (s < 172800) return `${Math.round(s / 3600)} h ago`;
    return `${Math.round(s / 86400)} days ago`;
  }
  function size(n?: number): string {
    if (!n) return '';
    const u = ['B', 'KB', 'MB', 'GB'];
    let i = 0, v = n;
    while (v >= 1024 && i < u.length - 1) { v /= 1024; i++; }
    return `${v < 10 && i > 0 ? v.toFixed(1) : Math.round(v)} ${u[i]}`;
  }

  onMount(() => { load(); poll = setInterval(load, 5000); });
  onDestroy(() => clearInterval(poll));
</script>

<div class="page-void min-h-screen">
  <PageHeader title="Git Share" subtitle="your own forge · public repos on IPFS" backHref="/" backLabel="HOME" index="07" />

  <main class="max-w-3xl mx-auto px-5 py-6 space-y-6">
    <p class="text-ink-300 text-sm leading-relaxed">
      Host your own git forge on this Orb, and keep the repositories you choose alive on IPFS, where anyone can clone
      them and other Orbs can mirror them. <span class="text-cursed-300">Only public repositories can be shared.</span>
      The Orb asks the forge what a visitor without an account may see and nothing more, so a private repository
      never leaves this device.
    </p>

    {#if err}
      <div class="rounded border border-red-700 bg-red-950/40 text-red-300 px-3 py-2 text-sm">{err}</div>
    {/if}
    {#if status && !status.available}
      <div class="rounded border border-amber-700 bg-amber-950/30 text-amber-200 px-3 py-2 text-sm">
        The git forge is not part of this build of the Orb software.
      </div>
    {/if}

    <!-- the forge -->
    <div class="panel p-4 space-y-3">
      <div class="flex items-center gap-3 flex-wrap">
        <h2 class="font-mono text-cursed-300 text-sm">Git forge</h2>
        <span class="font-mono text-[10px] uppercase tracking-wider px-2 py-1 rounded
                     {forgeOn ? 'bg-emerald-900/50 text-emerald-300' : forge.state === 'failed' ? 'bg-red-900/50 text-red-300' : 'bg-ink-800 text-ink-400'}">
          {forge.state === 'active' ? 'running' : forge.state === 'starting' ? 'starting' : forge.state === 'failed' ? 'failed' : 'off'}
        </span>
        {#if forgeOn}
          <span class="text-ink-400 text-xs">memory {forge.mem_usage || '…'} · limit {forge.memory_mb} MB</span>
        {/if}
        <div class="flex-1"></div>
        {#if forgeOn}
          <a class="btn text-sm px-4 py-2 rounded-md" href={forgeUrl} target="_blank" rel="noreferrer">Open the forge ↗</a>
          <button class="text-xs text-ink-400 hover:text-ink-200" on:click={stopForge} disabled={!!busy}>Stop</button>
        {/if}
      </div>

      {#if phases.forge}
        <p class="text-xs {phases.forge.startsWith('error') ? 'text-red-400' : 'text-amber-300'}">{phases.forge}</p>
      {/if}

      {#if !forgeOn}
        <p class="text-ink-300 text-[13px] leading-relaxed">
          Forgejo runs in its own container with a hard memory limit, its own network and no privileges on the Orb.
          Its database is a file inside its own storage, so there is no second container to feed. The first start
          downloads about 75 MB. Its new-repository form starts on "private".
        </p>
        <div class="flex items-center gap-3 flex-wrap">
          <label class="text-xs text-ink-400">Memory limit
            <select class="ml-2 bg-ink-800 border border-steel-600 rounded px-2 py-1 text-ink-100 text-sm" bind:value={memoryMb}>
              <option value={512}>512 MB — small repositories</option>
              <option value={768}>768 MB — recommended</option>
              <option value={1024}>1 GB</option>
              <option value={1536}>1.5 GB — large repositories</option>
            </select>
          </label>
          <button class="btn text-sm px-4 py-2 rounded-md" on:click={startForge} disabled={!!busy || !status?.available}>
            {busy === 'forge' || phases.forge ? 'Starting…' : 'Start the git forge'}
          </button>
        </div>
        {#if forge.memory_controller === false}
          <p class="text-xs text-amber-300">This Orb's kernel has its memory controller switched off, so the limit cannot be enforced and the forge will not start.</p>
        {/if}
      {:else}
        {#if oneTime}
          <div class="rounded border border-emerald-700 bg-emerald-950/30 px-3 py-2 text-sm space-y-1">
            <div class="text-emerald-200">Administrator <span class="font-mono">{oneTime.username}</span> created. This one-time password is shown once and stored nowhere:</div>
            <div class="flex items-center gap-2">
              <code class="font-mono text-ink-100 bg-ink-800 rounded px-2 py-1 select-all">{oneTime.password}</code>
              <button class="text-xs text-cursed-300 hover:underline" on:click={() => oneTime && copy(oneTime.password, 'pw')}>{copied === 'pw' ? 'copied' : 'copy'}</button>
              <button class="text-xs text-ink-400 hover:text-ink-200 ml-auto" on:click={() => (oneTime = null)}>I have saved it</button>
            </div>
            <div class="text-ink-400 text-xs">Sign in at the forge with it; you will be asked to choose your own password straight away.</div>
          </div>
        {:else if (forge.admins ?? 0) === 0}
          <div class="space-y-2">
            <p class="text-ink-300 text-[13px]">The forge has no administrator yet. Sign-up is closed, so accounts are created here or by an administrator.</p>
            <div class="flex items-center gap-2 flex-wrap">
              <input class="bg-ink-800 border border-steel-600 rounded px-2 py-1 text-ink-100 text-sm w-40" bind:value={adminUser} placeholder="user name" maxlength="40" />
              <input class="bg-ink-800 border border-steel-600 rounded px-2 py-1 text-ink-100 text-sm flex-1 min-w-[12rem]" bind:value={adminMail} placeholder="e-mail (used for commits made in the web editor)" />
              <button class="btn text-sm px-4 py-2 rounded-md" on:click={createAdmin} disabled={!!busy || !adminUser.trim() || !adminMail.trim()}>Create administrator</button>
            </div>
          </div>
        {/if}

        <details class="text-[13px]">
          <summary class="text-cursed-300 cursor-pointer font-mono text-xs">Settings and publishing</summary>
          <div class="mt-3 space-y-4">
            <div class="flex items-end gap-3 flex-wrap">
              <label class="text-xs text-ink-400">Memory limit
                <select class="mt-1 block bg-ink-800 border border-steel-600 rounded px-2 py-1 text-ink-100 text-sm" bind:value={memoryMb}>
                  <option value={512}>512 MB</option><option value={768}>768 MB</option><option value={1024}>1 GB</option><option value={1536}>1.5 GB</option><option value={2048}>2 GB</option>
                </select>
              </label>
              <label class="text-xs text-ink-400 flex-1 min-w-[14rem]">Public address shown in clone links
                <input class="mt-1 w-full bg-ink-800 border border-steel-600 rounded px-2 py-1 text-ink-100 text-sm font-mono" bind:value={rootUrl} placeholder={forge.root_url} />
              </label>
              <button class="btn text-sm px-4 py-2 rounded-md" on:click={saveSettings} disabled={!!busy}>{busy === 'settings' ? 'Restarting…' : 'Apply (restarts the forge)'}</button>
            </div>
            <div class="space-y-2">
              <div class="text-ink-200">Reach the forge from outside your network</div>
              <p class="text-ink-400 text-xs leading-relaxed">
                On your own network it is at <span class="font-mono text-ink-200">{forgeUrl}</span>. A Tor hidden service gives it an
                address anyone with Tor can reach, with no router changes and without revealing where the Orb is.
                The forge shows one address in its clone links, so choose which one that should be.
              </p>
              <div class="flex items-center gap-3 flex-wrap">
                <button class="btn text-sm px-4 py-2 rounded-md" on:click={publishOnion} disabled={!!busy}>{busy === 'onion' ? 'Publishing…' : 'Publish as a hidden service'}</button>
                <label class="text-xs text-ink-300 flex items-center gap-1"><input type="checkbox" bind:checked={onionAsAddress} /> use that address in clone links</label>
              </div>
              {#if onion}
                <div class="text-xs text-emerald-300 font-mono break-all">http://{onion}/ <button class="text-cursed-300 hover:underline ml-2" on:click={() => copy(`http://${onion}/`, 'onion')}>{copied === 'onion' ? 'copied' : 'copy'}</button></div>
              {/if}
              <p class="text-ink-500 text-xs">Manage or remove it under OrbNet → Tor hidden services. A Cloudflare Tunnel connector is not built into the Orb yet.</p>
            </div>
          </div>
        </details>
      {/if}
    </div>

    <!-- this Orb's public repositories -->
    {#if forgeOn}
      <div class="panel p-4 space-y-3">
        <h2 class="font-mono text-cursed-300 text-sm">Your public repositories</h2>
        {#if !status?.ipfs}
          <p class="text-xs text-amber-300">IPFS is off on this Orb. Turn it on (OrbNet → IPFS) to share a repository.</p>
        {/if}
        {#if reposErr}<p class="text-xs text-amber-300">{reposErr}</p>{/if}
        {#if repos.length === 0}
          <p class="text-ink-400 text-[13px]">
            Nothing public yet. The forge's new-repository form starts on "private"; open a repository in the forge and
            make it public (Settings → Danger zone → Change visibility) and it appears here. Private repositories are never listed on this page.
          </p>
        {/if}
        {#each repos as r (r.name)}
          <div class="rounded border border-ink-800 bg-ink-900/60 px-3 py-2 space-y-1">
            <div class="flex items-center gap-3 flex-wrap">
              <div class="min-w-0 flex-1">
                <div class="text-sm text-ink-100 font-mono truncate">{r.name}</div>
                {#if r.description}<div class="text-xs text-ink-400 truncate">{r.description}</div>{/if}
              </div>
              {#if phases[r.name]}
                <span class="text-xs text-amber-300">{phases[r.name]}</span>
              {:else if r.shared}
                <button class="text-xs text-cursed-300 hover:underline" on:click={() => sync(r)} disabled={!!busy}>check now</button>
                <button class="text-xs text-ink-400 hover:text-red-300" on:click={() => unshare(r)} disabled={!!busy}>stop sharing</button>
              {:else}
                <button class="btn text-sm px-4 py-2 rounded-md" on:click={() => share(r)} disabled={!!busy || r.empty || !status?.ipfs}
                        title={r.empty ? 'This repository has no commits yet' : ''}>Share on IPFS</button>
              {/if}
            </div>
            {#if r.shared}
              {#if r.cid}
                <div class="text-[11px] text-ink-400 font-mono break-all">
                  <span class="text-emerald-300">shared</span> · published {when(r.published_ms)} · checked {when(r.checked_ms)}
                </div>
                <div class="text-[11px] text-ink-300 font-mono break-all">
                  git clone {gateway(r.cid)} {r.name.split('/')[1]}
                  <button class="text-cursed-300 hover:underline ml-2" on:click={() => copy(`git clone ${gateway(r.cid)} ${r.name.split('/')[1]}`, r.name)}>{copied === r.name ? 'copied' : 'copy'}</button>
                </div>
              {:else if !phases[r.name]}
                <div class="text-[11px] text-ink-400">waiting for the first snapshot…</div>
              {/if}
              {#if r.error}<div class="text-[11px] text-red-400">{r.error}</div>{/if}
            {/if}
          </div>
        {/each}
        <p class="text-ink-500 text-xs leading-relaxed">
          A shared repository is checked for new commits every two minutes and re-published when its branches or tags move.
          Only its branches and tags are shared: no issues, pull requests, settings or hooks. If you make it private again
          it is withdrawn the next time it is checked.
        </p>
      </div>
    {/if}

    <!-- the network -->
    <div class="panel p-4 space-y-3">
      <div class="flex items-center gap-3">
        <h2 class="font-mono text-cursed-300 text-sm">Git Share network</h2>
        <span class="font-mono text-[10px] uppercase tracking-wider px-2 py-1 rounded {status?.share.active ? 'bg-emerald-900/50 text-emerald-300' : 'bg-ink-800 text-ink-400'}">
          {status?.share.active ? 'joined' : 'off'}
        </span>
        <div class="flex-1"></div>
        <button class="text-xs {status?.share.active ? 'text-ink-400 hover:text-ink-200' : 'text-cursed-300 hover:text-cursed-200'}" on:click={toggleIndex} disabled={!!busy || !status?.ipfs}>
          {status?.share.active ? 'Leave' : 'Join'}
        </button>
      </div>
      <p class="text-ink-400 text-xs leading-relaxed">
        Repositories other Orbs share, each signed by its publisher. Mirroring one keeps a full copy on this Orb and
        follows the publisher's updates; you do not need the forge running to mirror. Unsigned entries are not shown.
      </p>
      {#if net.filter((n) => !n.mine).length === 0}
        <p class="text-ink-500 text-[13px]">{status?.share.active ? 'No repositories from other Orbs yet.' : 'Join to see what other Orbs share.'}</p>
      {/if}
      {#each net.filter((n) => !n.mine) as n (n.identity + n.entry.name)}
        <div class="rounded border border-ink-800 bg-ink-900/60 px-3 py-2 space-y-1">
          <div class="flex items-center gap-3 flex-wrap">
            <div class="min-w-0 flex-1">
              <div class="text-sm text-ink-100 font-mono truncate">{n.entry.name}</div>
              <div class="text-[11px] text-ink-400 font-mono">
                by {n.entry.pub_name || 'unnamed'} <span title={n.identity}>{n.fp}</span> · {n.hosts} {n.hosts === 1 ? 'host' : 'hosts'}
                · updated {when(n.entry.updated_ms ?? 0)}{n.entry.size_bytes ? ` · ${size(n.entry.size_bytes)}` : ''}
              </div>
              {#if n.entry.description}<div class="text-xs text-ink-400 truncate">{n.entry.description}</div>{/if}
            </div>
            {#if phases[`${n.entry.name} (mirror)`]}
              <span class="text-xs {phases[`${n.entry.name} (mirror)`].startsWith('error') ? 'text-red-400' : 'text-amber-300'}">{phases[`${n.entry.name} (mirror)`]}</span>
            {:else if n.mirrored}
              <span class="text-xs text-emerald-300">mirrored</span>
              <button class="text-xs text-ink-400 hover:text-red-300" on:click={() => unmirror(n)} disabled={!!busy}>stop</button>
            {:else}
              <button class="btn text-sm px-4 py-2 rounded-md" on:click={() => mirror(n)} disabled={!!busy || !status?.ipfs}>Mirror</button>
            {/if}
          </div>
          {#if n.held_here}
            <div class="text-[11px] text-ink-300 font-mono break-all">
              git clone {gateway(n.entry.cid)} {n.entry.name.split('/')[1]}
              <button class="text-cursed-300 hover:underline ml-2" on:click={() => copy(`git clone ${gateway(n.entry.cid)} ${n.entry.name.split('/')[1]}`, n.identity + n.entry.name)}>{copied === n.identity + n.entry.name ? 'copied' : 'copy'}</button>
            </div>
          {/if}
          {#if n.mirror_error}<div class="text-[11px] text-amber-300">{n.mirror_error}</div>{/if}
        </div>
      {/each}
    </div>
  </main>
</div>
