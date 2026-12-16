//! Shortcuts have their own ID space. The common file projection stays unchanged.
use super::*;

impl Google {
    pub(super) fn reserve_shortcut(&self, alias: &str) -> Result<String> {
        let value = self.json(
            alias,
            self.http
                .get(format!("{}/files/generateIds", self.api))
                .query(&[("count", "1"), ("space", "drive"), ("type", "shortcuts")]),
        )?;
        Ok(id(value["ids"][0].as_str().context("missing shortcut ID")?)?.into())
    }

    pub(super) fn lookup_shortcut(
        &self,
        alias: &str,
        remote: &str,
        key: &str,
    ) -> Result<Option<LinkInfo>> {
        let _permit = self.metadata.enter();
        let fields = format!("{FIELDS},shared,shortcutDetails(targetId,targetResourceKey)");
        let mut req = self
            .http
            .get(self.file(remote)?)
            .query(&[("fields", fields)]);
        if !key.is_empty() {
            let mut value = header::HeaderValue::from_str(&format!("{remote}/{}", id(key)?))?;
            value.set_sensitive(true);
            req = req.header("X-Goog-Drive-Resource-Keys", value);
        }
        let res = self.send(alias, req)?;
        if res.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if res.status() == StatusCode::FORBIDDEN {
            let e = drive_error(res.status(), res.json().unwrap_or_default());
            if e.to_string().starts_with("denied:") {
                return Ok(None);
            }
            return Err(e);
        }
        let mut v: Value = checked(res)?.json().map_err(reqwest::Error::without_url)?;
        let target = string(&v["shortcutDetails"], "targetId");
        if !target.is_empty() {
            id(&target)?;
        }
        let target_key = string(&v["shortcutDetails"], "targetResourceKey");
        let shared = v["shared"] != false;
        v["shortcutDetails"] = Value::Null;
        let file: Remote = serde_json::from_value(v)?;
        ensure!(file.id == remote, "Drive returned another object");
        Ok(Some(LinkInfo {
            file,
            target,
            target_key,
            shared,
        }))
    }

    pub(super) fn post_shortcut(&self, dest: &Target, original: &str) -> Result<()> {
        let body = json!({
            "id":id(&dest.id)?, "name":dest.name, "parents":[id(&dest.parent)?],
            "mimeType":SHORTCUT, "shortcutDetails":{"targetId":id(original)?}
        });
        let reply = self.json(
            &dest.alias,
            self.http
                .post(format!("{}/files", self.api))
                .query(&[("fields", "id")])
                .json(&body),
        )?;
        ensure!(
            reply["id"] == dest.id,
            "unexpected shortcut acknowledgement"
        );
        Ok(())
    }

    // Used only for registered acceptance fixtures. Never transmit the ACL to the desktop.
    pub(super) fn sample_permissions(&self, alias: &str, remote: &str) -> Result<String> {
        let v = self.json(
            alias,
            self.http.get(self.file(remote)?).query(&[(
                "fields",
                "id,ownedByMe,permissions(id,type,role,deleted,allowFileDiscovery,expirationTime)",
            )]),
        )?;
        ensure!(
            v["id"] == remote && v["ownedByMe"] == true,
            "unowned acceptance fixture"
        );
        let mut entries: Vec<String> = v["permissions"]
            .as_array()
            .filter(|a| !a.is_empty())
            .context("missing fixture permissions")?
            .iter()
            .map(Value::to_string)
            .collect();
        entries.sort();
        Ok(crate::transfer::hex(&serde_json::to_vec(&entries)?))
    }
}
