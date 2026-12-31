// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! The native settings page for Google Drive. Only user actions cross the
//! process boundary. Rendering and account labels use the last local snapshot.
use std::borrow::Cow;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use arke_core::format::format_size;
use gpui::{
    AnyElement, App, ClickEvent, Context, Entity, Focusable as _, Task, Window, div, prelude::*,
};
use serde_json::{Value, json};

use super::registry::PageId;
use super::rows::{adaptive_row as card, choice_with, needs};
use super::{Page, SettingsPanel};
use crate::adp;
use crate::assets::Icon;
use crate::shell::{PickRequest, Shell, WindowRef};
use crate::text_input::TextInput;
use crate::theme;

mod accounts;
mod applications;
pub(super) use applications::{applications, supports_applications};
mod bandwidth;
mod navigation;
pub(super) use bandwidth::{background, download_limit, upload_limit};
pub(super) use navigation::anchored;
mod controls;
mod storage;
pub(super) use accounts::{add, alias, members, remove, reserve};
use controls::{button, field, line, select, setting, stack, sub_row, toggle};
pub(super) use storage::{
    cache_limit, cache_path, cleanup, grant, grants, placement, usage, write_mode,
};

const GIB: u64 = 1 << 30;
type Label = Cow<'static, str>;
type Cx<'a> = Context<'a, SettingsPanel>;

pub(super) struct State {
    anchors: std::rc::Rc<navigation::Anchors>,
    speed: bandwidth::Fields,
    apps: applications::Fields,
    status: Value,
    stats: Value,
    busy: bool,
    message: String,
    error: bool,
    watch: Option<Task<()>>,
    remount: Option<(Value, Value)>,
    remove: Option<Value>,
    login: Option<String>,
    current: String,
    successor: String,
    unit: &'static str,
    level: bool,
    grant_index: usize,
    name: Entity<TextInput>,
    alias: Entity<TextInput>,
    reserve: Entity<TextInput>,
    path: Entity<TextInput>,
    limit: Entity<TextInput>,
    sid: Entity<TextInput>,
}

fn value<'a>(record: &'a Value, key: &str) -> &'a str {
    record[key].as_str().unwrap_or_default()
}
fn slice<'a>(record: &'a Value, key: &str) -> &'a [Value] {
    record[key].as_array().map_or(&[], Vec::as_slice)
}
fn size(record: &Value, key: &str) -> String {
    format_size(record[key].as_u64().unwrap_or(0))
}
fn put(input: &Entity<TextInput>, text: String, cx: &mut App) {
    input.update(cx, |i, cx| i.set_text(text, cx));
}

impl State {
    pub(super) fn new(cx: &mut Cx<'_>) -> Self {
        let speed = bandwidth::Fields::new(cx);
        let apps = applications::Fields::new(cx);
        let mut field =
            |placeholder: String| cx.new(|cx| TextInput::new(placeholder, cx).key_stop());
        Self {
            anchors: std::rc::Rc::default(),
            speed,
            apps,
            status: Value::Null,
            stats: Value::Null,
            busy: false,
            message: String::new(),
            error: false,
            watch: None,
            remount: None,
            remove: None,
            login: None,
            current: String::new(),
            successor: String::new(),
            unit: "auto",
            level: false,
            grant_index: 0,
            name: field("Google Drive".into()),
            alias: field(t!("adp.alias").into_owned()),
            reserve: field("0".into()),
            path: field(t!("adp.parent_path").into_owned()),
            limit: field("GiB".into()),
            sid: field(t!("adp.sid").into_owned()),
        }
    }
    fn cfg(&self) -> &Value {
        &self.status["settings"]
    }
    fn available(&self) -> bool {
        !self.busy && !self.cfg().is_null()
    }
    fn accounts(&self) -> &[Value] {
        slice(&self.status, "accounts")
    }
    fn member(&self) -> Option<&Value> {
        self.accounts().iter().find(|a| a["alias"] == self.current)
    }
    fn select(&mut self, alias: String, cx: &mut App) {
        self.current = alias;
        self.remove = None;
        self.login = None;
        self.successor = self
            .accounts()
            .iter()
            .find(|a| a["alias"] != self.current)
            .map_or_default(|a| value(a, "alias").to_owned());
        let Some(account) = self.member() else {
            return;
        };
        put(&self.alias, value(account, "display_alias").into(), cx);
        let (unit, amount) = if let Some(n) = account["reserve_bytes"].as_u64() {
            ("gib", n / GIB)
        } else if let Some(n) = account["reserve_percent"].as_u64() {
            ("percent", n)
        } else {
            ("auto", 0)
        };
        self.unit = unit;
        put(&self.reserve, amount.to_string(), cx);
    }
    fn reset_inputs(&mut self, cx: &mut App) {
        self.speed.refresh(&self.status, cx);
        put(&self.name, value(self.cfg(), "volume_name").into(), cx);
        put(
            &self.limit,
            (self.cfg()["cache_max"].as_u64().unwrap_or_default() / GIB).to_string(),
            cx,
        );
        put(&self.path, String::new(), cx);
        self.grant_index = self
            .grant_index
            .min(slice(self.cfg(), "access").len().saturating_sub(1));
        let selected = self
            .member()
            .or_else(|| self.accounts().first())
            .map_or_default(|a| value(a, "alias").to_owned());
        self.select(selected, cx);
    }
}

enum Action {
    Load,
    Rpc(&'static str, Value),
    Cli(Vec<String>),
    Import(Arc<dyn Shell>, Option<WindowRef>),
    Preview(Value),
}

fn perform(action: Action) -> io::Result<Value> {
    let timeout = Duration::from_hours(24);
    match action {
        Action::Load => Ok(Value::Null),
        Action::Cli(args) => adp::cli(&args.iter().map(String::as_str).collect::<Vec<_>>()),
        Action::Rpc(method, params) => adp::manage(method, &params, timeout),
        Action::Preview(params) => {
            let plan = adp::manage("settings.preview", &params, adp::QUICK)?;
            if plan["remount"] == true || !slice(&plan, "mappings").is_empty() {
                return Ok(json!({"confirm":params,"plan":plan}));
            }
            adp::manage("settings.apply", &params, timeout)
        }
        Action::Import(shell, owner) => {
            let request = PickRequest {
                folders: false,
                title: t!("adp.picker").into_owned(),
                filter_name: "Google OAuth".into(),
                patterns: "*.json".into(),
                folder: None,
            };
            let Some(path) = shell.pick_file(&request, owner).map_err(io::Error::other)? else {
                return Ok(Value::Null);
            };
            adp::cli(&["client", "import", &path.to_string_lossy()])
        }
    }
}

impl SettingsPanel {
    pub(super) fn watch_cloud(&mut self, cx: &mut Cx<'_>) {
        // GPUI fixtures never connect to the user’s installed service.
        if cfg!(test) || self.category != PageId::Cloud.ix() {
            self.drive.watch = None;
            return;
        }
        self.request_drive(Action::Load, cx);
        self.drive.watch = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(5)).await;
                let snapshot = cx
                    .background_executor()
                    .spawn(async { adp::manage("pool.status", &Value::Null, adp::QUICK) })
                    .await;
                if this
                    .update(cx, |panel, cx| {
                        let d = &mut panel.drive;
                        if let Ok(data) = snapshot {
                            if d.busy {
                                d.status["evacuate"] = data["evacuate"].clone();
                            } else {
                                panel.apply_drive_snapshot(data, cx);
                                return;
                            }
                        } else if !d.busy {
                            d.status = Value::Null;
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    fn fail_drive(&mut self, msg: impl ToString, cx: &mut Cx<'_>) {
        self.drive.error = true;
        self.drive.message = msg.to_string();
        cx.notify();
    }

    fn patch_drive(&mut self, patch: Value, cx: &mut Cx<'_>) {
        let cfg = self.drive.cfg();
        let params = json!({"pool":cfg["pool"],"revision":cfg["revision"],"patch":patch});
        self.request_drive(Action::Preview(params), cx);
    }

    fn request_drive(&mut self, action: Action, cx: &mut Cx<'_>) {
        if self.drive.busy {
            return;
        }
        let load = matches!(action, Action::Load);
        let removing = matches!(action, Action::Rpc("account.removePlan", _));
        self.drive.busy = true;
        self.drive.message.clear();
        self.drive.error = false;
        self.drive.remount = None;
        self.drive.remove = None;
        self.drive.login = None;
        let (tx, rx) = flume::bounded(1);
        crate::explorer::spawn_thread("drive-settings", move || {
            let outcome = perform(action);
            let status = adp::manage("pool.status", &Value::Null, adp::QUICK);
            let cache_info = status
                .as_ref()
                .ok()
                .map(|_| adp::manage("cache.stats", &Value::Null, Duration::from_secs(30)));
            let _ = tx.send((outcome, status, cache_info));
        });
        cx.spawn(async move |this, cx| {
            let result = rx.recv_async().await;
            let _ = this.update(cx, |panel, cx| {
                let d = &mut panel.drive;
                d.busy = false;
                let Ok((outcome, status, cache_info)) = result else {
                    panel.fail_drive(t!("adp.unreachable"), cx);
                    return;
                };
                let bindings_changed = status
                    .as_ref()
                    .is_ok_and(|v| v["bindings"] != d.status["bindings"]);
                if let Ok(data) = status.as_ref() {
                    d.status = data.clone();
                } else {
                    d.status = Value::Null;
                }
                if let Some(Ok(data)) = cache_info.as_ref() {
                    d.stats = data.clone();
                }
                match outcome {
                    Err(e) => {
                        panel.fail_drive(e, cx);
                        return;
                    }
                    Ok(reply) if !reply["confirm"].is_null() => {
                        d.remount = Some((reply["confirm"].clone(), reply["plan"].clone()));
                        d.jump("cloud-status");
                    }
                    Ok(reply) if removing => d.remove = Some(reply),
                    Ok(reply) => {
                        if let Err(e) = status {
                            panel.fail_drive(e, cx);
                            return;
                        }
                        if !load && !reply.is_null() {
                            d.message = t!("adp.done").into_owned();
                        }
                        d.reset_inputs(cx);
                        crate::workspace::reload_places_everywhere(cx);
                    }
                }
                if bindings_changed {
                    panel.reload_applications(cx);
                }
                if let Some(Err(e)) = cache_info {
                    panel.fail_drive(e, cx);
                    return;
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

fn confirmation(params: &Value, plan: &Value, status: &Value, cx: &Cx<'_>) -> AnyElement {
    let next = &plan["settings"];
    let mut params = params.clone();
    let stop = plan["unmount"] == true;
    let ids = slice(plan, "mappings");
    let mut info = format!(
        "{} ({}:)",
        value(next, "volume_name"),
        value(next, "letter")
    );
    if !stop {
        use std::fmt::Write as _;
        let _ = write!(info, "  ·  {} {}", t!("adp.handles"), plan["open"]);
    }
    let blocked = !ids.is_empty() && next["mount_type"] != "disk";
    if !ids.is_empty() {
        params["mappings"] = json!(ids);
        info.push('\n');
        info.push_str(&if blocked {
            t!("adp.app_unmap_first")
        } else {
            t!("adp.app_disconnect")
        });
        for binding in slice(status, "bindings")
            .iter()
            .filter(|b| ids.contains(&b["id"]))
        {
            info.push('\n');
            info.push_str(value(binding, "cloud"));
        }
    }
    let method = if stop { "mount.stop" } else { "settings.apply" };
    card(
        Icon::Refresh,
        if stop {
            t!("adp.unmount")
        } else {
            t!("adp.remount")
        },
        Some(info.into()),
        line([
            button("pool-cancel", t!("confirm.cancel"), cx, |this, _, cx| {
                this.drive.remount = None;
                this.drive.reset_inputs(cx);
                cx.notify();
            }),
            needs(
                !blocked && (stop || plan["open"] == 0),
                button("pool-confirm", t!("adp.apply"), cx, move |this, _, cx| {
                    this.request_drive(Action::Rpc(method, params.clone()), cx);
                }),
            ),
        ]),
    )
}

fn service_info(status: &Value, mounted: bool) -> String {
    let svc = if status["service"] == true {
        t!("adp.service")
    } else {
        t!("adp.portable")
    };
    let badge = if status["online"] == true {
        t!("adp.connected")
    } else {
        t!("adp.off")
    };
    if status.is_null() {
        t!("adp.unreachable").into_owned()
    } else {
        format!(
            "{svc}  ·  {badge}  ·  {}  ·  {} {}  ·  {} {}",
            if mounted {
                value(status, "volume").to_owned()
            } else {
                t!("adp.unmounted").into_owned()
            },
            t!("adp.pending"),
            status["pending"],
            t!("adp.conflicts"),
            status["conflicts"]
        )
    }
}

pub(super) fn status(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    let d = &p.panel.drive;
    let status = &d.status;
    let mounted = status["mounted"] == true;
    let info = service_info(status, mounted);
    let mount = if mounted {
        t!("adp.unmount")
    } else {
        t!("adp.mount")
    };
    let actions = line([
        button("pool-refresh", t!("adp.refresh"), cx, |this, _, cx| {
            this.request_drive(Action::Load, cx);
        }),
        button("pool-mount", mount, cx, move |this, _, cx| {
            if mounted {
                let mut ids = slice(&this.drive.status, "bindings")
                    .iter()
                    .filter(|b| b["mode"] == "mapping")
                    .map(|b| value(b, "id"))
                    .collect::<Vec<_>>();
                if !ids.is_empty() {
                    ids.sort_unstable();
                    this.drive.remount = Some((
                        json!({"pool":this.drive.cfg()["pool"]}),
                        json!({"unmount":true,"settings":this.drive.cfg(),"mappings":ids}),
                    ));
                    cx.notify();
                    return;
                }
            }
            let action = if this.drive.status.is_null() {
                Action::Cli(vec!["mount".into()])
            } else {
                Action::Rpc(
                    if mounted { "mount.stop" } else { "mount.start" },
                    json!({"pool":this.drive.cfg()["pool"]}),
                )
            };
            this.request_drive(action, cx);
        }),
    ]);
    let mut rows = vec![card(
        Icon::Cloud,
        t!("adp.status"),
        Some(info.into()),
        needs(!d.busy, actions),
    )];
    if let Some((params, plan)) = &d.remount {
        rows.push(confirmation(params, plan, status, cx));
    }
    if !status.is_null() {
        rows.push(card(
            Icon::CloudSyncing,
            t!("adp.transfers"),
            Some(
                format!(
                    "{} {}  ·  {} {}",
                    t!("adp.free"),
                    size(status, "available"),
                    t!("adp.largest"),
                    size(status, "largest")
                )
                .into(),
            ),
            button("pool-queue", t!("adp.center"), cx, |_, _, cx| {
                cx.emit(super::SettingsEvent::CloudCenter);
            }),
        ));
    }
    let notice = if d.busy {
        t!("adp.working").into_owned()
    } else if !d.message.is_empty() {
        d.message.clone()
    } else {
        value(status, "mount_error").to_owned()
    };
    if !notice.is_empty() {
        rows.push(
            div()
                .px(theme::s_16())
                .pb(theme::s_8())
                .text_size(theme::fs_12())
                .text_color(if d.error || !value(status, "mount_error").is_empty() {
                    theme::danger()
                } else {
                    theme::text_muted()
                })
                .child(notice)
                .into_any_element(),
        );
    }
    stack(rows)
}

pub(super) fn volume_name(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    let d = &p.panel.drive;
    card(
        Icon::Drive,
        t!("adp.volume_name"),
        None,
        needs(
            d.available(),
            line([
                field(&d.name, p, cx),
                button("pool-name-apply", t!("adp.apply"), cx, |this, _, cx| {
                    let patch = json!({"volume_name":this.drive.name.read(cx).text().trim()});
                    this.patch_drive(patch, cx);
                }),
            ]),
        ),
    )
}

pub(super) fn letter(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    let d = &p.panel.drive;
    let choices: Vec<_> = ('D'..='Z')
        .map(|c| (c, Label::Owned(format!("{c}:"))))
        .collect();
    let current = value(d.cfg(), "letter").chars().next().unwrap_or('G');
    card(
        Icon::Drive,
        t!("adp.letter"),
        None,
        needs(
            d.available(),
            select("pool-letter", &choices, current, p, cx, |v, this, cx| {
                this.patch_drive(json!({"letter":v}), cx);
            }),
        ),
    )
}
pub(super) fn mount_type(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    card(
        Icon::WindowStart,
        t!("adp.mount_type"),
        None,
        setting(
            "mount_type",
            &[("disk", t!("adp.disk")), ("network", t!("adp.network"))],
            p,
            cx,
        ),
    )
}
pub(super) fn icon(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    card(
        Icon::Image,
        t!("adp.icon"),
        None,
        setting(
            "icon",
            &[
                ("cloud", t!("adp.page")),
                ("drive", t!("adp.hard_disk")),
                ("system", t!("adp.system")),
            ],
            p,
            cx,
        ),
    )
}
pub(super) fn auto_mount(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    card(
        Icon::Power,
        t!("adp.auto_mount"),
        Some(t!("adp.auto_detail")),
        needs(
            p.panel.drive.status["service"] == true,
            toggle("auto_mount", p, cx),
        ),
    )
}
pub(super) fn show_accounts(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    card(
        Icon::Sidebar,
        t!("adp.show_accounts"),
        Some(t!("adp.views")),
        toggle("show_accounts", p, cx),
    )
}
pub(super) fn starred(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    card(
        Icon::Pin,
        t!("adp.starred"),
        None,
        toggle("show_starred", p, cx),
    )
}
pub(super) fn recent(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    card(
        Icon::History,
        t!("adp.recent"),
        None,
        toggle("show_recent", p, cx),
    )
}
pub(super) fn pinned(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    card(
        Icon::CloudPinned,
        t!("adp.pinned"),
        None,
        toggle("show_offline", p, cx),
    )
}
pub(super) fn transfers(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    card(
        Icon::CloudSyncing,
        t!("adp.transfers"),
        None,
        toggle("show_transfers", p, cx),
    )
}
pub(super) fn trash(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    card(
        Icon::Trash,
        t!("adp.trash"),
        None,
        toggle("show_trash", p, cx),
    )
}
impl SettingsPanel {
    #[cfg(all(test, windows))]
    pub(crate) fn set_drive_loading_for_test(&mut self, loading: bool) {
        self.drive.busy = loading;
    }
    pub(crate) fn apply_drive_snapshot(&mut self, data: Value, cx: &mut Cx<'_>) {
        let changed = self.drive.cfg()["revision"] != data["settings"]["revision"]
            || self.drive.status["pool"] != data["pool"];
        let bindings_changed = self.drive.status["bindings"] != data["bindings"];
        self.drive.status = data;
        if bindings_changed {
            self.reload_applications(cx);
        }
        self.drive.speed.refresh(&self.drive.status, cx);
        if changed {
            self.drive.remount = None;
            self.drive.reset_inputs(cx);
            crate::workspace::reload_places_everywhere(cx);
        }
        cx.notify();
    }
}
