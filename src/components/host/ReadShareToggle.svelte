<!--
  Purpose: The host's read-only share switch, with its warning, read addresses, and status text.
  Role: Single owner of the share UI (R8, R10, R11, R18); embedded unchanged by HostSetupGuide
        (optional step) and HostSettingsView. Fetches status on mount, after its own toggle call,
        and on window focus, since the daemon broadcasts no events (KTD14).
-->
<script lang="ts">
  import { onMount } from "svelte";

  import * as commands from "../../lib/commands";
  import type { ReadShareStatus } from "../../types/readShare";

  /** Latest status from the daemon; null until the first fetch succeeds. */
  let status = $state<ReadShareStatus | null>(null);
  /** True during the initial / refresh fetch with no status yet. */
  let loading = $state(true);
  /** Error from the status call (distinct from a toggle error). */
  let statusErr = $state<string | null>(null);
  /** Error from the last enable/disable call; cleared on the next attempt. */
  let toggleErr = $state<string | null>(null);
  /** Target position while a toggle call is in flight; null when idle. */
  let pending = $state<boolean | null>(null);
  /** Address whose copy button was last pressed, for the text confirmation. */
  let copiedUrl = $state<string | null>(null);

  const isOn = $derived(status != null && status.state !== "off");
  const toggling = $derived(pending !== null);
  /** The switch keeps its previous position while toggling. */
  const switchOn = $derived(isOn);
  const switchDisabled = $derived(loading || toggling || (status == null));

  /** One `http://<ip>:<port>/` URL per reported address. */
  const urls = $derived(
    status ? status.addresses.map((ip) => `http://${ip}:${status!.port}/`) : [],
  );

  /**
   * Fetches the share status and stores it, recording a failure for the "Try again" row.
   *
   * External: `commands.getReadShareStatus` → daemon `get_read_share_status`; returns ReadShareStatus.
   */
  async function refresh(): Promise<void> {
    try {
      status = await commands.getReadShareStatus();
      statusErr = null;
    } catch (e) {
      statusErr = e instanceof Error ? e.message : String(e);
    } finally {
      loading = false;
    }
  }

  /**
   * Flips the switch: calls the daemon, then adopts the returned status. On failure the switch
   * returns to its real position (re-fetched) and the error is shown.
   *
   * External: `commands.setReadShareEnabled(bool)` → daemon `set_read_share_enabled`.
   */
  async function toggle(): Promise<void> {
    if (toggling || !status) return;
    const target = !isOn;
    toggleErr = null;
    pending = target;
    try {
      status = await commands.setReadShareEnabled(target);
      statusErr = null;
    } catch (e) {
      toggleErr = e instanceof Error ? e.message : String(e);
      await refresh();
    } finally {
      pending = null;
    }
  }

  /**
   * Retries a failed start by asking the daemon to enable the share again.
   *
   * External: `commands.setReadShareEnabled(true)` → daemon `set_read_share_enabled`.
   */
  async function retryStart(): Promise<void> {
    if (toggling) return;
    toggleErr = null;
    pending = true;
    try {
      status = await commands.setReadShareEnabled(true);
    } catch (e) {
      toggleErr = e instanceof Error ? e.message : String(e);
      await refresh();
    } finally {
      pending = null;
    }
  }

  /**
   * Copies one URL to the clipboard and records it for the "Copied" confirmation.
   *
   * @param url The `http://<ip>:<port>/` line to copy.
   * External: `navigator.clipboard.writeText(string)` → Promise<void>, rejects without permission.
   */
  async function copyUrl(url: string): Promise<void> {
    try {
      await navigator.clipboard.writeText(url);
      copiedUrl = url;
    } catch (e) {
      toggleErr = `Could not copy: ${e instanceof Error ? e.message : String(e)}`;
    }
  }

  onMount(() => {
    void refresh();
    // Window focus is how a change made from the CLI shows up (no event channel).
    const onFocus = (): void => void refresh();
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  });
</script>

<div class="flex flex-col gap-3">
  <!-- Warning: always visible, on or off; doubles as the switch's description. -->
  <p
    id="read-share-warning"
    class="max-w-xl rounded-[6px] border border-[var(--warn)]/40 bg-[var(--bg4)] px-3 py-2 text-[12px] leading-relaxed text-[var(--warn)]"
  >
    While this is on, anyone on your local network can read every backed-up file, including
    <span class="font-mono text-[11px]">.env</span> files and private keys, with no password.
    It is off by default.
  </p>

  <div class="flex items-center gap-3">
    <button
      type="button"
      role="switch"
      aria-checked={switchOn}
      aria-labelledby="read-share-label"
      aria-describedby="read-share-warning"
      disabled={switchDisabled}
      class="relative h-6 w-11 shrink-0 rounded-full border border-[var(--border)] transition-colors disabled:opacity-50 {switchOn ? 'bg-[var(--accent)]' : 'bg-[var(--bg3)]'}"
      onclick={() => void toggle()}
    >
      <span
        class="absolute top-0.5 left-0.5 h-5 w-5 rounded-full bg-[var(--text)] transition-transform {switchOn ? 'translate-x-5' : ''}"
      ></span>
    </button>
    <span id="read-share-label" class="text-[13px] font-medium text-[var(--text)]">
      Read-only share on the local network
    </span>
  </div>

  <!-- Status and errors live in one live region. -->
  <div class="flex flex-col gap-2 text-[12px]" role="status" aria-live="polite">
    {#if statusErr}
      <p class="text-[var(--warn)]">{statusErr}</p>
      <button
        type="button"
        class="w-fit text-[11px] uppercase tracking-[0.1em] text-[var(--accent)] hover:text-[var(--accent-hover)]"
        onclick={() => void refresh()}
      >
        Try again
      </button>
    {/if}

    {#if toggling}
      <p class="text-[var(--muted2)]">{pending ? "Turning on…" : "Turning off…"}</p>
    {/if}

    {#if toggleErr}
      <p class="text-[var(--warn)]">{toggleErr}</p>
    {/if}

    {#if status?.settings_unreadable}
      <p class="text-[var(--warn)]">The share settings file could not be read. Defaults are in use.</p>
    {/if}

    {#if status && !toggling}
      {#if status.state === "serving"}
        {#if urls.length === 0}
          <p class="text-[var(--muted2)]">No network address found</p>
        {:else}
          <ul class="flex flex-col gap-1.5">
            {#each urls as url (url)}
              <li class="flex flex-wrap items-center gap-3">
                <span class="select-all font-mono text-[12px] text-[var(--text)]">{url}</span>
                <button
                  type="button"
                  class="text-[11px] uppercase tracking-[0.1em] text-[var(--accent)] hover:text-[var(--accent-hover)]"
                  onclick={() => void copyUrl(url)}
                >
                  {copiedUrl === url ? "Copied" : "Copy"}
                </button>
              </li>
            {/each}
          </ul>
        {/if}
        <p class="text-[var(--muted2)]">
          A firewall on this machine must allow port {status.port} for other devices to connect.
        </p>
        <p class="text-[var(--muted2)]">The share is only up while this user is logged in.</p>
      {:else if status.state === "storage_not_available"}
        <p class="text-[var(--warn)]">Backup storage is not available. Nothing is being served.</p>
      {:else if status.state === "failed_to_start"}
        <p class="text-[var(--warn)]">
          {status.last_error ?? "The share could not start."}
        </p>
        <button
          type="button"
          class="w-fit text-[11px] uppercase tracking-[0.1em] text-[var(--accent)] hover:text-[var(--accent-hover)]"
          onclick={() => void retryStart()}
        >
          Try again
        </button>
      {/if}
    {/if}
  </div>
</div>
