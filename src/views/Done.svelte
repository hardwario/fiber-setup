<script lang="ts">
  import CopyCommand from "../lib/components/CopyCommand.svelte";
  import Icon from "../lib/components/Icon.svelte";
  import { fill, t } from "../lib/i18n/index.svelte";
  import { groups } from "../lib/groups";
  import { untrack } from "svelte";
  import { type Link, links } from "../lib/platform";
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

  // Each FIBER's address: from First start, else looked for here until it is found.
  let looked = $state<Record<string, string>>({});
  const ip = (name: string): string | undefined => wizard.found[name]?.ip ?? looked[name];

  /** Where the chosen components are reached, a FIBER's own section each (none for a FIBER
   * without components): each by the FIBER's address when it is known, and by its name, with the
   * user name it asks for. */
  const pages = $derived(
    fibers
      .map(({ name, settings: s }) => {
        const address = ip(name);
        const services = links(s.components, s, `${name}.local`).map((l) => ({
          ...l,
          byAddress: address && !l.byNameOnly ? l.url(address) : null,
          login: l.user === "login" ? s.username : l.user === "admin" ? "admin" : null,
        }));
        return { name, address, services };
      })
      .filter((p) => p.services.length > 0),
  );
  const GLYPH: Record<Link["label"], string> = {
    nodeRed: "workflow",
    dashboard: "gauge",
    chirpstack: "radio",
    gateways: "radio-tower",
    mqtt: "arrow-right-left",
    mqtts: "lock",
  };

  // Look every 5 s for a FIBER whose services have no address yet; First start may have been left
  // before it was found.
  $effect(() => {
    let stop = false;
    const loop = async () => {
      while (!stop) {
        const missing = untrack(() => pages.filter((p) => !p.address).map((p) => p.name));
        if (missing.length === 0 || !wizard.api) return;
        const api = wizard.api;
        const got = await Promise.all(missing.map((name) => api.findDevice(name, false).catch(() => null)));
        if (stop) return;
        const found = Object.fromEntries(missing.flatMap((name, i) => (got[i] ? [[name, got[i].ip]] : [])));
        if (Object.keys(found).length > 0) looked = { ...looked, ...found };
        await new Promise((r) => setTimeout(r, 5000));
      }
    };
    loop();
    return () => (stop = true);
  });

  // One FIBER: also by its address, when it was found.
  const address = $derived(names.length === 1 ? ip(names[0]) : undefined);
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
    {#if address}
      <p class="muted">{t().done.loginIp}</p>
      <CopyCommand text={`ssh ${login.username}@${address}`} />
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
      <ul class="services">
        {#each page.services as s (s.href)}
          <li>
            <span class="glyph"><Icon name={GLYPH[s.label]} size={18} stroke={1.75} /></span>
            <div class="service">
              <div>
                <span class="title">{t().done.links[s.label]}</span>
                {#if s.label === "gateways"}<span class="muted small"> · {t().done.gateways}</span>{/if}
                {#if s.label === "mqtts"}<span class="muted small"> · {t().done.mqtts}</span>{/if}
              </div>
              <dl class="ways">
                {#if s.byAddress}
                  <dt>{t().done.address}</dt>
                  <dd>{@render reach(s.byAddress)}</dd>
                {/if}
                <dt>{t().done.name}</dt>
                <dd>{@render reach(s.href)}</dd>
                <dt>{t().settings.user}</dt>
                <dd>
                  {#if s.login}<code class="mono chip">{s.login}</code>{:else}<span class="muted small">{t().done.noLogin}</span>{/if}
                </dd>
              </dl>
            </div>
          </li>
        {/each}
      </ul>
    {/each}
    {#if pages.some((p) => p.address)}
      <div class="note"><Icon name="info" size={16} /><span>{t().done.addressChanges}</span></div>
    {/if}
    {#if pages.some((p) => !p.address)}
      <div class="note"><Icon name="info" size={16} /><span>{t().done.addressLater}</span></div>
    {/if}
  </section>
{/if}

<!-- A service's address: a page opens in the browser; the others are for a gateway or a client. -->
{#snippet reach(href: string)}
  {#if href.startsWith("http")}
    <button class="link mono" type="button" onclick={() => wizard.api?.openLink(href)}
      >{href} <Icon name="external" size={12} /></button
    >
  {:else}
    <span class="mono">{href}</span>
  {/if}
{/snippet}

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
        >{#if networks.length > 1}<span class="mono">{named(group)}</span>{": "}{/if}{network(s)}{address ? ` · ${address}` : ""}</span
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
  /* A service: its glyph and name, then its address, its name on the network and the user name it
     asks for, one under the other. */
  .services {
    margin: 0;
    padding: 0;
    list-style: none;
  }
  .services li {
    display: grid;
    grid-template-columns: 36px minmax(0, 1fr);
    column-gap: 14px;
    padding: 14px 0;
    border-top: 1px solid var(--border);
  }
  .services li:last-child {
    padding-bottom: 0;
  }
  .glyph {
    display: grid;
    place-items: center;
    width: 36px;
    height: 36px;
    box-sizing: border-box;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--surface-2);
    color: var(--text-2);
  }
  .service {
    display: flex;
    flex-direction: column;
    gap: 8px;
    min-width: 0;
  }
  .title {
    font-weight: 600;
  }
  .ways {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    align-items: baseline;
    gap: 6px 14px;
    margin: 0;
  }
  .ways dt {
    color: var(--text-muted);
    font-size: 12.5px;
  }
  .ways dd {
    min-width: 0;
    margin: 0;
    overflow-wrap: anywhere;
  }
  .chip {
    padding: 1px 8px;
    border: 1px solid var(--border);
    border-radius: 6px;
    background: var(--surface-2);
    -webkit-user-select: text;
    user-select: text;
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
