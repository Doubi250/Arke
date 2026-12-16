//! The management UI submits a literal term and scope separately. Do not
//! route typed text through the local query parser or log a provider message.
use super::*;
use serde_json::{Value, json};

pub(crate) fn expression(term: &str) -> String {
    let escaped = term.replace('\\', "\\\\").replace('\'', "\\'");
    let phrase = if escaped.contains(char::is_whitespace) && !escaped.contains('"') {
        format!("\"{escaped}\"")
    } else {
        escaped
    };
    format!("trashed=false and fullText contains '{phrase}'")
}
pub(super) fn prefix(cfg: &Config, root: &str) -> Result<String> {
    Ok(format!("{}/", lower(cfg.path(root)?.trim_end_matches('/'))))
}
pub(super) fn in_scope(path: &str, prefix: Option<&str>) -> bool {
    prefix.is_none_or(|p| lower(path).starts_with(p))
}

#[derive(Default)]
pub(super) struct Window {
    pub ids: Vec<String>,
    truncated: bool,
}
impl Engine {
    pub(super) fn full_text(
        &self,
        a: &Account,
        term: &str,
        cap: usize,
        cancel: &AtomicBool,
    ) -> Result<Window> {
        let mut page = String::new();
        let query = expression(term);
        let mut result = Window::default();
        // A Drive page can be empty and still have a nextPageToken.
        for _ in 0..cap.div_ceil(1000).max(8) {
            // The legacy search API returns an empty list on cancellation.
            // The management route checks the same flag before publishing.
            if cancel.load(Ordering::Relaxed) {
                return Ok(Window::default());
            }
            ensure!(!self.stop.load(Ordering::Relaxed), "cancelled");
            ensure!(self.online(), "offline");
            let batch = self.drive.files(&a.alias, &page, &query)?;
            for file in batch.rows {
                if result.ids.len() == cap {
                    result.truncated = true;
                    return Ok(result);
                }
                result.ids.push(file.id);
            }
            if batch.next.is_empty() {
                return Ok(result);
            }
            if result.ids.len() >= cap {
                break;
            }
            page = batch.next;
        }
        result.truncated = true;
        Ok(result)
    }

    pub(crate) fn search_content(&self, args: &Value, cancel: &AtomicBool) -> Result<Value> {
        let term = args["term"].as_str().context("enter search text")?.trim();
        ensure!(
            !term.is_empty() && term.len() <= 2048,
            "enter 1 to 2048 bytes of search text"
        );
        let requested = args["account"]
            .as_str()
            .context("select a search account")?;
        let limit = args["limit"].as_u64().unwrap_or(100).clamp(1, 500) as usize;
        ensure!(self.online(), "offline");
        let cfg = self.config();
        let path = args["root"].as_str().context("select a search scope")?;
        let root = self.stat(path)?;
        ensure!(
            root.dir && !source(&root.path),
            "select a unified directory"
        );
        if let Some(t) = &self.validation {
            ensure!(under(&root.path, &t.root), "outside test scope");
        }
        let prefix = prefix(&cfg, &root.path)?;
        let accounts = db::accounts(&self.db.lock())?;
        let mut status = Vec::new();
        let mut seen = HashSet::new();
        let mut items = Vec::new();
        let mut truncated = false;
        let mut partial = false;
        let mut bytes = 0;
        for a in accounts
            .iter()
            .filter(|a| requested.is_empty() || a.alias.eq_ignore_ascii_case(requested))
        {
            ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
            let mut row = json!({"account":a.alias,"label":a.label(),"state":"done"});
            if !a.active() {
                row["state"] = json!(if a.rate_limited() {
                    "limited"
                } else {
                    a.mode()
                });
                partial = true;
            } else if items.len() >= limit {
                row["state"] = json!("skipped");
                truncated = true;
            } else {
                let hits = self.full_text(a, term, (limit * 4).max(1000), cancel);
                ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
                match hits {
                    Ok(window) => {
                        let c = db::snapshot(&self.home)?;
                        ensure!(
                            db::account(&c, &a.alias)?.sub == a.sub,
                            "account changed during search"
                        );
                        row["examined"] = json!(window.ids.len());
                        let mut unindexed = 0;
                        let mut more = window.truncated;
                        for id in window.ids {
                            ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
                            let Some(n) = db::bound(&c, &a.alias, &id)? else {
                                unindexed += 1;
                                continue;
                            };
                            if n.deleted
                                || source(&n.path)
                                || !in_scope(&n.path, Some(&prefix))
                                || !seen.insert(n.id.clone())
                            {
                                continue;
                            }
                            let item = json!({"id":n.id,"path":cfg.windows_path(&n.path),"account":a.alias,"label":a.label(),
                                "size":n.size,"dir":n.dir});
                            bytes += serde_json::to_vec(&item)?.len();
                            if items.len() == limit || bytes > 8 * MIB as usize {
                                more = true;
                                break;
                            }
                            items.push(item);
                        }
                        partial |= unindexed > 0;
                        row["unindexed"] = json!(unindexed);
                        row["truncated"] = json!(more);
                        truncated |= more;
                    }
                    Err(e) => {
                        let state = match crate::index::error_status(&e.to_string()) {
                            "limited" => "limited",
                            "auth" => "auth",
                            _ => "failed",
                        };
                        row["state"] = json!(state);
                        partial = true;
                    }
                }
            }
            status.push(row);
        }
        ensure!(!status.is_empty(), "select an existing search account");
        ensure!(!cancel.load(Ordering::Relaxed), "cancelled");
        Ok(
            json!({"items":items,"accounts":status,"partial":partial,"truncated":truncated,
            "root":cfg.windows_path(&root.path),"limit":limit}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lab_tests::members;
    #[test]
    fn only_the_selected_alias_and_visible_subtree_receive_a_literal_term() -> Result<()> {
        let (_root, d, p) = members(2)?;
        let term = r"中文 two words O'Neil \test account:B";
        for alias in ["A", "B"] {
            for dir in ["docs", "docs-more"] {
                let parent = d.external(
                    alias,
                    Remote {
                        name: dir.into(),
                        mime_type: FOLDER.into(),
                        parents: vec!["root".into()],
                        ..Default::default()
                    },
                )?;
                for i in 0..2 {
                    d.external(
                        alias,
                        Remote {
                            name: format!("{term} {i}"),
                            parents: vec![parent.id.clone()],
                            ..Default::default()
                        },
                    )?;
                }
            }
            p.sync_account(alias, false)?;
        }
        let cancel = AtomicBool::new(false);
        let mut args = json!({"term":term,"account":"A","root":"/docs","limit":10});
        d.fault("B", "limited: private term should not appear")?;
        let downloads = p.metrics.snapshot()["download"].clone();
        let chosen = p.search_content(&args, &cancel)?;
        assert_eq!(chosen["items"].as_array().unwrap().len(), 2);
        assert_eq!(chosen["accounts"].as_array().unwrap().len(), 1);
        assert_eq!(chosen["partial"], false);
        for item in chosen["items"].as_array().unwrap() {
            assert_eq!(item["account"], "A");
            assert!(
                item["path"]
                    .as_str()
                    .unwrap()
                    .starts_with(&p.config().windows_path("/docs/"))
            );
        }
        args["account"] = json!("");
        let partial = p.search_content(&args, &cancel)?;
        assert_eq!(partial["partial"], true);
        assert!(!partial.to_string().contains("private term"));
        assert_eq!(partial["accounts"][1]["state"], "limited");
        d.fault("B", "")?;
        args["limit"] = json!(1);
        let capped = p.search_content(&args, &cancel)?;
        assert_eq!(capped["truncated"], true);
        assert_eq!(capped["items"].as_array().unwrap().len(), 1);
        assert!(
            p.dispatch("search.query", &json!({"query":"gcontent:中文"}), &cancel)?
                .is_array()
        );
        args["account"] = json!("missing");
        assert!(p.search_content(&args, &cancel).is_err());
        args["account"] = json!("A");
        assert!(p.search_content(&args, &AtomicBool::new(true)).is_err());
        p.online.store(false, Ordering::Relaxed);
        assert!(p.search_content(&args, &cancel).is_err());
        assert_eq!(downloads, p.metrics.snapshot()["download"]);
        Ok(())
    }
}
