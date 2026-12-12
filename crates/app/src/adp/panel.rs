//! A native window for pool health, placement, transfers, recovery and project snapshots.
use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use arke_core::format::format_size;
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, TitlebarOptions, Window, WindowBounds,
    WindowOptions, div, prelude::*, px, relative, size,
};
use serde_json::{Value, json};

use super::{QUICK, call, contains};
use crate::shell::{PickRequest, Shell, WindowRef};
use crate::theme::{self, UiFont as _};

const ATTRIBUTION: &str = "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos";
const WINFSP: &str = "https://github.com/winfsp/winfsp";
use crate::components::{Button, Card};
use rust_i18n::t;
fn text<'a>(v: &'a Value, k: &str) -> &'a str {
    v[k].as_str().unwrap_or_default()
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
enum View {
    #[default]
    Accounts,
    Transfers,
    Trash,
    Snapshots,
}
impl View {
    fn name(self) -> String {
        match self {
            Self::Accounts => t!("adp.accounts").into_owned(),
            Self::Transfers => t!("adp.transfers").into_owned(),
            Self::Trash => t!("adp.trash").into_owned(),
            Self::Snapshots => t!("adp.snapshots").into_owned(),
        }
    }
    fn method(self) -> Option<&'static str> {
        match self {
            Self::Accounts => None,
            Self::Transfers => Some("transfer.list"),
            Self::Trash => Some("trash.list"),
            Self::Snapshots => Some("snapshot.list"),
        }
    }
}

#[derive(Clone)]
enum Action {
    Load,
    Tab(View),
    Rpc(&'static str, Value),
    Import,
    Login(String),
    Copy(String),
    Open(String),
}

#[derive(Default)]
struct Data {
    usage: Value,
    selected: Option<Value>,
    items: Vec<Value>,
}
impl Data {
    fn read(path: Option<&Path>, view: View) -> io::Result<Self> {
        let usage = call("pool.status", &Value::Null, QUICK)?;
        let selected = path
            .filter(|p| contains(p) && p.parent().is_some())
            .map(|p| call("file.status", &json!({"path":p}), QUICK))
            .transpose()?;
        let items = if let Some(method) = view.method() {
            serde_json::from_value(call(
                method,
                &json!({"limit":100}),
                Duration::from_secs(10),
            )?)?
        } else {
            vec![]
        };
        Ok(Self {
            usage,
            selected,
            items,
        })
    }
}

/// Only an explicit button press can launch Google's authorization in the system browser.
/// OAuth parameters, client secrets and refresh tokens do not go through Arke.
fn cli(args: &[&str]) -> io::Result<()> {
    let exe = std::env::current_exe()?.with_file_name("adp.exe");
    let output = Command::new(exe)
        .args(args)
        .creation_flags(0x0800_0000)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        ));
    }
    Ok(())
}
fn perform(action: Action, shell: &dyn Shell, owner: Option<WindowRef>) -> io::Result<String> {
    match action {
        Action::Load | Action::Tab(_) => return Ok(String::new()),
        Action::Import => {
            let request = PickRequest {
                title: t!("adp.picker").into_owned(),
                filter_name: "Google OAuth".into(),
                patterns: "*.json".into(),
                folder: None,
            };
            let Some(path) = shell.pick_file(&request, owner).map_err(io::Error::other)? else {
                return Ok(String::new());
            };
            cli(&["client", "import", &path.to_string_lossy()])?;
        }
        Action::Login(alias) => cli(&["account", "add", "--alias", &alias])?,
        Action::Rpc(method, args) => {
            let reply = call(method, &args, Duration::from_hours(24))?;
            if let Some(path) = reply["retained_local_copy"]
                .as_str()
                .or_else(|| reply["path"].as_str())
            {
                return Ok(path.to_owned());
            }
        }
        Action::Copy(_) | Action::Open(_) => return Err(io::ErrorKind::InvalidInput.into()),
    }
    Ok(t!("adp.done").into_owned())
}

struct Panel {
    shell: Arc<dyn Shell>,
    path: Option<PathBuf>,
    view: View,
    data: Data,
    busy: bool,
    notice: String,
    failed: bool,
}
pub(crate) fn open(shell: Arc<dyn Shell>, path: Option<PathBuf>, cx: &mut App) {
    let bounds = Bounds::centered(None, size(px(830.), px(670.)), cx);
    let opts = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        window_min_size: Some(size(px(640.), px(410.))),
        titlebar: Some(TitlebarOptions {
            title: Some("Arke Drive Pool".into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let result = cx.open_window(opts, move |window, cx| {
        cx.new(|cx| {
            let mut panel = Panel {
                shell,
                path,
                view: View::Accounts,
                data: Data::default(),
                busy: false,
                notice: String::new(),
                failed: false,
            };
            panel.act(Action::Load, window, cx);
            cx.spawn_in(window, async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_secs(4)).await;
                    if this
                        .update_in(cx, |this, window, cx| {
                            if !this.busy && matches!(this.view, View::Accounts | View::Transfers) {
                                this.act(Action::Load, window, cx);
                            }
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
            panel
        })
    });
    if let Err(e) = result {
        log::error!("Cannot open Drive Pool: {e}");
    }
}

impl Panel {
    fn act(&mut self, action: Action, window: &Window, cx: &mut Context<Self>) {
        match &action {
            Action::Open(url) => {
                if url == WINFSP || google_url(url) {
                    cx.open_url(url);
                }
                return;
            }
            Action::Copy(url) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
                self.notice = t!("adp.copied").into_owned();
                self.failed = false;
                cx.notify();
                return;
            }
            _ => {}
        }
        if self.busy {
            return;
        }
        if let Action::Tab(view) = &action {
            self.view = *view;
            self.data.items.clear();
        }
        let passive = matches!(action, Action::Load);
        if !passive {
            self.notice = t!("adp.working").into_owned();
            self.failed = false;
        }
        self.busy = true;
        let path = self.path.clone();
        let view = self.view;
        let shell = Arc::clone(&self.shell);
        let owner = crate::shell::window_ref(window);
        let (tx, rx) = flume::bounded(1);
        crate::explorer::spawn_thread("pool-panel", move || {
            let notice = perform(action, shell.as_ref(), owner);
            let _ = tx.send((notice, Data::read(path.as_deref(), view)));
        });
        cx.spawn(async move |this, cx| {
            let reply = rx.recv_async().await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                let result = match reply {
                    Ok((notice, Ok(data))) => {
                        this.data = data;
                        notice
                    }
                    Ok((Err(e), _) | (_, Err(e))) => Err(e),
                    Err(e) => Err(io::Error::other(e)),
                };
                match result {
                    Ok(s) if !passive => {
                        this.failed = false;
                        this.notice = s;
                    }
                    Ok(_) => {}
                    Err(e) => {
                        this.failed = true;
                        this.notice = e.to_string();
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

fn button(id: String, title: impl Into<String>, action: Action, cx: &Context<Panel>) -> AnyElement {
    Button::new(gpui::SharedString::from(id), title.into())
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
    fn overview(&self, cx: &Context<Self>) -> gpui::Div {
        let usage = &self.data.usage;
        let online = usage["online"] == true;
        let mode = if online {
            t!("adp.offline").into_owned()
        } else {
            t!("adp.online").into_owned()
        };
        let available = bytes(usage, "available");
        let caption = t!("adp.free").into_owned();
        let max = t!("adp.largest").into_owned();
        let pending = usage["pending"].as_u64().unwrap_or(0);
        let conflicts = usage["conflicts"].as_u64().unwrap_or(0);
        let heading = if usage["demo"] == true {
            "Drive Pool · Lab"
        } else {
            "Arke Drive Pool"
        };
        let title = div()
            .flex_1()
            .text_size(theme::fs_24())
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .child(format!("{heading}   {}", text(usage, "volume")));
        div()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .child(
                row()
                    .child(title)
                    .child(button(
                        "sync".into(),
                        t!("adp.sync").into_owned(),
                        Action::Rpc("pool.refresh", Value::Null),
                        cx,
                    ))
                    .child(button(
                        "offline".into(),
                        mode,
                        Action::Rpc("pool.online", json!({"online":!online})),
                        cx,
                    )),
            )
            .child(
                row()
                    .child(
                        div()
                            .text_size(theme::fs_20())
                            .child(format!("{available} {caption}")),
                    )
                    .child(hint(format!(
                        "  /  {}    ·    {max}  {}    ·    {}  {pending}    ·    {}  {conflicts}",
                        bytes(usage, "capacity"),
                        bytes(usage, "largest"),
                        t!("adp.pending").into_owned(),
                        t!("adp.conflicts").into_owned()
                    ))),
            )
    }
    fn selected(&self, cx: &Context<Self>) -> Option<gpui::Div> {
        let path = self.path.as_ref()?;
        let volume = self.data.usage["volume"].as_str()?;
        if super::drive(Path::new(volume)) != super::drive(path) {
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
        if !text(v, "mime").starts_with("application/vnd.google-apps.") || v["dir"] == true {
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
        if v["state"] != "clean" {
            buttons = buttons.child(button(
                "now".into(),
                t!("adp.upload").into_owned(),
                Action::Rpc("file.sync", json!({"path":path})),
                cx,
            ));
        }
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
                    text(v, "state"),
                    readonly,
                    t!("adp.cached").into_owned(),
                    bytes(v, "cached"),
                    bytes(v, "size"),
                    text(v, "remote"),
                    text(v, "version")
                )))
                .when(!text(v, "message").is_empty(), |e| {
                    e.child(hint(text(v, "message")))
                })
                .child(buttons),
        ))
    }
    fn account(&self, a: &Value, cx: &Context<Self>) -> gpui::Div {
        let name = text(a, "alias");
        let status = text(a, "status");
        let primary = if a["primary"] == true {
            t!("adp.primary").into_owned()
        } else {
            String::new()
        };
        let mut buttons = row()
            .child(heading(format!("Google Drive   {name}{primary}")))
            .child(hint(status))
            .child(div().flex_1());
        let rpc = |method, title| {
            button(
                format!("{method}-{name}"),
                title,
                Action::Rpc(method, json!({"alias":name})),
                cx,
            )
        };
        if status == "ready" {
            buttons = buttons
                .child(rpc("account.pause", t!("adp.pause").into_owned()))
                .child(rpc("account.readonly", t!("adp.readonly").into_owned()))
                .child(rpc("account.drain", t!("adp.drain").into_owned()));
        } else {
            buttons = buttons.child(rpc("account.resume", t!("adp.resume").into_owned()));
        }
        if self.data.usage["demo"] != true {
            buttons = buttons.child(button(
                format!("auth-{name}"),
                t!("adp.reauth").into_owned(),
                Action::Login(name.into()),
                cx,
            ));
        }
        if let Some(v) = &self.data.selected
            && v["readonly"] == false
            && status == "ready"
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
        card(
            div()
                .child(buttons)
                .child(bar)
                .child(hint(format!(
                    "{} / {}    ·    {} {}    ·    {} {}",
                    bytes(a, "used"),
                    bytes(a, "capacity"),
                    t!("adp.available").into_owned(),
                    bytes(a, "available"),
                    t!("adp.reserved").into_owned(),
                    bytes(a, "reserved")
                )))
                .when(!text(a, "message").is_empty(), |e| {
                    e.child(hint(text(a, "message")))
                }),
        )
    }
    fn accounts(&self, cx: &Context<Self>) -> gpui::Div {
        let rows = self.data.usage["accounts"]
            .as_array()
            .map_or(&[][..], Vec::as_slice);
        let mut view = div().flex().flex_col().gap(theme::s_12());
        if let Some(selected) = self.selected(cx) {
            view = view.child(selected);
        }
        for a in rows {
            view = view.child(self.account(a, cx));
        }
        if self.data.usage["demo"] != true {
            let mut tools = row().child(button(
                "client".into(),
                t!("adp.import").into_owned(),
                Action::Import,
                cx,
            ));
            if rows.len() < 4
                && let Some(alias) = ["A", "B", "C", "D"].into_iter().find(|s| {
                    !rows
                        .iter()
                        .any(|v| text(v, "alias").eq_ignore_ascii_case(s))
                })
            {
                tools = tools.child(button(
                    "new".into(),
                    format!("{} {alias}", t!("adp.add").into_owned()),
                    Action::Login(alias.into()),
                    cx,
                ));
            }
            if rows.is_empty() {
                view = view.child(hint(t!("adp.setup").into_owned()));
            }
            view = view.child(tools);
        }
        view
    }
    fn records(&self, cx: &Context<Self>) -> gpui::Div {
        let mut view = div().flex().flex_col().gap(theme::s_8());
        if self.data.items.is_empty() {
            return view.child(hint(t!("adp.empty").into_owned()));
        }
        for item in &self.data.items {
            let id = text(item, "id");
            let state = text(item, "state");
            let action = match (self.view, state) {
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
                "{}    ·    {state}    ·    {} / {}",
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
            if self.view == View::Snapshots {
                tools = tools.child(button(
                    format!("snap-{id}"),
                    t!("adp.snapshot_id").into_owned(),
                    Action::Copy(id.to_owned()),
                    cx,
                ));
            }
            view = view.child(card(
                div()
                    .child(heading(text(item, "path")))
                    .child(tools)
                    .when(!text(item, "message").is_empty(), |e| {
                        e.child(hint(text(item, "message")))
                    }),
            ));
        }
        view
    }
}

impl Render for Panel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut tabs = row();
        for v in [
            View::Accounts,
            View::Transfers,
            View::Trash,
            View::Snapshots,
        ] {
            tabs = if v == self.view {
                tabs.child(heading(v.name()).px(theme::s_8()))
            } else {
                tabs.child(button(
                    format!("tab-{}", v.name()),
                    v.name(),
                    Action::Tab(v),
                    cx,
                ))
            };
        }
        tabs = tabs.child(div().flex_1()).child(button(
            "refresh".into(),
            t!("adp.refresh").into_owned(),
            Action::Load,
            cx,
        ));
        let body = if self.view == View::Accounts {
            self.accounts(cx)
        } else {
            self.records(cx)
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(theme::s_12())
            .ui_font()
            .text_size(theme::fs_14())
            .p(theme::s_20())
            .bg(theme::paper())
            .text_color(theme::text())
            .child(self.overview(cx))
            .child(tabs)
            .when(!self.notice.is_empty(), |e| {
                e.child(
                    div()
                        .text_color(if self.failed {
                            theme::danger()
                        } else {
                            theme::text_muted()
                        })
                        .child(self.notice.clone()),
                )
            })
            .child(
                div()
                    .id("pool-body")
                    .min_h_0()
                    .flex_1()
                    .overflow_y_scroll()
                    .child(body),
            )
            .child(
                div()
                    .id("winfsp")
                    .text_size(theme::fs_12())
                    .text_color(theme::text_subtle())
                    .cursor_pointer()
                    .on_click(|_, _, cx| cx.open_url(WINFSP))
                    .child(format!("{ATTRIBUTION}   ·   {WINFSP}")),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn opens_only_google_web_links() {
        assert!(google_url("https://drive.google.com/file/d/123/view"));
        assert!(google_url("https://docs.google.com/document/d/123/edit"));
        assert!(!google_url("https://drive.google.com.example.org/"));
        assert!(!google_url("file:///C:/Windows"));
    }
}
