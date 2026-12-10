//! `sommelier task` backlog commands (section 5.1).

use std::collections::HashMap;
use std::fs;
use std::process::ExitCode;

use serde_json::{Value, json};

use crate::brief;
use crate::client::{self, Opts};
use crate::exit;
use crate::task::{board_row_to_task_payload, parse_board_tsv};
use crate::{errln, outln};

const USAGE: &str = "\
usage:
  sommelier task add --kind K --title T [--scope G] [--done-when D] [--feature ID] --brief FILE [--id ID] [--priority P] [--after ID] [--branch B] [--accepts C] [--size S] [--base SHA] [--risk low|normal] [--min-trust 0-3] [--review RULE] [--credit handle|none] [--prior-art] [--brief-sha256 H] [--json]
  Without --scope and --done-when an order for a --feature takes the paths of the feature as its scope and
  the run that proves it as its done condition. Without --feature both are required.
  sommelier task propose --kind K --title T [--scope G] [--done-when D] [--feature ID] --brief FILE [--id ID] [--branch B] [--json]
  A member proposes an order. It waits as `proposed` (never offered, not in `next`) until the owner approves
  or rejects it. At most 3 open proposals per member by default ([task] max_proposed_per_member).
  sommelier task approve ID [--priority P] [--edit KEY=VALUE]... [--json]
  sommelier task reject ID --why TEXT [--json]
  sommelier task withdraw ID [--why TEXT] [--json]
  `approve` (orchestrator) runs the checks of `add` again and makes the proposal ready. --edit changes a field
  first: title, kind, scope, done_when, feature, branch, priority, risk, min_trust, review, credit, size,
  accepts, track, base_sha, deps (comma list), prior_art (true or false). `reject` (orchestrator) tells the
  proposer why. `withdraw` takes back your own proposal.
  sommelier task list [--state S] [--mine] [--json]
  sommelier task show ID [--json]
  sommelier task cancel ID [--reason TEXT] [--json]
  sommelier task requeue ID [--reason TEXT] [--note TEXT] [--json]
  sommelier task import-board FILE [--dry-run] [--json]
  sommelier task land ID --ref REF [--sha SHA] [--json]
  `land` closes a task and records where the result lives (a branch name or a commit-ish), so an
  orchestrator or a human landing work by hand can mark it done without hand-writing a task.add call.
";

/// The longest brief `task propose` sends: the request frame of the hub is 8 KiB, and the other fields
/// and the JSON escapes need room too.
const MAX_PROPOSAL_BRIEF_BYTES: usize = 6 * 1024;

struct ParsedArgs {
    pos: Vec<String>,
    vals: HashMap<String, Vec<String>>,
    bools: Vec<String>,
}

impl ParsedArgs {
    fn parse(raw: &[String], value_flags: &[&str], bool_flags: &[&str]) -> Result<Self, String> {
        let mut a = Self {
            pos: Vec::new(),
            vals: HashMap::new(),
            bools: Vec::new(),
        };
        let mut it = raw.iter();
        while let Some(s) = it.next() {
            if s == "--" {
                a.pos.extend(it.by_ref().cloned());
                break;
            }
            let Some(flag) = s.strip_prefix("--") else {
                a.pos.push(s.clone());
                continue;
            };
            let (name, inline) = match flag.split_once('=') {
                Some((n, v)) => (n, Some(v.to_owned())),
                None => (flag, None),
            };
            if bool_flags.contains(&name) {
                a.bools.push(name.into());
            } else if value_flags.contains(&name) {
                let v = match inline {
                    Some(v) => v,
                    None => it
                        .next()
                        .cloned()
                        .ok_or_else(|| format!("--{name} needs a value"))?,
                };
                a.vals.entry(name.into()).or_default().push(v);
            } else {
                return Err(format!("unknown flag --{name}"));
            }
        }
        Ok(a)
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.vals
            .get(name)
            .and_then(|v| v.last())
            .map(String::as_str)
    }

    fn all(&self, name: &str) -> Vec<String> {
        self.vals.get(name).cloned().unwrap_or_default()
    }

    fn flag(&self, name: &str) -> bool {
        self.bools.iter().any(|b| b == name)
    }
}

fn client_opts(a: &ParsedArgs) -> Result<Opts, String> {
    let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
    let url = a
        .get("url")
        .map(str::to_owned)
        .or_else(|| env("SOMMELIER_URL"))
        .unwrap_or_else(|| format!("ws://127.0.0.1:{}", crate::DEFAULT_PORT));
    let token = match (
        a.get("token")
            .map(str::to_owned)
            .or_else(|| env("SOMMELIER_TOKEN")),
        a.get("token-file"),
    ) {
        (Some(t), _) => t,
        (None, file) => {
            let path = file
                .map(str::to_owned)
                .or_else(|| env("SOMMELIER_TOKEN_FILE"))
                .or_else(crate::key::client::default_marker_file)
                .ok_or("no token: pass --token, --token-file, set SOMMELIER_TOKEN, or run `sommelier join`")?;
            fs::read_to_string(&path)
                .map_err(|e| format!("cannot read token file {path}: {e}"))?
                .trim()
                .to_owned()
        }
    };
    Ok(Opts { url, token })
}

async fn call_op(opts: &Opts, op: &str, body: Value) -> Result<Value, String> {
    let mut payload = match body {
        Value::Object(m) => m,
        _ => serde_json::Map::new(),
    };
    payload.insert("op".into(), json!(op));
    payload.insert("rid".into(), json!("cli-task"));
    client::request_ok(opts, Value::Object(payload)).await
}

/// The order fields a caller asked for, as body fields. Only the flags that were given appear, so an
/// order without them keeps the defaults of the hub. The hub decides the risk and refuses what does
/// not fit.
fn order_fields(a: &ParsedArgs) -> Result<Value, String> {
    let mut out = serde_json::Map::new();
    if let Some(r) = a.get("risk") {
        if !matches!(r, "low" | "normal") {
            return Err(format!(
                "--risk takes low or normal, not `{r}`: the hub marks an order guarded by its scope"
            ));
        }
        out.insert("risk".into(), json!(r));
    }
    if let Some(n) = a.get("min-trust") {
        match n.parse::<u8>() {
            Ok(v) if v <= 3 => out.insert("min_trust".into(), json!(v)),
            _ => return Err(format!("--min-trust takes a number from 0 to 3, not `{n}`")),
        };
    }
    if let Some(r) = a.get("review") {
        if r.trim().is_empty() {
            return Err("--review needs the name of a review rule".into());
        }
        out.insert("review".into(), json!(r));
    }
    if let Some(c) = a.get("credit") {
        if !matches!(c, "handle" | "none") {
            return Err(format!("--credit takes handle or none, not `{c}`"));
        }
        out.insert("credit".into(), json!(c));
    }
    Ok(Value::Object(out))
}

/// One line with the order fields of a task row.
fn order_line(t: &Value) -> String {
    let mut line = format!(
        "risk={} min_trust={} review={} credit={}",
        t["risk"].as_str().unwrap_or("normal"),
        t["min_trust"].as_u64().unwrap_or(2),
        t["review"].as_str().unwrap_or("default"),
        t["credit"].as_str().unwrap_or("handle"),
    );
    if let Some(f) = t["feature"].as_str().filter(|f| !f.is_empty()) {
        line.push_str(&format!(" feature={f}"));
    }
    line
}

fn slug_id(title: &str) -> String {
    let slug: String = title
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let trimmed = slug.trim_matches('-');
    let short: String = trimmed.chars().take(32).collect();
    if short.is_empty() {
        format!("t-{}", crate::time::now_ms() / 1000)
    } else {
        short
    }
}

pub async fn run(args: &[String]) -> Result<ExitCode, String> {
    let Some((sub, rest)) = args.split_first() else {
        errln!("{USAGE}");
        return Ok(exit::code(exit::WRONG_USAGE));
    };

    match sub.as_str() {
        "add" => cmd_add(rest).await,
        "propose" => cmd_propose(rest).await,
        "approve" => cmd_approve(rest).await,
        "reject" => cmd_decide(rest, "task.reject").await,
        "withdraw" => cmd_decide(rest, "task.withdraw").await,
        "list" => cmd_list(rest).await,
        "show" => cmd_show(rest).await,
        "cancel" => cmd_cancel(rest).await,
        "requeue" => cmd_requeue(rest).await,
        "land" => cmd_land(rest).await,
        "import-board" => cmd_import_board(rest).await,
        "--help" | "-h" | "help" => {
            outln!("{USAGE}");
            Ok(exit::code(exit::OK))
        }
        other => {
            errln!("sommelier: unknown subcommand `task {other}`\n{USAGE}");
            Ok(exit::code(exit::WRONG_USAGE))
        }
    }
}

async fn cmd_add(raw: &[String]) -> Result<ExitCode, String> {
    let a = match ParsedArgs::parse(
        raw,
        &[
            "id",
            "kind",
            "title",
            "scope",
            "done-when",
            "brief",
            "brief-sha256",
            "priority",
            "after",
            "branch",
            "accepts",
            "track",
            "size",
            "base",
            "risk",
            "min-trust",
            "review",
            "credit",
            "feature",
            "url",
            "token",
            "token-file",
        ],
        &["prior-art", "json"],
    ) {
        Ok(a) => a,
        Err(e) => {
            errln!("sommelier: {e}");
            return Ok(exit::code(exit::WRONG_USAGE));
        }
    };
    let json_out = a.flag("json");
    let order = match order_fields(&a) {
        Ok(o) => o,
        Err(e) => {
            if json_out {
                outln!(
                    "{}",
                    json!({ "ok": false, "code": exit::WRONG_USAGE, "reason": e })
                );
            } else {
                errln!("sommelier: {e}");
            }
            return Ok(exit::code(exit::WRONG_USAGE));
        }
    };
    let opts = client_opts(&a)?;
    let kind = a.get("kind").ok_or("--kind is required")?;
    let title = a.get("title").ok_or("--title is required")?;
    let feature = a.get("feature").filter(|f| !f.is_empty());
    // With a feature the hub fills a scope and a done condition that were not given.
    let scope = match (a.get("scope"), feature) {
        (Some(s), _) => Some(s),
        (None, Some(_)) => None,
        (None, None) => return Err("--scope is required (or name a --feature)".into()),
    };
    let done_when = match (a.get("done-when"), feature) {
        (Some(d), _) => Some(d),
        (None, Some(_)) => None,
        (None, None) => return Err("--done-when is required (or name a --feature)".into()),
    };
    let brief_path = a.get("brief").ok_or("--brief FILE is required")?;
    let id = a
        .get("id")
        .map(str::to_owned)
        .unwrap_or_else(|| slug_id(title));
    let brief_bytes =
        fs::read(brief_path).map_err(|e| format!("cannot read brief {brief_path}: {e}"))?;
    let expected_sha = a.get("brief-sha256");
    let rec = match brief::put_brief_http(&opts, &id, &brief_bytes, expected_sha).await {
        Ok(r) => r,
        Err(e) => {
            if json_out {
                outln!(
                    "{}",
                    json!({ "ok": false, "code": exit::REFUSED, "reason": e })
                );
            } else {
                errln!("refused: {e}");
            }
            return Ok(exit::code(exit::REFUSED));
        }
    };

    let branch = a
        .get("branch")
        .map(str::to_owned)
        .unwrap_or_else(|| format!("work/{id}"));
    let mut payload = json!({
        "id": id,
        "kind": kind,
        "title": title,
        "priority": a.get("priority").unwrap_or("normal"),
        "deps": a.all("after"),
        "branch": branch,
        "accepts": a.get("accepts").unwrap_or(""),
        "track": a.get("track").unwrap_or(""),
        "prior_art": a.flag("prior-art"),
        "brief_sha256": rec.sha256,
    });
    if let (Some(p), Some(o)) = (payload.as_object_mut(), order.as_object()) {
        p.extend(o.clone());
    }
    if let Some(scope) = scope {
        payload["scope"] = json!(scope);
    }
    if let Some(done_when) = done_when {
        payload["done_when"] = json!(done_when);
    }
    if let Some(feature) = feature {
        payload["feature"] = json!(feature);
    }
    if let Some(size) = a.get("size") {
        payload["size"] = json!(size);
    }
    // The commit the lease starts from. The gates of a submission check its bundle against it.
    if let Some(base) = a.get("base") {
        payload["base_sha"] = json!(base);
    }

    match call_op(&opts, "task.add", payload).await {
        Ok(reply) => {
            if json_out {
                outln!(
                    "{}",
                    json!({
                        "ok": true,
                        "code": exit::OK,
                        "task": reply["task"],
                        "brief_sha256": rec.sha256,
                        "msg_id": reply["msg_id"],
                    })
                );
            } else {
                outln!(
                    "ok task {} added (brief sha256 {})",
                    id,
                    &rec.sha256[..12.min(rec.sha256.len())]
                );
                outln!("{}", order_line(&reply["task"]));
                for note in reply["notes"].as_array().into_iter().flatten() {
                    if let Some(n) = note.as_str() {
                        outln!("note: {n}");
                    }
                }
            }
            Ok(exit::code(exit::OK))
        }
        Err(e) => {
            if json_out {
                outln!(
                    "{}",
                    json!({ "ok": false, "code": exit::REFUSED, "reason": e })
                );
            } else {
                errln!("refused: {e}");
            }
            Ok(exit::code(exit::REFUSED))
        }
    }
}

/// Prints the result of a request: the JSON line, or `ok` with `line` and the notes of the hub.
fn report(json_out: bool, res: Result<Value, String>, extra: Value, line: &str) -> ExitCode {
    match res {
        Ok(reply) => {
            if json_out {
                let mut out = json!({ "ok": true, "code": exit::OK });
                if let (Some(o), Some(e)) = (out.as_object_mut(), extra.as_object()) {
                    o.extend(e.clone());
                }
                for key in ["task", "msg_id", "notes", "brief_sha256"] {
                    if !reply[key].is_null() {
                        out[key] = reply[key].clone();
                    }
                }
                outln!("{out}");
            } else {
                outln!("{line}");
                if reply["task"].is_object() {
                    outln!("{}", order_line(&reply["task"]));
                }
                for note in reply["notes"].as_array().into_iter().flatten() {
                    if let Some(n) = note.as_str() {
                        outln!("note: {n}");
                    }
                }
            }
            exit::code(exit::OK)
        }
        Err(e) => {
            if json_out {
                outln!(
                    "{}",
                    json!({ "ok": false, "code": exit::REFUSED, "reason": e })
                );
            } else {
                errln!("refused: {e}");
            }
            exit::code(exit::REFUSED)
        }
    }
}

async fn cmd_propose(raw: &[String]) -> Result<ExitCode, String> {
    let a = match ParsedArgs::parse(
        raw,
        &[
            "id",
            "kind",
            "title",
            "scope",
            "done-when",
            "brief",
            "feature",
            "branch",
            "url",
            "token",
            "token-file",
        ],
        &["json"],
    ) {
        Ok(a) => a,
        Err(e) => {
            errln!("sommelier: {e}");
            return Ok(exit::code(exit::WRONG_USAGE));
        }
    };
    let json_out = a.flag("json");
    let kind = a.get("kind").ok_or("--kind is required")?;
    let title = a.get("title").ok_or("--title is required")?;
    let feature = a.get("feature").filter(|f| !f.is_empty());
    if feature.is_none() && (a.get("scope").is_none() || a.get("done-when").is_none()) {
        return Err("--scope and --done-when are required (or name a --feature)".into());
    }
    let brief_path = a.get("brief").ok_or("--brief FILE is required")?;
    let text = fs::read_to_string(brief_path)
        .map_err(|e| format!("cannot read brief {brief_path}: {e}"))?;
    // The brief travels inside the request, and a request frame is 8 KiB.
    if text.len() > MAX_PROPOSAL_BRIEF_BYTES {
        return Err(format!(
            "the brief is {} bytes, a proposal brief travels in one request and may have {MAX_PROPOSAL_BRIEF_BYTES}: link an issue or a file for the details",
            text.len()
        ));
    }
    let opts = client_opts(&a)?;
    let mut payload = json!({ "kind": kind, "title": title, "brief": text });
    for (flag, key) in [
        ("id", "id"),
        ("scope", "scope"),
        ("done-when", "done_when"),
        ("feature", "feature"),
        ("branch", "branch"),
    ] {
        if let Some(v) = a.get(flag) {
            payload[key] = json!(v);
        }
    }
    let res = call_op(&opts, "task.propose", payload).await;
    let id = res
        .as_ref()
        .ok()
        .and_then(|r| r["task"]["id"].as_str())
        .unwrap_or("?")
        .to_owned();
    Ok(report(
        json_out,
        res,
        json!({}),
        &format!("ok task {id} proposed, it waits for the owner"),
    ))
}

/// The `edit` object of `task approve` from `--edit KEY=VALUE` flags.
fn approve_edits(edits: &[String]) -> Result<Value, String> {
    let mut out = serde_json::Map::new();
    for e in edits {
        let (k, v) = e
            .split_once('=')
            .ok_or_else(|| format!("--edit takes KEY=VALUE, not `{e}`"))?;
        let k = k.trim().replace('-', "_");
        let v = v.trim();
        let val = match k.as_str() {
            "min_trust" => match v.parse::<u8>() {
                Ok(n) if n <= 3 => json!(n),
                _ => return Err(format!("min_trust takes a number from 0 to 3, not `{v}`")),
            },
            "prior_art" => match v {
                "true" | "yes" | "1" => json!(true),
                "false" | "no" | "0" => json!(false),
                _ => return Err(format!("prior_art takes true or false, not `{v}`")),
            },
            "deps" | "after" => json!(
                v.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            ),
            _ => json!(v),
        };
        let key = if k == "after" { "deps".to_owned() } else { k };
        out.insert(key, val);
    }
    Ok(Value::Object(out))
}

async fn cmd_approve(raw: &[String]) -> Result<ExitCode, String> {
    let a = match ParsedArgs::parse(
        raw,
        &["priority", "edit", "url", "token", "token-file"],
        &["json"],
    ) {
        Ok(a) => a,
        Err(e) => {
            errln!("sommelier: {e}");
            return Ok(exit::code(exit::WRONG_USAGE));
        }
    };
    let Some(id) = a.pos.first() else {
        errln!(
            "sommelier: usage: sommelier task approve ID [--priority P] [--edit KEY=VALUE]... [--json]"
        );
        return Ok(exit::code(exit::WRONG_USAGE));
    };
    let json_out = a.flag("json");
    let edit = match approve_edits(&a.all("edit")) {
        Ok(e) => e,
        Err(e) => {
            errln!("sommelier: {e}");
            return Ok(exit::code(exit::WRONG_USAGE));
        }
    };
    let opts = client_opts(&a)?;
    let mut body = json!({ "id": id, "edit": edit });
    if let Some(p) = a.get("priority") {
        body["priority"] = json!(p);
    }
    let res = call_op(&opts, "task.approve", body).await;
    Ok(report(
        json_out,
        res,
        json!({ "id": id, "state": "ready" }),
        &format!("ok task {id} approved, it is ready"),
    ))
}

/// `task reject ID --why TEXT` and `task withdraw ID [--why TEXT]`.
async fn cmd_decide(raw: &[String], op: &str) -> Result<ExitCode, String> {
    let a = match ParsedArgs::parse(raw, &["why", "url", "token", "token-file"], &["json"]) {
        Ok(a) => a,
        Err(e) => {
            errln!("sommelier: {e}");
            return Ok(exit::code(exit::WRONG_USAGE));
        }
    };
    let (verb, usage) = if op == "task.reject" {
        ("rejected", "sommelier task reject ID --why TEXT [--json]")
    } else {
        (
            "withdrawn",
            "sommelier task withdraw ID [--why TEXT] [--json]",
        )
    };
    let Some(id) = a.pos.first() else {
        errln!("sommelier: usage: {usage}");
        return Ok(exit::code(exit::WRONG_USAGE));
    };
    if op == "task.reject" && a.get("why").is_none_or(|w| w.trim().is_empty()) {
        errln!("sommelier: usage: {usage}");
        return Ok(exit::code(exit::WRONG_USAGE));
    }
    let json_out = a.flag("json");
    let opts = client_opts(&a)?;
    let res = call_op(
        &opts,
        op,
        json!({ "id": id, "why": a.get("why").unwrap_or("") }),
    )
    .await;
    Ok(report(
        json_out,
        res,
        json!({ "id": id, "state": "cancelled", "proposal": verb }),
        &format!("ok proposal {id} {verb}"),
    ))
}

async fn cmd_list(raw: &[String]) -> Result<ExitCode, String> {
    let a = match ParsedArgs::parse(
        raw,
        &["state", "url", "token", "token-file"],
        &["mine", "json"],
    ) {
        Ok(a) => a,
        Err(e) => {
            errln!("sommelier: {e}");
            return Ok(exit::code(exit::WRONG_USAGE));
        }
    };
    let json_out = a.flag("json");
    let opts = client_opts(&a)?;
    let reply = call_op(
        &opts,
        "task.list",
        json!({
            "state": a.get("state").unwrap_or(""),
            "mine": a.flag("mine"),
        }),
    )
    .await?;
    if json_out {
        outln!(
            "{}",
            json!({ "ok": true, "code": exit::OK, "tasks": reply["tasks"] })
        );
    } else if let Some(tasks) = reply["tasks"].as_array() {
        if tasks.is_empty() {
            outln!("no tasks");
        } else {
            for t in tasks {
                let feature = t["feature"]
                    .as_str()
                    .filter(|f| !f.is_empty())
                    .map(|f| format!(", feature {f}"))
                    .unwrap_or_default();
                outln!(
                    "{} [{}] {} ({}, score {}, risk {}, min_trust {}{})",
                    t["id"].as_str().unwrap_or("?"),
                    t["state"].as_str().unwrap_or("?"),
                    t["title"].as_str().unwrap_or(""),
                    t["priority"].as_str().unwrap_or("normal"),
                    t["score"].as_i64().unwrap_or(0),
                    t["risk"].as_str().unwrap_or("normal"),
                    t["min_trust"].as_u64().unwrap_or(2),
                    feature,
                );
            }
        }
    }
    Ok(exit::code(exit::OK))
}

async fn cmd_show(raw: &[String]) -> Result<ExitCode, String> {
    let a = match ParsedArgs::parse(raw, &["url", "token", "token-file"], &["json"]) {
        Ok(a) => a,
        Err(e) => {
            errln!("sommelier: {e}");
            return Ok(exit::code(exit::WRONG_USAGE));
        }
    };
    let Some(id) = a.pos.first() else {
        errln!("sommelier: usage: sommelier task show ID [--json]");
        return Ok(exit::code(exit::WRONG_USAGE));
    };
    let json_out = a.flag("json");
    let opts = client_opts(&a)?;
    match call_op(&opts, "task.show", json!({ "id": id })).await {
        Ok(reply) => {
            if json_out {
                outln!(
                    "{}",
                    json!({
                        "ok": true,
                        "code": exit::OK,
                        "task": reply["task"],
                        "score": reply["score"],
                        "lease": reply["lease"],
                        "checkpoints": reply["checkpoints"],
                    })
                );
            } else {
                let t = &reply["task"];
                outln!(
                    "{} [{}] {} priority={} attempt={} scope={}",
                    t["id"].as_str().unwrap_or("?"),
                    t["state"].as_str().unwrap_or("?"),
                    t["title"].as_str().unwrap_or(""),
                    t["priority"].as_str().unwrap_or("normal"),
                    t["attempt"].as_u64().unwrap_or(1),
                    t["scope"].as_str().unwrap_or(""),
                );
                outln!("{}", order_line(t));
            }
            Ok(exit::code(exit::OK))
        }
        Err(e) => {
            if json_out {
                outln!(
                    "{}",
                    json!({ "ok": false, "code": exit::REFUSED, "reason": e })
                );
            } else {
                errln!("refused: {e}");
            }
            Ok(exit::code(exit::REFUSED))
        }
    }
}

async fn cmd_cancel(raw: &[String]) -> Result<ExitCode, String> {
    let a = match ParsedArgs::parse(raw, &["reason", "url", "token", "token-file"], &["json"]) {
        Ok(a) => a,
        Err(e) => {
            errln!("sommelier: {e}");
            return Ok(exit::code(exit::WRONG_USAGE));
        }
    };
    let Some(id) = a.pos.first() else {
        errln!("sommelier: usage: sommelier task cancel ID [--reason TEXT] [--json]");
        return Ok(exit::code(exit::WRONG_USAGE));
    };
    let json_out = a.flag("json");
    let opts = client_opts(&a)?;
    match call_op(
        &opts,
        "task.cancel",
        json!({ "id": id, "reason": a.get("reason").unwrap_or("cancelled") }),
    )
    .await
    {
        Ok(reply) => {
            if json_out {
                outln!(
                    "{}",
                    json!({ "ok": true, "code": exit::OK, "id": id, "state": "cancelled", "msg_id": reply["msg_id"] })
                );
            } else {
                outln!("ok task {id} cancelled");
            }
            Ok(exit::code(exit::OK))
        }
        Err(e) => {
            if json_out {
                outln!(
                    "{}",
                    json!({ "ok": false, "code": exit::REFUSED, "reason": e })
                );
            } else {
                errln!("refused: {e}");
            }
            Ok(exit::code(exit::REFUSED))
        }
    }
}

async fn cmd_land(raw: &[String]) -> Result<ExitCode, String> {
    let a = match ParsedArgs::parse(
        raw,
        &["ref", "sha", "url", "token", "token-file"],
        &["json"],
    ) {
        Ok(a) => a,
        Err(e) => {
            errln!("sommelier: {e}");
            return Ok(exit::code(exit::WRONG_USAGE));
        }
    };
    let Some(id) = a.pos.first() else {
        errln!("sommelier: usage: sommelier task land ID --ref REF [--sha SHA] [--json]");
        return Ok(exit::code(exit::WRONG_USAGE));
    };
    let Some(result_ref) = a.get("ref") else {
        errln!("sommelier: usage: sommelier task land ID --ref REF [--sha SHA] [--json]");
        return Ok(exit::code(exit::WRONG_USAGE));
    };
    let json_out = a.flag("json");
    let opts = client_opts(&a)?;
    let mut body = json!({
        "id": id,
        "existing": true,
        "state": "closed",
        "result_ref": result_ref,
    });
    if let Some(sha) = a.get("sha") {
        body["result_sha"] = json!(sha);
    }
    match call_op(&opts, "task.add", body).await {
        Ok(reply) => {
            if json_out {
                outln!(
                    "{}",
                    json!({ "ok": true, "code": exit::OK, "id": id, "state": "closed", "result_ref": result_ref, "msg_id": reply["msg_id"] })
                );
            } else {
                outln!("ok task {id} landed at {result_ref}");
            }
            Ok(exit::code(exit::OK))
        }
        Err(e) => {
            if json_out {
                outln!(
                    "{}",
                    json!({ "ok": false, "code": exit::REFUSED, "reason": e })
                );
            } else {
                errln!("refused: {e}");
            }
            Ok(exit::code(exit::REFUSED))
        }
    }
}

async fn cmd_requeue(raw: &[String]) -> Result<ExitCode, String> {
    let a = match ParsedArgs::parse(
        raw,
        &["reason", "note", "url", "token", "token-file"],
        &["json"],
    ) {
        Ok(a) => a,
        Err(e) => {
            errln!("sommelier: {e}");
            return Ok(exit::code(exit::WRONG_USAGE));
        }
    };
    let Some(id) = a.pos.first() else {
        errln!(
            "sommelier: usage: sommelier task requeue ID [--reason TEXT] [--note TEXT] [--json]"
        );
        return Ok(exit::code(exit::WRONG_USAGE));
    };
    let json_out = a.flag("json");
    let opts = client_opts(&a)?;
    match call_op(
        &opts,
        "task.requeue",
        json!({
            "id": id,
            "reason": a.get("reason").unwrap_or("requeued"),
            "resume_note": a.get("note").unwrap_or(""),
        }),
    )
    .await
    {
        Ok(reply) => {
            if json_out {
                outln!(
                    "{}",
                    json!({ "ok": true, "code": exit::OK, "id": id, "attempt": reply["attempt"], "msg_id": reply["msg_id"] })
                );
            } else {
                outln!(
                    "ok task {id} requeued (attempt {})",
                    reply["attempt"].as_u64().unwrap_or(1)
                );
            }
            Ok(exit::code(exit::OK))
        }
        Err(e) => {
            if json_out {
                outln!(
                    "{}",
                    json!({ "ok": false, "code": exit::REFUSED, "reason": e })
                );
            } else {
                errln!("refused: {e}");
            }
            Ok(exit::code(exit::REFUSED))
        }
    }
}

async fn cmd_import_board(raw: &[String]) -> Result<ExitCode, String> {
    let a = match ParsedArgs::parse(raw, &["url", "token", "token-file"], &["dry-run", "json"]) {
        Ok(a) => a,
        Err(e) => {
            errln!("sommelier: {e}");
            return Ok(exit::code(exit::WRONG_USAGE));
        }
    };
    let Some(file) = a.pos.first() else {
        errln!("sommelier: usage: sommelier task import-board FILE [--dry-run] [--json]");
        return Ok(exit::code(exit::WRONG_USAGE));
    };
    let json_out = a.flag("json");
    let dry_run = a.flag("dry-run");
    let text = fs::read_to_string(file).map_err(|e| format!("cannot read {file}: {e}"))?;
    let rows = parse_board_tsv(&text)?;

    let mut imported = Vec::new();
    if dry_run {
        for row in &rows {
            imported.push(board_row_to_task_payload(row));
        }
    } else {
        let opts = client_opts(&a)?;
        for row in &rows {
            let mut payload = board_row_to_task_payload(row);
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("upsert".into(), json!(true));
            }
            call_op(&opts, "task.add", payload.clone()).await?;
            imported.push(payload);
        }
    }

    if json_out {
        outln!(
            "{}",
            json!({
                "ok": true,
                "code": exit::OK,
                "count": imported.len(),
                "dry_run": dry_run,
                "tasks": imported,
            })
        );
    } else {
        outln!(
            "ok {} {} tasks from {}",
            if dry_run { "parsed" } else { "imported" },
            imported.len(),
            file
        );
    }
    Ok(exit::code(exit::OK))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> ParsedArgs {
        let raw: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        ParsedArgs::parse(&raw, &["risk", "min-trust", "review", "credit"], &[]).unwrap()
    }

    #[test]
    fn order_flags_become_body_fields_and_only_those_given() {
        assert_eq!(order_fields(&parse(&[])).unwrap(), json!({}));
        let a = parse(&[
            "--risk",
            "low",
            "--min-trust",
            "0",
            "--review",
            "newcomer",
            "--credit",
            "none",
        ]);
        assert_eq!(
            order_fields(&a).unwrap(),
            json!({"risk": "low", "min_trust": 0, "review": "newcomer", "credit": "none"})
        );
    }

    #[test]
    fn bad_order_flags_say_what_to_fix() {
        for (args, want) in [
            (&["--risk", "guarded"][..], "--risk takes low or normal"),
            (&["--min-trust", "4"][..], "--min-trust takes a number"),
            (&["--min-trust", "x"][..], "--min-trust takes a number"),
            (&["--credit", "all"][..], "--credit takes handle or none"),
            (&["--review", " "][..], "--review needs the name"),
        ] {
            let e = order_fields(&parse(args)).unwrap_err();
            assert!(e.contains(want), "{e}");
        }
    }

    #[test]
    fn approve_edits_become_typed_fields() {
        let e = approve_edits(&[
            "scope=src/a, src/b".into(),
            "min-trust=1".into(),
            "prior_art=true".into(),
            "after=t1, t2".into(),
        ])
        .unwrap();
        assert_eq!(
            e,
            json!({"scope": "src/a, src/b", "min_trust": 1, "prior_art": true, "deps": ["t1", "t2"]})
        );
        assert!(approve_edits(&["scope".into()]).is_err());
        assert!(approve_edits(&["min_trust=7".into()]).is_err());
    }

    #[test]
    fn the_order_line_shows_the_four_fields() {
        let t = json!({"risk": "guarded", "min_trust": 2, "review": "default", "credit": "none"});
        assert_eq!(
            order_line(&t),
            "risk=guarded min_trust=2 review=default credit=none"
        );
        assert_eq!(
            order_line(&json!({})),
            "risk=normal min_trust=2 review=default credit=handle"
        );
    }
}
