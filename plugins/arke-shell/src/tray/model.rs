//! Pure system-tray item table, ordering, overflow partition, and monotonic icon frame keying.

use std::collections::{BTreeMap, BTreeSet};

/// Decoded 32-bit RGBA bitmap for one tray icon (produced off the UI thread).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrayIconFrame {
    /// Monotonic generation-prefixed key (`"tray-<attach_seq>-<frame_seq>"`) preventing texture cache
    /// collisions across `NIM_MODIFY` updates or re-attaches.
    pub(crate) image_key: String,
    /// Width in pixels.
    pub(crate) width: u32,
    /// Height in pixels.
    pub(crate) height: u32,
    /// Premultiplied/straight RGBA pixels (`width * height * 4` bytes).
    pub(crate) rgba: Vec<u8>,
}

/// One live notification-area icon tracked by the tray host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TrayItem {
    /// Stable key: formatted GUID if supplied, otherwise `"hwnd:<hex>:uid:<uid>"`.
    pub(crate) id: String,
    /// Owning application's callback window handle.
    pub(crate) owner_hwnd: isize,
    /// Owning process ID recorded when the icon registered (checked before forwarding clicks).
    pub(crate) owner_pid: u32,
    /// Application-defined icon identifier (`NOTIFYICONDATAW.uID`).
    pub(crate) uid: u32,
    /// Application-defined callback message (`NOTIFYICONDATAW.uCallbackMessage`).
    pub(crate) callback_msg: u32,
    /// Tray protocol version (`0`, `3`, or `4` from `NIM_SETVERSION`).
    pub(crate) version: u32,
    /// Tooltip text (`szTip`).
    pub(crate) tooltip: String,
    /// Whether the owner hid this icon (`NIS_HIDDEN`).
    pub(crate) owner_hidden: bool,
    /// Latest decoded RGBA bitmap, if any.
    pub(crate) icon: Option<TrayIconFrame>,
}

/// Event emitted from the background Win32 tray host thread to the GPUI taskbar view.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum TrayEvent {
    /// `NIM_ADD` or `NIM_MODIFY` update.
    Upsert {
        /// Stable item identifier.
        id: String,
        /// Owning window handle.
        owner_hwnd: isize,
        /// Owning PID.
        owner_pid: u32,
        /// Application-defined icon ID.
        uid: u32,
        /// Optional callback message update.
        callback_msg: Option<u32>,
        /// Optional tooltip update.
        tooltip: Option<String>,
        /// Optional `NIS_HIDDEN` update.
        owner_hidden: Option<bool>,
        /// Optional newly decoded icon frame.
        icon: Option<TrayIconFrame>,
    },
    /// `NIM_DELETE`.
    Delete {
        /// Stable item identifier.
        id: String,
    },
    /// `NIM_SETVERSION`.
    SetVersion {
        /// Stable item identifier.
        id: String,
        /// Protocol version (`0`, `3`, `4`).
        version: u32,
    },
}

/// Formats a stable tray item ID from `(owner_hwnd, uid, optional guid)`.
#[must_use]
pub(crate) fn stable_id(owner_hwnd: isize, uid: u32, guid: Option<[u8; 16]>) -> String {
    if let Some(g) = guid
        && g.iter().any(|&b| b != 0)
    {
        let mut hex = String::with_capacity(37);
        hex.push_str("guid:");
        for b in g {
            use std::fmt::Write as _;
            let _ = write!(hex, "{b:02x}");
        }
        return hex;
    }
    format!("hwnd:{owner_hwnd:x}:uid:{uid}")
}

/// Pure in-memory table of live tray icons.
#[derive(Clone, Debug, Default)]
pub(crate) struct TrayModel {
    items: BTreeMap<String, TrayItem>,
}

impl TrayModel {
    /// Applies one [`TrayEvent`] and returns `true` if visible tray state changed.
    pub(crate) fn apply(&mut self, event: TrayEvent) -> bool {
        match event {
            TrayEvent::Upsert {
                id,
                owner_hwnd,
                owner_pid,
                uid,
                callback_msg,
                tooltip,
                owner_hidden,
                icon,
            } => {
                let entry = self.items.entry(id.clone()).or_insert_with(|| TrayItem {
                    id,
                    owner_hwnd,
                    owner_pid,
                    uid,
                    callback_msg: 0,
                    version: 0,
                    tooltip: String::new(),
                    owner_hidden: false,
                    icon: None,
                });
                entry.owner_hwnd = owner_hwnd;
                entry.owner_pid = owner_pid;
                entry.uid = uid;
                if let Some(msg) = callback_msg {
                    entry.callback_msg = msg;
                }
                if let Some(tip) = tooltip {
                    entry.tooltip = tip;
                }
                if let Some(hid) = owner_hidden {
                    entry.owner_hidden = hid;
                }
                if icon.is_some() {
                    entry.icon = icon;
                }
                true
            }
            TrayEvent::Delete { id } => self.items.remove(&id).is_some(),
            TrayEvent::SetVersion { id, version } => {
                if let Some(item) = self.items.get_mut(&id) {
                    item.version = version;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Removes entries whose owning window/process has disappeared.
    pub(crate) fn prune_dead(&mut self, mut is_alive: impl FnMut(isize, u32) -> bool) -> bool {
        let before = self.items.len();
        self.items
            .retain(|_, item| is_alive(item.owner_hwnd, item.owner_pid));
        self.items.len() != before
    }

    /// Partitions non-owner-hidden items into `(pinned_visible, overflow)` following `order` and
    /// `hidden_ids`.
    #[must_use]
    pub(crate) fn partition<'a>(
        &'a self,
        order: &[String],
        hidden_ids: &BTreeSet<String>,
    ) -> (Vec<&'a TrayItem>, Vec<&'a TrayItem>) {
        let mut ordered: Vec<&'a TrayItem> = Vec::with_capacity(self.items.len());
        let mut seen: BTreeSet<&str> = BTreeSet::new();
        for id in order {
            if let Some(item) = self.items.get(id)
                && !item.owner_hidden
                && seen.insert(item.id.as_str())
            {
                ordered.push(item);
            }
        }
        for item in self.items.values() {
            if !item.owner_hidden && seen.insert(item.id.as_str()) {
                ordered.push(item);
            }
        }

        let mut visible = Vec::new();
        let mut overflow = Vec::new();
        for item in ordered {
            if hidden_ids.contains(&item.id) {
                overflow.push(item);
            } else {
                visible.push(item);
            }
        }
        (visible, overflow)
    }

    /// Looks up a tray item by its stable ID.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn get(&self, id: &str) -> Option<&TrayItem> {
        self.items.get(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_model_tracks_upsert_partition_and_prune() {
        let mut m = TrayModel::default();
        let id1 = stable_id(0x10, 1, None);
        let id2 = stable_id(0x20, 2, Some([1; 16]));
        assert!(m.apply(TrayEvent::Upsert {
            id: id1.clone(),
            owner_hwnd: 0x10,
            owner_pid: 100,
            uid: 1,
            callback_msg: Some(0x8001),
            tooltip: Some("Discord".to_owned()),
            owner_hidden: Some(false),
            icon: None,
        }));
        assert!(m.apply(TrayEvent::Upsert {
            id: id2.clone(),
            owner_hwnd: 0x20,
            owner_pid: 200,
            uid: 2,
            callback_msg: Some(0x8002),
            tooltip: Some("IME".to_owned()),
            owner_hidden: Some(false),
            icon: None,
        }));
        assert!(m.apply(TrayEvent::SetVersion {
            id: id1.clone(),
            version: 4,
        }));
        assert_eq!(m.get(&id1).unwrap().version, 4);

        let mut hidden = BTreeSet::new();
        hidden.insert(id2.clone());
        let (vis, ovf) = m.partition(std::slice::from_ref(&id1), &hidden);
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].tooltip, "Discord");
        assert_eq!(ovf.len(), 1);
        assert_eq!(ovf[0].tooltip, "IME");

        assert!(m.prune_dead(|hwnd, _| hwnd == 0x10));
        assert!(m.get(&id2).is_none());
        assert!(m.apply(TrayEvent::Delete { id: id1 }));
    }
}
