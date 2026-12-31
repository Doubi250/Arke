// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Explicit online search, independent of the workspace's local search box.
//! No text is included in the panel's refresh requests or navigation memory.
use super::*;
use crate::text_input::{InputEvent, TextInput};
use dashboard::number;
use gpui::{Entity, Focusable, Subscription};

#[derive(Clone)]
pub(super) enum Command {
    Toggle,
    Account(String),
    Scope(bool),
    Submit,
    Cancel,
    Page(usize),
}
pub(super) struct Search {
    term: Entity<TextInput>,
    _events: Subscription,
    account: String,
    folder: bool,
    task: Option<work::Work>,
    reply: Value,
    error: String,
    offset: usize,
    #[cfg(test)]
    requests: Option<flume::Sender<(Value, flume::Sender<Value>)>>,
}
impl Search {
    fn clear(&mut self) {
        self.task = None;
        self.reply = Value::Null;
        self.error.clear();
        self.offset = 0;
    }
    fn new(folder: bool, window: &mut Window, cx: &mut Context<Panel>) -> Self {
        let term =
            cx.new(|cx| TextInput::new(t!("adp.content_placeholder").into_owned(), cx).key_stop());
        let events = cx.subscribe_in(
            &term,
            window,
            |p, _, event: &InputEvent, w, cx| match event {
                InputEvent::Confirm => p.content_command(Command::Submit, w, cx),
                InputEvent::Cancel => p.content_command(Command::Cancel, w, cx),
                InputEvent::Changed => {
                    if let Some(s) = p.content.as_mut() {
                        s.clear();
                    }
                    cx.notify();
                }
            },
        );
        window.focus(&term.focus_handle(cx), cx);
        Self {
            term,
            _events: events,
            account: String::new(),
            folder,
            task: None,
            reply: Value::Null,
            error: String::new(),
            offset: 0,
            #[cfg(test)]
            requests: None,
        }
    }
}
impl Panel {
    fn content_folder(&self) -> Option<PathBuf> {
        let file = self.data.selected.as_ref()?;
        let path = Path::new(file["path"].as_str()?);
        let folder = if file["dir"] == true {
            path
        } else {
            path.parent()?
        };
        let relative = folder.strip_prefix(text(&self.data.usage, "volume")).ok()?;
        let top = relative.components().next()?.as_os_str();
        if top.eq_ignore_ascii_case("@Accounts") {
            return None;
        }
        Some(folder.to_path_buf())
    }

    pub(super) fn content_command(
        &mut self,
        cmd: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.data.usage["capabilities"]["content_search_v1"] != 1 {
            return;
        }
        let folder = self.content_folder();
        if matches!(cmd, Command::Toggle) {
            if self.content.take().is_none() {
                self.content = Some(Search::new(folder.is_some(), window, cx));
            } else {
                window.focus(&self.focus, cx);
            }
            cx.notify();
            return;
        }
        let Some(s) = &mut self.content else {
            return;
        };
        match cmd {
            Command::Account(alias) => {
                s.clear();
                s.account = alias;
            }
            Command::Scope(local) => {
                s.clear();
                s.folder = local;
            }
            Command::Cancel => {
                s.clear();
                window.focus(&self.focus, cx);
            }
            Command::Page(offset) => s.offset = offset,
            Command::Submit => {
                let term = s.term.read(cx).text().trim();
                if term.is_empty()
                    || self.data.usage["online"] != true
                    || self.fetch.stale
                    || s.task.is_some()
                {
                    return;
                }
                let root = if s.folder {
                    let Some(dir) = folder else {
                        return;
                    };
                    dir
                } else {
                    self.data.usage["validation_root"]
                        .as_str()
                        .unwrap_or_else(|| text(&self.data.usage, "volume"))
                        .into()
                };
                let args = json!({"term":term,"account":s.account,"root":root,"limit":100});
                s.clear();
                #[cfg(test)]
                let requests = s.requests.clone();
                s.task = Some(work::run(
                    cx,
                    move |cancel| {
                        #[cfg(test)]
                        if let Some(requests) = requests {
                            let (tx, rx) = flume::bounded(1);
                            requests.send((args, tx)).unwrap();
                            return rx
                                .recv_timeout(Duration::from_secs(5))
                                .map_err(io::Error::other);
                        }
                        work::request("search.content", &args, cancel, Duration::from_secs(90))
                    },
                    |p, result, _| {
                        if let Some(s) = &mut p.content {
                            s.task = None;
                            match result {
                                Ok(data) => s.reply = data,
                                Err(e) => s.error = e.to_string(),
                            }
                        }
                    },
                ));
            }
            Command::Toggle => unreachable!(),
        }
        cx.notify();
    }
    pub(super) fn content_card(
        &self,
        s: &Search,
        window: &Window,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let input = crate::components::field_frame(s.term.focus_handle(cx).is_focused(window))
            .flex_1()
            .min_w(theme::scaled_px(156.))
            .child(s.term.clone());
        let mut query = row().child(input);
        if s.task.is_some() {
            query = query.child(hint(t!("adp.working"))).child(button(
                "content-cancel".into(),
                t!("adp.cancel_scan"),
                Action::Content(Command::Cancel),
                cx,
            ));
        } else if self.data.usage["online"] != true {
            query = query.child(hint(t!("adp.wait_online")));
        } else {
            query = query.child(button(
                "content-submit".into(),
                t!("adp.run_search"),
                Action::Content(Command::Submit),
                cx,
            ));
        }
        let choice = |id: String, label: &str, selected: bool, cmd| {
            button(
                id,
                if selected {
                    format!("✓ {label}")
                } else {
                    label.to_owned()
                },
                Action::Content(cmd),
                cx,
            )
        };
        let mut filters = row().child(hint(t!("adp.accounts"))).child(choice(
            "content-all".into(),
            &t!("adp.all"),
            s.account.is_empty(),
            Command::Account(String::new()),
        ));
        for a in self.data.usage["accounts"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
        {
            let alias = text(a, "alias");
            let label = a["display_alias"].as_str().unwrap_or(alias);
            filters = filters.child(choice(
                format!("content-account-{alias}"),
                label,
                s.account == alias,
                Command::Account(alias.into()),
            ));
        }
        if let Some(folder) = self.content_folder() {
            filters = filters
                .child(choice(
                    "content-volume".into(),
                    &t!("adp.whole_pool"),
                    !s.folder,
                    Command::Scope(false),
                ))
                .child(choice(
                    "content-current".into(),
                    &t!("adp.this_folder"),
                    s.folder,
                    Command::Scope(true),
                ))
                .when(s.folder, |r| {
                    r.child(hint(folder.display().to_string()).truncate())
                });
        }
        let mut body = div()
            .child(query)
            .child(filters)
            .child(hint(t!("adp.search_privacy")));
        if !s.error.is_empty() {
            body = body.child(hint(&s.error).text_color(theme::danger()));
        }
        if !s.reply.is_null() {
            body = body.child(s.results(cx));
        }
        card(body)
    }
}
impl Search {
    fn results(&self, cx: &Context<Panel>) -> gpui::Div {
        const SIZE: usize = 10;
        let v = &self.reply;
        let items = v["items"].as_array().map_or(&[][..], Vec::as_slice);
        let mut progress = row().child(hint(format!(
            "{}  ·  {} {}",
            text(v, "root"),
            t!("adp.matches"),
            items.len()
        )));
        if v["truncated"] == true {
            progress = progress.child(dashboard::badge(t!("adp.search_window"), true));
        }
        if v["partial"] == true {
            progress = progress.child(dashboard::badge(t!("adp.search_partial"), true));
        }
        for a in v["accounts"].as_array().map_or(&[][..], Vec::as_slice) {
            let status = text(a, "state");
            let missing = number(a, "unindexed");
            let mut label = format!("{}  {}", text(a, "label"), state_name(status));
            if missing != 0 {
                use std::fmt::Write as _;
                let _ = write!(label, " · {} {missing}", t!("adp.not_indexed"));
            }
            progress = progress.child(dashboard::badge(label, status != "done" || missing > 0));
        }
        let mut body = div().flex().flex_col().gap(theme::s_4()).child(progress);
        if items.is_empty() && v["partial"] == false && v["truncated"] == false {
            body = body.child(hint(t!("adp.empty")));
        }
        for (i, item) in items.iter().enumerate().skip(self.offset).take(SIZE) {
            let path = text(item, "path");
            body = body.child(
                row()
                    .child(hint(text(item, "label")))
                    .child(
                        hint(path)
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .id(gpui::SharedString::from(format!("content-path-{i}")))
                            .tooltip(crate::workspace::tooltip(path.to_owned())),
                    )
                    .child(button(
                        format!("content-result-{i}"),
                        t!("adp.locate"),
                        Action::Go(Route::Reveal(path.into())),
                        cx,
                    )),
            );
        }
        let mut pager = row();
        if self.offset > 0 {
            pager = pager.child(button(
                "content-prev".into(),
                t!("adp.prev"),
                Action::Content(Command::Page(self.offset.saturating_sub(SIZE))),
                cx,
            ));
        }
        if self.offset + SIZE < items.len() {
            pager = pager.child(button(
                "content-next".into(),
                t!("adp.next"),
                Action::Content(Command::Page(self.offset + SIZE)),
                cx,
            ));
        }
        body.child(pager)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{px, size};
    #[gpui::test]
    fn explicit_submit_cancel_navigation_and_late_replies(cx: &mut gpui::TestAppContext) {
        cx.update(crate::text_input::bind_keys);
        let (requests, incoming) = flume::unbounded();
        let (panel, cx) = cx.add_window_view(|w, cx| {
            let mut p = Panel::new(Memory::default(), w, cx);
            p.data.usage=json!({"volume":"W:\\","mounted":true,"online":true,"accounts":[{"alias":"A"}],
                "capabilities":{"content_search_v1":1}});
            p.pos.path = Some(r"W:\docs".into());
            p.data.selected = Some(json!({"path":"W:\\docs","dir":true}));
            let mut s = Search::new(true, w, cx);
            s.requests = Some(requests);
            s.account = "A".into();
            s.term.update(cx, |term, cx| term.set_text("中文 account:B", cx));
            p.content = Some(s);
            p
        });
        cx.simulate_resize(size(px(1220.), px(900.)));
        cx.run_until_parked();
        assert!(incoming.is_empty());
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let (args, first) = incoming.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(
            args,
            json!({"term":"中文 account:B","account":"A","root":"W:\\docs","limit":100})
        );
        let button = cx.debug_bounds("content-cancel").unwrap().center();
        cx.simulate_click(button, gpui::Modifiers::none());
        cx.run_until_parked();
        let button = cx.debug_bounds("content-submit").unwrap().center();
        cx.simulate_click(button, gpui::Modifiers::none());
        cx.run_until_parked();
        let (next, second) = incoming.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(args, next);
        first.send(json!({"items":[{"id":"late"}]})).unwrap();
        cx.run_until_parked();
        panel.read_with(cx, |p, _| {
            let s = p.content.as_ref().unwrap();
            assert!(s.task.is_some() && s.reply.is_null());
        });
        panel.update_in(cx, |p, w, cx| {
            p.enter(Some(r"W:\other".into()), View::Files, w, cx);
        });
        second.send(json!({"items":[{"id":"old-folder"}]})).unwrap();
        cx.run_until_parked();
        panel.read_with(cx, |p, _| assert!(p.content.is_none()));
        assert!(incoming.is_empty());
    }

    #[gpui::test]
    fn typing_selection_and_reconnection_never_submit_a_query(cx: &mut gpui::TestAppContext) {
        let (panel,cx)=cx.add_window_view(|w,cx|{
            let mut p=Panel::new(Memory::default(),w,cx);
            p.data.usage=json!({"volume":"W:\\","mounted":true,"online":true,"accounts":[{"alias":"A"},{"alias":"B"}],
                "capabilities":{"transfer_center":1}});
            p.pos.path=Some(r"W:\docs".into());
            p.data.selected=Some(json!({"path":"W:\\docs","dir":true}));
            p
        });
        cx.simulate_resize(size(px(1260.), px(900.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("content-toggle").is_none());
        panel.update(cx, |p, cx| {
            p.data.usage["capabilities"]["content_search_v1"] = json!(1);
            cx.notify();
        });
        cx.run_until_parked();
        let open = cx.debug_bounds("content-toggle").unwrap().center();
        cx.simulate_click(open, gpui::Modifiers::none());
        cx.run_until_parked();
        panel.update(cx, |p, cx| {
            let s = p.content.as_ref().unwrap();
            s.term
                .update(cx, |term, cx| term.set_text("中文 account:B", cx));
        });
        cx.run_until_parked();
        for key in ["content-account-A", "content-volume", "content-current"] {
            let pos = cx.debug_bounds(key).unwrap().center();
            cx.simulate_click(pos, gpui::Modifiers::none());
            cx.run_until_parked();
        }
        panel.update(cx, |p, cx| {
            let s = p.content.as_ref().unwrap();
            assert!(s.task.is_none() && s.reply.is_null() && s.folder);
            assert_eq!(s.account, "A");
            p.data.usage["online"] = json!(false);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("content-submit").is_none());
        panel.update(cx, |p, cx| {
            p.data.usage["online"] = json!(true);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("content-submit").is_some());
        panel.read_with(cx, |p, cx| {
            let s = p.content.as_ref().unwrap();
            assert_eq!(s.term.read(cx).text(), "中文 account:B");
            assert!(s.task.is_none() && s.reply.is_null());
        });
    }
}
