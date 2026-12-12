<script lang="ts">
  import CopyCommand from "../lib/components/CopyCommand.svelte";
  import Icon from "../lib/components/Icon.svelte";
  import { fill, t } from "../lib/i18n/index.svelte";
  import { groups } from "../lib/groups";
  import { links } from "../lib/platform";
  import { wizard, type Written } from "../lib/wizard.svelte";

  const offer = $derived(wizard.info?.platform ?? null);
  // The FIBERs by the names they were written with (fiber-<serial> with the FIBER platform), each
  // with its own settings: they can differ when the settings were changed between two writes.
  const fibers = $derived(wizard.fibers);
  const names = $derived(fibers.map((x) => x.name));
  /** The network and the software in words, the same for FIBERs written alike. */
  const network = (s: Written) =>
    s.network === "wifi"
      ? fill(t().settings.wifiSummary, { ssid: s.ssid })
      : s.network === "phone"
        ? t().settings.phone
        : t().settings.noneSummary;
  const software = (s: Written) => {
    const version = offer?.release.version ?? "";
    if (s.components.length === 0) return fill(t().done.softwarePlain, { version });
    const components = (offer?.components ?? [])
      .filter((c) => s.components.includes(c.id))
      .map((c) => (t().components as Record<string, { title: string } | undefined>)[c.id]?.title ?? c.title)
      .join(", ");
    return fill(t().done.softwareFiber, { version, components });
  };
  // One group each when all FIBERs were written alike; else one per login, network or software,
  // each under the names of its FIBERs.
  const logins = $derived(groups(fibers, (x) => JSON.stringify([x.settings.username, x.settings.password])));
  const networks = $derived(groups(fibers, (x) => network(x.settings)));
  const softwares = $derived(groups(fibers, (x) => software(x.settings)));
  const named = (group: { name: string }[]) => group.map((x) => `${x.name}.local`).join(", ");
  /** Where the chosen components are reached: by name, a FIBER's own page each (none for a FIBER
   * without components). */
  const pages = $derived(
    fibers
      .map(({ name, settings: s }) => ({ name, links: links(s.components, s.mqttLan, `${name}.local`) }))
      .filter((p) => p.links.length > 0),
  );
  // One FIBER: also by its address, when it was found.
  const found = $derived(names.length === 1 ? wizard.found[names[0]] : undefined);
  // The password it asks for: hidden until the user wants to see it, whatever its length.
  let shown = $state(false);
</script>

<section class="card pad">
  <h2><Icon name="terminal" size={16} /> {t().done.loginTitle}</h2>
  <p class="muted">{t().done.loginHint}</p>
  {#each logins as group (group[0].name)}
    {@const login = group[0].settings}
    {#if logins.length > 1}<div class="mono fiber">{named(group)}</div>{/if}
    {#each group as x (x.name)}
      <CopyCommand text={`ssh ${login.username}@${x.name}.local`} />
    {/each}
    {#if found}
      <p class="muted">{t().done.loginIp}</p>
      <CopyCommand text={`ssh ${login.username}@${found.ip}`} />
    {/if}
    <!-- What it asks for then: the login it was written with. -->
    <div class="login">
      <div class="row">
        <Icon name="user" size={15} /><span class="k">{t().settings.user}</span><span class="mono">{login.username}</span>
      </div>
      <div class="row">
        <Icon name="lock" size={15} /><span class="k">{t().settings.password}</span>
        <span class="secret">
          <span class="mono">{shown ? login.password : "••••••••"}</span>
          <button
            class="eye"
            type="button"
            aria-pressed={shown}
            aria-label={shown ? t().common.hidePassword : t().common.showPassword}
            title={shown ? t().common.hidePassword : t().common.showPassword}
            onclick={() => (shown = !shown)}
          >
            <Icon name={shown ? "eye-off" : "eye"} size={16} />
          </button>
        </span>
      </div>
    </div>
  {/each}
</section>

{#if pages.length > 0}
  <section class="card pad">
    <h2><Icon name="globe" size={16} /> {t().done.servicesTitle}</h2>
    <p class="muted">{t().done.servicesHint}</p>
    {#each pages as page (page.name)}
      {#if fibers.length > 1}<div class="mono fiber">{page.name}.local</div>{/if}
      <ul class="links">
        {#each page.links as l (l.href)}
          <li>
            <span class="k">{t().done.links[l.label]}</span>
            {#if l.href.startsWith("http")}
              <button class="link mono" type="button" onclick={() => wizard.api?.openLink(l.href)}
                >{l.href} <Icon name="external" size={12} /></button
              >
            {:else}
              <span class="mono">{l.href}</span>
            {/if}
            {#if l.user === "admin"}<span class="muted small">{t().done.admin}</span>{/if}
            {#if l.label === "gateways"}<span class="muted small under">{t().done.gateways}</span>{/if}
          </li>
        {/each}
      </ul>
    {/each}
  </section>
{/if}

<section class="card pad summary">
  <div class="row">
    <Icon name="monitor" size={15} /><span class="k">{t().done.name}</span><span class="mono"
      >{names.map((n) => `${n}.local`).join(", ")}</span
    >
  </div>
  {#each networks as group, i (group[0].name)}
    {@const s = group[0].settings}
    <div class="row">
      <Icon name={s.network === "wifi" ? "wifi" : s.network === "phone" ? "phone" : "ethernet"} size={15} /><span class="k"
        >{i === 0 ? t().done.network : ""}</span
      ><span
        >{#if networks.length > 1}<span class="mono">{named(group)}</span>{": "}{/if}{network(s)}{found ? ` · ${found.ip}` : ""}</span
      >
    </div>
  {/each}
  {#each softwares as group, i (group[0].name)}
    <div class="row">
      <Icon name="package" size={15} /><span class="k">{i === 0 ? t().done.software : ""}</span><span
        >{#if softwares.length > 1}<span class="mono">{named(group)}</span>{": "}{/if}{software(group[0].settings)}</span
      >
    </div>
  {/each}
</section>

<div class="actions">
  <button class="btn primary large" onclick={() => wizard.another()}><Icon name="refresh" size={15} /> {t().done.another}</button>
  <button class="btn large" onclick={() => wizard.api?.openLink("https://docs.hardwario.com/fiber/")}>
    <Icon name="book" size={15} />
    {t().done.docs}
    <Icon name="external" size={12} />
  </button>
</div>

<style>
  .summary {
    gap: 10px;
  }
  /* A value that needs two lines keeps its name and glyph on its first one. */
  .row {
    display: flex;
    flex-wrap: wrap;
    overflow-wrap: anywhere;
    align-items: flex-start;
    gap: 10px;
  }
  .row :global(svg) {
    margin-top: 3px;
    color: var(--text-muted);
  }
  .k {
    flex: 0 0 110px;
    color: var(--text-muted);
  }
  .row > span:last-child {
    flex: 1 1 200px;
    min-width: 0;
  }
  .login {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding-top: 4px;
  }
  .login .k {
    flex-basis: 150px;
  }
  .secret {
    display: flex;
    align-items: center;
    gap: 8px;
    -webkit-user-select: text;
    user-select: text;
  }
  .eye {
    display: grid;
    place-items: center;
    width: 28px;
    height: 24px;
    padding: 0;
    border: 0;
    border-radius: var(--radius-sm);
    background: none;
    color: var(--text-muted);
    cursor: pointer;
  }
  .eye:hover {
    background: var(--hover);
    color: var(--text);
  }
  .eye :global(svg) {
    margin-top: 0;
  }
  .actions {
    display: flex;
    gap: 10px;
    flex-wrap: wrap;
  }
  /* A component's page: its name, its address, and ChirpStack's own user name or what a gateway
     needs. */
  .links {
    display: flex;
    flex-direction: column;
    gap: 6px;
    margin: 0;
    padding: 0;
    list-style: none;
  }
  .links li {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 4px 10px;
    overflow-wrap: anywhere;
  }
  .links .k {
    flex: 0 0 110px;
    color: var(--text-muted);
  }
  /* A note too long to sit beside the address: on its own line, under the address. */
  .under {
    flex-basis: 100%;
    padding-left: 120px;
  }
  .fiber {
    font-weight: 500;
    margin-top: 4px;
  }
  .link {
    padding: 0;
    border: 0;
    background: none;
    color: var(--accent);
    font: inherit;
    cursor: pointer;
    text-align: left;
  }
  .link:hover {
    text-decoration: underline;
  }
  .small {
    font-size: 12.5px;
  }
  p {
    margin: 0;
  }
</style>
