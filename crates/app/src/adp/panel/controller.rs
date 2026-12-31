// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Per-window navigation and asynchronous snapshots. A visible page has at
//! most one read outstanding. A new query supersedes the old response.
use super::*;
use crate::assets::Icon;
use crate::page_filter::{FilterPage, FilterTarget, SearchBox, SearchBoxEvent};
use gpui::{
    Entity, EventEmitter, FocusHandle, ScrollHandle, SharedString, Subscription, Task,
    UniformListScrollHandle,
};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

#[derive(Default)]
struct WaitGuard(Arc<AtomicBool>);

impl Drop for WaitGuard {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

// A wait is only a cache invalidation hint. Never merge counters or state
// from a possibly old generation into the authoritative snapshot.
fn wait_for_update(args: &Value, cancel: &AtomicBool) -> io::Result<()> {
    let home = arke_adp_client::home().ok_or(io::ErrorKind::NotFound)?;
    let session = arke_adp_client::runtime(&home)?;
    arke_adp_client::call(
        &session,
        "events.wait",
        args,
        cancel,
        Duration::from_secs(5),
    )?;
    Ok(())
}

pub(crate) enum CenterEvent {
    Close,
    Settings(&'static str),
    Reveal(PathBuf),
    Search(&'static str),
}
#[derive(Clone, Copy, PartialEq)]
pub(super) enum FilterKind {
    Folder,
    Member,
    Direction,
}

#[derive(Clone)]
pub(super) enum Route {
    Filter(FilterKind),
    Back,
    Settings(&'static str),
    Reveal(PathBuf),
    Search(&'static str),
    File(PathBuf),
    Status(String),
    Account(String),
    Direction(String),
    Folder(String),
    Grouping(bool),
    Batch(String),
    Page(Value),
    Activity,
    ActivityPage(u64),
    Inspect(Value),
    Select(Value),
    Clear,
}
#[derive(Default, Clone)]
pub(super) struct Query {
    pub text: String,
    pub flat: bool,
    pub account: String,
    pub status: String,
    pub direction: String,
    pub batch: String,
    pub binding: String,
    pub cursor: Value,
}
impl Query {
    pub(super) fn request(&self, anchor: &str) -> Value {
        json!({"view":if self.flat {"flat"}else{"grouped"},"query":self.text,
                "account":self.account,"status":self.status,"direction":self.direction,"batch":self.batch,
                "binding_id":self.binding,"cursor":self.cursor,"anchor":anchor,"limit":100})
    }
}
#[derive(Default, Clone)]
pub(super) struct Position {
    pub view: View,
    pub path: Option<PathBuf>,
    pub query: Query,
    pub scroll: ScrollHandle,
    pub list: UniformListScrollHandle,
}
#[derive(Default, Clone)]
pub(crate) struct Memory(Rc<RefCell<Option<Position>>>);

#[derive(Default, PartialEq)]
pub(super) struct Data {
    pub usage: Value,
    pub local_file: bool,
    pub selected: Option<Value>,
    pub items: Vec<Value>,
    pub summary: Value,
    pub page: Value,
    pub activity: Value,
}
struct Read {
    view: View,
    path: Option<PathBuf>,
    query: Value,
    activity: Option<u64>,
    smart: bool,
}
fn count(v: &Value, k: &str) -> u64 {
    v[k].as_u64().unwrap_or_default()
}
fn destination(view: View, stats: &Value, smart: bool) -> View {
    if !smart {
        return view;
    }
    if count(stats, "unseen") > 0 {
        return View::Issues;
    }
    if stats["online"] == true
        && (count(&stats["manual"], "active") > 0
            || stats["policy"]["paused"] != true && count(&stats["background"], "active") > 0)
    {
        return View::Transfers;
    }
    view
}
impl Data {
    pub(super) fn supported(&self) -> bool {
        self.usage["capabilities"]["transfer_center"] == 1
    }
    fn read(read: Read) -> io::Result<(Self, View)> {
        // Re-discover even on an unmounted drive. The status and actions use
        // the owner's management pipe, not the drive letter.
        let home = arke_adp_client::home().ok_or(io::ErrorKind::NotFound)?;
        let session = arke_adp_client::runtime(&home)?;
        let get = |method: &str, args: &Value| {
            arke_adp_client::call(
                &session,
                method,
                args,
                &std::sync::atomic::AtomicBool::new(false),
                QUICK,
            )
        };
        Self::snapshot(read, get)
    }
    fn snapshot(
        read: Read,
        get: impl Fn(&str, &Value) -> io::Result<Value>,
    ) -> io::Result<(Self, View)> {
        let mut data = Self {
            usage: get("pool.status", &Value::Null)?,
            ..Self::default()
        };
        if data.supported() {
            data.summary = get("transfer.summary", &Value::Null)?;
            if let Some(offset) = read.activity {
                data.activity = get("activity.page", &json!({"offset":offset,"limit":6}))?;
            }
        }
        let view = if read.view == View::Issues && !data.supported() {
            View::Transfers
        } else {
            destination(read.view, &data.summary, read.smart)
        };
        let path = read.path.as_deref();
        if let Some(p) = path.filter(|_| view == View::Files) {
            if super::super::drive(p) == super::super::drive(Path::new(text(&data.usage, "volume")))
            {
                if data.usage["mounted"] == true {
                    let mut request = json!({"path":p});
                    if data.usage["capabilities"]["directory_usage_v1"] == 1 {
                        request["inspect"] = Value::Bool(true);
                    }
                    data.selected = Some(get("file.status", &request)?);
                }
            } else {
                data.local_file = p.is_file();
            }
        }
        if data.supported() && matches!(view, View::Transfers | View::Issues) {
            let method = if view == View::Issues {
                "transfer.issues"
            } else {
                "transfer.page"
            };
            let mut args = read.query;
            if destination(View::Files, &data.summary, read.smart) != View::Files {
                args = Query::default().request("");
            }
            if view == View::Issues {
                args = json!({"cursor":args["cursor"],"limit":20});
            }
            data.page = get(method, &args)?;
            data.items = serde_json::from_value(data.page["items"].take())?;
        } else if let Some(method) = view.method() {
            data.items = serde_json::from_value(get(method, &json!({"limit":100,"path":path}))?)?;
        }
        Ok((data, view))
    }
}

#[derive(Default)]
pub(super) struct Fetch {
    pub(super) stale: bool,
    loading: bool,
    generation: u64,
    smart: bool,
}
pub(crate) struct Panel {
    pub(crate) focus: FocusHandle,
    pub(crate) visible: bool,
    pub(super) pos: Position,
    pub(super) data: Data,
    pub(super) notice: String,
    pub(super) failed: bool,
    pub(super) busy: bool,
    #[cfg(windows)]
    pub(super) holders: holders::Check,
    pub(super) content: Option<content::Search>,
    pub(super) link: Option<shortcuts::State>,
    pub(super) usage: usage::Usage,
    pub(super) report: duplicates::Report,
    pub(super) quota_open: Option<String>,
    pub(super) activity: Option<u64>,
    pub(super) filter: Option<FilterKind>,
    pub(super) inspecting: Option<Value>,
    pub(super) selected: std::collections::BTreeMap<String, Value>,
    pub(super) back: Vec<Position>,
    pub(super) fetch: Fetch,
    memory: Memory,
    search: Entity<SearchBox>,
    _search_events: Subscription,
    refresh: Option<Task<()>>,
}
impl EventEmitter<CenterEvent> for Panel {}
impl FilterPage for Panel {
    fn filter_target(&self) -> Option<FilterTarget> {
        Some(FilterTarget::Items)
    }
    fn search_scope(&self) -> (Icon, SharedString) {
        (Icon::CloudSyncing, t!("adp.transfers").into_owned().into())
    }
    fn search_placeholder(&self, _: &gpui::App) -> SharedString {
        t!("adp.find_transfer").into_owned().into()
    }
    fn search_box(&self) -> Option<Entity<SearchBox>> {
        Some(self.search.clone())
    }
}
impl Panel {
    #[cfg(windows)]
    pub(crate) fn benchmark_filter(&mut self, text: &str, flat: bool, cx: &mut Context<Self>) {
        text.clone_into(&mut self.pos.query.text);
        self.pos.query.flat = flat;
        self.sync_search(cx);
        self.reset_list(cx);
    }
    #[cfg(windows)]
    pub(crate) fn benchmark_io(&self, up: bool) -> (u64, u64) {
        let lane = &self.data.summary[if up { "manual" } else { "foreground" }];
        (
            count(lane, if up { "up_bytes" } else { "down_bytes" }),
            lane["observed_ms"][usize::from(up)]
                .as_u64()
                .unwrap_or_default(),
        )
    }
    #[cfg(windows)]
    pub(crate) fn benchmark_ready(&self, pending: u64, results: Option<u64>) -> bool {
        self.visible
            && !self.fetch.stale
            && !self.fetch.loading
            && self.data.summary["pending"] == pending
            && match results {
                Some(n) => {
                    self.pos.view == View::Transfers
                        && self.data.page["total"] == n
                        && !self.data.items.is_empty()
                }
                None => self.pos.view == View::Files,
            }
    }
    pub(crate) fn new(memory: Memory, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let weak = cx.weak_entity();
        let search = cx.new(|cx| SearchBox::new(weak, window, cx));
        let events = cx.subscribe_in(&search, window, Self::search_changed);
        let pos = memory.0.borrow().clone().unwrap_or_default();
        Self {
            memory,
            search,
            _search_events: events,
            focus: cx.focus_handle(),
            visible: false,
            pos,
            data: Data::default(),
            back: vec![],
            busy: false,
            #[cfg(windows)]
            holders: holders::Check::default(),
            content: None,
            link: None,
            usage: usage::Usage::default(),
            report: duplicates::Report::default(),
            quota_open: None,
            notice: String::new(),
            failed: false,
            activity: None,
            filter: None,
            inspecting: None,
            selected: std::collections::BTreeMap::new(),
            refresh: None,
            fetch: Fetch::default(),
        }
    }
    fn reset_inspections(&mut self) {
        self.content = None;
        self.link = None;
        self.usage = usage::Usage::default();
        self.report = duplicates::Report::default();
        #[cfg(windows)]
        {
            self.holders = holders::Check::default();
        }
    }
    fn remember(&self) {
        if self.pos.path.is_none() && self.pos.query.batch.is_empty() {
            *self.memory.0.borrow_mut() = Some(self.pos.clone());
        }
    }
    pub(crate) fn enter(
        &mut self,
        path: Option<PathBuf>,
        view: View,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.visible = true;
        let direct = path.is_some() || view != View::Files;
        self.fetch.smart = !direct && self.memory.0.borrow().is_some();
        if direct {
            self.push(
                Position {
                    view,
                    path,
                    ..Position::default()
                },
                cx,
            );
        } else {
            let recent = self.memory.0.borrow().clone().unwrap_or_default();
            self.back.clear();
            self.replace(recent, cx);
        }
    }
    pub(crate) fn visibility(&mut self, shown: bool, _window: &mut Window, cx: &mut Context<Self>) {
        self.visible = shown;
        if shown {
            self.fetch.smart = self.pos.path.is_none()
                && self.inspecting.is_none()
                && self.pos.query.batch.is_empty();
            self.request(cx);
        } else {
            self.reset_inspections();
            self.refresh = None;
            self.remember();
        }
    }
    fn start_watch(&mut self, cx: &mut Context<Self>) {
        if cfg!(test) {
            return;
        }
        let s = &self.data.summary;
        let active =
            self.activity.is_some() || count(s, "pending") > 0 || self.pos.view == View::Transfers;
        let events = !self.fetch.stale
            && self.data.usage["capabilities"]["transfer_events"] == 1
            && s["epoch"].is_string()
            && s["cursor"].is_u64();
        let interval = if self.fetch.stale {
            3000
        } else if active {
            450
        } else {
            850
        };
        let params = json!({"since":s["cursor"],"epoch":s["epoch"],
            "timeout_ms": if active {1000} else {2500}});
        self.refresh = Some(cx.spawn(async move |this, cx| {
            let delay = if events {
                let guard = WaitGuard::default();
                let cancel = Arc::clone(&guard.0);
                let (tx, rx) = flume::bounded(1);
                crate::explorer::spawn_thread("cloud-events", move || {
                    let _ = tx.send(wait_for_update(&params, &cancel));
                });
                let notified = matches!(rx.recv_async().await, Ok(Ok(())));
                drop(guard);
                if notified { 16 } else { interval }
            } else {
                interval
            };
            cx.background_executor()
                .timer(Duration::from_millis(delay))
                .await;
            let _ = this.update(cx, |p, cx| {
                if p.visible && !p.fetch.loading {
                    p.read(cx);
                }
            });
        }));
    }
    fn request(&mut self, cx: &mut Context<Self>) {
        self.fetch.generation += 1;
        if !self.fetch.loading && self.visible && !cfg!(test) {
            self.read(cx);
        }
        cx.notify();
    }
    fn read(&mut self, cx: &mut Context<Self>) {
        let generation = self.fetch.generation;
        let key = self.anchor().1;
        let read = Read {
            view: self.pos.view,
            path: self.pos.path.clone(),
            query: self.pos.query.request(key),
            smart: self.fetch.smart,
            activity: self.activity,
        };
        self.fetch.loading = true;
        let (send, recv) = flume::bounded(1);
        crate::explorer::spawn_thread("cloud-page", move || {
            let _ = send.send(Data::read(read));
        });
        cx.spawn(async move |this, cx| {
            let response = recv
                .recv_async()
                .await
                .map_err(io::Error::other)
                .and_then(std::convert::identity);
            let _ = this.update(cx, |p, cx| p.receive(generation, response, cx));
        })
        .detach();
    }
    fn anchor(&self) -> (usize, &str) {
        let top = -self.pos.list.0.borrow().base_handle.offset().y;
        let index = (top / super::queue::row_height()).floor().max(0.) as usize;
        (
            index,
            self.data.items.get(index).map_or("", |t| text(t, "key")),
        )
    }
    fn receive(
        &mut self,
        generation: u64,
        response: io::Result<(Data, View)>,
        cx: &mut Context<Self>,
    ) {
        self.fetch.loading = false;
        if !self.visible {
            return;
        }
        if generation != self.fetch.generation {
            self.read(cx);
            return;
        }
        let (snapshot, view) = match response {
            Ok(data) => data,
            Err(error) => {
                self.fetch.stale = true;
                self.failed = true;
                self.notice = error.to_string();
                self.data.summary = Value::Null;
                self.data.activity = Value::Null;
                self.start_watch(cx);
                cx.notify();
                return;
            }
        };
        let changed = self.data != snapshot || self.fetch.stale || self.fetch.smart;
        if self.fetch.stale {
            self.notice.clear();
            self.failed = false;
        }
        let reroute = destination(View::Files, &snapshot.summary, self.fetch.smart) != View::Files;
        self.fetch.stale = false;
        self.fetch.smart = false;
        let q = &self.pos.query;
        if self.pos.view != view
            || reroute
                && (q.flat
                    || !q.text.is_empty()
                    || !q.status.is_empty()
                    || !q.account.is_empty()
                    || !q.direction.is_empty()
                    || count(&q.cursor, "offset") > 0)
        {
            self.back.push(self.pos.clone());
            self.pos = Position {
                view,
                ..Position::default()
            };
            self.sync_search(cx);
        }
        if snapshot.page["reset"] == true && view == View::Transfers {
            let (old, key) = self.anchor();
            if !key.is_empty()
                && let Some(index) = snapshot.items.iter().position(|t| text(t, "key") == key)
                && old != index
            {
                self.pos
                    .list
                    .scroll_to_item(index, gpui::ScrollStrategy::Top);
            }
        }
        if !snapshot.page.is_null() {
            self.pos.query.cursor =
                json!({"revision":snapshot.page["revision"],"offset":snapshot.page["offset"]});
        }
        if self.data.usage["pool"] != snapshot.usage["pool"] {
            self.selected.clear();
            self.inspecting = None;
        }
        if self.pos.view != View::Files
            || self.data.usage["pool"] != snapshot.usage["pool"]
            || self.data.selected.as_ref().map(|v| &v["id"])
                != snapshot.selected.as_ref().map(|v| &v["id"])
        {
            self.reset_inspections();
        }
        self.data = snapshot;
        self.refresh_usage(false, cx);
        self.start_watch(cx);
        self.remember();
        if changed {
            cx.notify();
        }
    }
    fn search_changed(
        &mut self,
        search: &Entity<SearchBox>,
        event: &SearchBoxEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SearchBoxEvent::Changed => {
                let query = search.read(cx).query(cx);
                if self.pos.query.text == query {
                    return;
                }
                if self.pos.view != View::Transfers {
                    self.back.push(self.pos.clone());
                    self.pos = Position {
                        view: View::Transfers,
                        ..Position::default()
                    };
                }
                self.pos.query.text = query;
                self.reset_list(cx);
            }
            SearchBoxEvent::ToList { .. } | SearchBoxEvent::Confirm => {
                window.focus(&self.focus, cx);
            }
        }
    }
    fn sync_search(&self, cx: &mut Context<Self>) {
        self.search
            .update(cx, |s, cx| s.restore_query(&self.pos.query.text, cx));
    }
    fn push(&mut self, pos: Position, cx: &mut Context<Self>) {
        if self.back.len() >= 16 {
            self.back.remove(0);
        }
        self.back.push(self.pos.clone());
        self.replace(pos, cx);
    }
    fn replace(&mut self, pos: Position, cx: &mut Context<Self>) {
        self.reset_inspections();
        self.pos = pos;
        self.filter = None;
        self.inspecting = None;
        self.sync_search(cx);
        self.data.selected = None;
        self.data.items.clear();
        self.data.page = Value::Null;
        self.notice.clear();
        self.request(cx);
    }
    fn reset_list(&mut self, cx: &mut Context<Self>) {
        self.fetch.smart = false;
        self.filter = None;
        self.pos.query.cursor = Value::Null;
        self.pos.list = UniformListScrollHandle::default();
        self.inspecting = None;
        self.data.items.clear();
        self.data.page = Value::Null;
        self.request(cx);
    }
    fn open_batch(&mut self, batch: String, cx: &mut Context<Self>) {
        let query = Query {
            batch,
            cursor: Value::Null,
            ..self.pos.query.clone()
        };
        self.push(
            Position {
                view: View::Transfers,
                query,
                ..Position::default()
            },
            cx,
        );
    }
    fn folder_tasks(&mut self, id: String, cx: &mut Context<Self>) {
        if self.pos.view != View::Transfers {
            self.push(
                Position {
                    view: View::Transfers,
                    query: Query {
                        binding: id,
                        ..Query::default()
                    },
                    ..Position::default()
                },
                cx,
            );
            return;
        }
        self.pos.query.binding = id;
        self.pos.query.batch.clear();
        self.reset_list(cx);
    }
    pub(super) fn navigate(&mut self, route: Route, window: &mut Window, cx: &mut Context<Self>) {
        self.fetch.smart = false;
        match route {
            Route::Back => {
                if self.inspecting.take().is_some() {
                    cx.notify();
                } else if let Some(pos) = self.back.pop() {
                    self.replace(pos, cx);
                } else {
                    cx.emit(CenterEvent::Close);
                }
                return;
            }
            Route::Settings(section) => {
                cx.emit(CenterEvent::Settings(section));
                return;
            }
            Route::Search(q) => {
                cx.emit(CenterEvent::Search(q));
                return;
            }
            Route::Reveal(path) => {
                cx.emit(CenterEvent::Reveal(path));
                return;
            }
            Route::File(path) => {
                let pos = Position {
                    path: Some(path),
                    ..Position::default()
                };
                self.push(pos, cx);
                return;
            }
            Route::Filter(kind) => {
                self.filter = (self.filter != Some(kind)).then_some(kind);
                cx.notify();
                return;
            }
            Route::Grouping(flat) => self.pos.query.flat = flat,
            Route::Clear => {
                self.pos.query = Query {
                    flat: self.pos.query.flat,
                    batch: self.pos.query.batch.clone(),
                    ..Query::default()
                };
                self.sync_search(cx);
            }
            Route::Status(v) => self.pos.query.status = v,
            Route::Account(v) => self.pos.query.account = v,
            Route::Folder(id) => return self.folder_tasks(id, cx),
            Route::Direction(v) => self.pos.query.direction = v,
            Route::Page(cursor) => {
                self.data.items.clear();
                self.data.page = Value::Null;
                self.pos.query.cursor = cursor;
                self.pos.list = UniformListScrollHandle::default();
                self.pos.scroll = ScrollHandle::default();
                self.inspecting = None;
                self.request(cx);
                return;
            }
            Route::Batch(batch) => return self.open_batch(batch, cx),
            Route::Activity => {
                self.activity = if self.activity.is_some() {
                    None
                } else {
                    Some(0)
                };
                self.request(cx);
                return;
            }
            Route::ActivityPage(offset) => {
                self.activity = Some(offset);
                self.request(cx);
                return;
            }
            Route::Inspect(item) => {
                self.inspecting = Some(item.clone());
                if let Some(id) = item["issue"].as_str()
                    && item["seen"] != true
                {
                    let args = json!({"pool":self.data.usage["pool"],"issues":[id]});
                    self.act(Action::Rpc("transfer.seen", args), window, cx);
                }
                cx.notify();
                return;
            }
            Route::Select(item) => {
                let id = text(&item, "key").to_owned();
                if self.selected.remove(&id).is_none() {
                    self.selected.insert(id, item);
                }
                cx.notify();
                return;
            }
        }
        self.reset_list(cx);
    }
    pub(super) fn act(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        match action {
            Action::Go(route) => self.navigate(route, window, cx),
            Action::Open(url) => {
                if url == WINFSP || google_url(&url) {
                    cx.open_url(&url);
                }
            }
            Action::Copy(url) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(url));
                self.notice = t!("adp.copied").into_owned();
                self.failed = false;
                cx.notify();
            }
            Action::Tab(view) => {
                self.fetch.smart = false;
                let path = if matches!(view, View::Versions | View::Files) {
                    self.pos.path.clone()
                } else {
                    None
                };
                self.push(
                    Position {
                        view,
                        path,
                        ..Position::default()
                    },
                    cx,
                );
            }
            #[cfg(windows)]
            Action::Holders => self.check_holders(cx),
            Action::Content(cmd) => self.content_command(cmd, window, cx),
            Action::Shortcut(cmd) => self.shortcut_command(cmd, window, cx),
            Action::FolderUsage => self.refresh_usage(true, cx),
            Action::Report(cmd) => self.duplicate_command(cmd, cx),
            Action::Quota(alias) => {
                self.quota_open = (self.quota_open.as_ref() != Some(&alias)).then_some(alias);
                cx.notify();
            }
            Action::Load => self.request(cx),
            _ if self.busy => {}
            Action::Save(method, args, suggested) => {
                self.save_to(method, args, &suggested, window, cx);
            }
            Action::Rpc(method, args) => {
                let (method, args) = if method == "file.pin"
                    && args["enabled"] == true
                    && self.data.supported()
                {
                    (
                        "pin.enqueue",
                        json!({"pool":self.data.usage["pool"],"operation":super::super::operation_id(),"paths":[args["path"]]}),
                    )
                } else {
                    (method, args)
                };
                self.command(method, args, cx);
            }
        }
    }
    fn command(&mut self, method: &'static str, args: Value, cx: &mut Context<Self>) {
        let silent = method == "transfer.seen";
        if !silent {
            self.busy = true;
            self.notice = t!("adp.working").into_owned();
        }
        self.failed = false;
        let (tx, rx) = flume::bounded(1);
        crate::explorer::spawn_thread("cloud-command", move || {
            let _ = tx.send(perform(Action::Rpc(method, args)));
        });
        cx.spawn(async move |this, cx| {
            let response = rx
                .recv_async()
                .await
                .map_err(io::Error::other)
                .and_then(std::convert::identity);
            let _ = this.update(cx, |p, cx| {
                if !silent {
                    p.busy = false;
                }
                match response {
                    Ok(msg) => {
                        if !silent {
                            p.notice = msg;
                        }
                        if method == "pool.refresh" {
                            crate::workspace::reload_places_everywhere(cx);
                        }
                        if matches!(method, "transfer.retryItems" | "conflict.resolve") {
                            p.selected.clear();
                            p.inspecting = None;
                        }
                    }
                    Err(e) => {
                        p.failed = true;
                        p.notice = e.to_string();
                    }
                }
                p.request(cx);
            });
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn old_service_and_smart_reentry_only_request_supported_data() {
        let req = || Read {
            view: View::Transfers,
            path: None,
            activity: None,
            smart: true,
            query: json!({"account":"B","query":"old"}),
        };
        let (old, view) = Data::snapshot(req(), |m, _| {
            Ok(match m {
                "pool.status" => json!({"mounted":false}),
                "transfer.list" => json!([{"id":"legacy"}]),
                _ => panic!("{m} not supported"),
            })
        })
        .unwrap();
        assert!(view == View::Transfers && !old.supported());
        assert_eq!(old.items[0]["id"], "legacy");
        for active in [0, 1] {
            let (d, v) = Data::snapshot(req(), |m, args| {
                Ok(match m {
                    "pool.status" => json!({"mounted":true,"capabilities":{"transfer_center":1}}),
                    "transfer.summary" => {
                        json!({"online":true,"manual":{"active":active},"foreground":{"active":3}})
                    }
                    "transfer.page" => {
                        assert_eq!(args["account"], if active == 1 { "" } else { "B" });
                        assert_eq!(args["query"], if active == 1 { "" } else { "old" });
                        json!({"items":[]})
                    }
                    _ => panic!("unexpected call {m}"),
                })
            })
            .unwrap();
            assert!(d.supported() && v == View::Transfers);
        }
    }
    #[test]
    fn explicit_target_and_first_visit_beat_smart_routing() {
        let mut s =
            json!({"unseen":1,"online":true,"manual":{"active":1},"foreground":{"active":8}});
        assert!(destination(View::Trash, &s, false) == View::Trash);
        assert!(destination(View::Files, &s, false) == View::Files);
        assert!(destination(View::Files, &s, true) == View::Issues);
        s["unseen"] = json!(0);
        assert!(destination(View::Trash, &s, true) == View::Transfers);
        s["manual"]["active"] = json!(0);
        assert!(destination(View::Trash, &s, true) == View::Trash);
        s["pending"] = json!(882);
        assert!(destination(View::Files, &s, true) == View::Files);
    }
}
