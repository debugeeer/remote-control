use super::*;

impl App {
    pub(super) fn cancel_hotkey_recording(&mut self) {
        if self.recording.take().is_some() {
            host::record_hotkey(false);
            if let Some(keys) = self.hotkeys
                && let Err(e) = super::super::tray::set_boss_key(keys.get(crate::hotkeys::Action::Boss))
            {
                self.toast(Tone::Err, format!("{e:#}"));
            }
        }
    }

    fn hotkey_settings(&mut self, ui: &mut egui::Ui) {
        use crate::hotkeys::{Action, Hotkey, Hotkeys};
        ui.add_space(22.0);
        set_head(ui, tr("快捷键", "Keyboard shortcuts"), None);
        if self.hotkeys.is_none()
            && (!self.hotkeys_load_failed || ui.button(tr("重新读取快捷键", "Retry loading shortcuts")).clicked())
        {
            match self.b.hotkeys() {
                Ok(keys) => self.hotkeys = Some(keys),
                Err(e) => {
                    self.hotkeys_load_failed = true;
                    self.toast(Tone::Err, format!("{e:#}"));
                }
            }
        }
        let Some(keys) = self.hotkeys else { return };
        let mut update = None;
        if let Some(action) = self.recording
            && let Some((vk, mods)) = host::recorded_hotkey()
        {
            if (vk, mods) == (0x1b, 0) {
                self.cancel_hotkey_recording();
            } else if mods == 0 && matches!(vk, 0x08 | 0x2e) {
                update = Some(keys.with(action, None).expect("disabling cannot create a conflict"));
            } else {
                match Hotkey::from_vk(vk, mods).and_then(|key| keys.with(action, Some(key))) {
                    Ok(next) => update = Some(next),
                    Err(e) => self.toast(Tone::Err, e.to_owned()),
                }
            }
        }
        let boss_summary = keys.get(Action::Boss).map_or_else(|| tr("已禁用", "Off").to_owned(), |h| h.label());
        let fs_summary = keys.get(Action::Fullscreen).map_or_else(|| tr("已禁用", "Off").to_owned(), |h| h.label());
        #[cfg(target_os = "macos")]
        let summary = format!("{} {boss_summary} · {} {fs_summary}", tr("最小化", "Minimize"), tr("全屏", "Fullscreen"));
        #[cfg(windows)]
        let summary = if is_en() {
            format!("Boss {boss_summary} · Fullscreen {fs_summary}")
        } else {
            format!("老板键 {boss_summary} · 全屏 {fs_summary}")
        };
        let open = self.hotkeys_open;
        let current_rec = self.recording;
        let mut toggle_open = false;
        let mut start_record: Option<Action> = None;
        let mut cancel_record = false;
        group(ui, |ui| {
            let c = pal();
            Item::new(Lead::Icon(ic::KEYBOARD), tr("本地快捷键", "Local shortcuts"))
                .desc(&summary)
                .first(true)
                .right_width(120.0)
                .show(ui, |ui| {
                    let open_lbl = tr("自定义", "Customize");
                    let close_lbl = tr("收起", "Hide");
                    let toggle_min_w = {
                        let w1 = ui.painter().layout_no_wrap(open_lbl.into(), font(12.0), Color32::PLACEHOLDER).size().x;
                        let w2 = ui.painter().layout_no_wrap(close_lbl.into(), font(12.0), Color32::PLACEHOLDER).size().x;
                        w1.max(w2) + 36.0
                    };
                    let (toggle_label, toggle_icon) = if open {
                        (close_lbl, ic::CHEVRON_UP)
                    } else {
                        (open_lbl, ic::CHEVRON_DOWN)
                    };
                    if Btn::new(toggle_label).trail_icon(toggle_icon).min_width(toggle_min_w).height(28.0).show(ui).clicked() {
                        toggle_open = true;
                    }
                });
            reveal(ui, Id::new("hotkeys-drawer"), open, 0.0, |ui| {
                let top = ui.cursor().top();
                ui.painter().hline(ui.max_rect().x_range(), top, Stroke::new(1.0, c.sep));
                Frame::NONE.inner_margin(Margin { left: 48, right: 20, top: 6, bottom: 10 }).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for (i, action) in Action::ALL.into_iter().enumerate() {
                        let label = match action {
                            #[cfg(windows)]
                            Action::Boss => tr("老板键（全局）", "Boss mode (global)"),
                            #[cfg(target_os = "macos")]
                            Action::Boss if current_rec.is_none() && keys.get(action).is_some()
                                && !super::super::tray::boss_registered() =>
                                tr("最小化窗口（全局键不可用）", "Minimize (global unavailable)"),
                            #[cfg(target_os = "macos")]
                            Action::Boss => tr("最小化 / 恢复本机窗口（全局）", "Minimize / restore local windows (global)"),
                            Action::Fullscreen => tr("进入 / 退出全屏", "Toggle fullscreen"),
                            Action::Release => tr("释放键鼠焦点", "Release input"),
                            Action::Sas => tr("发送 Ctrl+Alt+Del", "Send Ctrl+Alt+Del"),
                            Action::Quit => tr("退出远程会话", "Quit session"),
                        };
                        let binding = keys.get(action);
                        let recording = current_rec == Some(action);
                        let (row_rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
                        if i > 0 {
                            ui.painter().hline(row_rect.x_range(), row_rect.top(), Stroke::new(1.0, c.sep));
                        }
                        ui.painter().text(
                            row_rect.left_center(),
                            Align2::LEFT_CENTER,
                            label,
                            font(13.0),
                            c.text,
                        );
                        ui.scope_builder(
                            UiBuilder::new().max_rect(row_rect).layout(Layout::right_to_left(Align::Center)),
                            |ui| {
                                if recording {
                                    if Btn::new(tr("按下组合键…", "Press shortcut…"))
                                        .look(Look::Primary)
                                        .height(26.0)
                                        .show(ui)
                                        .clicked()
                                    {
                                        cancel_record = true;
                                    }
                                } else {
                                    let text = binding.map_or_else(
                                        || tr("未设置", "Disabled").to_owned(),
                                        |h| h.label(),
                                    );
                                    let btn = if binding.is_some() {
                                        Btn::new(&text)
                                    } else {
                                        Btn::new(&text).look(Look::Ghost)
                                    };
                                    if btn.height(26.0).show(ui).clicked() {
                                        start_record = Some(action);
                                    }
                                }
                            },
                        );
                    }
                    ui.add_space(6.0);
                    let (foot_rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
                    let hint = if current_rec.is_some() {
                        tr("按组合键保存 · Backspace 禁用 · Esc 取消", "Press keys to save · Backspace disables · Esc cancels")
                    } else {
                        tr("点击按键修改 · 录键时按 Backspace 可禁用", "Click a key to change · Backspace disables while recording")
                    };
                    ui.painter().text(foot_rect.left_center(), Align2::LEFT_CENTER, hint, font(11.5), c.text2);
                    if !keys.is_default() {
                        ui.scope_builder(
                            UiBuilder::new().max_rect(foot_rect).layout(Layout::right_to_left(Align::Center)),
                            |ui| {
                                if Btn::new(tr("恢复默认", "Reset defaults"))
                                    .look(Look::Ghost)
                                    .height(26.0)
                                    .enabled(current_rec.is_none())
                                    .show(ui)
                                    .clicked()
                                {
                                    update = Some(Hotkeys::default());
                                }
                            },
                        );
                    }
                });
            });
        });
        if toggle_open {
            self.hotkeys_open = !self.hotkeys_open;
            if !self.hotkeys_open {
                self.cancel_hotkey_recording();
            }
        }
        if cancel_record {
            self.cancel_hotkey_recording();
        } else if let Some(action) = start_record {
            if self.recording.is_some() {
                self.recording = Some(action);
            } else {
                match super::super::tray::set_boss_key(None) {
                    Ok(()) => {
                        self.recording = Some(action);
                        host::record_hotkey(true);
                    }
                    Err(e) => self.toast(Tone::Err, format!("{e:#}")),
                }
            }
        }
        if let Some(next) = update {
            let was_recording = self.recording.take().is_some();
            if was_recording { host::record_hotkey(false); }
            match self.b.set_hotkeys(keys, next) {
                Ok(()) => self.hotkeys = Some(next),
                Err(e) => {
                    self.toast(Tone::Err, format!("{e:#}"));
                    if was_recording
                        && let Err(e) = super::super::tray::set_boss_key(keys.get(Action::Boss))
                    {
                        self.toast(Tone::Err, format!("{e:#}"));
                    }
                }
            }
        }
    }
}

impl App {
    pub(super) fn settings(&mut self, ui: &mut egui::Ui, snap: &Snap) {
        // The page spaces its parts itself (the demo's margins); put back at the end.
        let spacing = ui.spacing().item_spacing;
        ui.spacing_mut().item_spacing.y = 0.0;
        set_title(ui, tr("设置", "Settings"));
        let b = self.b.clone();

        set_head(ui, tr("本机", "This Device"), None);
        let self_hi = self.settings_highlight(ui.ctx(), SettingsTarget::SelfName);
        let focus_name = std::mem::take(&mut self.focus_name);
        let mut open_trans_settings = false;
        let mut theme_toast: Option<String> = None;
        let theme_diy_open = &mut self.theme_diy_open;
        let theme_save_due = &mut self.theme_save_due;
        let show_trans_row = theme::has_backdrop() && !theme::transparency_enabled();
        let self_resp = group_highlighted(ui, self_hi, |ui| {
            let name = &mut self.name;
            let saved = &mut self.saved;
            let mut name_row = Item::new(Lead::Icon(ic::RENAME), tr("设备名称", "Device Name"));
            if snap.me.is_empty() {
                name_row = name_row.desc(tr("其他设备看到的本机名称", "Name shown to other devices"));
            } else {
                name_row.device_id = Some(&snap.me);
            }
            let copy_id = name_row
                .first(true)
                .right_width(276.0)
                .show(ui, |ui| {
                    let hint = RichText::new(&snap.name).color(pal().text3);
                    let edit = TextEdit::singleline(name).hint_text(hint);
                    let e = set_field(ui, edit, vec2(200.0, 32.0), 12, font(14.0), true);
                    if !e.has_focus() && !e.lost_focus() {
                        name.clone_from(&snap.set_name);
                    }
                    if focus_name {
                        // Jumped to from the side pane: ready to type over.
                        e.request_focus();
                        set_select_all(ui.ctx(), e.id, name.chars().count());
                    }
                    if e.lost_focus() {
                        let cleaned = name.replace(['\t', '\r', '\n'], " ");
                        let trimmed = cleaned.trim().to_string();
                        if trimmed != *name {
                            *name = trimmed.clone();
                        }
                        if trimmed != snap.set_name {
                            b.act(&format!("set-name\t{trimmed}"));
                            *saved = Some(Instant::now());
                        }
                    }
                    // `.saved`: pops in (.4s spring) and is gone after 1.8s.
                    if let Some(t) = saved.map(|t| t.elapsed().as_secs_f32()).filter(|t| *t < 1.8) {
                        ui.ctx().request_repaint();
                        let k = W_SPRING.at(t / 0.4);
                        let text = tr("✓ 已保存", "✓ Saved");
                        let g = ui.painter().layout_no_wrap(text.to_string(), font(12.0 * (0.9 + 0.1 * k)), pal().green);
                        let full = ui.painter().layout_no_wrap(text.to_string(), font(12.0), pal().green).size();
                        let (rect, _) = ui.allocate_exact_size(full, Sense::hover());
                        let at = rect.center() + vec2(0.0, -6.0 * (1.0 - k)) - g.size() / 2.0;
                        ui.painter().galley(at, g, pal().green.gamma_multiply(k.clamp(0.0, 1.0)));
                    }
                });
            if copy_id.is_some_and(|r| r.clicked()) {
                ui.ctx().copy_text(snap.me.clone());
                theme_toast = Some(tr("已复制本机设备 ID", "Device ID copied").into());
            }
            let cur_lang = i18n::pref();
            Item::new(Lead::Icon(ic::GLOBE), tr("语言", "Language"))
                .desc(tr(
                    "界面显示语言（默认跟随 Windows 系统语言）",
                    "Interface language (Auto follows Windows UI language)",
                ))
                .right_width(276.0)
                .show(ui, |ui| {
                    let prefs = [LangPref::En, LangPref::Zh, LangPref::Auto];
                    let labels = ["English", "简体中文", tr("跟随系统", "Auto")];
                    let on = prefs.iter().position(|p| *p == cur_lang).unwrap_or(2);
                    if let Some(i) = set_seg(ui, &labels, on) {
                        b.set_language(prefs[i]);
                    }
                });
            let cur_theme = theme::pref();
            Item::new(Lead::Icon(ic::THEME), tr("主题", "Theme"))
                .desc(tr(
                    "界面外观（默认跟随 Windows 系统主题）",
                    "Interface appearance (Auto follows Windows theme)",
                ))
                .right_width(220.0)
                .show(ui, |ui| {
                    let prefs = [ThemePref::Light, ThemePref::Dark, ThemePref::Auto];
                    let labels = [tr("浅色", "Light"), tr("深色", "Dark"), tr("跟随系统", "Auto")];
                    let on = prefs.iter().position(|p| *p == cur_theme).unwrap_or(2);
                    if let Some(i) = set_seg(ui, &labels, on) {
                        b.set_theme(prefs[i]);
                        ui.ctx().request_repaint();
                    }
                });
            let cur_axes = theme::axes();
            let preset_name = theme::PRESETS
                .iter()
                .find(|p| cur_axes.matches_preset(p))
                .map(|p| if is_en() { p.en } else { p.zh });
            let ambient_desc = match preset_name {
                Some(name) if is_en() => format!("{name} · ambient glass tint and accent"),
                Some(name) => format!("当前：{name} · 为毛玻璃添加柔和色彩与动效"),
                None if is_en() => format!("Custom ({}°) · expand 5-axis tuner", cur_axes.hue),
                None => format!("自定义（色相 {}°）· 展开 5 根自由轴微调", cur_axes.hue),
            };
            Item::new(Lead::Icon(ic::BRUSH), tr("氛围配色", "Ambient Color"))
                .desc(&ambient_desc)
                .right_width(280.0)
                .show(ui, |ui| {
                    let open_lbl = tr("自定义", "Customize");
                    let close_lbl = tr("收起", "Hide");
                    let toggle_min_w = {
                        let w1 = ui.painter().layout_no_wrap(open_lbl.into(), font(12.0), Color32::PLACEHOLDER).size().x;
                        let w2 = ui.painter().layout_no_wrap(close_lbl.into(), font(12.0), Color32::PLACEHOLDER).size().x;
                        // Match Btn::height(28.0) metrics: trail_icon (11 + 5) + horizontal padding (2 * 10).
                        w1.max(w2) + 36.0
                    };
                    let (toggle_label, toggle_icon) = if *theme_diy_open {
                        (close_lbl, ic::CHEVRON_UP)
                    } else {
                        (open_lbl, ic::CHEVRON_DOWN)
                    };
                    if Btn::new(toggle_label).trail_icon(toggle_icon).min_width(toggle_min_w).height(28.0).show(ui).clicked() {
                        *theme_diy_open = !*theme_diy_open;
                    }
                    ui.add_space(4.0);
                    if let Some(picked) = theme_swatch_strip(ui, cur_axes) {
                        *theme_save_due = None;
                        b.set_theme_axes(picked);
                        ui.ctx().request_repaint();
                    }
                });
            if *theme_diy_open
                && let Some(action) = theme_diy_drawer(ui, cur_axes, !show_trans_row)
            {
                match action {
                    ThemeDiyAction::Drag(next) => {
                        theme::set_axes(next);
                        *theme_save_due = Some((next, Instant::now()));
                        ui.ctx().request_repaint();
                    }
                    ThemeDiyAction::Save(next, msg) => {
                        *theme_save_due = None;
                        b.set_theme_axes(next);
                        ui.ctx().request_repaint();
                        if let Some(m) = msg {
                            theme_toast = Some(m);
                        }
                    }
                    ThemeDiyAction::CopyCode(code) => {
                        ui.ctx().copy_text(code);
                        theme_toast = Some(
                            tr("已复制主题码，粘贴到任意位置即可应用", "Theme code copied — paste anywhere to apply").into(),
                        );
                    }
                }
            }
            if show_trans_row {
                Item::new(Lead::Icon(ic::INFO), tr("透明效果未开启", "Transparency Effects Off"))
                    .desc(tr(
                        "Windows 已关闭「透明效果」，当前以纯色显示；开启后将实时切换为毛玻璃",
                        "Windows \"Transparency effects\" is off, showing a solid surface; turning it on switches to glass live",
                    ))
                    .right_width(150.0)
                    .show(ui, |ui| {
                        if Btn::new(tr("打开系统设置", "Open Settings")).show(ui).clicked() {
                            open_trans_settings = true;
                        }
                    });
            }
        });
        if let Some(msg) = theme_toast {
            self.toast(Tone::Ok, msg);
        }
        if open_trans_settings {
            self.open_transparency_settings();
        }
        if self.scroll_to_settings == Some(SettingsTarget::SelfName) {
            self.scroll_to_settings = None;
            ui.scroll_to_rect(self_resp.rect, Some(Align::Center));
        }

        if !backend::PREVIEW {
            ui.add_space(22.0);
            set_head(ui, tr("文件传输", "File transfer"), None);
            group(ui, |ui| {
                let custom = !snap.file_save_dir.is_empty();
                let path = if custom { snap.file_save_dir.as_str() } else { tr("下载 / RemoteControl", "Downloads / RemoteControl") };
                Item::new(Lead::Icon(ic::FOLDER), tr("文件默认保存位置", "Default download folder"))
                    .desc(path)
                    .first(true)
                    .right_width(200.0)
                    .show(ui, |ui| {
                        if Btn::new(tr("更改", "Change")).enabled(self.file_picker.is_none()).show(ui).clicked() {
                            self.file_picker = Some((None, card_files::start_picker(ui, true)));
                        }
                        if Btn::new(tr("恢复默认", "Reset")).look(Look::Ghost).enabled(custom).show(ui).clicked() {
                            b.act("set-file-save-dir\t");
                        }
                    });
            });
        }
        if !backend::PREVIEW { self.hotkey_settings(ui); }
        ui.add_space(22.0);
        set_head(ui, tr("网络与发现", "Network & Discovery"), None);
        let net_hi = self.settings_highlight(ui.ctx(), SettingsTarget::NetCheck);
        let (check_running, check_fixing, check_report, check_collapsed) = self.net_check.snapshot();
        let mut start_check = false;
        let mut toggle_collapse = false;
        let mut pending_action: Option<crate::doctor::FixAction> = None;
        let mut copy_report_text: Option<String> = None;
        let net_resp = group_highlighted(ui, net_hi, |ui| {
            let mut public = snap.public;
            let public_title = tr("公网辅助连接", "Public Relay Assist");
            Item::new(Lead::Icon(ic::GLOBE), public_title)
                .desc(tr(
                    "跨网直连时用于交换地址，不转发画面和数据",
                    "Exchanges addresses for cross-network P2P; never forwards video or data",
                ))
                .first(true)
                .show(ui, |ui| {
                    if switch(ui, &mut public, true, public_title).changed() {
                        b.act(&format!("set\tpublic\t{}", public as u8));
                    }
                });
            let mut lan = snap.lan;
            let lan_title = tr("局域网发现", "LAN Discovery");
            Item::new(Lead::Icon(ic::WIFI), lan_title)
                .desc(tr("允许与同一局域网的陌生设备自动互相发现", "Allow automatic mutual discovery with new devices on the same LAN"))
                .show(ui, |ui| {
                    if switch(ui, &mut lan, true, lan_title).changed() {
                        b.act(&format!("set\tlan\t{}", lan as u8));
                    }
                });
            let check_desc: String = if let Some(what) = &check_fixing {
                if is_en() {
                    format!("Applying fix: {what}…")
                } else {
                    format!("正在执行修复：{what}…")
                }
            } else if check_running {
                tr(
                    "正在检测 NAT 穿透条件、IPv6、代理/TUN、防火墙与中转…",
                    "Testing NAT hole-punching, IPv6, proxy/TUN, firewall & relays…",
                )
                .into()
            } else if let Some(rep) = check_report.as_ref().filter(|_| check_collapsed) {
                if rep.summary.is_empty() {
                    rep.headline.clone()
                } else {
                    format!("{} · {}", rep.headline, rep.summary)
                }
            } else {
                tr(
                    "检测 NAT 穿透条件、IPv6、代理/TUN 与防火墙状态，并提供修复建议",
                    "Check NAT P2P, IPv6, proxy/TUN, firewall & relays with guided fixes",
                )
                .into()
            };
            let lead = if check_running || check_fixing.is_some() {
                Lead::Spin
            } else {
                Lead::Pulse
            };
            Item::new(lead, tr("网络检测", "Network Check"))
                .desc(&check_desc)
                .right_width(210.0)
                .show(ui, |ui| {
                    if check_fixing.is_some() {
                        Btn::new(tr("修复中…", "Fixing…")).enabled(false).show(ui);
                    } else if check_running {
                        Btn::new(tr("检测中…", "Checking…")).enabled(false).show(ui);
                    } else if check_report.is_some() {
                        let lbl = if check_collapsed { tr("展开", "Expand") } else { tr("收起", "Collapse") };
                        if Btn::new(lbl).look(Look::Ghost).show(ui).clicked() {
                            toggle_collapse = true;
                        }
                        if Btn::new(tr("重新检测", "Re-test")).show(ui).clicked() {
                            start_check = true;
                        }
                    } else if Btn::new(tr("开始检测", "Run Check")).show(ui).clicked() {
                        start_check = true;
                    }
                });

            if let Some(rep) = &check_report {
                let busy = check_running || check_fixing.is_some();
                reveal(ui, Id::new("net-check-panel"), !check_collapsed, 0.0, |ui| {
                    self.net_check_panel(ui, rep, busy, &mut pending_action, &mut copy_report_text);
                });
            }
        });
        if toggle_collapse {
            self.net_check.toggle_collapsed();
        }
        if self.scroll_to_settings == Some(SettingsTarget::NetCheck) {
            self.scroll_to_settings = None;
            ui.scroll_to_rect(net_resp.rect, Some(Align::Center));
        }
        if start_check {
            self.start_net_check(ui.ctx(), snap, None, None);
        }
        if let Some(text) = copy_report_text {
            ui.ctx().copy_text(text);
            self.toast(Tone::Ok, tr("诊断报告已复制", "Diagnostic report copied"));
        }
        if let Some(act) = pending_action {
            self.handle_doctor_action(ui.ctx(), snap, act);
        }

        ui.add_space(22.0);
        self.relays(ui, snap);

        ui.add_space(22.0);
        let other = self.b.service_other();
        let missing = self.b.service_missing();
        // The Mac has no service: the lobby is the host, and these are its
        // own options (a LaunchAgent, power assertions).
        let mac = cfg!(target_os = "macos");
        let head = if mac { tr("后台运行", "Background") } else { tr("后台服务", "Background Service") };
        set_head(ui, head, None);
        group(ui, |ui| {
            if !mac {
                let installed = b.service_installed();
                let busy = b.busy();
                let (title, desc) = match (installed, snap.service) {
                    _ if b.retired() => (
                        tr("旧版大厅", "Previous lobby version"),
                        tr("请重新打开已安装的新版程序，不要从备份切换服务", "Reopen the installed app instead of using this backup"),
                    ),
                    (true, true) if missing => (
                        tr("运行中（原程序已被重命名或移动）", "Running (original executable renamed or moved)"),
                        tr("点击「切换至此版本」以更新后台服务路径", "Click \"Use This Version\" to update the background service path"),
                    ),
                    (true, true) if other => (
                        tr("运行中（程序路径不一致）", "Running (different executable path)"),
                        tr("点击「切换至此版本」以使用当前版本", "Click \"Use This Version\" to switch to this executable"),
                    ),
                    (true, true) => (
                        tr("运行中", "Running"),
                        tr("关闭窗口后仍保持在线", "Keeps this PC online after closing the window"),
                    ),
                    (true, false) if missing => (
                        tr("已安装（原程序路径无效）", "Installed (original executable not found)"),
                        tr("原程序可能已被重命名或移动，点击「切换至此版本」恢复", "The original executable may have been renamed or moved — click \"Use This Version\" to restore"),
                    ),
                    (true, false) if other => (
                        tr("已安装（未运行，程序路径不一致）", "Installed (not running, different path)"),
                        tr("点击「切换至此版本」以使用当前版本", "Click \"Use This Version\" to switch to this executable"),
                    ),
                    (true, false) => (
                        tr("已安装（未运行）", "Installed (not running)"),
                        tr("安装后支持开机自启并允许锁屏界面控制（需管理员权限）", "Enables online at boot & lock-screen control (requires admin)"),
                    ),
                    _ => (
                        tr("未安装", "Not installed"),
                        tr("安装后支持开机自启并允许锁屏界面控制（需管理员权限）", "Enables online at boot & lock-screen control (requires admin)"),
                    ),
                };
                Item::new(Lead::Icon(ic::SERVICE), title).desc(desc).first(true).right_width(280.0).show(ui, |ui| {
                    if b.retired() { return; }
                    if let Some(what) = &busy {
                        let label = if what.contains("卸载") || what.to_ascii_lowercase().contains("uninstall") {
                            tr("卸载中…", "Uninstalling…")
                        } else {
                            tr("安装中…", "Installing…")
                        };
                        Btn::new(label).busy().enabled(false).show(ui);
                    } else if !installed {
                        if Btn::new(tr("安装", "Install")).icon(ic::SHIELD).look(Look::Primary).show(ui).clicked() {
                            b.service(true);
                        }
                    } else {
                        if installed && other && Btn::new(tr("切换至此版本", "Use This Version")).icon(ic::SHIELD).look(Look::Primary).show(ui).clicked() {
                            b.service(true);
                        }
                        if Btn::new(tr("卸载", "Uninstall")).icon(ic::SHIELD).show(ui).clicked() {
                            b.service(false);
                        }
                    }
                });
            }
            let on = snap.service || mac;
            for (key, icon, title, desc, value) in [
                (
                    "boot",
                    ic::POWER,
                    if mac { tr("登录后自动上线", "Start at Login") } else { tr("开机自启", "Start with Windows") },
                    if mac {
                        tr("登录后在菜单栏后台保持在线，意外退出会自动重启", "Stays online in the menu bar after you log in; restarts if it crashes")
                    } else {
                        tr("系统启动后自动在后台保持在线", "Stay online in the background after Windows starts")
                    },
                    snap.boot,
                ),
                (
                    "lock",
                    ic::LOCK,
                    tr("允许锁屏控制", "Allow Lock Screen Control"),
                    tr("仅允许「我的设备」在锁屏状态下免确认连入", "Auto-accept connections from \"My Devices\" only"),
                    snap.lock,
                ),
                (
                    "awake",
                    ic::BOLT,
                    tr("接通电源时阻止睡眠", "Keep Awake on AC Power"),
                    if mac {
                        tr("保持在线，显示器仍按系统设置熄屏、锁屏", "Stays online; the display still sleeps and the screen still locks")
                    } else {
                        tr("保持在线，显示器仍按系统设置熄屏", "Stay online while allowing the display to turn off")
                    },
                    snap.awake,
                ),
            ] {
                let mut v = if on { value } else { false };
                let shown_desc = if on { desc } else { tr("安装后台服务后可用", "Available after installing the background service") };
                Item::new(Lead::Icon(icon), title)
                    .desc(shown_desc)
                    .first(mac && key == "boot")
                    .enabled(on)
                    .show(ui, |ui| {
                        if switch(ui, &mut v, on, title).changed() {
                            b.act(&format!("set\t{key}\t{}", v as u8));
                        }
                    });
            }
        });

        ui.add_space(22.0);
        self.vdisplays(ui, snap);

        ui.add_space(22.0);
        enum SkillAct {
            Install,
            Update,
            Uninstall,
        }
        let mut skill_act = None;
        let skill_desc = match self.skill_state {
            crate::term::SkillState::NotInstalled => tr(
                "为 Claude Code、Codex 安装远程控制 Skill，支持通过终端操作设备",
                "Install the remote-control Skill for Claude Code & Codex",
            ),
            crate::term::SkillState::Installed => tr("已安装 · 支持 Claude Code、Codex", "Installed · Claude Code & Codex"),
            crate::term::SkillState::Outdated => tr("已安装（当前程序路径或版本已变更）", "Installed (executable path or version changed)"),
        };
        if !snap.host_only {
            set_head(ui, tr("AI 集成", "AI Integration"), None);
            group(ui, |ui| {
                Item::new(Lead::Icon(ic::BOT), tr("配置 AI Skills", "Configure AI Skills"))
                    .desc(skill_desc)
                    .first(true)
                    .show(ui, |ui| match self.skill_state {
                        crate::term::SkillState::NotInstalled => {
                            if Btn::new(tr("安装", "Install")).show(ui).clicked() {
                                skill_act = Some(SkillAct::Install);
                            }
                        }
                        crate::term::SkillState::Installed => {
                            if Btn::new(tr("卸载", "Uninstall")).show(ui).clicked() {
                                skill_act = Some(SkillAct::Uninstall);
                            }
                        }
                        crate::term::SkillState::Outdated => {
                            if Btn::new(tr("卸载", "Uninstall")).show(ui).clicked() {
                                skill_act = Some(SkillAct::Uninstall);
                            }
                            if Btn::new(tr("更新", "Update")).look(Look::Primary).show(ui).clicked() {
                                skill_act = Some(SkillAct::Update);
                            }
                        }
                    });
            });
            ui.add_space(22.0);
        }
        if skill_act.is_some() && super::backend::PREVIEW {
            self.b.preview_only();
        } else if let Some(act) = skill_act {
            match act {
                SkillAct::Install => match crate::term::install_skill() {
                    Ok(where_) => {
                        let msg = if is_en() {
                            format!("Installed to {where_}; takes effect in new AI chats")
                        } else {
                            format!("已安装至 {where_}，将在新建 AI 对话中生效")
                        };
                        self.toast(Tone::Ok, msg);
                    }
                    Err(e) => {
                        let msg = if is_en() { format!("Install failed: {e:#}") } else { format!("安装失败：{e:#}") };
                        self.toast(Tone::Err, msg);
                    }
                },
                SkillAct::Update => match crate::term::install_skill() {
                    Ok(_) => self.toast(Tone::Ok, tr("已更新 AI Skills", "Updated AI Skills")),
                    Err(e) => {
                        let msg = if is_en() { format!("Update failed: {e:#}") } else { format!("更新失败：{e:#}") };
                        self.toast(Tone::Err, msg);
                    }
                },
                SkillAct::Uninstall => match crate::term::uninstall_skill() {
                    Ok(()) => self.toast(Tone::Ok, tr("已卸载 AI Skills", "Uninstalled AI Skills")),
                    Err(e) => {
                        let msg = if is_en() { format!("Uninstall failed: {e:#}") } else { format!("卸载失败：{e:#}") };
                        self.toast(Tone::Err, msg);
                    }
                },
            }
            self.skill_state = crate::term::skill_state();
        }

        if !self.host_only && snap.fleet_mode {
            let online_pcs: Vec<_> = snap.devs.iter()
                .filter(|d| d.listed && !d.phone && matches!(d.status, Status::Online { .. }))
                .collect();
            let windows: Vec<_> = online_pcs.iter().filter(|d| d.can_remote_update()).collect();
            set_head(
                ui,
                tr("远程运维与批量部署", "Fleet Management & Batch Deploy"),
                Some(tr(
                    "仅对已设本机为「我的设备」（免确认）的在线电脑生效，升级均为手动触发",
                    "Applies only to online PCs that auto-accept this computer; updates are strictly manual",
                )),
            );
            group(ui, |ui| {
                let updating = self.remote_update.upgrade().is_some();
                if !windows.is_empty() || updating {
                    let targets: Vec<_> = windows.iter()
                        .filter(|d| d.version.is_empty() || crate::update::is_newer(crate::update::APP_VERSION, &d.version))
                        .map(|d| d.id)
                        .collect();
                    let batch_desc = if is_en() {
                        format!("{} Windows PCs online, {} older/unknown version", windows.len(), targets.len())
                    } else {
                        format!("当前 {} 台 Windows 电脑在线，其中 {} 台版本较旧或未知", windows.len(), targets.len())
                    };
                    Item::new(Lead::Icon(ic::REFRESH), tr("批量远程升级", "Batch Remote Update"))
                        .desc(&batch_desc)
                        .first(true)
                        .show(ui, |ui| {
                            let label = if updating { tr("升级中…", "Updating…") } else { tr("升级旧版设备", "Update Outdated") };
                            if Btn::new(label)
                                .enabled(!updating && !targets.is_empty())
                                .show(ui)
                                .clicked()
                            {
                                self.trigger_batch_remote_update(ui.ctx(), targets);
                            }
                        });
                }
                let sync_desc = if snap.relays.is_empty() {
                    tr("同步本机公网中转开关到全部在线设备", "Sync public relay setting to all online PCs")
                } else {
                    tr("把本机自建中转列表和策略同步到全部在线设备", "Sync this PC's private relays and policy to all online PCs")
                };
                Item::new(Lead::Icon(ic::SERVER), tr("批量同步中转配置", "Sync Relay Config"))
                    .desc(sync_desc)
                    .first(windows.is_empty() && !updating)
                    .show(ui, |ui| {
                        let targets: Vec<(EndpointId, String)> =
                            online_pcs.iter().map(|d| (d.id, d.name.clone())).collect();
                        if Btn::new(tr("同步到全部在线设备", "Sync to Online PCs"))
                            .enabled(!targets.is_empty())
                            .show(ui)
                            .clicked()
                        {
                            self.sync_relays_to_all(ui.ctx(), snap, targets);
                        }
                    });
                Item::new(Lead::Icon(ic::SHIELD), tr("批量部署：仅被控模式", "Batch Deploy: Host-Only"))
                    .desc(tr("部署后的电脑隐藏主控入口，只接受远控", "Provisioned PCs hide viewer UI and only accept control"))
                    .show(ui, |ui| {
                        switch(ui, &mut self.deploy_opts.host_only, true, "deploy-host-only");
                    });
                Item::new(Lead::Icon(ic::SERVICE), tr("批量部署：安装后台服务", "Batch Deploy: Install Service"))
                    .desc(tr("自动安装系统服务，支持开机上线与锁屏/UAC 远控", "Install Windows service for boot-online, lock screen & UAC"))
                    .show(ui, |ui| {
                        switch(ui, &mut self.deploy_opts.install_service, true, "deploy-install-svc");
                    });
                if let Some(batch) = &snap.batch {
                    let rem = if batch.remaining_secs == 0 {
                        tr("已过期", "expired").to_string()
                    } else if batch.remaining_secs >= 3600 {
                        if is_en() {
                            format!("{}h left", batch.remaining_secs / 3600)
                        } else {
                            format!("剩余 {} 小时", batch.remaining_secs / 3600)
                        }
                    } else {
                        let mins = (batch.remaining_secs / 60).max(1);
                        if is_en() {
                            format!("{mins}m left")
                        } else {
                            format!("剩余 {mins} 分钟")
                        }
                    };
                    let status_desc = if is_en() {
                        format!(
                            "Enrolled {}/{} ({}){}",
                            batch.enrolled,
                            batch.max_devices,
                            rem,
                            if batch.usable { "" } else { " — inactive" }
                        )
                    } else {
                        format!(
                            "已注册 {}/{} 台（{}）{}",
                            batch.enrolled,
                            batch.max_devices,
                            rem,
                            if batch.usable { "" } else { " — 已失效" }
                        )
                    };
                    Item::new(Lead::Icon(ic::SHIELD), tr("当前批量注册码", "Active Batch Code"))
                        .desc(&status_desc)
                        .show(ui, |ui| {
                            if Btn::new(tr("撤销注册码", "Revoke")).show(ui).clicked() {
                                if super::backend::PREVIEW {
                                    self.b.preview_only();
                                } else {
                                    match self.b.request("batch-revoke") {
                                        Ok(reply) if reply.is_empty() => self.toast(Tone::Ok, tr(
                                            "已撤销批量注册码（已注册设备不受影响）", "Batch code revoked (enrolled devices kept)",
                                        )),
                                        _ => self.toast(Tone::Err, tr("撤销失败，请检查后台服务版本和连接", "Revocation failed; check the service version and connection")),
                                    }
                                }
                            }
                        });
                }
                Item::new(Lead::Icon(ic::COPY), tr("导出批量部署配置", "Export Batch Deploy Config"))
                    .desc(tr(
                        "生成含批量注册码与当前中转的 deploy.toml，放 exe 同目录双击或运行 deploy 命令即可",
                        "Generate deploy.toml with a batch enrollment code and current relays; place next to exe or run `deploy`",
                    ))
                    .show(ui, |ui| {
                        let export = Btn::new(tr("导出 deploy.toml", "Export deploy.toml")).show(ui).clicked();
                        let copy = Btn::new(tr("复制 PowerShell 命令", "Copy PowerShell")).look(Look::Primary).show(ui).clicked();
                        if !export && !copy { return; }
                        if super::backend::PREVIEW { self.b.preview_only(); return; }
                        let Ok(code) = self.b.request("batch-code-reuse") else {
                            self.toast(Tone::Err, tr("未能生成批量注册码，请检查后台服务是否在线且已更新", "Could not get a batch code; check that the service is online and up to date"));
                            return;
                        };
                        let code = code.trim();
                        if !rc_ident::batch_code::BatchCode::decode(code).is_ok_and(|c| c.controller.to_string() == snap.me) {
                            self.toast(Tone::Err, tr("未收到本机的有效批量注册码", "No valid batch code for this controller"));
                            return;
                        }
                        let cfg = self.build_deploy_config(snap, code.to_owned());
                        if export {
                            match crate::deploy::export_config(&cfg) {
                                Ok(path) => self.toast(Tone::Ok, format!("{} {}", tr("已导出至", "Saved to"), path.display())),
                                Err(e) => self.toast(Tone::Err, format!("{e:#}")),
                            }
                        } else {
                            ui.ctx().copy_text(crate::deploy::render_powershell_command(&cfg));
                            self.toast(Tone::Ok, tr("已复制；命令含有效注册码，请仅交给管理员", "Copied; this command contains a live enrollment code. Share only with administrators."));
                        }
                    });
            });
        }

        let phase = self.self_update.snapshot();
        let controlling_others = !self.b.sessions().is_empty();
        let being_controlled = snap.hosting.is_some();
        let title = format!("Remote Control v{}", crate::update::APP_VERSION);
        let desc = match &phase {
            UpdatePhase::Idle => tr("仅支持手动检查更新，不在后台自动弹窗", "Check for updates manually; never prompts in background").to_string(),
            UpdatePhase::Checking => tr("正在检查更新…", "Checking for updates…").to_string(),
            UpdatePhase::UpToDate => tr("已是最新版本", "You are on the latest version").to_string(),
            UpdatePhase::Available(m) => {
                let next = m.version.trim().trim_start_matches('v');
                let note = m.notes.lines().next().map(str::trim).unwrap_or("");
                if is_en() {
                    if note.is_empty() {
                        format!("New version v{next} available")
                    } else {
                        format!("New version v{next} available · {note}")
                    }
                } else if note.is_empty() {
                    format!("发现新版本 v{next}")
                } else {
                    format!("发现新版本 v{next} · {note}")
                }
            }
            UpdatePhase::Downloading { version, done, total } => match total.filter(|&t| t > 0) {
                Some(t) => {
                    let pct = done.saturating_mul(100) / t;
                    if is_en() {
                        format!("Downloading v{version} · {pct}% ({:.1} / {:.1} MB)", *done as f64 / 1e6, t as f64 / 1e6)
                    } else {
                        format!("正在下载 v{version} · {pct}%（{:.1} / {:.1} MB）", *done as f64 / 1e6, t as f64 / 1e6)
                    }
                }
                None => {
                    if is_en() {
                        format!("Downloading v{version} ({:.1} MB)…", *done as f64 / 1e6)
                    } else {
                        format!("正在下载 v{version}（{:.1} MB）…", *done as f64 / 1e6)
                    }
                }
            },
            UpdatePhase::ReadyToApply(..) => tr("正在应用更新并重启…", "Applying update and restarting…").to_string(),
            UpdatePhase::Error(e) => {
                if is_en() {
                    format!("Update check failed: {e}")
                } else {
                    format!("更新失败：{e}")
                }
            }
        };
        let mut open_repo = false;
        set_head_with(ui, tr("关于", "About"), None, 0.0, |ui| {
            if set_head_link(ui, "GitHub", crate::update::GITHUB_URL).clicked() {
                open_repo = true;
            }
        });
        if open_repo && let Err(e) = crate::doctor::open_shell_target(crate::update::GITHUB_URL) {
            self.toast(Tone::Warn, format!("{e:#}"));
        }
        group(ui, |ui| {
            Item::new(Lead::Icon(ic::INFO), &title).desc(&desc).first(true).show(ui, |ui| match &phase {
                UpdatePhase::Idle => {
                    if Btn::new(tr("检查更新", "Check for Updates")).show(ui).clicked() {
                        self.self_update.start_check(ui.ctx());
                    }
                }
                UpdatePhase::Checking => {
                    Btn::new(tr("检查中…", "Checking…")).enabled(false).show(ui);
                }
                UpdatePhase::UpToDate => {
                    if Btn::new(tr("重新检查", "Check Again")).show(ui).clicked() {
                        self.self_update.start_check(ui.ctx());
                    }
                }
                UpdatePhase::Available(m) => {
                    if Btn::new(tr("重新检查", "Recheck")).show(ui).clicked() {
                        self.self_update.start_check(ui.ctx());
                    }
                    if Btn::new(tr("立即更新", "Update Now")).look(Look::Primary).show(ui).clicked() {
                        if controlling_others {
                            self.toast(
                                Tone::Warn,
                                tr("当前正在远控其他设备，请先关闭远控窗口后再更新", "Close active viewer windows before updating"),
                            );
                        } else {
                            let svc = self.b.service_installed() && !self.b.service_other();
                            if being_controlled
                                && let Err(e) = crate::update::can_apply_unattended(svc)
                            {
                                self.toast(Tone::Warn, format!("{e:#}"));
                            } else {
                                if being_controlled {
                                    self.toast(
                                        Tone::Info,
                                        tr("正在下载更新，完成后将短暂断开并自动重连", "Downloading update; remote session will reconnect automatically"),
                                    );
                                }
                                self.self_update.start_download(ui.ctx(), m.clone());
                            }
                        }
                    }
                }
                UpdatePhase::Downloading { .. } | UpdatePhase::ReadyToApply(..) => {
                    Btn::new(tr("更新中…", "Updating…")).enabled(false).show(ui);
                }
                UpdatePhase::Error(_) => {
                    if Btn::new(tr("重试", "Retry")).show(ui).clicked() {
                        self.self_update.start_check(ui.ctx());
                    }
                }
            });
        });
        ui.spacing_mut().item_spacing = spacing;
    }


    /// 设置 → 自建中转: the relays this computer owns, tried top to bottom.
    /// A relay code pasted under them adds one; each can go (with 撤回).
    pub(super) fn relays(&mut self, ui: &mut egui::Ui, snap: &Snap) {
        let job = self.b.job().filter(|j| j.what.starts_with("relay-"));
        let running = job.as_ref().is_some_and(|j| j.answer.is_none());
        if let Some(j) = &job
            && let Some(answer) = &j.answer
        {
            match (j.what.as_str(), answer) {
                ("relay-claim", Ok(url)) => {
                    let host = host_of(url);
                    self.toast(Tone::Ok, if is_en() { format!("Added relay {host}") } else { format!("已添加中转 {host}") });
                    self.adding_relay = false;
                    self.relay_paste.clear();
                }
                (_, Err(e)) => {
                    self.toast(Tone::Err, e.clone());
                }
                _ => {}
            }
            self.b.clear_job();
        }
        let relays: Vec<_> = snap.relays.iter().filter(|r| !self.hidden_relay(&r.url)).cloned().collect();
        // The node probes the relays every few seconds; 重新测速 asks it to now.
        let probing = self.relay_probe_at.is_some_and(|t| t.elapsed() < Duration::from_secs(1));

        let mut manual_refresh = false;
        set_head_with(
            ui,
            tr("自建中转", "Private Relays"),
            Some(tr(
                "直连受阻时走中转；未设首选时每次连接自动选最快的",
                "Used when direct P2P fails; without a primary, each connection takes the fastest",
            )),
            if relays.is_empty() { 0.0 } else { 26.0 },
            |ui| {
                if relays.is_empty() {
                    return;
                }
                if probing {
                    // `.sh-act.spinning`: turned off while its icon turns, once in .75s.
                    let tip = tr("测速中…", "Probing…");
                    let (rect, r) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::hover());
                    r.widget_info(|| WidgetInfo::labeled(WidgetType::Button, false, tip));
                    let mut p = ui.painter().clone();
                    p.multiply_opacity(0.42);
                    let turn = (ui.input(|i| i.time) / 0.75).fract() as f32 * std::f32::consts::TAU;
                    w_glyph(&p, rect.center(), ic::REFRESH, 13.0, pal().text2, turn);
                    ui.ctx().request_repaint();
                    r.on_hover_text(tip);
                } else if icon_button(ui, ic::REFRESH, 26.0, 13.0, tr("重新测速", "Re-test latency"), false).clicked() {
                    manual_refresh = true;
                }
            },
        );
        if manual_refresh && !relays.is_empty() && !probing {
            self.relay_probe_at = Some(Instant::now());
            self.b.act("relay-probe");
        }
        let relay_hi = self.settings_highlight(ui.ctx(), SettingsTarget::Relays);
        let relay_resp = group_highlighted(ui, relay_hi, |ui| {
            for (i, r) in relays.iter().enumerate() {
                let primary = matches!(r.state.as_str(), "home" | "pdown");
                let via = host_of(&r.via);
                let (state, color): (String, _) = match r.state.as_str() {
                    "home" => (tr("首选 · 已连接", "Primary · Connected").into(), pal().green),
                    "on" => (tr("已连接", "Connected").into(), pal().green),
                    "pdown" if !r.via.is_empty() => (
                        if is_en() { format!("Primary unavailable, using {via} for now") } else { format!("首选不可用，临时走 {via}") },
                        pal().amber,
                    ),
                    "pdown" => (tr("首选不可用", "Primary unavailable").into(), pal().amber),
                    "down" => (tr("未连接", "Not connected").into(), pal().amber),
                    "fail" => (tr("连接失败", "Connection failed").into(), pal().amber),
                    _ => (tr("正在连接…", "Connecting…").into(), pal().gone),
                };
                let desc_suffix = match r.rtt_ms {
                    Some(ms) => {
                        let ms = ms.max(1);
                        let sc = if ms >= 200 { pal().amber_text } else { pal().text2 };
                        Some((format!(" · {ms} ms"), sc))
                    }
                    None if r.state == "wait" => Some((tr(" · 测速中…", " · Testing…").to_string(), pal().text2)),
                    None if matches!(r.state.as_str(), "down" | "pdown") => Some((tr(" · 超时", " · Timed out").to_string(), pal().amber_text)),
                    None => None,
                };
                let host = host_of(&r.url);
                let (mut remove, mut pick, mut unpick) = (false, false, false);
                let line = Item {
                    title_font: FontId::monospace(13.0),
                    desc: Some((&state, if color == pal().amber { pal().amber_text } else { pal().text2 })),
                    desc_suffix,
                    ..Item::new(Lead::Dot(color), &host).first(i == 0)
                };
                line.show(ui, |ui| {
                    let rem_acc = if is_en() { format!("Remove {host}") } else { format!("移除 {host}") };
                    remove = icon_button(ui, ic::DEL, 32.0, 14.0, &rem_acc, true).clicked();
                    if primary {
                        let acc = if is_en() { format!("Clear {host} as primary") } else { format!("取消首选 {host}") };
                        unpick = Btn::new(tr("取消首选", "Clear Primary"))
                            .look(Look::Ghost)
                            .name(acc)
                            .show(ui)
                            .on_hover_text(tr("不设首选：每次连接自动选最快的中转", "No primary: each connection takes the fastest relay"))
                            .clicked();
                    } else {
                        let pick_acc = if is_en() { format!("Set {host} as primary") } else { format!("设为首选 {host}") };
                        pick = Btn::new(tr("设为首选", "Set as Primary"))
                            .look(Look::Ghost)
                            .name(pick_acc)
                            .show(ui)
                            .on_hover_text(tr(
                                "走中转时固定走它；它不可用时自动换到别的中转",
                                "Relayed traffic goes through it; another relay takes over while it is down",
                            ))
                            .clicked();
                    }
                });
                if pick {
                    self.b.act(&format!("relay-use\t{}", r.url));
                    let msg = if is_en() { format!("Set {host} as primary") } else { format!("已将 {host} 设为首选") };
                    self.toast(Tone::Ok, msg);
                }
                if unpick {
                    self.b.act("relay-no-primary");
                    self.toast(Tone::Ok, tr("已取消首选：每次连接自动选最快的中转", "Primary cleared: each connection takes the fastest relay"));
                }
                if remove {
                    let msg = if is_en() { format!("Removed relay {host}") } else { format!("已移除中转 {host}") };
                    self.undoable(Undoable::Relay(r.url.clone()), msg);
                }
            }
            let first = relays.is_empty();
            let adding = self.adding_relay;
            // `.item.add-form`: slides down into place (.3s) when opened.
            reveal(ui, Id::new("relay-add-form"), adding, 0.0, |ui| {
                let c = pal();
                let w = ui.available_width();
                // padding 12, a 32px field, 5px, the 17.4px hint, 12.
                let (rect, _) = ui.allocate_exact_size(vec2(w, 78.4), Sense::hover());
                if !first {
                    ui.painter().hline(rect.x_range(), rect.top(), Stroke::new(1.0, c.sep));
                }
                let top = rect.top() + 12.0;
                glyph(ui.painter(), pos2(rect.left() + 25.0, top + 9.0), ic::SERVER, 17.0, w_accent_text());
                let inner = Rect::from_min_max(pos2(rect.left() + 48.0, top), pos2(rect.right() - 14.0, top + 32.0));
                ui.scope_builder(UiBuilder::new().max_rect(inner).layout(Layout::right_to_left(Align::Center)), |ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    let ready = !running && !self.relay_paste.trim().is_empty();
                    let add = if running {
                        Btn::new(tr("添加中…", "Adding…")).busy().enabled(false).show(ui)
                    } else {
                        Btn::new(tr("添加", "Add")).look(Look::Primary).enabled(ready).show(ui)
                    };
                    let cancel = Btn::new(tr("取消", "Cancel")).look(Look::Ghost).show(ui).clicked();
                    ui.add_space(6.0);
                    let hint = RichText::new(tr("粘贴中转码", "Paste relay code")).color(c.text3);
                    let edit = TextEdit::singleline(&mut self.relay_paste).hint_text(hint);
                    let e = set_field(ui, edit, vec2(ui.available_width(), 32.0), 12, font(14.0), !running);
                    if ui.ctx().memory(|m| m.focused().is_none()) && !running && self.relay_paste.is_empty() {
                        e.request_focus();
                    }
                    let enter = e.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let esc = e.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape));
                    if cancel || esc {
                        self.adding_relay = false;
                        self.relay_paste.clear();
                    }
                    if (add.clicked() || enter) && ready {
                        self.b.start_job(format!("relay-claim\t{}", self.relay_paste.replace(['\t', '\r', '\n'], " ")));
                    }
                });
                // The hint, with the command in the code font.
                let (before, after) = if is_en() { ("Run ", " on your relay server to get a relay code") } else { ("在自建中转服务器上运行 ", " 获取中转码") };
                let fmt = |f: FontId| TextFormat { font_id: f, color: c.text2, line_height: Some(17.4), ..Default::default() };
                let mut job = LayoutJob::default();
                job.append(before, 0.0, fmt(font(12.0)));
                job.append("rc-relay ui", 0.0, fmt(FontId::monospace(12.0)));
                job.append(after, 0.0, fmt(font(12.0)));
                let g = ui.painter().layout_job(job);
                ui.painter().galley(pos2(rect.left() + 48.0, top + 32.0 + 5.0), g, c.text2);
            });
            if !adding && set_add_row(ui, tr("添加中转服务器", "Add Private Relay"), 16.0, first, None).clicked() {
                self.adding_relay = true;
            }
        });
        if self.scroll_to_settings == Some(SettingsTarget::Relays) {
            self.scroll_to_settings = None;
            ui.scroll_to_rect(relay_resp.rect, Some(Align::Center));
        }
    }

    /// 设置 → 虚拟屏: SudoVDA driver state, active virtual displays, and local persistent display form.
    pub(super) fn vdisplays(&mut self, ui: &mut egui::Ui, snap: &Snap) {
        set_head(ui, tr("虚拟屏", "Virtual Displays"), None);
        let vd_hi = self.settings_highlight(ui.ctx(), SettingsTarget::Vdisplay);
        let vd = snap.vdriver.as_ref();
        let status = vd.map_or("not_installed", |v| v.status.as_str());
        let busy = self.b.vdisplay_busy() || status == "installing";
        let installed = status == "installed";
        let failed = status == "failed";
        let fail_err = vd.map(|v| v.error.as_str()).unwrap_or("");
        if !installed {
            self.vdisp_add_open = false;
            self.vdisp_form_init = false;
        }

        let vd_resp = group_highlighted(ui, vd_hi, |ui| {
            let c = pal();
            // The driver line: its title with a "?" that opens what it is for.
            let drv_title = tr("虚拟屏驱动", "Virtual Display Driver");
            let help_open = self.vdisp_info_open && !failed;
            let mut line = Item::new(Lead::Icon(ic::DESKTOP), drv_title).first(true).right_width(300.0);
            if !failed {
                line = line.title_info(help_open, tr("虚拟屏说明", "About virtual displays"));
            }
            let info = line.show(ui, |ui| {
                if busy {
                    Btn::new(tr("处理中…", "Working…")).busy().enabled(false).show(ui);
                } else if installed {
                    if Btn::new(tr("卸载", "Uninstall")).look(Look::Ghost).show(ui).clicked() {
                        self.b.vdisplay_driver(false, snap.service);
                    }
                    ui.label(RichText::new(tr("已安装", "Installed")).font(font(13.0)).color(c.green));
                } else if failed {
                    let mut btn = Btn::new(tr("重试", "Retry")).look(Look::Primary);
                    if !snap.service {
                        btn = btn.icon(ic::SHIELD);
                    }
                    if btn.show(ui).clicked() {
                        self.b.vdisplay_driver(true, snap.service);
                    }
                    if icon_button(ui, ic::INFO, 28.0, 14.0, tr("查看失败原因", "Show failure details"), false).clicked() {
                        self.vdisp_err_open = !self.vdisp_err_open;
                    }
                    ui.label(RichText::new(tr("安装失败", "Failed")).font(font(13.0)).color(c.danger));
                } else {
                    let mut btn = Btn::new(tr("安装", "Install")).look(Look::Primary);
                    if !snap.service {
                        btn = btn.icon(ic::SHIELD);
                    }
                    if btn.show(ui).clicked() {
                        self.b.vdisplay_driver(true, snap.service);
                    }
                }
            });
            if info.is_some_and(|r| r.clicked()) {
                self.vdisp_info_open = !self.vdisp_info_open;
            }

            // `.vd-help`: what the driver is for, on a faint band (slides down).
            reveal(ui, Id::new("vd-help"), help_open, 0.0, |ui| {
                let info_text = tr(
                    "安装后支持：\n· 未连接显示器或笔记本合盖时，仍可远程查看桌面\n· 为电脑添加虚拟屏，将其他设备用作副屏\n如无需要，可不安装",
                    "Enables:\n· Remote desktop even with no monitor or laptop lid closed\n· Extra virtual displays for phones or other PCs as side screens\nOptional if you don't need it",
                );
                let lines: Vec<&str> = info_text.lines().collect();
                let (body, last) = lines.split_at(lines.len().saturating_sub(1));
                let hide = set_band(ui, &body.join("\n"), c.text2, last.first().copied().unwrap_or(""), tr("收起", "Hide"));
                if hide {
                    self.vdisp_info_open = false;
                }
            });
            reveal(ui, Id::new("vd-err"), failed && self.vdisp_err_open, 0.0, |ui| {
                let msg = if fail_err.is_empty() {
                    tr("安装未完成，可尝试以管理员身份运行 remote-control vdisplay install", "Install did not complete; try running remote-control vdisplay install as administrator").to_string()
                } else {
                    fail_err.to_string()
                };
                if set_band(ui, &msg, c.danger, "", tr("收起", "Hide")) {
                    self.vdisp_err_open = false;
                }
            });

            if snap.vdisplay_recovery {
                ui.horizontal(|ui| {
                    if Btn::new(tr("恢复显示布局", "Restore display layout")).enabled(!busy).show(ui).clicked() {
                        self.b.vdisplay_recover(false);
                    }
                    if self.b.vdisplay_recover_failed() &&
                        Btn::new(tr("接受当前布局", "Accept current layout")).enabled(!busy).show(ui).clicked() {
                        self.b.vdisplay_recover(true);
                    }
                });
            }
            if !installed {
                return;
            }

            for d in &snap.vdisplays {
                // `.vd-tag.host / .auto / .temp`.
                let (kind_tag, tag_bg, tag_fg) = match d.kind.as_str() {
                    "persistent" => (tr("常驻", "Pinned"), w_accent_tint(), c.text),
                    "auto" => (tr("自动", "Auto"), c.green_tint, c.green),
                    _ => (tr("临时", "Temp"), rgba(0xaf82ff, 0.18), hex(0xb99bff)),
                };
                let title = if is_en() {
                    format!("Virtual {}", d.slot)
                } else {
                    format!("虚拟屏 {}", d.slot)
                };
                let src_desc = if d.kind == "persistent" {
                    tr("本机新建，手动关闭前一直保留", "Created locally; kept until closed").to_string()
                } else {
                    let who = if d.source_name.is_empty() {
                        tr("控制端", "Controller").to_string()
                    } else {
                        d.source_name.clone()
                    };
                    match (d.kind.as_str(), d.expires_in_secs) {
                        ("auto", Some(s)) => {
                            if is_en() {
                                format!("Auto-created by {who}, removing in {s}s")
                            } else {
                                format!("{who}自动创建，{s} 秒后删除")
                            }
                        }
                        ("auto", None) => {
                            if is_en() {
                                format!("Auto-created by {who}, removed on physical display or 2 min after disconnect")
                            } else {
                                format!("{who}自动创建，接上物理屏或断开 2 分钟后删除")
                            }
                        }
                        (_, Some(s)) => {
                            if is_en() {
                                format!("Created by {who}, removing in {s}s")
                            } else {
                                format!("{who}新建，{s} 秒后删除")
                            }
                        }
                        (_, None) => {
                            if is_en() {
                                format!("Created by {who}, removed 2 min after disconnect")
                            } else {
                                format!("{who}新建，断开 2 分钟后删除")
                            }
                        }
                    }
                };
                let desc = format!("{}×{} · {}Hz · {src_desc}", d.width, d.height, d.hz);
                Item::new(Lead::Icon(ic::DESKTOP), &title)
                    .sub()
                    .title_badge(kind_tag, tag_bg, tag_fg)
                    .desc(&desc)
                    .right_width(120.0)
                    .show(ui, |ui| {
                        if Btn::new(tr("关闭", "Close")).enabled(!busy).show(ui).clicked() {
                            self.b.vdisplay_close(d.id.clone());
                        }
                    });
            }

            let at_limit = snap.vdisplays.len() >= crate::vdisplay::MAX_VIRTUAL_DISPLAYS;
            let form_open = self.vdisp_add_open && !at_limit;
            if form_open && !self.vdisp_form_init {
                let (lw, lh, lhz) = vd
                    .map(|v| (v.last_width, v.last_height, v.last_hz))
                    .unwrap_or((crate::vdisplay::DEFAULT_WIDTH, crate::vdisplay::DEFAULT_HEIGHT, crate::vdisplay::DEFAULT_HZ));
                self.vdisp_w = lw.to_string();
                self.vdisp_h = lh.to_string();
                self.vdisp_hz = lhz.to_string();
                self.vdisp_form_init = true;
            }
            // `.item.vd-form` (padding 8 14 10 42), its rows `.vd-row` (padding 4 6).
            reveal(ui, Id::new("vd-form"), form_open, 0.0, |ui| {
                let top = ui.cursor().top();
                ui.painter().hline(ui.max_rect().x_range(), top, Stroke::new(1.0, c.sep));
                Frame::NONE.inner_margin(Margin { left: 48, right: 20, top: 8, bottom: 10 }).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = vec2(6.0, 0.0);
                    let parsed_w = self.vdisp_w.trim().parse::<u16>().ok();
                    let parsed_h = self.vdisp_h.trim().parse::<u16>().ok();
                    let parsed_hz = self.vdisp_hz.trim().parse::<u16>().ok();

                    set_vd_row(ui, tr("分辨率", "Size"), |ui| {
                        for &(pw, ph, label) in &[
                            (1280u16, 720u16, "1280×720"),
                            (1920, 1080, "1920×1080"),
                            (2560, 1440, "2560×1440"),
                            (2560, 1600, "2560×1600"),
                            (3840, 2160, "3840×2160"),
                        ] {
                            if set_chip(ui, label, parsed_w == Some(pw) && parsed_h == Some(ph)).clicked() {
                                self.vdisp_w = pw.to_string();
                                self.vdisp_h = ph.to_string();
                            }
                        }
                    });
                    set_vd_row(ui, "", |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        set_num(ui, &mut self.vdisp_w);
                        ui.label(RichText::new("×").size(12.0).color(c.text2));
                        set_num(ui, &mut self.vdisp_h);
                    });
                    set_vd_row(ui, tr("刷新率", "Refresh"), |ui| {
                        for &phz in &[60u16, 120, 144, 165, 240] {
                            if set_chip(ui, &phz.to_string(), parsed_hz == Some(phz)).clicked() {
                                self.vdisp_hz = phz.to_string();
                            }
                        }
                    });
                    set_vd_row(ui, "", |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        set_num(ui, &mut self.vdisp_hz);
                        ui.label(RichText::new("Hz").size(12.0).color(c.text2));
                    });

                    let spec_ok = match (parsed_w, parsed_h, parsed_hz) {
                        (Some(w), Some(h), Some(hz)) => crate::vdisplay::validate_spec(w, h, hz),
                        (Some(_), Some(_), None) => Err(anyhow::anyhow!("{}", tr("刷新率范围：60 到 240 Hz", "Refresh rate: 60 to 240 Hz"))),
                        _ => Err(anyhow::anyhow!("{}", tr("分辨率范围：1280×720 到 3840×2160（横竖都可以）", "Resolution: 1280×720 to 3840×2160 (landscape or portrait)"))),
                    };
                    // `.vd-err`: always 16px, so the form keeps its height.
                    let (err_rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 16.0), Sense::hover());
                    if let Err(err) = &spec_ok {
                        ui.painter().text(err_rect.left_center() + vec2(58.0, 0.0), Align2::LEFT_CENTER, format!("{err}"), font(11.5), c.danger);
                    }

                    // `.vd-btns` (padding 10 6 2): the note on the left, 取消 and 创建.
                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.add_space(-6.0);
                        ui.label(RichText::new(tr("手动关闭前一直保留，重启后自动恢复", "Kept until closed; auto-restored on reboot")).size(11.5).color(c.text2));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            if Btn::new(tr("创建", "Create")).look(Look::Primary).height(30.0).enabled(!busy && spec_ok.is_ok()).show(ui).clicked()
                                && let Ok((w, h, hz)) = spec_ok
                            {
                                self.b.vdisplay_add(w, h, hz);
                                self.vdisp_add_open = false;
                                self.vdisp_form_init = false;
                            }
                            if Btn::new(tr("取消", "Cancel")).look(Look::Ghost).height(30.0).show(ui).clicked() {
                                self.vdisp_add_open = false;
                                self.vdisp_form_init = false;
                            }
                        });
                    });
                    ui.add_space(2.0);
                });
            });
            if !form_open {
                let note = at_limit.then(|| tr("最多 4 块虚拟屏", "Max 4 virtual displays"));
                if set_add_row(ui, tr("新建虚拟屏", "New virtual display"), 48.0, false, note).clicked() {
                    self.vdisp_add_open = true;
                    self.vdisp_form_init = false;
                }
            }
        });
        if self.scroll_to_settings == Some(SettingsTarget::Vdisplay) {
            self.scroll_to_settings = None;
            ui.scroll_to_rect(vd_resp.rect, Some(Align::Center));
        }
    }

}
