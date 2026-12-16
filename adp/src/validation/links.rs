//! Only server-registered fixtures may be measured or removed.
use super::*;
use crate::provider::{LinkInfo, SHORTCUT};

impl Trial {
    pub(crate) fn check_link_sample(
        &self,
        origin: &str,
        target: &str,
        alias: &str,
        parent: &str,
    ) -> Result<()> {
        let rows = self.receipts.lock();
        ensure!(
            rows.iter().any(|r| r.account == origin && r.id == target)
                && rows
                    .iter()
                    .any(|r| r.account == alias && r.id == parent && r.directory),
            "use registered test fixtures"
        );
        Ok(())
    }
    pub(crate) fn record_link_sample(&self, alias: &str, info: &LinkInfo) -> Result<()> {
        let mut rows = self.receipts.lock();
        let file = &info.file;
        if !rows.iter().any(|r| r.account == alias && r.id == file.id) {
            rows.push(Receipt {
                account: alias.into(),
                id: file.id.clone(),
                parent: file.parent().into(),
                name: file.name.clone(),
                directory: false,
                digest: format!("shortcut:{}", info.target),
                version: file.version_key(),
            });
        }
        self.save(&rows)
    }
    pub(super) fn inspect_sample(&self, e: &Engine, args: &Value) -> Result<Value> {
        let n = e.stat(args["path"].as_str().context("sample path required")?)?;
        e.permit_write(&n.path)?;
        let rows = self.receipts.lock();
        let r = rows
            .iter()
            .find(|r| r.account == n.account && r.id == n.remote)
            .context("unregistered fixture")?;
        let v = e
            .drive
            .shortcut_info(&r.account, &r.id, "")?
            .context("test sample unavailable")?;
        let f = &v.file;
        ensure!(
            f.owned_by_me && !f.trashed && f.name == r.name && f.parent() == r.parent,
            "sample identity changed"
        );
        let permissions = e.drive.permission_digest(&r.account, &r.id)?;
        Ok(
            json!({"id":r.id,"name":f.name,"mime":f.mime_type,"parents":f.parents,
            "hash":f.sha256_checksum,"permissions":permissions,"target":v.target,
            "shared":v.shared,"web":f.web_view_link.starts_with("https://drive.google.com/")}),
        )
    }
    pub(super) fn trash_links(&self, e: &Engine) -> Result<Value> {
        let mut count = 0;
        let rows = self.receipts.lock();
        for r in rows.iter().filter(|r| r.digest.starts_with("shortcut:")) {
            let a = db::account(&e.db.lock(), &r.account)?;
            ensure!(
                a.active() && a.changes_allowed(),
                "fixture account unavailable"
            );
            let info = e
                .drive
                .shortcut_info(&r.account, &r.id, "")?
                .context("missing test shortcut")?;
            let f = &info.file;
            ensure!(
                f.id == r.id
                    && f.mime_type == SHORTCUT
                    && f.owned_by_me
                    && f.name == r.name
                    && f.parent() == r.parent
                    && r.digest == format!("shortcut:{}", info.target)
                    && rows
                        .iter()
                        .any(|p| p.directory && p.account == r.account && p.id == r.parent),
                "test shortcut changed"
            );
            if !f.trashed {
                let changed = e.drive.trash(&r.account, &r.id, true)?;
                ensure!(
                    changed.id == r.id && changed.trashed,
                    "shortcut trash failed"
                );
            }
            Self::refresh(e, &r.account)?;
            count += 1;
        }
        Ok(json!({"checked":count}))
    }
}
