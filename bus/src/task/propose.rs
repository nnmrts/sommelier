//! Proposed tasks: a member proposes an order, the owner approves or rejects it.
//!
//! `task.propose` stores a task in state `proposed` with a proposal record (who, when). A proposed task
//! is never offered, never leased and never in `next`. `task.approve` runs the checks of `task.add`
//! again, with the owner's edits, and makes it `ready`. `task.reject` (with a reason) and
//! `task.withdraw` (by the proposer) make it `cancelled`. The brief of a proposal waits in
//! `briefs/proposed/` and becomes the brief of the order on approval.

use serde_json::{Map, Value, json};

use super::{
    TaskRow, has_required_fields, merge_task_fields, query_task, query_tasks, settle_order,
    str_field,
};
use crate::brief;
use crate::hooks::OpContext;
use crate::msg::{Kind, Message, Role};
use crate::time::rfc3339;

/// Longest reason of a rejection or a withdrawal, in characters.
pub const MAX_WHY_CHARS: usize = 500;

/// The fields a proposer may set. Priority, risk, trust, review and credit are the owner's.
const PROPOSE_FIELDS: [&str; 7] = [
    "id",
    "title",
    "kind",
    "scope",
    "done_when",
    "feature",
    "branch",
];

/// The fields the owner may change on approval.
const EDIT_FIELDS: [&str; 17] = [
    "title",
    "kind",
    "scope",
    "done_when",
    "feature",
    "branch",
    "priority",
    "risk",
    "min_trust",
    "review",
    "credit",
    "size",
    "accepts",
    "track",
    "base_sha",
    "deps",
    "prior_art",
];

fn task_id(body: &Value, op: &str) -> Result<String, String> {
    str_field(body, "id")
        .or_else(|| str_field(body, "task"))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{op} requires `id`"))
}

fn update(ctx: &OpContext<'_>, id: &str, body: Value, state: &str) -> Message {
    Message {
        id: 0,
        ts: rfc3339(ctx.now_ms),
        from: "hub".into(),
        role: Role::Hub,
        kind: Kind::TaskUpdate,
        topic: format!("task/{id}"),
        body: body.to_string(),
        refs: vec![format!("state:{state}")],
        to: Vec::new(),
    }
}

fn slug(title: &str) -> String {
    let slug: String = title
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let mut out = String::new();
    for part in slug.split('-').filter(|p| !p.is_empty()) {
        if !out.is_empty() {
            out.push('-');
        }
        out.push_str(part);
    }
    // At most 32 characters, cut after a whole word when the title is longer.
    let mut short = String::new();
    for part in out.split('-') {
        let extra = if short.is_empty() { 0 } else { 1 };
        if short.len() + extra + part.len() > 32 {
            if short.is_empty() {
                short = part.chars().take(32).collect();
            }
            break;
        }
        if extra == 1 {
            short.push('-');
        }
        short.push_str(part);
    }
    if short.is_empty() {
        "proposal".into()
    } else {
        short
    }
}

/// The id of a new proposal: the one asked for, or the slug of the title with a number when taken.
fn new_id(ctx: &OpContext<'_>, body: &Value, title: &str) -> Result<String, String> {
    let data_dir = &ctx.config().data_dir;
    let taken = |id: &str| -> Result<bool, String> {
        Ok(query_task(ctx.store.connection(), id)?.is_some() || brief::brief_exists(data_dir, id))
    };
    if let Some(id) = str_field(body, "id").filter(|s| !s.is_empty()) {
        brief::validate_brief_id(&id)?;
        if taken(&id)? {
            return Err(format!("task id `{id}` is taken, pick another id"));
        }
        return Ok(id);
    }
    let base = slug(title);
    if !taken(&base)? {
        return Ok(base);
    }
    for n in 2..100 {
        let id = format!("{base}-{n}");
        if !taken(&id)? {
            return Ok(id);
        }
    }
    Err(format!("no free task id for `{base}`, give one with `id`"))
}

fn proposal_of(ctx: &OpContext<'_>, id: &str) -> Result<TaskRow, String> {
    let task =
        query_task(ctx.store.connection(), id)?.ok_or_else(|| format!("task `{id}` not found"))?;
    if task.state != "proposed" {
        return Err(format!(
            "task `{id}` is not a proposal waiting for a decision, its state is `{}`",
            task.state
        ));
    }
    Ok(task)
}

fn proposer(task: &TaskRow) -> String {
    task.proposal
        .as_ref()
        .and_then(|p| p.get("by"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| task.created_by.clone())
}

fn reason(body: &Value, required: bool, op: &str) -> Result<String, String> {
    let why = str_field(body, "why")
        .or_else(|| str_field(body, "reason"))
        .unwrap_or_default();
    if required && why.is_empty() {
        return Err(format!(
            "{op} requires `why`, the reason the proposer reads"
        ));
    }
    if why.chars().count() > MAX_WHY_CHARS {
        return Err(format!(
            "the reason is {} characters, the limit is {MAX_WHY_CHARS}",
            why.chars().count()
        ));
    }
    Ok(why)
}

/// `task.propose`: a member proposes an order. It waits as `proposed` for the owner.
pub fn on_propose(ctx: &mut OpContext<'_>, body: &Value) -> Result<Map<String, Value>, String> {
    let max = ctx.config().task.max_proposed_per_member;
    if max == 0 {
        return Err("this hub takes no proposals ([task] max_proposed_per_member is 0)".into());
    }
    let data_dir = ctx.config().data_dir.clone();
    if data_dir.as_os_str().is_empty() {
        return Err("this hub has no data folder to keep the brief of a proposal".into());
    }
    let now_sec = ctx.now_ms / 1000;
    let me = ctx.caller.name.clone();

    // Only the fields of a proposer count. Anything else in the body is the owner's to set.
    let mut fields = Map::new();
    for key in PROPOSE_FIELDS {
        if let Some(v) = body.get(key) {
            fields.insert(key.into(), v.clone());
        }
    }
    let fields = Value::Object(fields);
    let title = str_field(&fields, "title")
        .filter(|s| !s.is_empty())
        .ok_or("task.propose requires `title`")?;
    if str_field(&fields, "kind").is_none_or(|s| s.is_empty()) {
        return Err("task.propose requires `kind`".into());
    }
    let text = body
        .get("brief")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("task.propose requires `brief`, the text that tells a worker what to do")?;

    let open = query_tasks(ctx.store.connection())?
        .iter()
        .filter(|t| t.state == "proposed" && proposer(t) == me)
        .count();
    if open >= max {
        return Err(format!(
            "you have {open} open proposals, the limit is {max}: withdraw one or wait for the owner to decide"
        ));
    }

    let id = new_id(ctx, &fields, &title)?;
    let mut row = TaskRow {
        id: id.clone(),
        state: "proposed".into(),
        created_by: me.clone(),
        created_at: now_sec,
        ready_at: 0,
        branch: format!("work/{id}"),
        brief_sha256: brief::sha256_hex(text.as_bytes()),
        ..TaskRow::default()
    };
    merge_task_fields(&mut row, &fields);
    row.id = id.clone();
    row.state = "proposed".into();
    let notes = settle_order(&mut row, &fields, &data_dir)?;
    if !has_required_fields(&row) {
        return Err(
            "a proposal needs title, kind, scope and done_when (or a feature that gives the last two)"
                .into(),
        );
    }
    row.proposal = Some(json!({ "by": me, "at": now_sec, "state": "open" }));

    let rec = brief::put_proposal_brief(&data_dir, &id, text.as_bytes())?;
    let msg = update(
        ctx,
        &id,
        json!({
            "v": 1,
            "task": id,
            "prev": "",
            "state": "proposed",
            "attempt": row.attempt,
            "by": me,
            "reason": "proposed",
            "task_row": row,
        }),
        "proposed",
    );
    let msg_id = match ctx.emit(msg) {
        Ok(n) => n,
        Err(e) => {
            brief::drop_proposal_brief(&data_dir, &id);
            return Err(e);
        }
    };
    let mut out = Map::new();
    out.insert("task".into(), json!(row));
    out.insert("brief_sha256".into(), json!(rec.sha256));
    out.insert("msg_id".into(), json!(msg_id));
    if !notes.is_empty() {
        out.insert("notes".into(), json!(notes));
    }
    Ok(out)
}

/// `task.approve`: the owner makes a proposal an order, with optional edits, after the checks of
/// `task.add`.
pub fn on_approve(ctx: &mut OpContext<'_>, body: &Value) -> Result<Map<String, Value>, String> {
    let id = task_id(body, "task.approve")?;
    let mut row = proposal_of(ctx, &id)?;
    let data_dir = ctx.config().data_dir.clone();
    let now_sec = ctx.now_ms / 1000;

    let mut edit = match body.get("edit") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(m)) => m.clone(),
        Some(_) => return Err("`edit` must be an object of fields".into()),
    };
    if let Some(bad) = edit.keys().find(|k| !EDIT_FIELDS.contains(&k.as_str())) {
        return Err(format!(
            "`{bad}` can not be edited on approval, these can: {}",
            EDIT_FIELDS.join(", ")
        ));
    }
    if let Some(p) = str_field(body, "priority").filter(|s| !s.is_empty()) {
        edit.insert("priority".into(), json!(p));
    }
    let edit = Value::Object(edit);

    // The same checks as task.add, on the proposal with the edits. The feature is checked again even
    // when the edits leave it alone: the map may have changed since the proposal.
    merge_task_fields(&mut row, &edit);
    let mut check = edit.clone();
    if check.get("feature").is_none()
        && let (Some(f), Some(obj)) = (row.feature.clone(), check.as_object_mut())
    {
        obj.insert("feature".into(), json!(f));
    }
    let notes = settle_order(&mut row, &check, &data_dir)?;
    if !has_required_fields(&row) {
        return Err("ready task requires id, title, kind, scope, and done_when".into());
    }

    let text = brief::get_proposal_brief(&data_dir, &id)?
        .ok_or_else(|| format!("the brief of proposal `{id}` is missing on the hub"))?;
    let rec = brief::put_brief(&data_dir, &id, text.as_bytes(), None)?;
    row.brief_sha256 = rec.sha256.clone();
    row.state = "ready".into();
    row.ready_at = now_sec;
    let me = ctx.caller.name.clone();
    merge_task_fields(
        &mut row,
        &json!({ "proposal": { "state": "approved", "decided_by": me, "decided_at": now_sec } }),
    );

    let msg = update(
        ctx,
        &id,
        json!({
            "v": 1,
            "task": id,
            "prev": "proposed",
            "state": "ready",
            "attempt": row.attempt,
            "by": me,
            "reason": "approved",
            "task_row": row,
        }),
        "ready",
    );
    let msg_id = ctx.emit(msg)?;
    brief::drop_proposal_brief(&data_dir, &id);
    let mut out = Map::new();
    out.insert("task".into(), json!(row));
    out.insert("msg_id".into(), json!(msg_id));
    if !notes.is_empty() {
        out.insert("notes".into(), json!(notes));
    }
    Ok(out)
}

fn close(
    ctx: &mut OpContext<'_>,
    task: &TaskRow,
    outcome: &str,
    why: &str,
) -> Result<Map<String, Value>, String> {
    let now_sec = ctx.now_ms / 1000;
    let me = ctx.caller.name.clone();
    let id = task.id.clone();
    let msg = update(
        ctx,
        &id,
        json!({
            "v": 1,
            "task": id,
            "prev": "proposed",
            "state": "cancelled",
            "attempt": task.attempt,
            "by": me,
            "reason": if why.is_empty() { outcome } else { why },
            "closed_at": now_sec,
            "proposal": {
                "state": outcome,
                "decided_by": me,
                "decided_at": now_sec,
                "why": why,
            },
        }),
        "cancelled",
    );
    let msg_id = ctx.emit(msg)?;
    brief::drop_proposal_brief(&ctx.config().data_dir, &id);
    let mut out = Map::new();
    out.insert("state".into(), json!("cancelled"));
    out.insert("proposal".into(), json!(outcome));
    out.insert("msg_id".into(), json!(msg_id));
    Ok(out)
}

/// `task.reject`: the owner turns a proposal down, with a reason for the proposer.
pub fn on_reject(ctx: &mut OpContext<'_>, body: &Value) -> Result<Map<String, Value>, String> {
    let id = task_id(body, "task.reject")?;
    let why = reason(body, true, "task.reject")?;
    let task = proposal_of(ctx, &id)?;
    close(ctx, &task, "rejected", &why)
}

/// `task.withdraw`: the proposer takes its own proposal back.
pub fn on_withdraw(ctx: &mut OpContext<'_>, body: &Value) -> Result<Map<String, Value>, String> {
    let id = task_id(body, "task.withdraw")?;
    let why = reason(body, false, "task.withdraw")?;
    let task = proposal_of(ctx, &id)?;
    let by = proposer(&task);
    if by != ctx.caller.name {
        return Err(format!(
            "only the proposer {by} may withdraw proposal `{id}`"
        ));
    }
    close(ctx, &task, "withdrawn", &why)
}

#[cfg(test)]
mod tests {
    use super::slug;

    #[test]
    fn a_title_becomes_a_short_id() {
        assert_eq!(slug("Fix the  shader bounds!"), "fix-the-shader-bounds");
        assert_eq!(slug("***"), "proposal");
        assert!(slug(&"a".repeat(80)).len() <= 32);
        assert_eq!(
            slug("Cache the policy snapshot between ticks"),
            "cache-the-policy-snapshot"
        );
    }
}
