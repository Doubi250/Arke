// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use super::*;

fn meter(account: &Value) -> AnyElement {
    let total = account["capacity"].as_f64().unwrap_or_default();
    let used = account["used"].as_f64().unwrap_or_default();
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Only the width of the filled bar uses a clamped fraction"
    )]
    let ratio = if total > 0. {
        (used / total).clamp(0., 1.) as f32
    } else {
        0.
    };
    div()
        .h(theme::s_4())
        .w(theme::scaled_px(132.))
        .rounded(theme::r_4())
        .bg(theme::line())
        .child(
            div()
                .h_full()
                .w(gpui::relative(ratio))
                .rounded(theme::r_4())
                .bg(theme::usage_fill(ratio)),
        )
        .into_any_element()
}
fn alias_options(d: &State, others: bool) -> Vec<(usize, Label)> {
    d.accounts()
        .iter()
        .enumerate()
        .filter(|(_, a)| !others || a["alias"] != d.current)
        .map(|(i, a)| (i, Label::Owned(value(a, "display_alias").to_owned())))
        .collect()
}
fn consent(cx: &Cx<'_>) -> AnyElement {
    stack([
        card(
            Icon::Cloud,
            t!("adp.full_access"),
            Some(t!("adp.data_use")),
            button("drive-policy", t!("adp.privacy"), cx, |_, _, cx| {
                cx.open_url("https://doubi250.github.io/Arke/privacy.html");
            }),
        ),
        sub_row(
            t!("adp.members"),
            line([
                button(
                    "drive-consent-cancel",
                    t!("confirm.cancel"),
                    cx,
                    |this, _, cx| {
                        this.drive.login = None;
                        cx.notify();
                    },
                ),
                button(
                    "drive-consent",
                    t!("adp.continue_google"),
                    cx,
                    |this, _, cx| {
                        if let Some(alias) = this.drive.login.take() {
                            let command = if alias.is_empty() {
                                Action::Cli(vec!["account".into(), "add".into()])
                            } else {
                                login(alias)
                            };
                            this.request_drive(command, cx);
                        }
                    },
                ),
            ]),
        ),
    ])
}

fn login(alias: String) -> Action {
    Action::Cli(vec![
        "account".into(),
        "add".into(),
        "--alias".into(),
        alias,
    ])
}

fn account_rows(d: &State) -> Vec<AnyElement> {
    let mut rows = Vec::new();
    for a in d.accounts() {
        let title = format!(
            "{}{}",
            value(a, "display_alias"),
            if a["primary"] == true {
                t!("adp.primary")
            } else {
                "".into()
            }
        );
        let auth = if a["full_scope"] == true || d.status["demo"] == true {
            t!("adp.full_access")
        } else {
            t!("adp.old_scope")
        };
        let state = adp::panel::state_name(value(a, "status"));
        let email = value(a, "email");
        let prefix = if email.is_empty() {
            String::new()
        } else {
            format!("{email}  ·  ")
        };
        let info = format!(
            "{prefix}{state}  ·  {auth}\n{} / {}  ·  {} {}  ·  {} {}",
            size(a, "used"),
            size(a, "capacity"),
            t!("adp.available"),
            size(a, "available"),
            t!("adp.reserve"),
            size(a, "reserve")
        );
        rows.push(card(Icon::Cloud, title, Some(info.into()), meter(a)));
        if !value(a, "message").is_empty() {
            rows.push(
                div()
                    .px(theme::s_16())
                    .text_color(theme::danger())
                    .text_size(theme::fs_12())
                    .child(value(a, "message").to_owned())
                    .into_any_element(),
            );
        }
    }
    rows
}

pub(in crate::workspace::settings_panel) fn members(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    let d = &p.panel.drive;
    let mut rows = account_rows(d);
    if let Some(a) = d.member() {
        let current = d
            .accounts()
            .iter()
            .position(|r| r["alias"] == d.current)
            .unwrap_or_default();
        let picker = select(
            "pool-active",
            &alias_options(d, false),
            current,
            p,
            cx,
            |ix, this, cx| {
                let key = value(&this.drive.accounts()[ix], "alias").to_owned();
                this.drive.select(key, cx);
                cx.notify();
            },
        );
        rows.push(card(
            Icon::Settings,
            t!("adp.members"),
            None,
            needs(d.available(), picker),
        ));
        let mut buttons = vec![];
        if a["primary"] != true {
            buttons.push(button(
                "pool-primary",
                t!("adp.set_primary"),
                cx,
                |this, _, cx| {
                    this.request_drive(
                        Action::Rpc("account.setPrimary", json!({"alias":this.drive.current})),
                        cx,
                    );
                },
            ));
        }
        if d.status["demo"] != true {
            buttons.push(button("pool-auth", t!("adp.reauth"), cx, |this, _, cx| {
                this.drive.login = Some(this.drive.current.clone());
                cx.notify();
            }));
        }
        let policy = match value(a, "policy") {
            "paused" => "account.pause",
            "readonly" => "account.readonly",
            "draining" => "account.drain",
            _ => "account.resume",
        };
        buttons.push(select(
            "pool-policy",
            &[
                ("account.resume", t!("adp.ready")),
                ("account.pause", t!("adp.pause")),
                ("account.readonly", t!("adp.readonly")),
                ("account.drain", t!("adp.drain")),
            ],
            policy,
            p,
            cx,
            |method, this, cx| {
                this.request_drive(Action::Rpc(method, json!({"alias":this.drive.current})), cx);
            },
        ));
        rows.push(sub_row(
            value(a, "display_alias").to_owned().into(),
            needs(d.available(), line(buttons)),
        ));
    } else {
        rows.push(card(
            Icon::Cloud,
            t!("adp.members"),
            Some(t!("adp.setup")),
            div().into_any_element(),
        ));
    }
    if d.login.as_ref().is_some_and(|a| !a.is_empty()) {
        rows.push(needs(d.available(), consent(cx)));
    }
    stack(rows)
}

pub(in crate::workspace::settings_panel) fn add(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    let d = &p.panel.drive;
    if d.login.as_deref() == Some("") {
        return needs(d.available(), consent(cx));
    }
    let mut actions = vec![button(
        "pool-client",
        t!("adp.import"),
        cx,
        |this, window, cx| {
            this.request_drive(
                Action::Import(Arc::clone(&this.shell), crate::shell::window_ref(window)),
                cx,
            );
        },
    )];
    if d.accounts().len() < 4 {
        actions.push(button("pool-add", t!("adp.add"), cx, |this, _, cx| {
            this.drive.login = Some(String::new());
            cx.notify();
        }));
    }
    card(
        Icon::Plus,
        t!("adp.add"),
        None,
        needs(d.available() && d.status["demo"] != true, line(actions)),
    )
}

pub(in crate::workspace::settings_panel) fn alias(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    let d = &p.panel.drive;
    card(
        Icon::Settings,
        t!("adp.alias"),
        None,
        needs(
            d.available() && d.member().is_some(),
            line([
                field(&d.alias, p, cx),
                button("pool-alias", t!("adp.apply"), cx, |this, _, cx| {
                    let args = json!({"alias":this.drive.current,"display_alias":this.drive.alias.read(cx).text()});
                    this.request_drive(Action::Rpc("account.rename", args), cx);
                }),
            ]),
        ),
    )
}

pub(in crate::workspace::settings_panel) fn reserve(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    let d = &p.panel.drive;
    let unit = select(
        "pool-unit",
        &[
            ("auto", t!("adp.automatic")),
            ("gib", "GiB".into()),
            ("percent", "%".into()),
        ],
        d.unit,
        p,
        cx,
        |choice, this, cx| {
            this.drive.unit = choice;
            cx.notify();
        },
    );
    let mut controls = vec![unit];
    if d.unit != "auto" {
        controls.push(field(&d.reserve, p, cx));
    }
    controls.push(button(
        "pool-reserve",
        t!("adp.apply"),
        cx,
        |this, _, cx| {
            let amount = if this.drive.unit == "auto" {
                0
            } else {
                let Ok(amount) = this.drive.reserve.read(cx).text().trim().parse::<u64>() else {
                    this.fail_drive(t!("adp.number"), cx);
                    return;
                };
                amount
            };
            let args = json!({"alias":this.drive.current,"unit":this.drive.unit,"value":amount});
            this.request_drive(Action::Rpc("account.reserve", args), cx);
        },
    ));
    card(
        Icon::Drive,
        t!("adp.reserve"),
        None,
        needs(d.available() && d.member().is_some(), line(controls)),
    )
}

fn removal(mode: &'static str, plan: &Value, d: &State) -> Action {
    Action::Rpc(
        "account.remove",
        json!({"alias":plan["alias"],"id":plan["id"],"mode":mode,"successor":d.successor,"applications":plan["applications"]}),
    )
}

fn removal_info(plan: &Value) -> String {
    let mut info = format!(
        "{}  ·  {}  ·  {} {}  ·  {} {}  ·  {} {}",
        value(plan, "display_alias"),
        size(plan, "bytes"),
        t!("adp.files"),
        plan["files"],
        t!("adp.pending"),
        plan["pending"],
        t!("adp.unsupported"),
        plan["unsupported"]
    );
    let apps = slice(plan, "applications");
    if !apps.is_empty() {
        info.push('\n');
        info.push_str(&t!("adp.app_affected"));
        for item in apps {
            use std::fmt::Write as _;
            let _ = write!(
                info,
                "\n{}  ·  {} {}",
                value(item, "cloud"),
                t!("adp.files"),
                item["files"]
            );
        }
    }
    info
}
pub(in crate::workspace::settings_panel) fn remove(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    let d = &p.panel.drive;
    let Some(plan) = &d.remove else {
        let mut desc = t!("adp.keep").into_owned();
        if d.busy
            && let Some(info) = d.status["evacuate"].get(&d.current)
        {
            use std::fmt::Write as _;
            let _ = write!(desc, "  ·  {} / {}", info["done"], info["total"]);
        }
        return card(
            Icon::Trash,
            t!("adp.remove"),
            Some(desc.into()),
            needs(
                d.available() && d.member().is_some(),
                button("pool-remove", t!("adp.review"), cx, |this, _, cx| {
                    this.request_drive(
                        Action::Rpc("account.removePlan", json!({"alias":this.drive.current})),
                        cx,
                    );
                }),
            ),
        );
    };
    let info = removal_info(plan);
    let mut rows = vec![card(
        Icon::Trash,
        t!("adp.remove"),
        Some(info.into()),
        button("pool-keep", t!("confirm.cancel"), cx, |this, _, cx| {
            this.drive.remove = None;
            cx.notify();
        }),
    )];
    if plan["primary"] == true && d.accounts().len() > 1 {
        let current = d
            .accounts()
            .iter()
            .position(|r| r["alias"] == d.successor)
            .unwrap_or_default();
        rows.push(sub_row(
            t!("adp.successor"),
            select(
                "pool-successor",
                &alias_options(d, true),
                current,
                p,
                cx,
                |ix, this, cx| {
                    this.drive.successor = value(&this.drive.accounts()[ix], "alias").to_owned();
                    cx.notify();
                },
            ),
        ));
    }
    let actions = [
        ("pool-detach", "detach", t!("adp.detach"), true),
        (
            "pool-evacuate",
            "copy",
            t!("adp.evacuate"),
            plan["unsupported"] == 0 && d.accounts().len() > 1,
        ),
    ]
    .map(|(id, mode, title, ok)| {
        needs(
            d.available() && ok && plan["pending"] == 0,
            button(id, title, cx, move |this, _, cx| {
                if let Some(plan) = &this.drive.remove {
                    this.request_drive(removal(mode, plan, &this.drive), cx);
                }
            }),
        )
    });
    rows.push(sub_row(t!("adp.keep"), line(actions)));
    stack(rows)
}
