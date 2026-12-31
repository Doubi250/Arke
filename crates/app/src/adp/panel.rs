// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! The cloud page inside an Arke workspace. File operations keep their original
//! broker and object-level permission checks.
mod content;
mod controller;
mod dashboard;
mod duplicates;
#[cfg(windows)]
mod holders;
mod queue;
mod shortcuts;
mod usage;
mod work;
use controller::Route;
pub(crate) use controller::{CenterEvent, Memory, Panel};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::components::{Button, ButtonVariant, Card};
use arke_core::format::format_size;
use gpui::{AnyElement, ClickEvent, Context, Window, div, prelude::*, relative};
use serde_json::{Value, json};

use super::{QUICK, call, manage};
use crate::theme::{self, UiFont as _};

const ATTRIBUTION: &str = "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos";
const WINFSP: &str = "https://github.com/winfsp/winfsp";

fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
}
pub(crate) fn state_name(key: &str) -> String {
    match key {
        "ready" => t!("adp.ready"),
        "limited" => t!("adp.limited"),
        "full" => t!("adp.full"),
        "low" => t!("adp.low"),
        "paused" => t!("adp.paused"),
        "offline" => t!("adp.off"),
        "auth" => t!("adp.auth_needed"),
        "clean" => t!("adp.clean"),
        "uploading" => t!("adp.uploading"),
        "blocked" => t!("adp.blocked"),
        "readonly" => t!("adp.readonly"),
        "draining" => t!("adp.drain"),
        "conflict" => t!("adp.conflicts"),
        "dirty" | "rename" | "mkdir" | "import" => t!("adp.pending"),
        "migrate" => t!("adp.migrate"),
        "restore" => t!("adp.restore"),
        "retry" => t!("adp.waiting"),
        "queued" => t!("adp.queued"),
        "done" => t!("adp.done"),
        "running" => t!("adp.in_progress"),
        "failed" => t!("adp.failed"),
        "trashed" => t!("adp.trashed"),
        "delete" => t!("adp.deleting"),
        _ => return key.to_owned(),
    }
    .into_owned()
}
fn bytes(v: &Value, k: &str) -> String {
    format_size(v[k].as_u64().unwrap_or(0))
}
fn google_url(s: &str) -> bool {
    [
        "https://drive.google.com/",
        "https://docs.google.com/",
        "https://sheets.google.com/",
        "https://slides.google.com/",
    ]
    .iter()
    .any(|prefix| s.starts_with(prefix))
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum View {
    #[default]
    Files,
    Transfers,
    Issues,
    Trash,
    Snapshots,
    Versions,
}
impl View {
    fn name(self) -> String {
        match self {
            Self::Files => t!("adp.home").into_owned(),
            Self::Issues => t!("adp.issues").into_owned(),
            Self::Transfers => t!("adp.transfers").into_owned(),
            Self::Trash => t!("adp.trash").into_owned(),
            Self::Snapshots => t!("adp.snapshots").into_owned(),
            Self::Versions => t!("adp.versions").into_owned(),
        }
    }
    fn method(self) -> Option<&'static str> {
        match self {
            Self::Files | Self::Issues => None,
            Self::Transfers => Some("transfer.list"),
            Self::Trash => Some("trash.list"),
            Self::Snapshots => Some("snapshot.list"),
            Self::Versions => Some("file.revisions"),
        }
    }
}

#[derive(Clone)]
enum Action {
    Load,
    Quota(String),
    Report(duplicates::Command),
    FolderUsage,
    Content(content::Command),
    Shortcut(shortcuts::Command),
    #[cfg(windows)]
    Holders,
    Tab(View),
    Go(Route),
    Rpc(&'static str, Value),
    Save(&'static str, Value, String),
    Copy(String),
    Open(String),
}

fn perform(action: Action) -> io::Result<String> {
    match action {
        Action::Load
        | Action::Content(_)
        | Action::Shortcut(_)
        | Action::FolderUsage
        | Action::Report(_)
        | Action::Quota(_)
        | Action::Tab(_)
        | Action::Go(_) => {
            return Ok(String::new());
        }
        Action::Rpc(method, args) => {
            let reply = if matches!(method, "pin.enqueue" | "transfer.retryItems") {
                let reply = super::batch_call(method, &args)?;
                return Ok(format!(
                    "{} {}  ·  {} {}",
                    t!("adp.accepted"),
                    reply["accepted"],
                    t!("adp.skipped"),
                    reply["skipped"]
                ));
            } else if matches!(
                method,
                "transfer.control" | "transfer.seen" | "pool.online" | "pool.refresh"
            ) {
                manage(method, &args, Duration::from_secs(60))?
            } else {
                call(method, &args, Duration::from_hours(24))?
            };
            if method == "snapshot.diff" {
                let added = reply["added_or_changed"].as_array().map_or(0, Vec::len);
                let removed = reply["removed"].as_array().map_or(0, Vec::len);
                let sample = ["added_or_changed", "removed"]
                    .into_iter()
                    .flat_map(|k| reply[k].as_array().into_iter().flatten())
                    .filter_map(Value::as_str)
                    .take(4)
                    .collect::<Vec<_>>()
                    .join(" · ");
                return Ok(format!(
                    "{}  +/Δ {added}   − {removed}    {sample}",
                    t!("adp.compare")
                ));
            }
            if method == "snapshot.restore"
                && let Some(output) = args["to"].as_str()
            {
                return Ok(output.into());
            }
            if let Some(path) = reply["retained_local_copy"]
                .as_str()
                .or_else(|| reply["path"].as_str())
            {
                return Ok(path.to_owned());
            }
        }
        #[cfg(windows)]
        Action::Holders => return Err(io::ErrorKind::InvalidInput.into()),
        Action::Copy(_) | Action::Open(_) | Action::Save(..) => {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    Ok(t!("adp.done").into_owned())
}

impl Panel {
    fn save_to(
        &mut self,
        method: &'static str,
        mut args: Value,
        suggested: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let root = if matches!(method, "file.import" | "file.copy") {
            Some(PathBuf::from(text(&self.data.usage, "volume")))
        } else {
            std::env::var_os("USERPROFILE").map(PathBuf::from)
        };
        let Some(root) = root else {
            return;
        };
        let choose = cx.prompt_for_new_path(&root, Some(suggested));
        self.busy = true;
        cx.spawn_in(window, async move |this, cx| {
            let selected = choose.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match selected {
                    Ok(Ok(Some(path))) => {
                        let key = if method == "file.import" {
                            "path"
                        } else {
                            "to"
                        };
                        args[key] = json!(path);
                        this.act(Action::Rpc(method, args), window, cx);
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(err)) => {
                        this.notice = err.to_string();
                        this.failed = true;
                    }
                    Err(err) => {
                        this.notice = err.to_string();
                        this.failed = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

fn button(id: String, title: impl Into<String>, action: Action, cx: &Context<Panel>) -> AnyElement {
    Button::new(gpui::SharedString::from(id.clone()), title.into())
        .selector(id)
        .key_stop()
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            this.act(action.clone(), window, cx);
        }))
        .into_any_element()
}
fn card(content: gpui::Div) -> gpui::Div {
    div().child(Card::new().child(content.flex().flex_col().gap(theme::s_8()).p(theme::s_12())))
}
fn row() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(theme::s_8())
}
fn hint(s: impl Into<String>) -> gpui::Div {
    div()
        .text_color(theme::text_muted())
        .text_size(theme::fs_13())
        .child(s.into())
}
fn heading(s: impl Into<String>) -> gpui::Div {
    div()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_size(theme::fs_15())
        .child(s.into())
}

impl Panel {
    fn file_actions(path: &Path, v: &Value, cx: &Context<Self>) -> gpui::Div {
        let mut buttons = row();
        let link = text(v, "link");
        if google_url(link) {
            buttons = buttons
                .child(button(
                    "view".into(),
                    t!("adp.web").into_owned(),
                    Action::Open(link.into()),
                    cx,
                ))
                .child(button(
                    "copy".into(),
                    t!("adp.link").into_owned(),
                    Action::Copy(link.into()),
                    cx,
                ));
        }
        let pinned = v["pinned"] == true;
        let doc = text(v, "mime").starts_with("application/vnd.google-apps.") && v["dir"] != true;
        if doc {
            let name = path.file_stem().unwrap_or_default().to_string_lossy();
            let office = match text(v, "mime") {
                "application/vnd.google-apps.document" => Some("docx"),
                "application/vnd.google-apps.spreadsheet" => Some("xlsx"),
                "application/vnd.google-apps.presentation" => Some("pptx"),
                _ => None,
            };
            if let Some(format) = office {
                for ext in [format, "pdf"] {
                    buttons = buttons.child(button(
                        format!("doc-{ext}"),
                        format!("{} {}", t!("adp.export"), ext.to_ascii_uppercase()),
                        Action::Save(
                            "file.export",
                            json!({"path":path,"format":ext}),
                            format!("{name}.{ext}"),
                        ),
                        cx,
                    ));
                }
            }
        } else {
            buttons = buttons
                .child(button(
                    "pin".into(),
                    if pinned {
                        t!("adp.unpin").into_owned()
                    } else {
                        t!("adp.pin").into_owned()
                    },
                    Action::Rpc("file.pin", json!({"path":path,"enabled":!pinned})),
                    cx,
                ))
                .child(button(
                    "free".into(),
                    t!("adp.release").into_owned(),
                    Action::Rpc("file.release", json!({"path":path})),
                    cx,
                ));
        }
        if !doc && v["dir"] != true && !text(v, "remote").is_empty() {
            buttons = buttons.child(button(
                "versions".into(),
                t!("adp.versions").into_owned(),
                Action::Tab(View::Versions),
                cx,
            ));
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            buttons = buttons.child(button(
                "download".into(),
                t!("adp.download").into_owned(),
                Action::Save("file.download", json!({"path":path}), name.clone()),
                cx,
            ));
            if v["readonly"] == true {
                buttons = buttons.child(button(
                    "import-copy".into(),
                    t!("adp.import_copy").into_owned(),
                    Action::Save("file.copy", json!({"path":path}), name),
                    cx,
                ));
            }
        }
        if matches!(
            text(v, "state"),
            "dirty" | "rename" | "import" | "migrate" | "mkdir"
        ) {
            buttons = buttons.child(button(
                "now".into(),
                t!("adp.upload").into_owned(),
                Action::Rpc("file.sync", json!({"path":path})),
                cx,
            ));
        }
        buttons
    }
    fn snapshot_actions(
        &self,
        mut tools: gpui::Div,
        index: usize,
        item: &Value,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let id = text(item, "id");

        let folder = Path::new(text(item, "path")).parent();
        if let Some(previous) = self
            .data
            .items
            .iter()
            .skip(index + 1)
            .find(|v| Path::new(text(v, "path")).parent() == folder)
        {
            tools = tools.child(button(
                format!("diff-{id}"),
                t!("adp.compare").into_owned(),
                Action::Rpc("snapshot.diff", json!({"left":previous["id"],"right":id})),
                cx,
            ));
        }
        tools = tools
            .child(button(
                format!("restore-{id}"),
                t!("adp.restore_new").into_owned(),
                Action::Save(
                    "snapshot.restore",
                    json!({"id":id}),
                    format!("Restored-{id}"),
                ),
                cx,
            ))
            .child(button(
                format!("export-{id}"),
                t!("adp.delivery").into_owned(),
                Action::Save(
                    "snapshot.export",
                    json!({"id":id}),
                    format!("Delivery-{id}.zip"),
                ),
                cx,
            ));
        tools = tools.child(button(
            format!("snap-{id}"),
            t!("adp.snapshot_id").into_owned(),
            Action::Copy(id.to_owned()),
            cx,
        ));

        tools
    }
    fn selected(&self, cx: &Context<Self>) -> Option<gpui::Div> {
        let path = self.pos.path.as_ref()?;
        let volume = self.data.usage["volume"].as_str()?;
        if super::drive(Path::new(volume)) != super::drive(path) {
            if self.data.local_file {
                let name = path.file_name()?.to_string_lossy().into_owned();
                return Some(card(
                    div()
                        .child(heading(path.display().to_string()))
                        .child(row().child(button(
                            "upload-file".into(),
                            t!("adp.import_copy").into_owned(),
                            Action::Save("file.import", json!({"source":path}), name),
                            cx,
                        ))),
                ));
            }
            return Some(card(
                div()
                    .child(heading(path.display().to_string()))
                    .child(hint(t!("adp.snapshot_note").into_owned()))
                    .child(row().child(button(
                        "snapshot".into(),
                        t!("adp.snapshot_create").into_owned(),
                        Action::Rpc("snapshot.create", json!({"source":path})),
                        cx,
                    ))),
            ));
        }
        let v = self.data.selected.as_ref()?;
        let buttons = self.link_actions(Self::file_actions(path, v, cx), v, cx);
        #[cfg(windows)]
        let buttons = buttons.when(
            path.parent().is_some() && self.data.usage["capabilities"]["local_holders_v1"] == 1,
            |b| {
                b.child(button(
                    "holders".into(),
                    if self.holders_active() {
                        t!("adp.recheck")
                    } else {
                        t!("adp.holders")
                    }
                    .into_owned(),
                    Action::Holders,
                    cx,
                ))
            },
        );
        let readonly = if v["readonly"] == true {
            t!("adp.readonly_suffix").into_owned()
        } else {
            String::new()
        };
        Some(card(
            div()
                .child(heading(path.display().to_string()))
                .child(hint(format!(
                    "{}   ·   {}{}   ·   {}  {} / {}   ·   ID {}   ·   v{}",
                    text(v, "account"),
                    state_name(text(v, "state")),
                    readonly,
                    t!("adp.cached").into_owned(),
                    bytes(v, "cached"),
                    bytes(v, "size"),
                    text(v, "remote"),
                    text(v, "version")
                )))
                .when(v["offline_ready"].is_boolean(), |e| {
                    let label = if v["offline_ready"] == true {
                        t!("adp.offline_ready")
                    } else {
                        t!("adp.offline_partial")
                    };
                    e.child(hint(format!(
                        "{label}  {} / {}",
                        v["offline_files"], v["offline_total"]
                    )))
                })
                .when(!text(v, "synced_at").is_empty(), |e| {
                    e.child(hint(format!(
                        "{}  {}",
                        t!("adp.last_sync"),
                        text(v, "synced_at")
                    )))
                })
                .when(!text(v, "message").is_empty(), |e| {
                    e.child(hint(text(v, "message")))
                })
                .child(buttons),
        ))
    }
    fn account(&self, a: &Value, cx: &Context<Self>) -> gpui::Div {
        let name = text(a, "alias");
        let status = text(a, "status");
        let label = a["display_alias"].as_str().unwrap_or(name);
        let title = if a["primary"] == true {
            format!("{label}{}", t!("adp.primary"))
        } else {
            label.to_owned()
        };
        let mut buttons = row()
            .child(heading(title))
            .child(dashboard::badge(
                state_name(status),
                !matches!(status, "ready" | "low"),
            ))
            .when(!text(a, "email").is_empty(), |d| {
                d.child(hint(text(a, "email")).truncate())
            })
            .when(
                a["full_scope"] == false && self.data.usage["demo"] != true,
                |d| d.child(hint(t!("adp.old_scope"))),
            )
            .child(div().flex_1());
        if let Some(v) = &self.data.selected
            && v["readonly"] == false
            && matches!(status, "ready" | "low")
            && v["state"] == "clean"
        {
            let (method, title) = if v["dir"] == true {
                ("directory.bind", t!("adp.bind").into_owned())
            } else {
                ("file.migrate", t!("adp.migrate").into_owned())
            };
            if text(v, "account") != name || v["dir"] == true {
                buttons = buttons.child(button(
                    format!("place-{name}"),
                    title,
                    Action::Rpc(method, json!({"path":v["path"],"alias":name})),
                    cx,
                ));
            }
        }
        let detail = self.data.usage["capabilities"]["quota_detail_v1"] == 1;
        let open = detail && self.quota_open.as_deref() == Some(name);
        if detail {
            buttons = buttons.child(button(
                format!("usage-{name}"),
                if open {
                    t!("adp.collapse")
                } else {
                    t!("adp.quota_details")
                }
                .into_owned(),
                Action::Quota(name.to_owned()),
                cx,
            ));
        }
        card(self.account_usage(a, buttons, open))
    }
    fn account_usage(&self, a: &Value, buttons: gpui::Div, open: bool) -> gpui::Div {
        let name = text(a, "alias");
        let total = a["capacity"].as_f64().unwrap_or(0.);
        let used = a["used"].as_f64().unwrap_or(0.);
        #[expect(
            clippy::cast_possible_truncation,
            reason = "A clamped UI fraction intentionally uses GPUI's f32"
        )]
        let ratio = if total > 0. {
            (used / total).clamp(0., 1.) as f32
        } else {
            0.
        };
        let bar = div()
            .w_full()
            .rounded(theme::r_4())
            .h(theme::s_4())
            .bg(theme::line())
            .child(
                div()
                    .rounded(theme::r_4())
                    .h_full()
                    .w(relative(ratio))
                    .bg(theme::usage_fill(ratio)),
            );
        let exact = format!(
            "{} B / {} B    ·    {} {} B    ·    {} {} B    ·    {} {} B",
            a["used"],
            a["capacity"],
            t!("adp.available"),
            a["available"],
            t!("adp.reserve"),
            a["reserve"],
            t!("adp.reserved"),
            a["reserved"]
        );
        div()
            .child(buttons)
            .child(bar)
            .child(
                div()
                    .id(gpui::SharedString::from(format!("quota-{name}")))
                    .tooltip(crate::workspace::tooltip(exact))
                    .child(hint(format!(
                        "{} / {}    ·    {} {}    ·    {} {}    ·    {} {}",
                        bytes(a, "used"),
                        bytes(a, "capacity"),
                        t!("adp.available").into_owned(),
                        bytes(a, "available"),
                        t!("adp.reserve"),
                        bytes(a, "reserve"),
                        t!("adp.reserved").into_owned(),
                        bytes(a, "reserved")
                    ))),
            )
            .when(open, |e| self.quota_breakdown(a, e))
            .when(!text(a, "message").is_empty(), |e| {
                e.child(hint(text(a, "message")))
            })
    }
    fn quota_breakdown(&self, a: &Value, e: gpui::Div) -> gpui::Div {
        let sample = &a["quota"];
        let value = |key: &str| {
            sample[key]
                .as_u64()
                .map_or_else(|| t!("adp.unknown").into_owned(), format_size)
        };
        let status = if sample["consistent"] == true {
            format!(
                "{}  {}",
                t!("adp.quota_checked"),
                text(sample, "checked_at")
            )
        } else {
            t!("adp.quota_wait").into_owned()
        };
        let e = e.child(
            row()
                .child(hint(format!(
                    "{}  {}",
                    t!("adp.total_used"),
                    bytes(a, "used")
                )))
                .child(hint(format!("Drive  {}", value("drive"))))
                .child(hint(format!(
                    "{}  {}",
                    t!("adp.trash_part"),
                    value("trash")
                )))
                .child(hint(format!(
                    "{}  {}",
                    t!("adp.other_services"),
                    value("other")
                ))),
        );
        e.child(
            row()
                .when(self.data.usage["online"] != true, |d| {
                    d.child(dashboard::badge(t!("adp.off").into_owned(), true))
                })
                .child(hint(status)),
        )
    }
    fn accounts(&self, window: &Window, cx: &Context<Self>) -> gpui::Div {
        let rows = self.data.usage["accounts"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let mut view = div().flex().flex_col().gap(theme::s_12());
        if let Some(selected) = self.selected(cx) {
            view = view.child(selected);
            if let Some(detail) = self.link_details(window, cx) {
                view = view.child(card(detail));
            }
            if self.data.usage["capabilities"]["directory_usage_v1"] == 1
                && self
                    .data
                    .selected
                    .as_ref()
                    .is_some_and(|v| v["dir"] == true && !v["index_activity"].is_null())
            {
                view = view.child(card(self.folder_totals(cx)));
            }
            #[cfg(windows)]
            if self.holders_active() {
                let dir = self
                    .data
                    .selected
                    .as_ref()
                    .is_some_and(|v| v["dir"] == true);
                view = view.child(card(self.holder_details(dir)));
            }
        }
        for a in rows {
            view = view.child(self.account(a, cx));
        }
        if self.pos.path.is_some()
            && self.data.usage["capabilities"]["duplicate_report_v1"] == 1
            && self
                .data
                .selected
                .as_ref()
                .is_some_and(|v| v["dir"] == true && !v["index_activity"].is_null())
        {
            view = view.child(card(self.duplicate_report(cx)));
        }
        view
    }
    fn records(&self, cx: &Context<Self>) -> gpui::Div {
        let mut view = div().flex().flex_col().gap(theme::s_8());
        if self.data.items.is_empty() {
            return view.child(hint(t!("adp.empty").into_owned()));
        }
        for (index, item) in self.data.items.iter().enumerate() {
            let id = text(item, "id");
            let state = text(item, "state");
            let state_label = state_name(state);
            let action = match (self.pos.view, state) {
                (View::Transfers, "blocked" | "retry") => {
                    Some(("transfer.retry", t!("adp.retry").into_owned()))
                }
                (View::Transfers, "conflict") => {
                    Some(("conflict.resolve", t!("adp.both").into_owned()))
                }
                (View::Trash, _) => Some(("trash.restore", t!("adp.restore").into_owned())),
                _ => None,
            };
            let mut tools = row().child(hint(format!(
                "{}    ·    {state_label}    ·    {} / {}",
                text(item, "account"),
                bytes(item, "sent"),
                bytes(item, "size")
            )));
            if let Some((method, title)) = action {
                tools = tools.child(button(
                    format!("{method}-{id}"),
                    title,
                    Action::Rpc(method, json!({"id":id})),
                    cx,
                ));
            }
            if self.pos.view == View::Versions {
                let named = self
                    .pos
                    .path
                    .as_deref()
                    .and_then(Path::file_name)
                    .unwrap_or_default()
                    .to_string_lossy();
                let verified = self.data.usage["capabilities"]["revision_save_v1"] == 1;
                let state = if verified {
                    text(item, "availability")
                } else if item["keepForever"] == true {
                    "kept"
                } else {
                    "unknown"
                };
                let label = match state {
                    "current" => t!("adp.rev_now"),
                    "kept" => t!("adp.rev_kept"),
                    "not_kept" => t!("adp.rev_unkept"),
                    "sync" => t!("adp.rev_sync"),
                    "restricted" => t!("adp.rev_denied"),
                    "export" => t!("adp.export"),
                    _ => t!("adp.unknown"),
                };
                let size = text(item, "size")
                    .parse::<u64>()
                    .map_or_else(|_| t!("adp.unknown").into_owned(), format_size);
                let when = text(item, "modifiedTime");
                tools = row().child(hint(format!("v{id}   {when}   ·   {size}   ·   {label}")));
                if matches!(state, "current" | "kept") && (!verified || item["canSave"] == true) {
                    let mut args = json!({"path":self.pos.path,"revision":id});
                    if verified {
                        args["object"] = item["object"].clone();
                    }
                    let method = if state == "current" {
                        "file.download"
                    } else {
                        "file.revision"
                    };
                    tools = tools.child(button(
                        format!("rev-{id}"),
                        t!("adp.save_copy").into_owned(),
                        Action::Save(method, args, format!("v{id}-{named}")),
                        cx,
                    ));
                }
            }
            if self.pos.view == View::Snapshots {
                tools = self.snapshot_actions(tools, index, item, cx);
            }
            view = view.child(card(
                div()
                    .when(self.pos.view != View::Versions, |e| {
                        e.child(heading(text(item, "path")))
                    })
                    .child(tools)
                    .when(!text(item, "message").is_empty(), |e| {
                        e.child(hint(text(item, "message")))
                    }),
            ));
        }
        view
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use controller::Data;
    use gpui::{px, size};
    #[gpui::test]
    fn management_controls_follow_the_selected_object_and_account_policy(
        cx: &mut gpui::TestAppContext,
    ) {
        let (panel,cx)=cx.add_window_view(|window,cx|{
            let mut panel=Panel::new(Memory::default(),window,cx);
            panel.pos.path=Some(PathBuf::from(r"X:\notes.txt"));
            panel.data=Data{
                usage:json!({"volume":"X:\\","online":true,"accounts":[
                    {"alias":"A","status":"ready","primary":true,"capacity":2048,"used":20},
                    {"alias":"B","status":"readonly","capacity":4096,"used":1024}]}),
                selected:Some(json!({"path":"X:\\notes.txt","account":"A","state":"clean","mime":"text/plain","remote":"doc","readonly":false})),
                ..Default::default()
            };
            panel
        });
        cx.simulate_resize(size(px(830.), px(670.)));
        cx.run_until_parked();
        for id in ["sync", "offline", "versions", "pin", "free"] {
            assert!(cx.debug_bounds(id).is_some(), "missing control {id}");
        }
        assert!(cx.debug_bounds("place-B").is_none());
        assert!(cx.debug_bounds("account.pause-A").is_none());
        assert!(cx.debug_bounds("auth-A").is_none());
        assert!(cx.debug_bounds("usage-A").is_none());
        panel.update(cx, |p, cx| {
            p.data.usage["capabilities"]["quota_detail_v1"] = json!(1);
            p.quota_open = Some("A".into());
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("usage-A").is_some());
        panel.update(cx, |p, cx| {
            p.data.usage["accounts"][1]["status"] = json!("ready");
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("place-B").is_some());
        panel.update(cx,|p,cx|{
            p.data.selected=Some(json!({"mime":"application/vnd.google-apps.document","state":"clean","readonly":true}));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("doc-pdf").is_some());
        assert!(cx.debug_bounds("doc-docx").is_some());
        assert!(cx.debug_bounds("pin").is_none());
        panel.update(cx, |p, cx| {
            p.pos.view = View::Transfers;
            p.data.items = vec![json!({"id":"one","path":"X:\\notes.txt","state":"conflict"})];
            cx.notify();
        });
        cx.simulate_resize(size(px(640.), px(410.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("conflict.resolve-one").is_some());
        panel.update(cx, |p, cx| {
            p.pos.view = View::Versions;
            p.data.usage["capabilities"]["revision_save_v1"] = json!(1);
            p.data.items = vec![
                json!({"id":"3","availability":"current","canSave":true,"size":"4096"}),
                json!({"id":"2","availability":"kept","canSave":true}),
                json!({"id":"1","availability":"not_kept","canSave":false}),
                json!({"id":"unknown"}),
            ];
            cx.notify();
        });
        cx.simulate_resize(size(px(970.), px(880.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("rev-3").is_some());
        assert!(cx.debug_bounds("rev-2").is_some());
        assert!(cx.debug_bounds("rev-1").is_none());
        assert!(cx.debug_bounds("rev-unknown").is_none());
    }

    #[gpui::test]
    fn application_queue_filters_switch_folder_and_preserve_view(cx: &mut gpui::TestAppContext) {
        let (panel,cx)=cx.add_window_view(|window,cx|{
            let mut panel=Panel::new(Memory::default(),window,cx);
            panel.pos.view=View::Files;
            panel.data=Data{
                usage:json!({"volume":"W:\\","online":true,"capabilities":{"transfer_center":1}}),
                summary:json!({"bindings":[
                    {"id":"one","mode":"sync","cloud":"W:\\Documents","status":{"pending":2,"phase":"queued"}},
                    {"id":"two","mode":"hana","cloud":"W:\\History","status":{"pending":0,"phase":"waiting_app","blocked":true,"versions":3}}
                ]}),
                ..Default::default()
            };
            panel
        });
        cx.simulate_resize(size(px(1200.), px(910.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("cloud-apps").is_some());
        for (id, binding, view) in [
            ("app-transfers-one", "one", "grouped"),
            ("queue-flat", "one", "flat"),
            ("queue-folders", "one", "flat"),
            ("folder-two", "two", "flat"),
            ("queue-clear", "", "flat"),
        ] {
            let position = cx
                .debug_bounds(id)
                .unwrap_or_else(|| panic!("missing {id}"))
                .center();
            cx.simulate_click(position, gpui::Modifiers::none());
            cx.run_until_parked();
            panel.read_with(cx, |p, _| {
                assert!(p.pos.view == View::Transfers);
                let query = p.pos.query.request("");
                assert_eq!(query["binding_id"], binding, "after {id}");
                assert_eq!(query["view"], view, "after {id}");
                assert!(query["cursor"].is_null());
            });
        }
    }

    #[test]
    fn opens_only_google_web_links() {
        assert!(google_url("https://drive.google.com/file/d/123/view"));
        assert!(google_url("https://docs.google.com/document/d/123/edit"));
        assert!(!google_url("https://drive.google.com.example.org/"));
        assert!(!google_url("file:///C:/Windows"));
    }
}
