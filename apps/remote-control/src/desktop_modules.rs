// Desktop-only modules are declared at crate root alongside the shared node.
#[cfg_attr(target_os = "macos", path = "mac/agent_gui.rs")]
mod agent_gui;
mod audio;
#[cfg(windows)]
mod capture;
mod cli;
#[cfg_attr(target_os = "macos", path = "mac/consent.rs")]
mod consent;
#[cfg_attr(target_os = "macos", path = "mac/ctlbar.rs")]
mod ctlbar;
#[cfg_attr(target_os = "macos", path = "mac/clipboard.rs")]
mod clipboard;
mod clipfiles;
mod clipsync;
#[cfg(windows)]
mod ccd;
#[cfg_attr(target_os = "macos", path = "mac/cursor.rs")]
mod cursor;
#[cfg(windows)]
mod decode;
mod deploy;
#[cfg_attr(target_os = "macos", path = "mac/desktop.rs")]
mod desktop;
#[cfg(windows)]
mod desktop_icons;
#[cfg_attr(target_os = "macos", path = "mac/encode.rs")]
mod encode;
#[cfg_attr(target_os = "macos", path = "mac/gamepad.rs")]
mod gamepad;
#[cfg(windows)]
mod gdi;
#[cfg_attr(target_os = "macos", path = "mac/enctest.rs")]
mod enctest;
#[cfg(windows)]
mod gpu;
#[cfg(windows)]
mod hdr;
mod host;
#[cfg_attr(target_os = "macos", path = "mac/inject.rs")]
mod inject;
mod input_guard;
#[cfg_attr(target_os = "macos", path = "mac/install.rs")]
mod install;
mod keys;
pub(crate) use crate::store::hotkeys;
mod mac_keys;
mod lobby;
mod lossim;
#[cfg_attr(target_os = "macos", path = "mac/mf.rs")]
mod mf;
#[cfg_attr(target_os = "macos", path = "mac/monitors.rs")]
mod monitors;
#[cfg(windows)]
mod nv12;
#[cfg_attr(target_os = "macos", path = "mac/pipeline.rs")]
mod pipeline;
#[cfg_attr(target_os = "macos", path = "mac/power.rs")]
mod power;
#[cfg(windows)]
mod present;
mod popout_link;
#[cfg_attr(target_os = "macos", path = "mac/privacy.rs")]
mod privacy;
#[cfg(windows)]
mod qsv;
mod quality;
#[cfg(windows)]
mod snapshot;
#[cfg_attr(target_os = "macos", path = "mac/toolbar.rs")]
mod toolbar;
#[cfg(windows)]
mod torgb;
mod trace;
mod uni_demux;
mod update;
#[cfg_attr(target_os = "macos", path = "mac/vdisplay.rs")]
mod vdisplay;
#[cfg_attr(target_os = "macos", path = "mac/vdisplay_driver.rs")]
mod vdisplay_driver;
mod video_rx;
mod video_tx;
mod view;
#[cfg(windows)]
mod vp;
#[cfg(all(test, windows))]
mod display_matrix_tests;
#[cfg(all(test, windows))]
mod weak_net_tests;
#[cfg(windows)]
mod wgc;
#[cfg_attr(target_os = "macos", path = "mac/window.rs")]
mod window;
#[cfg_attr(target_os = "macos", path = "mac/winlist.rs")]
mod winlist;
#[cfg_attr(target_os = "macos", path = "mac/wlan.rs")]
mod wlan;
#[cfg(windows)]
mod yuv444;
/// macOS plumbing shared by the `mac/` modules (Objective-C, CoreFoundation, CoreGraphics helpers).
#[cfg(target_os = "macos")]
#[path = "mac/sys.rs"]
mod macsys;
/// CoreMedia / CoreVideo / VideoToolbox declarations (encoder and viewer).
#[cfg(target_os = "macos")]
#[path = "mac/media.rs"]
mod macmedia;
/// ScreenCaptureKit: the host's picture and sound.
#[cfg(target_os = "macos")]
#[path = "mac/sck.rs"]
mod macsck;
/// Core Audio Process Tap (macOS 14.2+): pre-volume, pre-mute system sound capture.
#[cfg(target_os = "macos")]
#[path = "mac/tap.rs"]
mod mactap;
/// VideoToolbox decoding for the viewer.
#[cfg(target_os = "macos")]
#[path = "mac/decode.rs"]
mod macdecode;
/// The viewer's AppKit window.
#[cfg(target_os = "macos")]
#[path = "mac/viewer.rs"]
mod macviewer;
