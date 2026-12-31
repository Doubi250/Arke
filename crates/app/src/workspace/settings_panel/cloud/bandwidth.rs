// Copyright (C) 2026 Doubi250
// SPDX-License-Identifier: AGPL-3.0-only
// Additional terms under section 7 of the license: see NOTICE.

//! Policy revision and edit state are independent of mount settings. A live
//! status refresh must not replace unsaved inputs or force a remount.
use super::*;

#[derive(Clone, Copy, PartialEq)]
enum Unit {
    Mb,
    Mib,
}
impl Unit {
    fn factor(self) -> u64 {
        match self {
            Self::Mb => 1_000_000,
            Self::Mib => 1_048_576,
        }
    }
    fn format(self, value: u64) -> String {
        let factor = self.factor();
        let mut out = (value / factor).to_string();
        let mut tail = value % factor;
        if tail > 0 {
            out.push('.');
        }
        while tail != 0 {
            tail *= 10;
            out.push_str(&(tail / factor).to_string());
            tail %= factor;
        }
        out
    }
    fn parse(self, input: &str) -> Option<u64> {
        let input = input.trim().replace(',', ".");
        let (whole, part) = input.split_once('.').unwrap_or((&input, ""));
        if !whole.bytes().all(|c| c.is_ascii_digit())
            || !part.bytes().all(|c| c.is_ascii_digit())
            || part.len() > 20
        {
            return None;
        }
        let scale = 10u128.pow(u32::try_from(part.len()).ok()?);
        let fraction = if part.is_empty() {
            0
        } else {
            part.parse::<u128>().ok()?
        };
        let bytes = u128::from(whole.parse::<u64>().ok()?) * u128::from(self.factor())
            + (fraction * u128::from(self.factor()) + scale / 2) / scale;
        if bytes == 0 && fraction != 0 {
            return None;
        }
        u64::try_from(bytes)
            .ok()
            .filter(|n| i64::try_from(*n).is_ok())
    }
}
#[derive(Clone, Copy)]
enum Flow {
    Up,
    Down,
}
impl Flow {
    fn key(self) -> &'static str {
        match self {
            Self::Up => "up_bps",
            Self::Down => "down_bps",
        }
    }
}
struct Rate {
    field: Entity<TextInput>,
    unit: Unit,
    last: String,
}
impl Rate {
    fn new(cx: &mut Cx<'_>) -> Self {
        Self {
            field: cx.new(|cx| TextInput::new("0", cx).key_stop()),
            unit: Unit::Mb,
            last: String::new(),
        }
    }
    fn show(&mut self, speed: u64, cx: &mut App) {
        self.last = self.unit.format(speed);
        if self.last != self.field.read(cx).text() {
            put(&self.field, self.last.clone(), cx);
        }
    }
    fn edited(&self, cx: &App) -> bool {
        self.field.read(cx).text() != self.last
    }
}
pub(super) struct Fields {
    up: Rate,
    down: Rate,
    pool: String,
    saving: bool,
    pub(super) message: String,
    pub(super) error: bool,
}
impl Fields {
    pub(super) fn new(cx: &mut Cx<'_>) -> Self {
        Self {
            up: Rate::new(cx),
            down: Rate::new(cx),
            pool: String::new(),
            saving: false,
            message: String::new(),
            error: false,
        }
    }
    fn get(&self, flow: Flow) -> &Rate {
        match flow {
            Flow::Up => &self.up,
            Flow::Down => &self.down,
        }
    }
    fn get_mut(&mut self, flow: Flow) -> &mut Rate {
        match flow {
            Flow::Up => &mut self.up,
            Flow::Down => &mut self.down,
        }
    }
    pub(super) fn refresh(&mut self, status: &Value, cx: &mut App) {
        let changed = self.pool != value(status, "pool");
        self.pool = value(status, "pool").into();
        for flow in [Flow::Up, Flow::Down] {
            let field = self.get_mut(flow);
            if let Some(speed) = status["transfer_policy"][flow.key()].as_u64()
                && (changed || !field.edited(cx))
            {
                field.show(speed, cx);
            }
        }
    }
    fn invalid(&mut self) {
        self.message = t!("adp.bad_rate").into_owned();
        self.error = true;
    }
}
impl SettingsPanel {
    fn convert_rate(&mut self, flow: Flow, unit: Unit, cx: &mut Cx<'_>) {
        let speed = &mut self.drive.speed;
        let field = speed.get_mut(flow);
        let Some(n) = field.unit.parse(field.field.read(cx).text()) else {
            speed.invalid();
            cx.notify();
            return;
        };
        let was_edited = field.edited(cx);
        field.unit = unit;
        put(&field.field, unit.format(n), cx);
        if !was_edited {
            field.last = unit.format(n);
        }
        speed.message.clear();
        cx.notify();
    }
    fn apply_rate(&mut self, flow: Option<Flow>, cx: &mut Cx<'_>) {
        let d = &mut self.drive;
        let policy = &d.status["transfer_policy"];
        if d.speed.saving || policy.is_null() {
            return;
        }
        let pool = value(&d.status, "pool").to_owned();
        let mut args = json!({"pool":pool,"revision":policy["revision"]});
        let (method, submitted) = if let Some(f) = flow {
            let rate = d.speed.get(f);
            let raw = rate.field.read(cx).text().to_string();
            let Some(amount) = rate.unit.parse(&raw) else {
                d.speed.invalid();
                cx.notify();
                return;
            };
            args["transfer"] = json!({(f.key()):amount});
            ("settings.apply", Some((f, raw, amount)))
        } else {
            args["paused"] = json!(policy["paused"] != true);
            ("transfer.control", None)
        };
        d.speed.saving = true;
        d.speed.message.clear();
        d.error = false;
        let (send, recv) = flume::bounded(1);
        crate::explorer::spawn_thread("drive-bandwidth", move || {
            let result = if method == "settings.apply" {
                perform(Action::Preview(args))
            } else {
                adp::manage(method, &args, adp::QUICK)
            };
            let latest = if result.is_err() {
                adp::manage("pool.status", &Value::Null, adp::QUICK).ok()
            } else {
                None
            };
            let _ = send.send((result, latest));
        });
        cx.spawn(async move |this, cx| {
            let response = recv.recv_async().await;
            let _ = this.update(cx, |panel, cx| {
                let d = &mut panel.drive;
                d.speed.saving = false;
                if d.status["pool"] != pool {
                    return;
                }
                let (reply, latest) = response.unwrap_or_else(|e| (Err(io::Error::other(e)), None));
                match reply {
                    Ok(data) => {
                        d.status["transfer_policy"] = data["policy"].clone();
                        if let Some((f, raw, amount)) = submitted {
                            let rate = d.speed.get_mut(f);
                            if rate.field.read(cx).text() == raw {
                                rate.show(amount, cx);
                            }
                        }
                        d.speed.message = t!("adp.done").into_owned();
                        d.speed.error = false;
                    }
                    Err(e) => {
                        if let Some(status) = latest
                            && status["pool"] == pool
                        {
                            d.status["transfer_policy"] = status["transfer_policy"].clone();
                            d.speed.refresh(&d.status, cx);
                        }
                        d.speed.message = e.to_string();
                        d.speed.error = true;
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}
fn enabled(d: &State) -> bool {
    d.status["capabilities"]["transfer_center"] == 1 && !d.speed.saving && !d.busy
}

pub(in crate::workspace::settings_panel) fn background(
    p: &Page<'_>,
    cx: &mut Cx<'_>,
) -> AnyElement {
    let d = &p.panel.drive;
    let paused = d.status["transfer_policy"]["paused"] == true;
    let label = if paused {
        t!("adp.resume_bg")
    } else {
        t!("adp.pause_bg")
    };
    let note = if d.status.is_null() {
        t!("adp.unreachable")
    } else if d.status["capabilities"]["transfer_center"] != 1 {
        t!("adp.legacy")
    } else {
        t!("adp.policy_note")
    };
    card(
        Icon::CloudSyncing,
        t!("adp.background"),
        Some(note),
        needs(
            enabled(d),
            button("pause-background", label, cx, |panel, _, cx| {
                panel.apply_rate(None, cx);
            }),
        ),
    )
}
fn rate(p: &Page<'_>, cx: &mut Cx<'_>, flow: Flow) -> AnyElement {
    let d = &p.panel.drive;
    let rate = d.speed.get(flow);
    let (title, unit_id, apply_id) = match flow {
        Flow::Up => (t!("adp.up_limit"), "up-rate-unit", "up-rate-apply"),
        Flow::Down => (t!("adp.down_limit"), "down-rate-unit", "down-rate-apply"),
    };
    let units = [(Unit::Mb, "MB/s".into()), (Unit::Mib, "MiB/s".into())];
    let unit = select(
        unit_id,
        &units,
        rate.unit,
        p,
        cx,
        move |choice, panel, cx| panel.convert_rate(flow, choice, cx),
    );
    let action = button(apply_id, t!("adp.apply"), cx, move |panel, _, cx| {
        panel.apply_rate(Some(flow), cx);
    });
    card(
        Icon::CloudSyncing,
        title,
        Some(t!("adp.zero_rate")),
        needs(
            enabled(d),
            line([controls::editor(&rate.field, p, cx, 124.), unit, action]),
        ),
    )
}
pub(in crate::workspace::settings_panel) fn upload_limit(
    p: &Page<'_>,
    cx: &mut Cx<'_>,
) -> AnyElement {
    rate(p, cx, Flow::Up)
}
pub(in crate::workspace::settings_panel) fn download_limit(
    p: &Page<'_>,
    cx: &mut Cx<'_>,
) -> AnyElement {
    rate(p, cx, Flow::Down)
}

#[cfg(test)]
mod tests {
    use super::Unit;
    #[test]
    fn switching_rate_units_is_lossless_and_unknown_values_are_not_unlimited() {
        for unit in [Unit::Mb, Unit::Mib] {
            for n in [
                0,
                1,
                65_536,
                5_000_000,
                734_003_205,
                9_223_372_036_854_775_807,
            ] {
                assert_eq!(unit.parse(&unit.format(n)), Some(n));
            }
            for invalid in [
                "",
                "-2",
                "123.4.5",
                "NaN",
                "1e6",
                "0.000000001",
                "18446744073709551615",
            ] {
                assert_eq!(unit.parse(invalid), None);
            }
        }
        assert_eq!(Unit::Mb.parse("1,25"), Some(1_250_000));
        assert_eq!(Unit::Mib.parse("0.0625"), Some(65_536));
        assert_eq!(Unit::Mb.format(65_536), "0.065536");
    }
}
