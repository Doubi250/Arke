// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

use super::*;

pub(in crate::workspace::settings_panel) fn placement(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    let data = &p.panel.drive.status;
    let reserved: u64 = slice(data, "accounts")
        .iter()
        .filter_map(|a| a["reserved"].as_u64())
        .sum();
    let space = format!(
        "{} {}   ·   {} {}   ·   {} {}",
        t!("adp.free"),
        size(data, "available"),
        t!("adp.largest"),
        size(data, "largest"),
        t!("adp.reserved"),
        format_size(reserved)
    );
    card(
        Icon::Sort,
        t!("adp.placement"),
        Some(space.into()),
        setting(
            "placement",
            &[
                ("primary", t!("adp.primary_first")),
                ("free", t!("adp.free_first")),
                ("balanced", t!("adp.balanced")),
            ],
            p,
            cx,
        ),
    )
}
pub(in crate::workspace::settings_panel) fn write_mode(
    p: &Page<'_>,
    cx: &mut Cx<'_>,
) -> AnyElement {
    let help = if p.panel.drive.cfg()["write_mode"] == "cloud" {
        t!("adp.cloud_detail")
    } else {
        t!("adp.local_detail")
    };
    card(
        Icon::CloudSyncing,
        t!("adp.write_mode"),
        Some(help),
        setting(
            "write_mode",
            &[("local", t!("adp.local")), ("cloud", t!("adp.wait"))],
            p,
            cx,
        ),
    )
}
pub(in crate::workspace::settings_panel) fn usage(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    let d = &p.panel.drive;
    let stats = &d.stats;
    let mut info = format!(
        "{}  ·  {} {}  ·  {} {}\n{} {}  ·  {} {}  ·  {} {}",
        size(stats, "total"),
        t!("adp.reclaimable"),
        size(stats, "reclaimable"),
        t!("adp.pinned"),
        size(stats, "pinned"),
        t!("adp.pending"),
        size(stats, "dirty"),
        t!("adp.thumbnails"),
        size(stats, "thumbnails"),
        t!("adp.free"),
        size(stats, "free")
    );
    if stats["local_writable"].is_u64() {
        use std::fmt::Write as _;
        let _ = write!(
            info,
            "\n{} {}  ·  {} {}",
            t!("adp.local_writable"),
            size(stats, "local_writable"),
            t!("adp.retained_space"),
            size(stats, "retained")
        );
    }
    card(
        Icon::Drive,
        t!("adp.usage"),
        Some(info.into()),
        needs(
            d.available(),
            line([
                button(
                    "pool-cache-refresh",
                    t!("adp.refresh"),
                    cx,
                    |this, _, cx| this.request_drive(Action::Load, cx),
                ),
                button(
                    "pool-cache-clean",
                    t!("adp.clean_cache"),
                    cx,
                    |this, _, cx| this.request_drive(Action::Rpc("cache.clean", json!({})), cx),
                ),
            ]),
        ),
    )
}
pub(in crate::workspace::settings_panel) fn cache_path(
    p: &Page<'_>,
    cx: &mut Cx<'_>,
) -> AnyElement {
    let d = &p.panel.drive;
    stack([
        card(
            Icon::Folder,
            t!("adp.cache_path"),
            Some(value(d.cfg(), "cache").to_owned().into()),
            needs(
                d.available(),
                button("pool-browse", t!("settings.browse"), cx, |_, _, cx| {
                    let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
                        files: false,
                        directories: true,
                        multiple: false,
                        prompt: Some(t!("adp.parent_path").into_owned().into()),
                    });
                    cx.spawn(async move |panel, cx| {
                        let choice = paths.await;
                        let _ = panel.update(cx, |panel, cx| match choice {
                            Ok(Ok(Some(paths))) => {
                                if let Some(path) = paths.first() {
                                    put(&panel.drive.path, path.to_string_lossy().into_owned(), cx);
                                }
                            }
                            Ok(Ok(None)) => {}
                            Ok(Err(e)) => panel.fail_drive(e, cx),
                            Err(e) => panel.fail_drive(e, cx),
                        });
                    })
                    .detach();
                }),
            ),
        ),
        sub_row(
            t!("adp.parent_path"),
            needs(
                d.available(),
                line([
                    field(&d.path, p, cx),
                    button("pool-move", t!("adp.move"), cx, |this, _, cx| {
                        let path = this.drive.path.read(cx).text().trim().to_owned();
                        if !std::path::Path::new(&path).is_absolute() {
                            this.fail_drive(t!("adp.absolute"), cx);
                            return;
                        }
                        this.request_drive(
                            Action::Cli(vec!["cache".into(), "move".into(), path]),
                            cx,
                        );
                    }),
                ]),
            ),
        ),
    ])
}
pub(in crate::workspace::settings_panel) fn cache_limit(
    p: &Page<'_>,
    cx: &mut Cx<'_>,
) -> AnyElement {
    let d = &p.panel.drive;
    card(
        Icon::Drive,
        t!("adp.cache_limit"),
        Some(t!("adp.protected")),
        needs(
            d.available(),
            line([
                field(&d.limit, p, cx),
                button("pool-cache-apply", t!("adp.apply"), cx, |this, _, cx| {
                    let bytes = this
                        .drive
                        .limit
                        .read(cx)
                        .text()
                        .trim()
                        .parse::<u64>()
                        .ok()
                        .and_then(|v| v.checked_mul(GIB));
                    if let Some(bytes) = bytes {
                        this.patch_drive(json!({"cache_max":bytes}), cx);
                    } else {
                        this.fail_drive(t!("adp.number"), cx);
                    }
                }),
            ]),
        ),
    )
}
pub(in crate::workspace::settings_panel) fn cleanup(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    card(
        Icon::Clock,
        t!("adp.cleanup"),
        None,
        setting(
            "cleanup",
            &[
                ("lru", t!("adp.lru")),
                ("week", t!("adp.week")),
                ("month", t!("adp.month")),
                ("manual", t!("adp.manual")),
            ],
            p,
            cx,
        ),
    )
}

pub(in crate::workspace::settings_panel) fn grants(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    let d = &p.panel.drive;
    let mut rows = vec![card(
        Icon::Lock,
        t!("adp.grants"),
        Some(value(&d.status, "owner").to_owned().into()),
        div().into_any_element(),
    )];
    let grants = slice(d.cfg(), "access");
    if !grants.is_empty() {
        let choices: Vec<_> = grants
            .iter()
            .enumerate()
            .map(|(ix, g)| {
                let label = if g["write"] == true {
                    t!("adp.rw")
                } else {
                    t!("adp.readonly")
                };
                (ix, format!("{}  ·  {label}", value(g, "sid")).into())
            })
            .collect();
        let picker = select(
            "pool-grants",
            &choices,
            d.grant_index,
            p,
            cx,
            |ix, this, cx| {
                this.drive.grant_index = ix;
                cx.notify();
            },
        );
        rows.push(sub_row(
            t!("adp.authorized"),
            needs(
                d.available(),
                line([
                    picker,
                    button("pool-revoke", t!("adp.revoke"), cx, |this, _, cx| {
                        let mut grants = slice(this.drive.cfg(), "access").to_vec();
                        if this.drive.grant_index < grants.len() {
                            grants.remove(this.drive.grant_index);
                            this.patch_drive(json!({"access":grants}), cx);
                        }
                    }),
                ]),
            ),
        ));
    }
    stack(rows)
}
pub(in crate::workspace::settings_panel) fn grant(p: &Page<'_>, cx: &mut Cx<'_>) -> AnyElement {
    let d = &p.panel.drive;
    let picker = select(
        "pool-write",
        &[(false, t!("adp.readonly")), (true, t!("adp.rw"))],
        d.level,
        p,
        cx,
        |write, this, cx| {
            this.drive.level = write;
            cx.notify();
        },
    );
    let grant = button("pool-grant", t!("adp.grant"), cx, |this, _, cx| {
        let mut grants = slice(this.drive.cfg(), "access").to_vec();
        let sid = this.drive.sid.read(cx).text().trim();
        grants.retain(|g| g["sid"] != sid);
        grants.push(json!({"sid":sid,"write":this.drive.level}));
        this.patch_drive(json!({"access":grants}), cx);
    });
    card(
        Icon::Lock,
        t!("adp.grant"),
        Some(t!("adp.sid")),
        needs(
            d.available() && d.status["service"] == true,
            line([field(&d.sid, p, cx), picker, grant]),
        ),
    )
}
