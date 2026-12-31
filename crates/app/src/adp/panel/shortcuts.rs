// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Drive shortcuts are read-only .url entries. Creating one always goes
//! through an explicit physical account, a preview and a separate confirmation.
use super::*;
use crate::text_input::TextInput;
use gpui::{Entity, Focusable};

const MIME: &str = "application/vnd.google-apps.shortcut";

#[derive(Clone)]
pub(super) enum Command {
    Resolve,
    Locate,
    New,
    Account(String),
    Browse,
    Preview,
    Submit,
    Edit,
    Close,
}

struct Draft {
    name: Entity<TextInput>,
    folder: PathBuf,
    account: String,
    operation: String,
}

#[derive(Default)]
pub(super) struct State {
    draft: Option<Draft>,
    task: Option<work::Work>,
    reply: Value,
    error: String,
}

fn action(id: &str, label: impl Into<String>, cmd: Command, cx: &Context<Panel>) -> AnyElement {
    button(format!("link-{id}"), label, Action::Shortcut(cmd), cx)
}

impl Panel {
    fn link_supported(&self, v: &Value) -> bool {
        let Some(relative) = Path::new(text(v, "path"))
            .strip_prefix(text(&self.data.usage, "volume"))
            .ok()
        else {
            return false;
        };
        if relative
            .components()
            .next()
            .is_none_or(|p| p.as_os_str().eq_ignore_ascii_case("@Accounts"))
            || v["state"] != "clean"
            || text(v, "remote").is_empty()
        {
            return false;
        }
        let capability = if v["mime"] == MIME {
            "shortcut_resolve_v1"
        } else {
            "shortcut_create_v1"
        };
        self.data.usage["capabilities"][capability] == 1
    }

    pub(super) fn link_actions(
        &self,
        buttons: gpui::Div,
        v: &Value,
        cx: &Context<Self>,
    ) -> gpui::Div {
        if !self.link_supported(v) || self.link.is_some() {
            return buttons;
        }
        if v["mime"] == MIME {
            return buttons.child(action(
                "inspect",
                t!("adp.link_target"),
                Command::Resolve,
                cx,
            ));
        }
        if self.data.usage["online"] == true && !self.fetch.stale {
            return buttons.child(action("new", t!("adp.link_new"), Command::New, cx));
        }
        buttons
    }

    fn browse_link(&self, cx: &mut Context<Self>) {
        let Some(draft) = self.link.as_ref().and_then(|l| l.draft.as_ref()) else {
            return;
        };
        let operation = draft.operation.clone();
        let choice = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("adp.parent_path").into_owned().into()),
        });
        cx.spawn(async move |panel, cx| {
            let chosen = choice.await;
            let _ = panel.update(cx, |p, cx| {
                if let Some(state) = &mut p.link
                    && let Some(d) = &mut state.draft
                    && d.operation == operation
                {
                    match chosen {
                        Ok(Ok(Some(mut paths))) => {
                            if let Some(path) = paths.pop() {
                                d.folder = path;
                                state.error.clear();
                            }
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(e)) => state.error = e.to_string(),
                        Err(e) => state.error = e.to_string(),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn new_link(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(v) = &self.data.selected else {
            return;
        };
        let path = Path::new(text(v, "path"));
        let Some(folder) = path.parent() else {
            return;
        };
        let initial =
            if text(v, "mime").starts_with("application/vnd.google-apps.") && v["dir"] != true {
                path.file_stem()
            } else {
                path.file_name()
            }
            .unwrap_or_default()
            .to_string_lossy();
        let name = cx.new(|cx| {
            let mut field = TextInput::new(t!("col.name").into_owned(), cx).key_stop();
            field.set_text(initial.into_owned(), cx);
            field
        });
        window.focus(&name.focus_handle(cx), cx);
        self.link = Some(State {
            draft: Some(Draft {
                name,
                folder: folder.into(),
                account: String::new(),
                operation: super::super::operation_id(),
            }),
            ..State::default()
        });
    }

    pub(super) fn shortcut_command(
        &mut self,
        cmd: Command,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(cmd, Command::Close) {
            self.link = None;
            window.focus(&self.focus, cx);
            cx.notify();
            return;
        }
        let Some(v) = &self.data.selected else {
            return;
        };
        if !self.link_supported(v) || self.link.as_ref().is_some_and(|l| l.task.is_some()) {
            return;
        }
        let mut args = json!({"pool":self.data.usage["pool"],"path":v["path"],"remote":v["remote"],"id":v["id"]});
        match cmd {
            Command::New => self.new_link(window, cx),
            Command::Account(alias) => {
                if let Some(state) = &mut self.link
                    && let Some(d) = &mut state.draft
                {
                    d.account = alias;
                    state.error.clear();
                }
            }
            Command::Browse => self.browse_link(cx),
            Command::Edit => {
                if let Some(state) = &mut self.link
                    && let Some(d) = &mut state.draft
                {
                    state.reply = Value::Null;
                    d.operation = super::super::operation_id();
                    window.focus(&d.name.focus_handle(cx), cx);
                }
            }
            Command::Locate | Command::Resolve => {
                self.link = Some(State::default());
                self.run_link("shortcut.resolve", args, matches!(cmd, Command::Locate), cx);
            }
            Command::Preview | Command::Submit => {
                let Some(state) = &self.link else {
                    return;
                };
                let Some(d) = &state.draft else {
                    return;
                };
                if self.fetch.stale || self.data.usage["online"] != true || d.account.is_empty() {
                    return;
                }
                args["operation"] = json!(d.operation);
                args["account"] = json!(d.account);
                args["name"] = json!(d.name.read(cx).text().trim());
                args["folder"] = json!(d.folder);
                let method = if matches!(cmd, Command::Submit) {
                    if state.reply["state"] != "preview" {
                        return;
                    }
                    args["signature"] = state.reply["signature"].clone();
                    args["check_only"] = state.reply["existing"].clone();
                    "shortcut.create"
                } else {
                    "shortcut.preview"
                };
                self.run_link(method, args, false, cx);
            }
            Command::Close => unreachable!(),
        }
        cx.notify();
    }

    fn run_link(
        &mut self,
        method: &'static str,
        args: Value,
        locate: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(state) = &mut self.link else {
            return;
        };
        state.error.clear();
        state.reply = Value::Null;
        state.task = Some(work::run(
            cx,
            move |cancel| work::request(method, &args, cancel, Duration::from_secs(120)),
            move |p, result, cx| {
                let Some(state) = &mut p.link else {
                    return;
                };
                state.task = None;
                match result {
                    Ok(v) => {
                        if locate && let Some(path) = v["path"].as_str() {
                            cx.emit(CenterEvent::Reveal(path.into()));
                        }
                        state.reply = v;
                    }
                    Err(e) => {
                        state.error = e.to_string();
                        if method == "shortcut.create" {
                            state.reply = json!({"state":"unverified"});
                        }
                    }
                }
            },
        ));
    }
}

impl Panel {
    fn link_draft(&self, d: &Draft, window: &Window, cx: &Context<Self>) -> gpui::Div {
        let mut members = row().child(hint(t!("adp.link_owner")));
        for account in self.data.usage["accounts"]
            .as_array()
            .map_or(&[][..], Vec::as_slice)
        {
            if !matches!(text(account, "status"), "ready" | "low") {
                continue;
            }
            let alias = text(account, "alias");
            let label = account["display_alias"].as_str().unwrap_or(alias);
            let title = if d.account == alias {
                format!("✓ {label}")
            } else {
                label.into()
            };
            members = members.child(action(
                &format!("owner-{alias}"),
                title,
                Command::Account(alias.into()),
                cx,
            ));
        }
        let field = crate::components::field_frame(d.name.focus_handle(cx).is_focused(window))
            .flex_1()
            .min_w(theme::scaled_px(140.))
            .child(d.name.clone());
        let mut name = row().child(hint(t!("col.name"))).child(field);
        if self.fetch.stale || self.data.usage["online"] != true {
            name = name.child(hint(t!("adp.wait_online")));
        } else if !d.account.is_empty() {
            name = name.child(action(
                "preview",
                t!("adp.link_preview"),
                Command::Preview,
                cx,
            ));
        }
        div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(
                row()
                    .child(hint(d.folder.display().to_string()))
                    .child(action("folder", t!("settings.browse"), Command::Browse, cx)),
            )
            .child(members)
            .child(name)
    }

    fn link_confirmation(v: &Value, cx: &Context<Self>) -> gpui::Div {
        let mut details = div()
            .flex()
            .flex_col()
            .gap(theme::s_8())
            .child(hint(format!(
                "{} · {}   →   {} · {}  /  {}",
                text(v, "source"),
                text(v, "original"),
                text(v, "account"),
                text(v, "folder"),
                text(v, "name")
            )));
        if v["shared"] == true {
            details = details.child(hint(t!("adp.link_shared")).text_color(theme::danger()));
        }
        let title = if v["existing"] == true {
            t!("adp.link_check")
        } else {
            t!("adp.link_confirm")
        };
        details.child(
            row()
                .child(action("confirm", title, Command::Submit, cx))
                .child(action("edit", t!("adp.back"), Command::Edit, cx)),
        )
    }

    fn link_result(v: &Value, creating: bool, cx: &Context<Self>) -> gpui::Div {
        let mut detail = row();
        match text(v, "state") {
            "available" => {
                detail = detail.child(hint(format!(
                    "{}  ·  {}",
                    text(v, "account"),
                    text(v, "name")
                )));
                if let Some(path) = v["path"].as_str() {
                    detail = detail.child(hint(path)).child(action(
                        "locate",
                        t!("adp.locate"),
                        Command::Locate,
                        cx,
                    ));
                } else if google_url(text(v, "link")) {
                    detail = detail.child(button(
                        "link-web".into(),
                        t!("adp.web"),
                        Action::Open(text(v, "link").into()),
                        cx,
                    ));
                }
            }
            "confirmed" => {
                detail = detail.child(hint(t!("adp.link_created")));
                if let Some(path) = v["path"].as_str() {
                    detail = detail.child(hint(path)).child(button(
                        "link-result".into(),
                        t!("adp.locate"),
                        Action::Go(Route::Reveal(path.into())),
                        cx,
                    ));
                } else {
                    detail = detail.child(hint(t!("adp.not_indexed")));
                }
            }
            "inaccessible" => detail = detail.child(hint(t!("adp.link_inaccessible"))),
            "mismatch" => {
                detail = detail.child(hint(t!("adp.link_mismatch")).text_color(theme::danger()));
            }
            _ => detail = detail.child(hint(t!("adp.link_unknown"))),
        }
        if !creating || v["state"] != "confirmed" {
            let check = if creating {
                Command::Preview
            } else {
                Command::Resolve
            };
            detail = detail.child(action("check", t!("adp.recheck"), check, cx));
        }
        detail
    }

    pub(super) fn link_details(&self, window: &Window, cx: &Context<Self>) -> Option<gpui::Div> {
        let s = self.link.as_ref()?;
        let file = self.data.selected.as_ref()?;
        if !self.link_supported(file) {
            return None;
        }
        let title = if s.draft.is_some() {
            t!("adp.link_new")
        } else {
            t!("adp.link_target")
        };
        let mut details = div().child(row().child(heading(title)).child(action(
            "close",
            t!("props.close"),
            Command::Close,
            cx,
        )));
        if !s.error.is_empty() {
            details = details.child(hint(&s.error).text_color(theme::danger()));
        }
        if s.task.is_some() {
            details = details.child(hint(t!("adp.working")));
        } else if s.reply["state"] == "preview" {
            if self.fetch.stale || self.data.usage["online"] != true {
                details = details.child(hint(t!("adp.wait_online")));
            } else {
                details = details.child(Self::link_confirmation(&s.reply, cx));
            }
        } else if s.reply.is_null()
            && let Some(d) = &s.draft
        {
            details = details.child(self.link_draft(d, window, cx));
        } else {
            details = details.child(Self::link_result(&s.reply, s.draft.is_some(), cx));
        }
        Some(details)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{px, size};

    #[gpui::test]
    fn shortcut_preview_is_explicit_and_independent_of_target_lookup(
        cx: &mut gpui::TestAppContext,
    ) {
        let (panel, cx) = cx.add_window_view(|w, cx| {
            let mut p = Panel::new(Memory::default(), w, cx);
            p.data.usage = json!({"volume":"W:\\","online":true,"mounted":true,
                "accounts":[{"alias":"A","status":"ready"},{"alias":"B","status":"ready"}],
                "capabilities":{"transfer_center":1,"shortcut_resolve_v1":1}});
            p.pos.path = Some(r"W:\docs\名字.txt".into());
            p.data.selected = Some(json!({"path":p.pos.path,"id":"n","account":"A",
                "state":"clean","remote":"f","mime":"text/plain"}));
            p
        });
        cx.simulate_resize(size(px(1220.), px(1000.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("link-new").is_none());
        panel.update(cx, |p, cx| {
            p.data.usage["capabilities"]["shortcut_create_v1"] = json!(1);
            cx.notify();
        });
        cx.run_until_parked();
        let new = cx.debug_bounds("link-new").unwrap().center();
        cx.simulate_click(new, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("link-preview").is_none());
        let second = cx.debug_bounds("link-owner-B").unwrap().center();
        cx.simulate_click(second, gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(cx.debug_bounds("link-preview").is_some());
        assert!(cx.debug_bounds("link-confirm").is_none());
        panel.update(cx, |p, cx| {
            let state = p.link.as_mut().unwrap();
            let d = state.draft.as_ref().unwrap();
            assert_eq!(d.folder, Path::new(r"W:\docs"));
            assert_eq!(d.account, "B");
            assert_eq!(d.name.read(cx).text(), "名字.txt");
            assert!(state.task.is_none());
            state.reply =
                json!({"state":"preview","account":"B","source":"A","name":"test","shared":true});
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("link-confirm").is_some());
        let dismiss = cx.debug_bounds("link-close").unwrap().center();
        cx.simulate_click(dismiss, gpui::Modifiers::none());
        cx.run_until_parked();
        panel.update(cx, |p, cx| {
            assert!(p.link.is_none());
            p.data.usage["capabilities"]["shortcut_create_v1"] = json!(0);
            p.data.selected.as_mut().unwrap()["mime"] = json!(MIME);
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("link-inspect").is_some());
        assert!(cx.debug_bounds("link-new").is_none());
    }
}
