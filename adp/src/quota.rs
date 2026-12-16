//! Detail belongs to a single about.get sample, never a second quota source.
use crate::{api::identity, model::Account, provider::Quota};
use serde_json::{Value, json};
use std::collections::HashMap;

#[derive(Default)]
pub(crate) struct Samples(HashMap<String, (i64, Quota, String)>);
impl Samples {
    pub fn forget(&mut self, a: &Account) {
        self.0.remove(&a.sub);
    }
    pub fn record(&mut self, a: &Account, quota: Quota) {
        let at = jiff::Timestamp::now()
            .to_zoned(jiff::tz::TimeZone::system())
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string();
        self.0.insert(a.sub.clone(), (a.checked, quota, at));
    }
    pub fn describe(&self, a: &Account) -> Value {
        let mut info = identity(a);
        if let Some((checked, q, at)) = self.0.get(&a.sub)
            && *checked == a.checked
            && q.used == a.used
            && q.capacity == a.capacity
        {
            let consistent = q.drive.is_none_or(|v| v <= q.used)
                && q.trash.is_none_or(|t| t <= q.drive.unwrap_or(q.used));
            let other = if consistent {
                q.drive.map(|d| q.used - d)
            } else {
                None
            };
            let live = if consistent {
                q.drive.zip(q.trash).map(|(d, t)| d - t)
            } else {
                None
            };
            info["quota"] = json!({"drive":q.drive,"trash":q.trash,"drive_live":live,"other":other,
                "checked":checked,"checked_at":at,"consistent":consistent});
        }
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{db, lab_tests::members, model::GIB};
    use anyhow::Result;
    #[test]
    fn missing_zero_over_quota_inconsistent_and_different_samples() -> Result<()> {
        let (_dir, _d, p) = members(2)?;
        let mut a = db::account(&p.db.lock(), "A")?;
        a.capacity = 99 * GIB;
        a.used = 100 * GIB;
        let mut samples = Samples::default();
        let mut record = |d: Option<u64>, t: Option<u64>| {
            samples.record(
                &a,
                Quota {
                    capacity: a.capacity,
                    used: a.used,
                    drive: d,
                    trash: t,
                },
            );
            samples.describe(&a)["quota"].clone()
        };
        assert!(record(None, None)["other"].is_null());
        assert_eq!(record(Some(0), Some(0))["other"], 100 * GIB);
        assert!(record(Some(101 * GIB), None)["other"].is_null());
        assert_eq!(record(Some(10), Some(11))["consistent"], false);
        let details = record(Some(80 * GIB), Some(12 * GIB));
        assert_eq!(details["other"], 20 * GIB);
        assert_eq!(details["drive_live"], 68 * GIB);
        assert_eq!(a.available(), 0);
        a.display_alias = "Office".into();
        assert_eq!(samples.describe(&a)["quota"], details);
        a.used += 1;
        assert!(samples.describe(&a)["quota"].is_null());
        a.used -= 1;
        a.checked += 1;
        assert!(samples.describe(&a)["quota"].is_null());
        a.checked -= 1;
        a.sub = "other".into();
        assert!(samples.describe(&a)["quota"].is_null());
        Ok(())
    }
    #[test]
    fn details_are_local_until_account_removal() -> Result<()> {
        for count in [2, 4] {
            let (_dir, d, p) = members(count)?;
            p.online.store(false, std::sync::atomic::Ordering::Relaxed);
            for _ in 0..3 {
                let status = p.summary()?;
                assert!(
                    status["accounts"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|a| a["quota"]["consistent"] == true)
                );
            }
            p.online.store(true, std::sync::atomic::Ordering::Relaxed);
            p.quota("A")?;
            let cancel = std::sync::atomic::AtomicBool::new(false);
            let plan = p.dispatch("account.removePlan", &json!({"alias":"A"}), &cancel)?;
            p.dispatch(
                "account.remove",
                &json!({"alias":"A","mode":"detach","id":plan["id"],"successor":"B"}),
                &cancel,
            )?;
            assert_eq!(p.quotas.lock().0.len(), count - 1);
            d.set_limit("A", 2 * GIB)?;
            p.register("A", "A", false)?;
            assert_eq!(p.quotas.lock().0["A"].1.capacity, 2 * GIB);
        }
        Ok(())
    }
}
