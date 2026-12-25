// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

//! The `link` channel's JSON messages (docs/link.md "Channels") and the helper's status as the
//! primary reports it (`helper` control message, `GET /api/link`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One message on the `link` channel. Unknown types are ignored by both sides.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum LinkMsg {
    /// First message of each side.
    Hello(Hello),
    /// Helper to primary, every 5 s.
    Health(Box<Health>),
    /// Helper to primary: the USB host state of its gadget, on change.
    Usb { state: String },
    /// Helper to primary: what the target does with the camera (streaming, size, rate), on
    /// change and after hello (docs/camera.md).
    Camera(crate::camera::HostState),
    /// Primary to helper: reset the helper's HID backend at `level` ("Reset HID"). Sent only
    /// to a helper whose hello lists [`FEATURE_HID_RESET`]; answered by `hid_reset_result`.
    HidReset {
        id: u64,
        #[serde(default)]
        level: crate::hid::ResetLevel,
    },
    /// Helper to primary: how the reset `id` went.
    HidResetResult(ResetResult),
    /// Primary to helper: run keep-awake with these settings (on hello and on every change).
    /// Sent only to a helper whose hello lists [`FEATURE_KEEP_AWAKE`]; the helper reports
    /// whether it circles in its control loop's `keep_awake` message.
    KeepAwake(crate::hid::keep_awake::Wire),
    /// Primary to helper: switch the gadget's pen & touch digitizer to `mode` (docs/digitizer.md).
    /// Sent only to a helper whose hello lists [`FEATURE_DIGITIZER`]; answered by
    /// `digitizer_result`.
    Digitizer {
        id: u64,
        mode: crate::hid::DigitizerMode,
    },
    /// Primary to helper: write `mode` as `[hid.otg] digitizer` into the helper's config file
    /// (the primary's Save); answered by `digitizer_result`.
    DigitizerSave {
        id: u64,
        mode: crate::hid::DigitizerMode,
    },
    /// Helper to primary: how `digitizer` or `digitizer_save` `id` went.
    DigitizerResult(ResetResult),
}

/// In the helper's hello `features`: it answers `hid_reset`.
pub const FEATURE_HID_RESET: &str = "hid_reset";
/// In the helper's hello `features`: it runs keep-awake as `keep_awake` says.
pub const FEATURE_KEEP_AWAKE: &str = "keep_awake";
/// In the helper's hello `features`: it serves virtual media requests on channel 5
/// (`link::media`; its own `[media]` may still be off, which its answers say).
pub const FEATURE_MEDIA: &str = "media";

/// In the helper's hello `features`: it answers `digitizer` and `digitizer_save`.
pub const FEATURE_DIGITIZER: &str = "digitizer";

/// `hid_reset_result`: `ok` with what was done in `message`, or the failure's `code` (as in
/// `POST /api/hid/reset`) and `message`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetResult {
    pub id: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default)]
    pub message: String,
}

impl ResetResult {
    pub fn new(id: u64, r: Result<String, crate::hid::ResetError>) -> Self {
        match r {
            Ok(message) => Self {
                id,
                ok: true,
                code: None,
                message,
            },
            Err(e) => Self {
                id,
                ok: false,
                code: Some(e.code().into()),
                message: e.to_string(),
            },
        }
    }
    pub fn into_result(self) -> Result<String, crate::hid::ResetError> {
        if self.ok {
            Ok(self.message)
        } else {
            Err(crate::hid::ResetError::from_code(
                self.code.as_deref().unwrap_or("failed"),
                self.message,
            ))
        }
    }
}

/// `hello`: the helper sends `version`, `functions` and `usb`; the primary `use` and
/// `watchdog_ms`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Hello {
    /// The link protocol's major version ([`super::VERSION`]).
    pub link: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Offered functions: `null` (or absent) = not offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub functions: Option<Offered>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usb: Option<UsbState>,
    /// The functions the primary takes from the helper.
    #[serde(default, rename = "use", skip_serializing_if = "Option::is_none")]
    pub use_: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watchdog_ms: Option<u32>,
    /// Helper: the optional messages it answers ([`FEATURE_HID_RESET`]). Absent from an older
    /// helper, which ignores them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub features: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Offered {
    pub keyboard: Option<Value>,
    pub pointer: Option<Value>,
    pub microphone: Option<Value>,
    pub camera: Option<Value>,
}

impl Offered {
    pub fn names(&self) -> Vec<String> {
        [
            ("keyboard", &self.keyboard),
            ("pointer", &self.pointer),
            ("microphone", &self.microphone),
            ("camera", &self.camera),
        ]
        .iter()
        .filter(|(_, v)| v.as_ref().is_some_and(|v| !v.is_null()))
        .map(|(n, _)| (*n).to_owned())
        .collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsbState {
    pub state: String,
}

/// The helper's health. Every field may be unknown (`null`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Health {
    pub temp_c: Option<f64>,
    /// The firmware's throttling flags (`get_throttled`), when the kernel exposes them.
    pub throttled: Option<String>,
    pub wifi_rssi_dbm: Option<i32>,
    /// Wi-Fi power save on (`iw`); unknown without `iw`.
    pub wifi_power_save: Option<bool>,
    pub uptime_s: Option<u64>,
    pub load1: Option<f64>,
    pub mem_free_mb: Option<u64>,
    pub clock_synced: Option<bool>,
    /// Times the watchdog released everything since the helper started.
    #[serde(default)]
    pub watchdog_releases: u64,
    /// The microphone player's figures, when the helper offers the microphone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mic: Option<crate::mic::player::PlayoutStatus>,
    /// The camera's figures, when the helper offers the camera.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera: Option<crate::camera::uvc::HostStatus>,
}

impl LinkMsg {
    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("link message serializes")
    }
    /// `None` for anything that is not a known message.
    pub fn parse(data: &[u8]) -> Option<Self> {
        serde_json::from_slice(data).ok()
    }
}

/// What the primary knows about its helper.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HelperStatus {
    /// A helper is connected and said hello.
    pub connected: bool,
    /// Seconds since it connected, or since it was lost; `null` if never seen.
    pub since_s: Option<u64>,
    /// Round trip of the link's own pings over the last 60 s, ms.
    pub rtt_ms_p50: Option<f64>,
    pub rtt_ms_p99: Option<f64>,
    /// Helper connections after the first one since the primary started.
    pub reconnects: u64,
    /// The USB host state of the helper's gadget ("configured", "suspended", ...).
    pub usb_state: Option<String>,
    pub functions: FunctionsStatus,
    /// The helper's unkvm version.
    pub version: Option<String>,
    /// The helper's address as the primary sees it.
    pub address: Option<String>,
    /// Why the link does not work, when something is known.
    pub error: Option<String>,
    /// Input messages the primary sent over the link (keys, buttons, moves, wheel,
    /// release-all) since it started.
    pub events_sent: u64,
    /// Pointer moves merged into the one before while the link was busy.
    pub events_merged: u64,
    /// Input dropped because no helper was connected.
    pub events_dropped: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FunctionsStatus {
    /// What the helper offers.
    pub offered: Vec<String>,
    /// What this primary takes from it (`[functions]`).
    pub used: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_wire_forms() {
        let h = LinkMsg::Hello(Hello {
            link: 1,
            use_: Some(vec!["keyboard".into(), "pointer".into()]),
            watchdog_ms: Some(1000),
            ..Default::default()
        });
        assert_eq!(
            h.to_json(),
            r#"{"type":"hello","link":1,"use":["keyboard","pointer"],"watchdog_ms":1000}"#
        );
        let helper = r#"{"type":"hello","link":1,"version":"0.1.0","functions":{"keyboard":{"boot":true},"pointer":{"absolute":true,"relative":true},"microphone":null,"camera":null},"usb":{"state":"configured"}}"#;
        let Some(LinkMsg::Hello(h)) = LinkMsg::parse(helper.as_bytes()) else {
            panic!("parses")
        };
        assert_eq!(h.functions.unwrap().names(), vec!["keyboard", "pointer"]);
        assert_eq!(h.usb.unwrap().state, "configured");
        assert!(LinkMsg::parse(br#"{"type":"functions","enable":[]}"#).is_none());
        assert!(LinkMsg::parse(b"not json").is_none());
    }

    #[test]
    fn reset_wire_forms() {
        let m = LinkMsg::HidReset {
            id: 3,
            level: crate::hid::ResetLevel::Replug,
        };
        assert_eq!(
            m.to_json(),
            r#"{"type":"hid_reset","id":3,"level":"replug"}"#
        );
        // The level may be left out.
        assert_eq!(
            LinkMsg::parse(br#"{"type":"hid_reset","id":4}"#),
            Some(LinkMsg::HidReset {
                id: 4,
                level: crate::hid::ResetLevel::Reset
            })
        );
        let ok = LinkMsg::HidResetResult(ResetResult::new(3, Ok("released".into())));
        assert_eq!(
            ok.to_json(),
            r#"{"type":"hid_reset_result","id":3,"ok":true,"message":"released"}"#
        );
        let no = ResetResult::new(5, Err(crate::hid::ResetError::Refused("camera".into())));
        assert_eq!(no.code.as_deref(), Some("refused"));
        assert_eq!(
            no.into_result(),
            Err(crate::hid::ResetError::Refused("camera".into()))
        );
        // Keep-awake's settings, flat.
        let w = LinkMsg::KeepAwake(crate::hid::keep_awake::Wire {
            settings: Default::default(),
            streaming: true,
            absolute: false,
            abs_per_px: [34.0, 60.0],
            centre: [0, 0],
        });
        assert_eq!(
            w.to_json(),
            r#"{"type":"keep_awake","mode":"off","idle_secs":10,"radius":3,"period_ms":2000,"interval_ms":80,"streaming":true,"absolute":false,"abs_per_px":[34.0,60.0],"centre":[0,0]}"#
        );
        assert_eq!(LinkMsg::parse(w.to_json().as_bytes()), Some(w));
        // An older helper's hello has no features.
        let Some(LinkMsg::Hello(h)) = LinkMsg::parse(br#"{"type":"hello","link":1}"#) else {
            panic!()
        };
        assert_eq!(h.features, None);
    }
}
