//! DNS layer: every record of a Cloudflare zone.
//!
//! Saving lists the zone's records through the Cloudflare API and stores them in
//! `.undoable/objects`, so an unchanged zone is kept once. Records can hold verification tokens,
//! so like infra state they never leave `.undoable` except inside encrypted offsite copies, and
//! nothing here prints a record's content.
//!
//! Going back puts the zone back the way it was: records added since are removed, changed ones
//! are set back, removed ones are created again. A record that was deleted and recreated with the
//! same values is left alone. The safety savepoint made just before holds the zone as it was, so
//! going back is itself undoable.

use crate::objects::Objects;
use crate::store::{Layer, Project, Savepoint};
use crate::ui;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

/// One `[[dns]]` entry in undoable.toml.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DnsConfig {
    #[serde(default = "cloudflare")]
    pub provider: String,
    /// The zone, like `example.com`.
    pub zone: String,
    /// Where the API token is read from: this environment variable, or the same name in
    /// `.env`, `.env.local` or `.dev.vars`.
    #[serde(default = "token_env")]
    pub token_env: String,
}

fn cloudflare() -> String {
    "cloudflare".into()
}
fn token_env() -> String {
    "CLOUDFLARE_API_TOKEN".into()
}

/// A DNS record as saved. The id lets going back update a record in place.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub name: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub ttl: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxied: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    /// Per record settings (like flatten_cname). A PUT without them would reset them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Value>,
    /// Managed by Cloudflare (a Worker route, Email Routing): the API refuses changes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
}

impl Record {
    /// Same record apart from its id.
    fn same(&self, o: &Record) -> bool {
        self.kind == o.kind
            && self.name == o.name
            && (self.content == o.content || (self.data.is_some() && self.data == o.data))
            && self.ttl == o.ttl
            && self.proxied == o.proxied
            && self.priority == o.priority
            && self.comment == o.comment
            && self.tags == o.tags
            && self.settings == o.settings
    }

    /// What the API takes to create or replace it.
    fn body(&self) -> Value {
        let mut b = json!({ "type": self.kind, "name": self.name, "ttl": self.ttl.max(1) });
        match &self.data {
            Some(d) if !d.is_null() => b["data"] = d.clone(),
            _ => b["content"] = json!(self.content),
        }
        if matches!(self.kind.as_str(), "A" | "AAAA" | "CNAME") {
            b["proxied"] = json!(self.proxied.unwrap_or(false));
        }
        if let Some(p) = self.priority {
            b["priority"] = json!(p);
        }
        if let Some(c) = &self.comment {
            b["comment"] = json!(c);
        }
        if let Some(t) = &self.tags {
            b["tags"] = json!(t);
        }
        if let Some(s) = &self.settings {
            b["settings"] = s.clone();
        }
        b
    }

    /// Type and name only: content can be a secret.
    pub fn show(&self) -> String {
        format!("{} {}", self.kind, self.name)
    }

    fn from_api(v: &Value) -> Option<Record> {
        let kind = v["type"].as_str()?.to_string();
        Some(Record {
            id: v["id"].as_str()?.to_string(),
            name: v["name"].as_str()?.to_string(),
            content: v["content"].as_str().unwrap_or_default().to_string(),
            ttl: v["ttl"].as_u64().unwrap_or(1),
            proxied: matches!(kind.as_str(), "A" | "AAAA" | "CNAME")
                .then(|| v["proxied"].as_bool().unwrap_or(false)),
            priority: v["priority"].as_u64(),
            data: v.get("data").filter(|d| d.is_object()).cloned(),
            comment: v["comment"].as_str().map(str::to_string),
            tags: v["tags"].as_array().filter(|t| !t.is_empty()).map(|t| {
                t.iter()
                    .filter_map(|x| x.as_str().map(str::to_string))
                    .collect()
            }),
            settings: v
                .get("settings")
                .filter(|s| s.as_object().is_some_and(|o| !o.is_empty()))
                .cloned(),
            read_only: v["meta"]["read_only"].as_bool().unwrap_or(false)
                || v["locked"].as_bool().unwrap_or(false),
            kind,
        })
    }
}

// ---------- what changes ----------

/// The steps that turn `now` back into `then`.
#[derive(Debug, Default)]
pub struct Plan {
    /// Records added since the savepoint.
    pub delete: Vec<Record>,
    /// Records changed since: the id stays, the values go back.
    pub update: Vec<(String, Record)>,
    /// Records removed since.
    pub create: Vec<Record>,
    /// Records Cloudflare manages, which differ but cannot be changed through the API.
    pub skipped: Vec<Record>,
}

impl Plan {
    /// Nothing to change. Managed records that differ are not counted: they cannot change.
    pub fn is_empty(&self) -> bool {
        self.delete.is_empty() && self.update.is_empty() && self.create.is_empty()
    }
    pub fn summary(&self) -> String {
        let mut parts = vec![];
        if !self.create.is_empty() {
            parts.push(format!("{} put back", self.create.len()));
        }
        if !self.update.is_empty() {
            parts.push(format!("{} set back", self.update.len()));
        }
        if !self.delete.is_empty() {
            parts.push(format!("{} removed", self.delete.len()));
        }
        parts.join(", ")
    }
}

pub fn plan(then: &[Record], now: &[Record]) -> Plan {
    let then_ids: HashMap<&str, &Record> = then.iter().map(|r| (r.id.as_str(), r)).collect();
    let now_ids: HashMap<&str, &Record> = now.iter().map(|r| (r.id.as_str(), r)).collect();
    let mut p = Plan::default();
    let mut gone: Vec<&Record> = vec![];
    for r in then {
        match now_ids.get(r.id.as_str()) {
            Some(cur) if cur.same(r) => {}
            Some(cur) if cur.read_only || r.read_only => p.skipped.push(r.clone()),
            Some(_) => p.update.push((r.id.clone(), r.clone())),
            None => gone.push(r),
        }
    }
    let mut added: Vec<&Record> = now
        .iter()
        .filter(|r| !then_ids.contains_key(r.id.as_str()))
        .collect();
    p.skipped
        .extend(added.iter().filter(|r| r.read_only).map(|r| (*r).clone()));
    added.retain(|r| !r.read_only);
    // Deleted and made again with the same values: nothing to do.
    for g in gone {
        if let Some(i) = added.iter().position(|a| a.same(g)) {
            added.remove(i);
        } else {
            p.create.push(g.clone());
        }
    }
    p.delete = added.into_iter().cloned().collect();
    p
}

/// `undo diff` lines, from the savepoint to now. Types and names only.
pub fn changes_text(p: &Plan) -> String {
    let mut out = String::new();
    for r in &p.delete {
        out += &format!("  {} {}\n", ui::ok("new    "), r.show());
    }
    for r in &p.create {
        out += &format!("  {} {}\n", ui::bad("removed"), r.show());
    }
    for (_, r) in &p.update {
        out += &format!("  {} {}\n", ui::warn("changed"), r.show());
    }
    out
}

// ---------- the Cloudflare API ----------

trait Api {
    fn list(&self) -> Result<Vec<Record>>;
    fn create(&self, r: &Record) -> Result<()>;
    fn update(&self, id: &str, r: &Record) -> Result<()>;
    fn delete(&self, id: &str) -> Result<()>;
}

const API: &str = "https://api.cloudflare.com/client/v4";

struct Cloudflare {
    agent: ureq::Agent,
    token: String,
    zone_id: String,
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(Duration::from_secs(20))
        .build()
}

/// Cloudflare's own error message, never the request body.
fn cf_error(e: ureq::Error) -> anyhow::Error {
    match e {
        ureq::Error::Status(401 | 403, _) => {
            anyhow::anyhow!("the API token was refused. It needs Zone, DNS, Edit for this zone")
        }
        ureq::Error::Status(code, r) => {
            let v: Value = r.into_json().unwrap_or_default();
            let msg = v["errors"][0]["message"]
                .as_str()
                .unwrap_or("request failed");
            anyhow::anyhow!("Cloudflare said {code}: {msg}")
        }
        e => anyhow::anyhow!("could not reach Cloudflare: {e}"),
    }
}

impl Cloudflare {
    fn connect(token: String, zone: &str) -> Result<Self> {
        let agent = agent();
        let v: Value = agent
            .get(&format!("{API}/zones"))
            .query("name", zone)
            .set("Authorization", &format!("Bearer {token}"))
            .call()
            .map_err(cf_error)?
            .into_json()?;
        let zone_id = v["result"][0]["id"]
            .as_str()
            .with_context(|| {
                format!("zone {zone} is not on this Cloudflare account, or the token cannot see it")
            })?
            .to_string();
        Ok(Self {
            agent,
            token,
            zone_id,
        })
    }

    fn auth(&self, req: ureq::Request) -> ureq::Request {
        req.set("Authorization", &format!("Bearer {}", self.token))
    }
}

impl Api for Cloudflare {
    fn list(&self) -> Result<Vec<Record>> {
        let mut out = vec![];
        let mut page = 1;
        loop {
            let v: Value = self
                .auth(
                    self.agent
                        .get(&format!("{API}/zones/{}/dns_records", self.zone_id)),
                )
                .query("per_page", "1000")
                .query("page", &page.to_string())
                .call()
                .map_err(cf_error)?
                .into_json()?;
            for r in v["result"].as_array().into_iter().flatten() {
                out.extend(Record::from_api(r));
            }
            let pages = v["result_info"]["total_pages"].as_u64().unwrap_or(1);
            if page >= pages || page >= 100 {
                break;
            }
            page += 1;
        }
        out.sort_by(|a, b| (&a.kind, &a.name, &a.content).cmp(&(&b.kind, &b.name, &b.content)));
        Ok(out)
    }
    fn create(&self, r: &Record) -> Result<()> {
        self.auth(
            self.agent
                .post(&format!("{API}/zones/{}/dns_records", self.zone_id)),
        )
        .send_json(r.body())
        .map_err(cf_error)?;
        Ok(())
    }
    fn update(&self, id: &str, r: &Record) -> Result<()> {
        self.auth(
            self.agent
                .put(&format!("{API}/zones/{}/dns_records/{id}", self.zone_id)),
        )
        .send_json(r.body())
        .map_err(cf_error)?;
        Ok(())
    }
    fn delete(&self, id: &str) -> Result<()> {
        self.auth(
            self.agent
                .delete(&format!("{API}/zones/{}/dns_records/{id}", self.zone_id)),
        )
        .call()
        .map_err(cf_error)?;
        Ok(())
    }
}

/// The token from the environment, else from the project's env files. Never printed.
fn token(project_root: &Path, var: &str) -> Option<String> {
    if let Ok(t) = std::env::var(var)
        && !t.trim().is_empty()
    {
        return Some(t.trim().to_string());
    }
    for f in [".env", ".env.local", ".dev.vars"] {
        let Ok(text) = std::fs::read_to_string(project_root.join(f)) else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim().trim_start_matches("export ");
            if let Some(v) = line
                .strip_prefix(var)
                .and_then(|r| r.trim_start().strip_prefix('='))
            {
                let v = v.trim().trim_matches(|c| c == '"' || c == '\'');
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

fn open(project: &Project, dc: &DnsConfig) -> Result<Box<dyn Api>> {
    if dc.provider != "cloudflare" {
        bail!("DNS provider {} is not supported yet", dc.provider);
    }
    let t = token(&project.root, &dc.token_env).with_context(|| {
        format!(
            "set {} to a Cloudflare API token with Zone, DNS, Edit",
            dc.token_env
        )
    })?;
    Ok(Box::new(Cloudflare::connect(t, &dc.zone)?))
}

// ---------- the layer ----------

fn label(dc: &DnsConfig) -> String {
    format!("dns {}", dc.zone)
}

fn config_of(provider: &str, zone: &str, project: Option<&Project>) -> DnsConfig {
    // The token variable may have been changed in undoable.toml since.
    let var = project
        .and_then(|p| {
            p.config
                .dns
                .iter()
                .find(|d| d.zone == zone && d.provider == provider)
                .map(|d| d.token_env.clone())
        })
        .unwrap_or_else(token_env);
    DnsConfig {
        provider: provider.into(),
        zone: zone.into(),
        token_env: var,
    }
}

fn records_of(objs: &Objects, h: &str) -> Result<Vec<Record>> {
    serde_json::from_slice(&objs.get(h)?).context("saved DNS records are unreadable")
}

/// Saves one zone. Returns None (with a one line note) when it cannot be read, so a missing
/// token never blocks a savepoint of everything else.
pub fn save(project: &Project, objs: &Objects, dc: &DnsConfig) -> Option<Layer> {
    let result = (|| -> Result<Layer> {
        let records = open(project, dc)?.list()?;
        let bytes = serde_json::to_vec(&records)?;
        Ok(Layer::Dns {
            provider: dc.provider.clone(),
            zone: dc.zone.clone(),
            records: objs.put(&bytes)?,
            count: records.len() as u64,
        })
    })();
    match result {
        Ok(l) => Some(l),
        Err(e) => {
            eprintln!("{} {} not saved: {e:#}", ui::warn("!"), label(dc));
            None
        }
    }
}

/// Every stored object a DNS layer needs, for offsite copies.
pub fn objects_of(layer: &Layer) -> Vec<String> {
    match layer {
        Layer::Dns { records, .. } => vec![records.clone()],
        _ => vec![],
    }
}

/// `undo verify`: the saved records are there and complete.
pub fn verify(objs: &Objects, layer: &Layer) -> Result<String> {
    let Layer::Dns { records, count, .. } = layer else {
        bail!("not a DNS layer");
    };
    let list = records_of(objs, records)?;
    if list.len() as u64 != *count {
        bail!("{} records, expected {count}", list.len());
    }
    Ok(format!("{count} records intact"))
}

/// `undo diff`: records new, removed or changed since the savepoint.
pub fn diff(project: &Project, objs: &Objects, layer: &Layer) -> Result<Option<(String, Plan)>> {
    let Layer::Dns {
        provider,
        zone,
        records,
        ..
    } = layer
    else {
        return Ok(None);
    };
    let dc = config_of(provider, zone, Some(project));
    let then = records_of(objs, records)?;
    let now = open(project, &dc)
        .and_then(|a| a.list())
        .with_context(|| format!("reading {}", label(&dc)))?;
    let p = plan(&then, &now);
    Ok((!p.is_empty()).then(|| (dc.zone.clone(), p)))
}

/// Runs the plan and returns what failed. One refused record does not stop the others: the
/// removals may already have run, so stopping would leave the zone half way.
fn apply(api: &dyn Api, p: &Plan) -> Vec<String> {
    let mut failed = vec![];
    // Removals first, so a CNAME can come back where another record was added.
    for r in &p.delete {
        if let Err(e) = api.delete(&r.id) {
            failed.push(format!("could not remove {}: {e:#}", r.show()));
        }
    }
    for (id, r) in &p.update {
        if let Err(e) = api.update(id, r) {
            failed.push(format!("could not set back {}: {e:#}", r.show()));
        }
    }
    for r in &p.create {
        if let Err(e) = api.create(r) {
            failed.push(format!("could not put back {}: {e:#}", r.show()));
        }
    }
    failed
}

/// `undo to`: puts the zone back. `current` is the layer in the safety savepoint made a moment
/// ago, so the zone is not listed twice.
pub fn restore(
    project: &Project,
    objs: &Objects,
    target: &Savepoint,
    layer: &Layer,
    current: Option<&Layer>,
) -> Result<(String, String, Vec<String>)> {
    let Layer::Dns {
        provider,
        zone,
        records,
        ..
    } = layer
    else {
        bail!("not a DNS layer");
    };
    let dc = config_of(provider, zone, Some(project));
    let name = label(&dc);
    let Some(Layer::Dns { records: cur, .. }) = current else {
        return Ok((
            name,
            "not checked".into(),
            vec![format!(
                "{}: could not read the zone now, so it was left as is. Fix that, then run undo to {} again",
                label(&dc),
                target.id
            )],
        ));
    };
    if cur == records {
        return Ok((name, "no changes".into(), vec![]));
    }
    let p = plan(&records_of(objs, records)?, &records_of(objs, cur)?);
    if p.is_empty() {
        return Ok((name, "no changes".into(), vec![]));
    }
    let api = open(project, &dc)?;
    let mut notes: Vec<String> = apply(api.as_ref(), &p)
        .into_iter()
        .map(|f| format!("{name}: {f}"))
        .collect();
    notes.extend(p.skipped.iter().map(|r| {
        format!(
            "{name}: {} is managed by Cloudflare and was left as it is",
            r.show()
        )
    }));
    Ok((name, p.summary(), notes))
}

// ---------- undo init ----------

/// Zones the token in the environment or env files can see, when there are only a few.
pub fn detect(root: &Path) -> Vec<DnsConfig> {
    let Some(t) = token(root, &token_env()) else {
        return vec![];
    };
    let Ok(resp) = agent()
        .get(&format!("{API}/zones"))
        .query("per_page", "5")
        .set("Authorization", &format!("Bearer {t}"))
        .call()
    else {
        return vec![];
    };
    let Ok(v) = resp.into_json::<Value>() else {
        return vec![];
    };
    let zones: Vec<String> = v["result"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|z| z["name"].as_str().map(str::to_string))
        .collect();
    if zones.is_empty() || zones.len() > 3 {
        return vec![];
    }
    zones
        .into_iter()
        .map(|zone| DnsConfig {
            provider: cloudflare(),
            zone,
            token_env: token_env(),
        })
        .collect()
}

pub fn render(list: &[DnsConfig]) -> String {
    let mut s = String::from(
        "\n# DNS records of a Cloudflare zone. The token (Zone, DNS, Edit) is read from the\n# environment or from .env, never from this file.\n",
    );
    if list.is_empty() {
        s += "# [[dns]]\n# zone = \"example.com\"\n";
    }
    for d in list {
        s += "[[dns]]\n";
        if d.provider != "cloudflare" {
            s += &format!("provider = {:?}\n", d.provider);
        }
        s += &format!("zone = {:?}\n", d.zone);
        if d.token_env != token_env() {
            s += &format!("token_env = {:?}\n", d.token_env);
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    fn rec(id: &str, kind: &str, name: &str, content: &str) -> Record {
        Record {
            id: id.into(),
            kind: kind.into(),
            name: name.into(),
            content: content.into(),
            ttl: 1,
            proxied: matches!(kind, "A" | "AAAA" | "CNAME").then_some(true),
            priority: None,
            data: None,
            comment: None,
            tags: None,
            settings: None,
            read_only: false,
        }
    }

    #[test]
    fn plan_puts_the_zone_back() {
        let then = vec![
            rec("1", "A", "example.com", "1.2.3.4"),
            rec("2", "CNAME", "www.example.com", "example.com"),
            rec("3", "TXT", "example.com", "v=spf1 -all"),
        ];
        let mut changed = rec("1", "A", "example.com", "9.9.9.9");
        changed.proxied = Some(false);
        let now = vec![
            changed,
            // www deleted, an agent added a test record, TXT deleted and made again as is
            rec("4", "A", "test.example.com", "5.6.7.8"),
            rec("5", "TXT", "example.com", "v=spf1 -all"),
        ];
        let p = plan(&then, &now);
        assert_eq!(p.update.len(), 1);
        assert_eq!(p.update[0].1.content, "1.2.3.4");
        assert_eq!(p.create.len(), 1);
        assert_eq!(p.create[0].name, "www.example.com");
        assert_eq!(p.delete.len(), 1);
        assert_eq!(p.delete[0].id, "4");
        assert_eq!(p.summary(), "1 put back, 1 set back, 1 removed");
        assert!(plan(&then, &then).is_empty());
    }

    #[test]
    fn body_fits_the_record_type() {
        let txt = rec("1", "TXT", "example.com", "hello");
        assert!(txt.body().get("proxied").is_none());
        let mut srv = rec("2", "SRV", "_sip._tcp.example.com", "");
        srv.data =
            Some(json!({ "port": 5060, "target": "sip.example.com", "weight": 1, "priority": 10 }));
        let b = srv.body();
        assert!(b.get("content").is_none());
        assert_eq!(b["data"]["port"], 5060);
        assert_eq!(
            rec("3", "A", "a.example.com", "1.1.1.1").body()["proxied"],
            true
        );
    }

    #[derive(Default)]
    struct Fake {
        log: RefCell<Vec<String>>,
    }
    impl Api for Fake {
        fn list(&self) -> Result<Vec<Record>> {
            Ok(vec![])
        }
        fn create(&self, r: &Record) -> Result<()> {
            self.log.borrow_mut().push(format!("create {}", r.name));
            Ok(())
        }
        fn update(&self, id: &str, _: &Record) -> Result<()> {
            self.log.borrow_mut().push(format!("update {id}"));
            Ok(())
        }
        fn delete(&self, id: &str) -> Result<()> {
            self.log.borrow_mut().push(format!("delete {id}"));
            Ok(())
        }
    }

    #[test]
    fn removals_go_first() {
        let then = vec![rec("1", "CNAME", "app.example.com", "x.example.net")];
        let now = vec![rec("2", "A", "app.example.com", "1.2.3.4")];
        let api = Fake::default();
        assert!(apply(&api, &plan(&then, &now)).is_empty());
        assert_eq!(
            *api.log.borrow(),
            vec!["delete 2", "create app.example.com"]
        );
    }

    #[test]
    fn managed_records_are_left_and_tags_count() {
        let mut worker = rec("9", "AAAA", "api.example.com", "100::");
        worker.read_only = true;
        let mut tagged = rec("1", "A", "example.com", "1.2.3.4");
        tagged.tags = Some(vec!["team:web".into()]);
        let then = vec![tagged.clone()];
        let mut untagged = tagged.clone();
        untagged.tags = None;
        let p = plan(&then, &[untagged, worker]);
        assert_eq!(p.update.len(), 1);
        assert_eq!(
            p.update[0].1.body()["tags"],
            serde_json::json!(["team:web"])
        );
        assert!(p.delete.is_empty());
        assert_eq!(p.skipped.len(), 1);
    }

    #[test]
    fn token_comes_from_env_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "OTHER=1\nUNDO_TEST_CF_TOKEN=\"abc123\"\n",
        )
        .unwrap();
        assert_eq!(
            token(dir.path(), "UNDO_TEST_CF_TOKEN").as_deref(),
            Some("abc123")
        );
        assert_eq!(token(dir.path(), "UNDO_TEST_MISSING"), None);
    }

    #[test]
    fn render_keeps_defaults_short() {
        let s = render(&[DnsConfig {
            provider: cloudflare(),
            zone: "example.com".into(),
            token_env: token_env(),
        }]);
        assert!(s.contains("[[dns]]\nzone = \"example.com\"\n"));
        let parsed: BTreeMap<String, Vec<DnsConfig>> = toml::from_str(&s).unwrap();
        assert_eq!(parsed["dns"][0].token_env, "CLOUDFLARE_API_TOKEN");
    }
}
