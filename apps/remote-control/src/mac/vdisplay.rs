//! macOS: no virtual display driver yet (SudoVDA is Windows only). The types
//! and limits are the ones `vdisplay.rs` uses, so the shared code (settings,
//! the viewer's menus, the protocol) is the same. Unsupported is not an
//! installable driver or an authoritative snapshot of zero displays.

#![allow(dead_code)]

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::{Result, bail};

use crate::store;

pub const MAX_VIRTUAL_DISPLAYS: usize = 4;
pub const MIN_LONG_SIDE: u16 = 1280;
pub const MAX_LONG_SIDE: u16 = 3840;
pub const MIN_SHORT_SIDE: u16 = 720;
pub const MAX_SHORT_SIDE: u16 = 2160;
pub const MIN_HZ: u16 = 60;
pub const MAX_HZ: u16 = 240;

pub const DEFAULT_WIDTH: u16 = 1920;
pub const DEFAULT_HEIGHT: u16 = 1080;
pub const DEFAULT_HZ: u16 = 60;

/// How long temporary/auto displays survive after the creating controller disconnects.
pub const TEMP_GRACE_DURATION: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayKind {
    Persistent,
    Temporary,
    Auto,
}

impl DisplayKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DisplayKind::Persistent => "persistent",
            DisplayKind::Temporary => "temporary",
            DisplayKind::Auto => "auto",
        }
    }

    pub fn to_wire(self) -> u8 {
        match self {
            DisplayKind::Persistent => crate::proto::VDISP_KIND_PERSISTENT,
            DisplayKind::Temporary => crate::proto::VDISP_KIND_TEMP,
            DisplayKind::Auto => crate::proto::VDISP_KIND_AUTO,
        }
    }

    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim() {
            "persistent" => Some(DisplayKind::Persistent),
            "temporary" => Some(DisplayKind::Temporary),
            "auto" => Some(DisplayKind::Auto),
            _ => None,
        }
    }

    pub fn label_zh(self) -> &'static str {
        match self {
            DisplayKind::Persistent => "常驻",
            DisplayKind::Temporary => "临时",
            DisplayKind::Auto => "自动",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplaySource {
    Local,
    Remote { peer_id: String, peer_name: String },
}

#[derive(Clone, Debug)]
pub struct VirtualDisplayInfo {
    /// 1-based display slot ("虚拟屏 1", "虚拟屏 2", ...), taking the smallest free number.
    pub slot: u8,
    /// Stable lowercase GUID string (matches `guid`).
    pub id: String,
    /// Windows GDI device name, e.g. `\\.\DISPLAY5`.
    pub device_name: String,
    pub target_id: u32,
    pub width: u16,
    pub height: u16,
    pub hz: u16,
    pub dpi_percent: u16,
    pub kind: DisplayKind,
    pub source: DisplaySource,
    /// For `Remote` displays, the per-peer slot index used to derive a deterministic GUID.
    pub peer_slot: u8,
    /// Set when the creating controller disconnects; deleted once elapsed.
    pub expires_at: Option<Instant>,
}

impl VirtualDisplayInfo {
    pub fn expires_in_secs(&self) -> Option<u64> {
        self.expires_at
            .map(|t| t.saturating_duration_since(Instant::now()).as_secs())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DriverState {
    NotInstalled,
    Installing,
    Installed,
    Failed(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedPersistentDisplay {
    pub slot: u8,
    pub width: u16,
    pub height: u16,
    pub hz: u16,
    pub dpi_percent: u16,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PersistentConfig {
    pub last_width: u16,
    pub last_height: u16,
    pub last_hz: u16,
    pub displays: Vec<SavedPersistentDisplay>,
}

impl Default for PersistentConfig {
    fn default() -> Self {
        Self {
            last_width: DEFAULT_WIDTH,
            last_height: DEFAULT_HEIGHT,
            last_hz: DEFAULT_HZ,
            displays: Vec::new(),
        }
    }
}

pub fn config_path(key_path: &Path) -> PathBuf {
    key_path.with_file_name("vdisplays.txt")
}

impl PersistentConfig {
    pub fn load(path: &Path) -> Self {
        let mut cfg = Self::default();
        let Ok(text) = std::fs::read_to_string(path) else {
            return cfg;
        };
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let f: Vec<&str> = line.split('\t').collect();
            match f[0] {
                "last" if f.len() >= 4 => {
                    if let (Ok(w), Ok(h), Ok(raw_hz)) = (
                        f[1].parse::<u16>(),
                        f[2].parse::<u16>(),
                        f[3].parse::<u16>(),
                    ) && let Ok((w, h, hz)) = validate_spec(w, h, if raw_hz == 59 { 60 } else { raw_hz })
                    {
                        cfg.last_width = w;
                        cfg.last_height = h;
                        cfg.last_hz = hz;
                    }
                }
                "display" if f.len() >= 5 => {
                    if let (Ok(slot), Ok(w), Ok(h), Ok(raw_hz)) = (
                        f[1].parse::<u8>(),
                        f[2].parse::<u16>(),
                        f[3].parse::<u16>(),
                        f[4].parse::<u16>(),
                    ) && (1..=MAX_VIRTUAL_DISPLAYS as u8).contains(&slot)
                        && let Ok((w, h, hz)) = validate_spec(w, h, if raw_hz == 59 { 60 } else { raw_hz })
                    {
                        let dpi = f
                            .get(5)
                            .and_then(|s| s.parse::<u16>().ok())
                            .unwrap_or(0);
                        if !cfg.displays.iter().any(|d| d.slot == slot) {
                            cfg.displays.push(SavedPersistentDisplay {
                                slot,
                                width: w,
                                height: h,
                                hz,
                                dpi_percent: dpi,
                            });
                        }
                    }
                }
                _ => {}
            }
        }
        cfg.displays.sort_by_key(|d| d.slot);
        cfg.displays.truncate(MAX_VIRTUAL_DISPLAYS);
        cfg
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let mut out = String::from("# remote-control virtual displays v1\n");
        out += &format!(
            "last\t{}\t{}\t{}\n",
            self.last_width, self.last_height, self.last_hz
        );
        for d in &self.displays {
            out += &format!(
                "display\t{}\t{}\t{}\t{}\t{}\n",
                d.slot, d.width, d.height, d.hz, d.dpi_percent
            );
        }
        store::write_atomic(path, out.as_bytes())
    }

    pub fn next_free_slot(&self) -> Option<u8> {
        (1..=MAX_VIRTUAL_DISPLAYS as u8)
            .find(|s| !self.displays.iter().any(|d| d.slot == *s))
    }
}

/// Validates and normalizes a custom virtual display specification (Plan §3.4):
/// - Long side: 1280..=3840, short side: 720..=2160 (both landscape and portrait allowed)
/// - Refresh rate: 60..=240 Hz
/// - Odd width or height is rounded down by 1 (video encoders require even dimensions)
pub fn validate_spec(width: u16, height: u16, hz: u16) -> Result<(u16, u16, u16)> {
    let long = width.max(height);
    let short = width.min(height);
    if !(MIN_LONG_SIDE..=MAX_LONG_SIDE).contains(&long)
        || !(MIN_SHORT_SIDE..=MAX_SHORT_SIDE).contains(&short)
    {
        bail!(
            "{width}×{height} 不支持：长边要 {MIN_LONG_SIDE}–{MAX_LONG_SIDE}，短边要 {MIN_SHORT_SIDE}–{MAX_SHORT_SIDE}（横竖都行）"
        );
    }
    if !(MIN_HZ..=MAX_HZ).contains(&hz) {
        bail!("刷新率范围：{} 到 {} Hz", MIN_HZ, MAX_HZ);
    }
    Ok((width & !1, height & !1, hz))
}

/// What `reconcile_displays` changed (nothing on the Mac).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub pruned_ephemeral: usize,
    pub restored_persistent: usize,
    pub failed_persistent: usize,
    pub refreshed_names: usize,
    pub skipped: bool,
}

impl ReconcileReport {
    pub fn changed(self) -> bool {
        self.pruned_ephemeral > 0 || self.restored_persistent > 0 || self.failed_persistent > 0 || self.refreshed_names > 0
    }
}

/// The remembered displays a reconnecting controller got back.
#[derive(Debug, Default)]
pub struct RestoreOutcome {
    pub snapshot: Vec<crate::proto::VdisplayMemoryEntry>,
    pub error: Option<String>,
}

/// The compatibility enum cannot represent Unsupported. It must never
/// turn into an installation failure on the desktop control stream.
#[derive(Debug)]
pub(crate) struct Unsupported;

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(crate::i18n::tr("这台 Mac 不支持受管虚拟屏", "Managed virtual displays are unsupported on macOS"))
    }
}

impl std::error::Error for Unsupported {}

pub(crate) fn unsupported() -> anyhow::Error { Unsupported.into() }

pub(crate) fn unsupported_message() -> crate::proto::Msg {
    crate::proto::Msg::VirtualDisplayError { message: Unsupported.to_string() }
}

/// The Windows viewer opens a 1280×720 placeholder on a no-display hint.
/// Set the platform before that hint, without advertising any real source.
pub(crate) fn no_display_info() -> crate::proto::Msg {
    crate::proto::Msg::Info {
        width: 1280, height: 720, encoder: String::new(),
        streaming: crate::proto::Streaming { host_mac: true, ..Default::default() },
    }
}

/// The same API as on Windows; nothing is ever created.
#[derive(Clone)]
pub struct VirtualDisplayManager {
    config_path: PathBuf,
}

impl VirtualDisplayManager {
    pub fn new(_host_id: String, config_path: PathBuf, _on_change: Option<Arc<dyn Fn() + Send + Sync>>) -> Self {
        Self { config_path }
    }

    pub fn set_on_change(&self, _cb: Arc<dyn Fn() + Send + Sync>) {}

    pub fn reconcile_displays(&self) -> Result<ReconcileReport> {
        Ok(ReconcileReport { skipped: true, ..Default::default() })
    }

    pub fn owned_temporary_snapshot_matched(
        &self,
        _peer_id: &str,
        _requested: &[crate::proto::VdisplaySpec],
    ) -> Result<Vec<crate::proto::VdisplayMemoryEntry>, Unsupported> {
        Err(Unsupported)
    }

    pub fn restore_persistent(&self) {}

    pub fn driver_state(&self, _fresh: bool) -> DriverState {
        // Legacy local management API only; never serialize this as VDRIVER_FAILED.
        DriverState::Failed(Unsupported.to_string())
    }

    pub fn list(&self) -> Vec<VirtualDisplayInfo> {
        Vec::new()
    }

    pub fn last_local_spec(&self) -> (u16, u16, u16) {
        let c = PersistentConfig::load(&self.config_path);
        (c.last_width, c.last_height, c.last_hz)
    }

    pub fn add_persistent(&self, _width: u16, _height: u16, _hz: u16) -> Result<VirtualDisplayInfo> {
        Err(unsupported())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_remote(
        &self,
        _peer_id: &str,
        _peer_name: &str,
        _kind: DisplayKind,
        _width: u16,
        _height: u16,
        _hz: u16,
        _dpi_percent: u16,
    ) -> Result<VirtualDisplayInfo> {
        Err(unsupported())
    }

    pub fn close_by_slot(&self, _slot: u8) -> Result<VirtualDisplayInfo> {
        Err(unsupported())
    }

    pub fn on_peer_connected(&self, _peer_id: &str) {}

    pub fn on_peer_disconnected(&self, _peer_id: &str, _protected: &[String]) {}

    pub fn close_all(&self, _clear_persistent_config: bool) {}

    pub fn install_driver(&self) -> Result<()> {
        Err(unsupported())
    }

    pub fn uninstall_driver(&self) -> Result<()> {
        Err(unsupported())
    }

    pub fn shutdown(&self, _keep_persistent: bool) {}
}

#[test]
fn unsupported_is_not_an_empty_snapshot_or_an_installable_driver() {
    let vd = VirtualDisplayManager::new(String::new(), PathBuf::new(), None);
    assert!(matches!(vd.driver_state(true), DriverState::Failed(_)));
    assert!(matches!(unsupported_message(), crate::proto::Msg::VirtualDisplayError { .. }));
    assert!(matches!(no_display_info(), crate::proto::Msg::Info { streaming, .. }
        if streaming.host_mac && !streaming.detached_display_supported && streaming.fps == 0));
    assert!(matches!(vd.owned_temporary_snapshot_matched("peer", &[]), Err(Unsupported)));
    assert!(vd.reconcile_displays().unwrap().skipped);
    let outcome = crate::privacy::PrivacyController::default()
        .restore_remembered_displays(&vd, "peer", "", &[], || false);
    assert!(outcome.error.is_some());
}
