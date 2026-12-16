//! Logical bytes in the visible namespace. Nothing opens the files or follows
//! a Google shortcut. Each chunk is a SQL aggregate in one read-only snapshot.
use crate::{db, engine::Engine, model::*};
use anyhow::{Result, ensure};
use rusqlite::params;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering::Relaxed},
};

impl Engine {
    pub(crate) fn folder_usage(&self, path: &str, cancel: &AtomicBool) -> Result<Value> {
        let c = db::snapshot(&self.home)?;
        let root = self.stat_at(&c, path)?;
        ensure!(
            root.dir && !source(&root.path),
            "select a unified directory"
        );
        let aliases = db::accounts(&c)?;
        let incomplete =
            aliases.is_empty() || aliases.iter().any(|a| a.cursor.is_empty() || !a.active());
        let syncing = !self.synchronizing.lock().is_empty();
        let at = jiff::Timestamp::now()
            .to_zoned(jiff::tz::TimeZone::system())
            .strftime("%Y-%m-%d %H:%M:%S")
            .to_string();
        let path = lower(&root.path);
        let prefix = path.trim_end_matches('/');
        let mut next = format!("{prefix}/");
        let end = format!("{prefix}0");
        let mut query = c.prepare(
            "SELECT account,kind,COUNT(*),SUM(size),MAX(key) FROM (
                SELECT key,account,size,CASE WHEN dir=1 THEN 1
                  WHEN json_extract(data,'$.mime')='application/vnd.google-apps.shortcut' THEN 3
                  WHEN json_extract(data,'$.mime') GLOB 'application/vnd.google-apps.*' THEN 2
                  ELSE 0 END kind
                FROM nodes INDEXED BY path WHERE deleted=0 AND key>=?1 AND key<?2
                  AND key NOT IN ('/','/@accounts') AND key NOT GLOB '/@accounts/*'
                ORDER BY key LIMIT 4096
             ) GROUP BY account,kind",
        )?;
        let mut members = BTreeMap::new();
        let mut counts = [0_u64; 4];
        let mut size = 0;
        loop {
            ensure!(
                !cancel.load(Relaxed) && !self.stop.load(Relaxed),
                "cancelled"
            );
            let mut rows = query.query(params![next, end])?;
            let mut count = 0;
            while let Some(row) = rows.next()? {
                let kind = usize::from(row.get::<_, u8>(1)?);
                let num = row.get::<_, i64>(2)? as u64;
                count += num;
                counts[kind] += num;
                if kind == 0 {
                    let alias = row.get::<_, String>(0)?;
                    let bytes = row.get::<_, i64>(3)? as u64;
                    size += bytes;
                    *members.entry(alias).or_insert(0_u64) += bytes;
                }
                next = next.max(row.get::<_, String>(4)?);
            }
            if count < 4096 {
                break;
            }
            // Windows filenames never contain NUL. Advance after the last key.
            next.push('\0');
        }
        let rows = members
            .into_iter()
            .map(|(alias, bytes)| {
                let label = aliases.iter().find(|a| a.alias == alias).map(|a| a.label());
                json!({"account":alias,"label":label,"bytes":bytes})
            })
            .collect::<Vec<_>>();
        Ok(
            json!({"id":root.id,"path":self.config().windows_path(&root.path),"files":counts[0],
            "folders":counts[1],"documents":counts[2],"shortcuts":counts[3],"size":size,"accounts":rows,
            "as_of":at,"online":self.online(),"syncing":syncing,"incomplete":incomplete}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lab_tests::members;

    #[test]
    fn scoped_totals_count_visible_files_once_without_shortcut_bytes() -> Result<()> {
        for count in [2, 4] {
            let (_home, _d, p) = members(count)?;
            let mut a = Node::new("/a/data", false);
            a.size = 100;
            a.account = "A".into();
            let mut b = Node::new("/a/data (2)", false);
            b.size = 40;
            b.account = "B".into();
            {
                let c = p.db.lock();
                for path in ["/a", "/ab", "/a/empty"] {
                    db::save(&c, &Node::new(path, true))?;
                }
                for (path, mime) in [("/a/doc.url", "document"), ("/a/link.url", "shortcut")] {
                    let mut n = Node::new(path, false);
                    n.mime = format!("application/vnd.google-apps.{mime}");
                    n.size = 900;
                    db::save(&c, &n)?;
                }
                let mut local = Node::new("/a/soon", false);
                local.size = 12;
                local.state = "dirty".into();
                db::save(&c, &local)?;
                for path in ["/@Accounts/A/data", "/ab/data", "/a/deleted"] {
                    let mut n = Node::new(path, false);
                    n.size = 123;
                    n.deleted = path.ends_with("deleted");
                    db::save(&c, &n)?;
                }
                db::save(&c, &a)?;
                db::save(&c, &b)?;
            }
            let before = p.metrics.snapshot();
            let cancel = AtomicBool::new(false);
            let query = |root| p.folder_usage(root, &cancel);
            let v = query("/A")?;
            assert_eq!(v["size"], 152);
            assert_eq!(v["files"], 3);
            assert_eq!(v["folders"], 1);
            assert_eq!(v["shortcuts"], 1);
            assert_eq!(v["documents"], 1);
            assert_eq!(v["accounts"][0]["account"], "");
            assert_eq!(v["accounts"][0]["bytes"], 12);
            assert_eq!(v["accounts"][1]["bytes"], 100);
            assert_eq!(v["accounts"][2]["bytes"], 40);
            assert_eq!(query("/")?["size"], 275);
            assert_eq!(query("/a/empty")?["folders"], 0);
            p.online.store(false, Relaxed);
            a.size = 9;
            db::save(&p.db.lock(), &a)?;
            assert_eq!(query("/a")?["size"], 61);
            b.path = "/ab/moved".into();
            db::save(&p.db.lock(), &b)?;
            assert_eq!(query("/a")?["size"], 21);
            b.deleted = true;
            db::save(&p.db.lock(), &b)?;
            assert_eq!(query("/")?["size"], 144);
            assert_eq!(query("/a")?["online"], false);
            cancel.store(true, Relaxed);
            assert!(query("/").is_err());
            assert_eq!(before, p.metrics.snapshot());
        }
        Ok(())
    }

    #[test]
    #[ignore = "30 samples per directory size in a 100k lab"]
    fn timed_directory_sizes() -> Result<()> {
        let (_home, _d, p) = members(4)?;
        crate::duplicates::tests::fixture(&p)?;
        for (dir, files, limit) in [("/group-01", 10_000, 300), ("/", 100_000, 2000)] {
            let mut us = Vec::new();
            for _ in 0..30 {
                let t = std::time::Instant::now();
                let v = p.folder_usage(dir, &AtomicBool::new(false))?;
                us.push(t.elapsed().as_micros());
                assert_eq!(v["files"], files);
                assert_eq!(v["size"], files * 1024);
            }
            us.sort_unstable();
            println!(
                "files={files} n={} p95_us={} all_us={us:?}",
                us.len(),
                us[28]
            );
            assert!(us[28] <= limit * 1000);
        }
        Ok(())
    }
}
