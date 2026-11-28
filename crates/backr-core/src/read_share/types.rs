/*
 * Purpose: Wire types for the read-share IPC methods and the client-side probe.
 * Role: Single definition shared by the daemon handlers, the Tauri proxy commands, and the CLI,
 *       so the request/response contract cannot drift between them. Everything here serializes
 *       with snake_case field names and snake_case enum values.
 */

use serde::{Deserialize, Serialize};

/// What the read share is doing right now, as reported by `get_read_share_status`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadShareState {
    /// The share is switched off; the port is closed.
    Off,
    /// The share is switched on and answering requests from `backup_root`.
    Serving,
    /// The share is switched on and the port is open, but `backup_root` cannot be opened or
    /// its mount is gone, so every request is refused.
    StorageNotAvailable,
    /// The share is switched on in the settings file but the server could not be started
    /// (for example the port was already in use); see `last_error`.
    FailedToStart,
}

/// Response of `get_read_share_status` (and of the toggle methods, which return fresh status).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadShareStatus {
    /// Current state of the share.
    pub state: ReadShareState,
    /// TCP port the share listens on (or would listen on when switched on).
    pub port: u16,
    /// This machine's private and link-local IPv4 addresses, as plain strings without a port.
    pub addresses: Vec<String>,
    /// Text of the most recent start failure; `None` when the last start succeeded or none ran.
    pub last_error: Option<String>,
    /// True when `host_share.toml` exists but could not be read, so defaults are in use.
    pub settings_unreadable: bool,
    /// True once the one-time dashboard notice has been dismissed (or the share was switched on).
    pub notice_dismissed: bool,
}

/// Parameters of `set_read_share_enabled`.
///
/// `enabled` deliberately has no serde default: a call that omits the key fails to
/// deserialize instead of silently reading as "switch off".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetReadShareEnabledRequest {
    /// Desired state of the share: `true` to switch it on, `false` to switch it off.
    pub enabled: bool,
}

/// Outcome of asking a host's share port whether a Backr read share answers there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadShareProbeState {
    /// A Backr read share answered (its `Server` header identified it).
    BackrShare,
    /// Nothing answered: connection refused, timed out, or the host is unreachable.
    NoAnswer,
    /// Something answered on the port, but it is not a Backr read share.
    SomethingElse,
}

/// Response of `probe_read_share`: the address that was probed and what was found there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadShareProbeResult {
    /// The probed address as `<host>:<port>`.
    pub address: String,
    /// What answered at that address.
    pub state: ReadShareProbeState,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every state serializes to the stable snake_case string the frontend switches on.
    #[test]
    fn states_serialize_as_snake_case_strings() {
        let cases = [
            (ReadShareState::Off, "off"),
            (ReadShareState::Serving, "serving"),
            (ReadShareState::StorageNotAvailable, "storage_not_available"),
            (ReadShareState::FailedToStart, "failed_to_start"),
        ];
        for (state, expected) in cases {
            assert_eq!(serde_json::to_value(state).unwrap(), expected);
        }
    }

    /// Every probe state serializes to its stable snake_case string.
    #[test]
    fn probe_states_serialize_as_snake_case_strings() {
        let cases = [
            (ReadShareProbeState::BackrShare, "backr_share"),
            (ReadShareProbeState::NoAnswer, "no_answer"),
            (ReadShareProbeState::SomethingElse, "something_else"),
        ];
        for (state, expected) in cases {
            assert_eq!(serde_json::to_value(state).unwrap(), expected);
        }
    }

    /// A status value survives a JSON round trip and uses the documented field names.
    #[test]
    fn status_round_trips_through_json() {
        let status = ReadShareStatus {
            state: ReadShareState::FailedToStart,
            port: 22257,
            addresses: vec!["192.168.1.42".into()],
            last_error: Some("address in use".into()),
            settings_unreadable: true,
            notice_dismissed: false,
        };
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json["state"], "failed_to_start");
        assert_eq!(json["port"], 22257);
        assert_eq!(json["addresses"][0], "192.168.1.42");
        assert_eq!(json["last_error"], "address in use");
        assert_eq!(json["settings_unreadable"], true);
        assert_eq!(json["notice_dismissed"], false);
        let parsed: ReadShareStatus = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, status);
    }

    /// `{"enabled": true}` and `{"enabled": false}` are both honoured as written.
    #[test]
    fn set_request_reads_the_enabled_key() {
        let on: SetReadShareEnabledRequest = serde_json::from_str(r#"{"enabled": true}"#).unwrap();
        let off: SetReadShareEnabledRequest =
            serde_json::from_str(r#"{"enabled": false}"#).unwrap();
        assert!(on.enabled);
        assert!(!off.enabled);
    }

    /// A request without the `enabled` key is an error, never a silent `false`.
    #[test]
    fn set_request_without_enabled_is_an_error() {
        assert!(serde_json::from_str::<SetReadShareEnabledRequest>("{}").is_err());
        assert!(serde_json::from_str::<SetReadShareEnabledRequest>("null").is_err());
        assert!(serde_json::from_str::<SetReadShareEnabledRequest>(r#"{"enabled": "yes"}"#).is_err());
    }

    /// A probe result survives a JSON round trip.
    #[test]
    fn probe_result_round_trips_through_json() {
        let result = ReadShareProbeResult {
            address: "192.168.1.42:22257".into(),
            state: ReadShareProbeState::NoAnswer,
        };
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["state"], "no_answer");
        let parsed: ReadShareProbeResult = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, result);
    }
}
