// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Owner-only local folders. Inputs and file pickers live here. App-data
//! transactions and encryption stay in the companion, never on a GPUI frame.
use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Form {
    #[default]
    List,
    Add,
    Recover,
    History,
    Restore,
    Rebind,
    Detach,
    Review,
}
pub(super) struct Fields {
    local: Entity<TextInput>,
    cloud: Entity<TextInput>,
    kit: Entity<TextInput>,
    password: Entity<TextInput>,
    repeat: Entity<TextInput>,
    items: Vec<Value>,
    selected: String,
    form: Form,
    mode: &'static str,
    plan: Value,
    versions: Vec<Value>,
    version: usize,
    location: Value,
    last_restored: Option<(String, String)>,
    working: bool,
    note: String,
}

fn input(label: Label, secret: bool, cx: &mut Cx<'_>) -> Entity<TextInput> {
    cx.new(|cx| {
        let mut field = TextInput::new(label.into_owned(), cx).key_stop();
        if secret {
            field.set_masked(true, cx);
        }
        field
    })
}
impl Fields {
    pub(super) fn new(cx: &mut Cx<'_>) -> Self {
        Self {
            local: input(t!("adp.app_local"), false, cx),
            cloud: input(t!("adp.app_cloud"), false, cx),
            kit: input(t!("adp.app_kit"), false, cx),
            password: input(t!("adp.app_password"), true, cx),
            repeat: input(t!("adp.app_repeat"), true, cx),
            items: vec![],
            selected: String::new(),
            form: Form::List,
            mode: "sync",
            plan: Value::Null,
            versions: vec![],
            version: 0,
            location: Value::Null,
            last_restored: None,
            working: false,
            note: String::new(),
        }
    }
    fn clear_secrets(&mut self, cx: &mut Cx<'_>) {
        // Drop the editor, including its undo history.
        self.password = input(t!("adp.app_password"), true, cx);
        self.repeat = input(t!("adp.app_repeat"), true, cx);
    }
    fn current(&self) -> Option<&Value> {
        self.items.iter().find(|v| v["id"] == self.selected)
    }
    fn change(&mut self, id: String) {
        if self.selected != id {
            self.selected = id;
            self.versions.clear();
            self.version = 0;
            self.last_restored = None;
            self.note.clear();
        }
    }
    fn update(&mut self, list: &Value) {
        let selected = self.selected.clone();
        self.items = slice(list, "items").to_vec();
        if self.current().is_none() {
            let first = self
                .items
                .first()
                .map_or_default(|v| value(v, "id").to_owned());
            self.change(first);
        }
        if self.selected != selected && !matches!(self.form, Form::Add | Form::Recover) {
            self.form = Form::List;
            self.plan = Value::Null;
        }
    }
}
impl State {
    pub(in crate::workspace::settings_panel) fn supports_apps(&self) -> bool {
        self.status["capabilities"]["bindings_v1"] == 1
    }
}
pub(in crate::workspace::settings_panel) fn supports_applications(p: &Page<'_>) -> bool {
    p.panel.drive.supports_apps()
}
fn app_mode(name: &str) -> Label {
    match name {
        "mapping" => t!("adp.app_map"),
        "hana" => t!("adp.app_hana"),
        _ => t!("adp.app_sync"),
    }
}
fn stamp(panel: &SettingsPanel, time: &Value) -> String {
    time.as_u64().filter(|n| *n > 0).map_or_else(
        || "—".to_owned(),
        |ms| {
            panel
                .shell
                .format_time_long(std::time::UNIX_EPOCH + Duration::from_millis(ms))
        },
    )
}
impl SettingsPanel {
    pub(super) fn reload_applications(&mut self, cx: &mut Cx<'_>) {
        if !self.drive.supports_apps() || slice(&self.drive.status, "bindings").is_empty() {
            self.drive.apps.items.clear();
        } else if !cfg!(test) {
            self.application_request("binding.list", json!({}), cx);
        }
    }
    fn application_request(&mut self, method: &'static str, args: Value, cx: &mut Cx<'_>) {
        let d = &mut self.drive;
        if d.apps.working || !d.supports_apps() {
            return;
        }
        d.apps.working = true;
        if method != "binding.list" {
            d.error = false;
            d.message.clear();
            d.apps.note.clear();
        }
        let (send, reply) = flume::bounded(1);
        crate::explorer::spawn_thread("drive-application", move || {
            let result = adp::binding(method, &args);
            let list = if result.is_ok()
                && matches!(
                    method,
                    "binding.apply" | "binding.control" | "binding.rebind" | "binding.recover"
                ) {
                Some(adp::binding("binding.list", &json!({})))
            } else {
                None
            };
            let _ = send.send((result, list));
        });
        cx.spawn(async move |this, cx| {
            let result = reply.recv_async().await;
            let _ = this.update(cx, |panel, cx| {
                panel.drive.apps.working = false;
                let Ok((reply, list)) = result else {
                    panel.fail_drive(t!("adp.unreachable"), cx);
                    return;
                };
                match reply {
                    Err(e) => panel.fail_drive(explain(&e.to_string()), cx),
                    Ok(data) => {
                        panel.application_reply(method, &data, cx);
                        match list {
                            Some(Ok(rows)) => panel.drive.apps.update(&rows),
                            Some(Err(e)) => panel.fail_drive(e, cx),
                            None => {}
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
    fn application_reply(&mut self, method: &str, data: &Value, cx: &mut Cx<'_>) {
        let a = &mut self.drive.apps;
        match method {
            "binding.list" => a.update(data),
            "binding.preview" | "binding.restorePreview" => a.plan = data.clone(),
            "binding.location" => {
                a.location = data.clone();
                if let [root] = slice(data, "roots")
                    && let Some(path) = root.as_str()
                {
                    put(&a.local, path.to_owned(), cx);
                }
            }
            "binding.versions" | "binding.recover" => {
                let list = if method == "binding.recover" {
                    a.change(value(&data["binding"], "id").to_owned());
                    &data["versions"]
                } else {
                    data
                };
                a.versions = slice(list, "items").to_vec();
                a.version = 0;
                a.form = Form::History;
            }
            "binding.restore" => {
                a.plan = Value::Null;
                a.form = Form::List;
                let path = value(data, "target");
                a.last_restored = Some((value(data, "version").to_owned(), path.to_owned()));
                a.note = format!("{}  ·  {path}", t!("adp.app_restored"));
            }
            _ => {
                if data["id"].is_string() {
                    a.change(value(data, "id").to_owned());
                }
                a.form = Form::List;
                a.plan = Value::Null;
                if method == "binding.rebind" {
                    a.last_restored = None;
                }
                a.note = t!("adp.done").into_owned();
            }
        }
    }
    fn edit_application(&mut self, form: Form, cx: &mut Cx<'_>) {
        let a = &mut self.drive.apps;
        a.form = form;
        a.plan = if form == Form::Review {
            a.current()
                .map_or(Value::Null, |b| b["detail"]["confirm"].clone())
        } else {
            Value::Null
        };
        a.note.clear();
        a.clear_secrets(cx);
        self.drive.message.clear();
        self.drive.error = false;
        if matches!(form, Form::Add | Form::Recover) {
            put(&a.local, String::new(), cx);
            put(&a.kit, String::new(), cx);
            a.location = Value::Null;
            a.mode = if form == Form::Recover {
                "hana"
            } else {
                "sync"
            };
            let cloud = if form == Form::Recover {
                format!(
                    r"{}:\{}\Hana-CN",
                    value(&self.drive.status["settings"], "letter"),
                    t!("adp.apps")
                )
            } else {
                String::new()
            };
            put(&a.cloud, cloud, cx);
        } else if form == Form::Rebind {
            let path = a
                .last_restored
                .as_ref()
                .map_or_default(|(_, path)| path.clone());
            put(&a.local, path, cx);
        } else if form == Form::Restore {
            put(&a.local, String::new(), cx);
        }
        self.drive.jump("cloud-applications");
        cx.notify();
    }
    fn app_control(&mut self, action: &str, cx: &mut Cx<'_>) {
        let a = &self.drive.apps;
        let Some(row) = a.current() else { return };
        if a.form == Form::Review && row["detail"]["confirm"] != a.plan {
            self.fail_drive(t!("adp.app_stale"), cx);
            return;
        }
        let mut request = json!({"id":row["id"],"revision":row["revision"],"op":adp::operation_id(),
            "action":action,"confirm":row["detail"]["confirm"]});
        let method = if action == "rebind" {
            let local = a.local.read(cx).text().trim();
            request["local"] = json!(local);
            if let Some((version, target)) = &a.last_restored
                && local == target
            {
                request["version"] = json!(version);
            }
            "binding.rebind"
        } else {
            "binding.control"
        };
        self.application_request(method, request, cx);
    }
    fn enroll_application(&mut self, cx: &mut Cx<'_>) {
        let a = &mut self.drive.apps;
        let mut args = json!({"token":a.plan["token"]});
        let recovery = a.form == Form::Recover;
        if a.mode == "hana" {
            let secret = a.password.read(cx).text();
            if secret.chars().count() < 12 || (!recovery && secret != a.repeat.read(cx).text()) {
                self.fail_drive(t!("adp.app_secret_error"), cx);
                return;
            }
            args["kit"] = json!(a.kit.read(cx).text().trim());
            args["passphrase"] = json!(secret);
            args["cloud"] = json!(a.cloud.read(cx).text().trim());
            a.clear_secrets(cx);
        }
        self.application_request(
            if recovery {
                "binding.recover"
            } else {
                "binding.apply"
            },
            args,
            cx,
        );
    }
}

fn explain(error: &str) -> String {
    let message = error.to_lowercase();
    let known = [
        ("preview changed", "adp.app_stale"),
        ("expired", "adp.app_stale"),
        ("not enough", "adp.app_space"),
        ("enough free space", "adp.app_space"),
        ("overlap", "adp.app_overlap"),
        ("local root unavailable", "adp.app_root_missing"),
        ("reparse", "adp.app_links"),
        ("junctions", "adp.app_links"),
        ("hana_home", "adp.app_wrong_home"),
        ("cn profile", "adp.app_wrong_home"),
        ("recovery kit", "adp.app_kit_error"),
        ("decrypt", "adp.app_kit_error"),
        ("changed before publication", "adp.app_changed"),
        ("changed during encryption", "adp.app_changed"),
        ("sync busy", "adp.app_busy"),
        ("new folder", "adp.app_new_folder"),
    ];
    known
        .iter()
        .find(|(needle, _)| message.contains(needle))
        .map_or_else(|| error.to_owned(), |(_, key)| t!(*key).into_owned())
}
#[derive(Clone, Copy)]
enum PathKind {
    Local,
    Cloud,
    Kit,
    KitFile,
    Restore,
}
fn path_control(
    kind: PathKind,
    id: &'static str,
    title: Label,
    p: &Page<'_>,
    cx: &Cx<'_>,
) -> AnyElement {
    let a = &p.panel.drive.apps;
    let target = match kind {
        PathKind::Cloud => &a.cloud,
        PathKind::Kit | PathKind::KitFile => &a.kit,
        _ => &a.local,
    };
    let input = target.clone();
    let caption = title.clone();
    let browse = button(id, t!("adp.app_choose"), cx, move |_, _, cx| {
        let file = matches!(kind, PathKind::KitFile);
        let result = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: file,
            directories: !file,
            multiple: false,
            prompt: Some(caption.clone().into_owned().into()),
        });
        let input = input.clone();
        cx.spawn(async move |panel, cx| {
            let choice = result.await;
            let _ = panel.update(cx, |panel, cx| match choice {
                Ok(Ok(Some(paths))) => {
                    if let Some(path) = paths.first() {
                        let stamp = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_secs();
                        let selected = match kind {
                            PathKind::Kit => path.join(format!("Hana-CN-{stamp}.age")),
                            PathKind::Restore => path.join(format!("Hana-CN-{stamp}")),
                            _ => path.clone(),
                        };
                        put(&input, selected.to_string_lossy().into_owned(), cx);
                        panel.drive.apps.plan = Value::Null;
                        cx.notify();
                    }
                }
                Ok(Ok(None)) => {}
                Ok(Err(e)) => panel.fail_drive(e, cx),
                Err(e) => panel.fail_drive(e, cx),
            });
        })
        .detach();
    });
    sub_row(title, line([controls::editor(target, p, cx, 315.), browse]))
}
fn open_form(id: &'static str, label: Label, form: Form, cx: &Cx<'_>) -> AnyElement {
    button(id, label, cx, move |panel, _, cx| {
        panel.edit_application(form, cx);
    })
}
fn cancel(cx: &Cx<'_>) -> AnyElement {
    open_form("app-cancel", t!("confirm.cancel"), Form::List, cx)
}
fn detail(label: Label, description: String, control: AnyElement) -> AnyElement {
    card(None, label.into_owned(), Some(description.into()), control)
}
fn blank() -> AnyElement {
    div().into_any_element()
}
fn secrets(p: &Page<'_>, cx: &Cx<'_>, rows: &mut Vec<AnyElement>) {
    let a = &p.panel.drive.apps;
    let restore = a.form == Form::Recover;
    rows.push(path_control(
        if restore {
            PathKind::KitFile
        } else {
            PathKind::Kit
        },
        "app-pick-kit",
        t!("adp.app_kit"),
        p,
        cx,
    ));
    rows.push(detail(
        t!("adp.app_password"),
        t!("adp.app_secret_help").into_owned(),
        field(&a.password, p, cx),
    ));
    if !restore {
        rows.push(sub_row(t!("adp.app_repeat"), field(&a.repeat, p, cx)));
    }
}
fn preview_form(p: &Page<'_>, cx: &Cx<'_>, rows: &mut Vec<AnyElement>) {
    let a = &p.panel.drive.apps;
    let plan = &a.plan;
    let record = &plan["binding"];
    let path = format!("{}\n{}", value(record, "local"), value(record, "cloud"));
    rows.push(detail(t!("adp.app_first"), path, blank()));
    let stat = format!(
        "{} {}  ·  {} {}  ·  {} {}\n{} {}  ·  {} {}",
        t!("adp.files"),
        plan["local"],
        t!("adp.app_remote_count"),
        plan["cloud"],
        t!("adp.app_duplicates"),
        plan["same_name"],
        t!("adp.app_free_local"),
        size(plan, "local_free"),
        t!("adp.free"),
        size(plan, "available")
    );
    let mut info = if a.mode == "hana" {
        format!(
            "{} {}  ·  {}",
            t!("adp.app_source_size"),
            size(plan, "local_bytes"),
            t!("adp.app_seal")
        )
    } else {
        format!(
            "{} {}  ·  {} {}  ·  {}",
            t!("adp.upload"),
            size(plan, "upload"),
            t!("adp.download"),
            size(plan, "download"),
            t!("adp.app_no_delete")
        )
    };
    let mut placement = std::collections::BTreeMap::new();
    for item in slice(plan, "placement") {
        let target = item[1].as_str().unwrap_or("—");
        *placement.entry(target).or_insert(0usize) += 1;
    }
    if !placement.is_empty() {
        info.push('\n');
        info.push_str(
            &placement
                .iter()
                .map(|(k, n)| format!("{k} × {n}"))
                .collect::<Vec<_>>()
                .join("  ·  "),
        );
    }
    let can_enable = plan["pending"] == 0
        && slice(plan, "unavailable").is_empty()
        && !placement.contains_key("—");
    if !can_enable {
        info.push('\n');
        info.push_str(&t!("adp.app_not_ready"));
    }
    rows.push(detail(
        t!("adp.app_estimate"),
        format!("{stat}\n{info}"),
        blank(),
    ));
    if a.mode == "hana" {
        secrets(p, cx, rows);
    }
    rows.push(sub_row(
        app_mode(a.mode),
        line([
            cancel(cx),
            button("app-back", t!("adp.app_edit"), cx, |panel, _, cx| {
                panel.drive.apps.plan = Value::Null;
                panel.drive.apps.clear_secrets(cx);
                cx.notify();
            }),
            needs(
                can_enable,
                button("app-apply", t!("adp.app_enable"), cx, |panel, _, cx| {
                    panel.enroll_application(cx);
                }),
            ),
        ]),
    ));
}
fn recovery_form(p: &Page<'_>, cx: &Cx<'_>, rows: &mut Vec<AnyElement>) {
    rows.push(path_control(
        PathKind::Cloud,
        "app-archive",
        t!("adp.app_cloud"),
        p,
        cx,
    ));
    secrets(p, cx, rows);
    rows.push(detail(
        t!("adp.app_recover"),
        t!("adp.app_read_only").into_owned(),
        line([
            cancel(cx),
            button("app-open-kit", t!("adp.app_history"), cx, |panel, _, cx| {
                panel.enroll_application(cx);
            }),
        ]),
    ));
}
fn new_binding(p: &Page<'_>, cx: &mut Cx<'_>, rows: &mut Vec<AnyElement>) {
    let d = &p.panel.drive;
    let a = &d.apps;
    if !a.plan.is_null() {
        return preview_form(p, cx, rows);
    }
    if a.form == Form::Recover {
        return recovery_form(p, cx, rows);
    }
    let mut choices = vec![("sync", app_mode("sync"))];
    if d.status["capabilities"]["directory_mapping_v1"] == 1 && d.cfg()["mount_type"] == "disk" {
        choices.push(("mapping", app_mode("mapping")));
    }
    if d.status["capabilities"]["version_sync_v1"] == 1 {
        choices.push(("hana", app_mode("hana")));
    }
    let help = match a.mode {
        "mapping" => t!("adp.app_map_help"),
        "hana" => t!("adp.app_hana_help"),
        _ => t!("adp.app_sync_help"),
    };
    rows.push(detail(
        t!("adp.app_mode"),
        help.into_owned(),
        select("app-mode", &choices, a.mode, p, cx, |mode, panel, cx| {
            let drive = value(panel.drive.cfg(), "letter");
            let cloud = if mode == "hana" {
                format!(r"{drive}:\{}\Hana-CN", t!("adp.apps"))
            } else {
                String::new()
            };
            let fields = &mut panel.drive.apps;
            fields.mode = mode;
            put(&fields.local, String::new(), cx);
            put(&fields.cloud, cloud, cx);
            if mode == "hana" {
                panel.application_request("binding.location", json!({}), cx);
            }
            cx.notify();
        }),
    ));
    if a.mode == "hana" && !a.location.is_null() {
        let info = &a.location;
        let mut parts = vec![value(info, "version").to_string()];
        for root in slice(info, "roots") {
            if let Some(s) = root.as_str() {
                parts.push(s.to_string());
            }
        }
        for key in ["user", "machine"] {
            if let Some(v) = info[key].as_str() {
                parts.push(format!("HANA_HOME  {v}"));
            }
        }
        rows.push(detail(t!("adp.app_active"), parts.join("\n"), blank()));
    }
    rows.push(path_control(
        PathKind::Local,
        "app-pick-local",
        t!("adp.app_local"),
        p,
        cx,
    ));
    rows.push(path_control(
        PathKind::Cloud,
        "app-pick-cloud",
        t!("adp.app_cloud"),
        p,
        cx,
    ));
    rows.push(detail(t!("adp.app_first"),t!("adp.app_preview_help").into_owned(),line([
        cancel(cx),
        button("app-preview",t!("adp.review"),cx,|panel,_,cx|{
            let f=&panel.drive.apps;
            let args=json!({"mode":f.mode,"local":f.local.read(cx).text().trim(),"cloud":f.cloud.read(cx).text().trim()});
            panel.application_request("binding.preview",args,cx);
        })
    ])));
}

fn control(id: &'static str, label: Label, action: &'static str, cx: &Cx<'_>) -> AnyElement {
    button(id, label, cx, move |panel, _, cx| {
        panel.app_control(action, cx);
    })
}
fn show_versions(p: &Page<'_>, cx: &Cx<'_>, rows: &mut Vec<AnyElement>) {
    let a = &p.panel.drive.apps;
    let Some(item) = a.versions.get(a.version) else {
        rows.push(detail(
            t!("adp.app_history"),
            t!("adp.app_no_versions").into_owned(),
            cancel(cx),
        ));
        return;
    };
    version_card(item, p, cx, rows);
    if a.form == Form::History {
        rows.push(sub_row(
            t!("adp.app_restore"),
            line([
                cancel(cx),
                needs(
                    item["ready"] == true,
                    open_form("app-restore", t!("adp.restore"), Form::Restore, cx),
                ),
            ]),
        ));
    } else if a.plan.is_null() {
        rows.push(path_control(
            PathKind::Restore,
            "app-restore-target",
            t!("adp.app_local"),
            p,
            cx,
        ));
        rows.push(detail(t!("adp.app_restore"),t!("adp.app_new_folder").into_owned(),line([
            cancel(cx),button("app-restore-preview",t!("adp.review"),cx,|panel,_,cx|{
                let fields=&panel.drive.apps;
                let args=json!({"id":fields.selected,"version":fields.versions[fields.version]["id"],
                    "target":fields.local.read(cx).text().trim()});
                panel.application_request("binding.restorePreview",args,cx);
            })
        ])));
    } else {
        rows.push(detail(
            t!("adp.app_restore"),
            format!(
                "{}\n{}  ·  {}",
                value(&a.plan, "target"),
                size(&a.plan, "bytes"),
                t!("adp.app_new_folder")
            ),
            line([
                cancel(cx),
                button(
                    "app-restore-confirm",
                    t!("adp.restore"),
                    cx,
                    |panel, _, cx| {
                        let token = panel.drive.apps.plan["token"].clone();
                        panel.application_request("binding.restore", json!({"token":token}), cx);
                    },
                ),
            ]),
        ));
    }
}
fn version_card(item: &Value, p: &Page<'_>, cx: &Cx<'_>, rows: &mut Vec<AnyElement>) {
    let a = &p.panel.drive.apps;
    let options: Vec<(usize, Label)> = a
        .versions
        .iter()
        .enumerate()
        .map(|(ix, v)| {
            let time = stamp(p.panel, &v["created"]);
            let short = &value(v, "id").chars().take(6).collect::<String>();
            (ix, format!("{time}  ·  {short}").into())
        })
        .collect();
    let accounts = slice(item, "accounts")
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    let status = if item["ready"] == true {
        t!("adp.ready")
    } else if item["phase"] == "staged" {
        t!("adp.pending")
    } else {
        t!("adp.app_missing")
    };
    let info = format!(
        "{}  ·  {} {}  ·  {}  ·  {} {}\n{} {}  ·  {} {}  ·  {} {}",
        status,
        t!("adp.files"),
        item["files"],
        size(item, "bytes"),
        t!("adp.upload"),
        size(item, "added"),
        t!("adp.accounts"),
        accounts,
        t!("adp.app_active"),
        value(item, "application"),
        t!("adp.app_last_restore"),
        stamp(p.panel, &item["last_restore"])
    );
    rows.push(detail(
        t!("adp.app_history"),
        info,
        select(
            "app-history",
            &options,
            a.version,
            p,
            cx,
            |ix, panel, cx| {
                let a = &mut panel.drive.apps;
                a.version = ix;
                a.plan = Value::Null;
                a.form = Form::History;
                cx.notify();
            },
        ),
    ));
}
fn binding_actions(record: &Value, p: &Page<'_>, cx: &Cx<'_>) -> Vec<AnyElement> {
    let a = &p.panel.drive.apps;
    let mode = value(record, "mode");
    let phase = value(record, "phase");
    let mut actions = vec![];
    if a.form == Form::List {
        if a.items.len() > 1 {
            let current = a
                .items
                .iter()
                .position(|v| v["id"] == a.selected)
                .unwrap_or_default();
            let options: Vec<(usize, Label)> = a
                .items
                .iter()
                .enumerate()
                .map(|(i, v)| {
                    (
                        i,
                        format!("{}  ·  {}", value(v, "name"), value(v, "cloud")).into(),
                    )
                })
                .collect();
            actions.push(select(
                "app-select",
                &options,
                current,
                p,
                cx,
                |ix, panel, cx| {
                    let fields = &mut panel.drive.apps;
                    let Some(row) = fields.items.get(ix) else {
                        return;
                    };
                    let id = value(row, "id").to_owned();
                    fields.change(id);
                    cx.notify();
                },
            ));
        }
        let paused = record["paused"] == true;
        if record["recovery_only"] != true {
            if !paused {
                actions.push(control(
                    "app-sync",
                    if mode == "hana" {
                        t!("adp.app_create")
                    } else {
                        t!("adp.sync")
                    },
                    "sync",
                    cx,
                ));
            }
            actions.push(if paused {
                control("app-resume", t!("adp.resume"), "resume", cx)
            } else {
                control("app-pause", t!("adp.pause"), "pause", cx)
            });
        }
        if mode == "hana" {
            actions.push(button(
                "app-versions",
                t!("adp.app_history"),
                cx,
                |panel, _, cx| {
                    panel.application_request(
                        "binding.versions",
                        json!({"id":panel.drive.apps.selected}),
                        cx,
                    );
                },
            ));
        }
        if record["mapped"] != true {
            actions.push(open_form(
                "app-rebind",
                t!("adp.app_rebind"),
                Form::Rebind,
                cx,
            ));
        }
        actions.push(open_form(
            "app-detach",
            t!("adp.app_detach"),
            Form::Detach,
            cx,
        ));
        if matches!(phase, "deletions" | "conflict" | "missing_member") {
            actions.push(open_form("app-review", t!("adp.review"), Form::Review, cx));
        }
    }
    actions
}
fn selected_binding(p: &Page<'_>, cx: &Cx<'_>, rows: &mut Vec<AnyElement>) {
    let d = &p.panel.drive;
    let a = &d.apps;
    let Some(record) = a.current() else { return };
    let mode = value(record, "mode");
    let phase = value(record, "phase");
    let status = &record["detail"];
    let name = value(record, "name");
    let heading = format!(
        "{name}  ·  {}  ·  {}",
        app_mode(mode),
        adp::binding_phase(phase)
    );
    let mut info = format!(
        "{}\n{}\n{} {}  ·  {} {}",
        value(record, "local"),
        value(record, "cloud"),
        t!("adp.app_last"),
        stamp(p.panel, &record["last_success"]),
        t!("adp.pending"),
        status["pending"].as_u64().unwrap_or_default()
    );
    if mode == "hana" {
        use std::fmt::Write as _;
        let _ = write!(
            info,
            "\n{}  ·  {} {}  ·  {}  ·  {} {}",
            value(record, "version"),
            t!("adp.app_history"),
            status["versions"].as_u64().unwrap_or_default(),
            size(status, "bytes"),
            t!("adp.app_last_restore"),
            stamp(p.panel, &status["last_restore"])
        );
        if status["pending_bytes"].is_u64() {
            let _ = write!(
                info,
                "\n{} {}",
                t!("adp.app_batch_left"),
                size(status, "pending_bytes")
            );
        }
        if let Some(start) = status["unprotected_since"].as_u64().filter(|&ms| ms > 0) {
            let last = std::time::UNIX_EPOCH + Duration::from_millis(start);
            let seconds = last.elapsed().unwrap_or_default().as_secs();
            let _ = write!(
                info,
                "\n{}  {}:{:02}:{:02}",
                t!("adp.app_since_copy"),
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60
            );
        }
    }
    if let Some(reason) = status["reason"].as_str() {
        info.push('\n');
        info.push_str(&explain(reason));
    }
    let actions = binding_actions(record, p, cx);
    rows.push(card(
        Icon::CloudSyncing,
        heading,
        Some(info.into()),
        line(actions),
    ));
    binding_form(record, p, cx, rows);
}
fn binding_form(record: &Value, p: &Page<'_>, cx: &Cx<'_>, rows: &mut Vec<AnyElement>) {
    let a = &p.panel.drive.apps;
    let phase = value(record, "phase");
    let status = &record["detail"];
    match a.form {
        Form::Review => {
            let mut names = status["decisions"]
                .as_object()
                .map_or_else(Vec::new, |v| v.keys().cloned().collect());
            let (label, action) = match phase {
                "deletions" => (t!("adp.app_delete"), "approve"),
                "conflict" => (t!("adp.app_both"), "keep_both"),
                "missing_member" => {
                    names = slice(status, "unavailable")
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect();
                    if names.is_empty() {
                        names.push(t!("adp.app_new_members").into_owned());
                    }
                    (t!("adp.app_members"), "accept_members")
                }
                _ => {
                    rows.push(sub_row(t!("adp.app_stale"), cancel(cx)));
                    return;
                }
            };
            let enabled = phase != "missing_member" || slice(status, "unavailable").is_empty();
            rows.push(detail(
                label,
                names.join("\n"),
                line([
                    cancel(cx),
                    needs(enabled, control("app-approve", t!("adp.apply"), action, cx)),
                ]),
            ));
        }
        Form::Detach => {
            let help = if record["mapped"] == true {
                t!("adp.app_unmap")
            } else {
                t!("adp.app_keep")
            };
            rows.push(detail(
                t!("adp.app_detach"),
                help.into_owned(),
                line([
                    cancel(cx),
                    control("app-confirm-detach", t!("adp.app_detach"), "detach", cx),
                ]),
            ));
        }
        Form::History | Form::Restore => show_versions(p, cx, rows),
        Form::Rebind => {
            rows.push(path_control(
                PathKind::Local,
                "app-new-path",
                t!("adp.app_local"),
                p,
                cx,
            ));
            rows.push(detail(
                t!("adp.app_rebind"),
                t!("adp.app_rebind_help").into_owned(),
                line([
                    cancel(cx),
                    control("app-confirm-rebind", t!("adp.apply"), "rebind", cx),
                ]),
            ));
        }
        _ => {}
    }
}

pub(in crate::workspace::settings_panel) fn applications(
    p: &Page<'_>,
    cx: &mut Cx<'_>,
) -> AnyElement {
    let state = &p.panel.drive;
    let a = &state.apps;
    let mut rows = vec![];
    let mut actions = vec![];
    if a.form == Form::List {
        actions.push(open_form("app-add", t!("adp.app_add"), Form::Add, cx));
        if state.status["capabilities"]["version_sync_v1"] == 1 {
            actions.push(open_form(
                "app-recover",
                t!("adp.app_recover"),
                Form::Recover,
                cx,
            ));
        }
        actions.push(button(
            "app-refresh",
            t!("adp.refresh"),
            cx,
            |panel, _, cx| {
                panel.application_request("binding.list", json!({}), cx);
            },
        ));
        actions.push(button("app-center", t!("adp.center"), cx, |_, _, cx| {
            cx.emit(super::super::SettingsEvent::CloudCenter);
        }));
    }
    let hint = if a.working {
        t!("adp.working")
    } else if a.note.is_empty() {
        t!("adp.app_intro")
    } else {
        a.note.clone().into()
    };
    rows.push(card(Icon::Cloud, t!("adp.apps"), Some(hint), line(actions)));
    if matches!(a.form, Form::Add | Form::Recover) {
        new_binding(p, cx, &mut rows);
    } else {
        selected_binding(p, cx, &mut rows);
    }
    needs(!a.working && state.available(), stack(rows))
}
