/*
 * Purpose: DTOs for the host read-only share IPC commands.
 * Role: Mirrors `backr_core::read_share::ReadShareStatus`; consumed by ReadShareToggle,
 *       HostDashboardView, commands.ts wrappers, and the dev mock backend.
 */

/** Lifecycle state of the share, as reported by the daemon (snake_case wire values). */
export type ReadShareState = "off" | "serving" | "storage_not_available" | "failed_to_start";

/** Response of `get_read_share_status` and of the toggle/dismiss methods. */
export type ReadShareStatus = {
  state: ReadShareState;
  /** TCP port the share listens on (or would listen on when switched on). */
  port: number;
  /** Plain IPv4 strings without a port; the GUI builds `http://<ip>:<port>/`. */
  addresses: string[];
  /** Text of the most recent start failure, or null. */
  last_error: string | null;
  /** True when the settings file exists but could not be read (defaults in use). */
  settings_unreadable: boolean;
  /** True once the one-time dashboard notice was dismissed or the share was switched on. */
  notice_dismissed: boolean;
};

/** What answered at the paired host's share port (snake_case wire values). */
export type ReadShareProbeState = "backr_share" | "no_answer" | "something_else";

/** Response of `probe_read_share`; mirrors `backr_core::read_share::ReadShareProbeResult`. */
export type ReadShareProbeResult = {
  /** The probed address as `<host>:<port>`. */
  address: string;
  state: ReadShareProbeState;
};
