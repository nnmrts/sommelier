//! `metric.add` (orchestrator): the metrics of one run, written by the hub as the FACT
//! `metric/<sha>/<machine_class>`, which the regress module projects into `METRIC` and `BASELINE`.
//!
//! The topic `metric/` is the hub's own, so a client cannot write it. This op is the way in for a
//! runner that is not on the hub machine, such as a lander that runs a test suite on its own
//! hardware. Without it metrics reach the hub only through `sommelier metric add` on the hub machine,
//! which writes the tables but not the log.

use serde_json::{Map, Value, json};

use crate::hooks::OpContext;
use crate::msg::{Kind, Message, Role};
use crate::report::orders::{plain_commit, plain_id};
use crate::time::rfc3339;

/// Most rows in one request.
pub const MAX_ROWS: usize = 64;

/// The body of a hub message is at most 4096 bytes. Leave room for the frame.
const MAX_BODY: usize = 4000;

/// Handles the requests `metric.*`.
pub fn on_op(
    ctx: &mut OpContext<'_>,
    op: &str,
    body: &Value,
) -> Result<Map<String, Value>, String> {
    match op {
        "metric.add" => add(ctx, body),
        other => Err(format!("unknown op `{other}` (metric.add)")),
    }
}

/// A metric name: lower case letters, digits, `.` and `_`, 1 to 64 characters.
fn plain_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 64
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_'))
}

fn text<'a>(body: &'a Value, field: &str) -> Result<&'a str, String> {
    body.get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("the request needs the text field `{field}`"))
}

/// The FACT body of a `metric.add` request, checked. Pure, so it is tested without a hub.
pub fn fact_body(body: &Value) -> Result<(String, String, String), String> {
    let sha = text(body, "sha")?;
    if !plain_commit(sha) {
        return Err("`sha` must be a commit of 7 to 64 lower case hex digits".into());
    }
    let machine_class = text(body, "machine_class")?;
    if !plain_id(machine_class) {
        return Err(
            "`machine_class` must be 1 to 64 characters of letters, digits, `.`, `_` or `-`".into(),
        );
    }
    let run_id = match body.get("run_id") {
        None | Some(Value::Null) => "run-0",
        Some(Value::String(r)) if plain_id(r) => r.as_str(),
        Some(_) => {
            return Err(
                "`run_id` must be 1 to 64 characters of letters, digits, `.`, `_` or `-`".into(),
            );
        }
    };
    let rows = body
        .get("rows")
        .and_then(Value::as_array)
        .filter(|r| !r.is_empty() && r.len() <= MAX_ROWS)
        .ok_or_else(|| format!("the request needs `rows`, a list of 1 to {MAX_ROWS} metrics"))?;
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let scenario = text(row, "scenario")?;
        if !plain_id(scenario) {
            return Err(format!(
                "scenario `{}` must be 1 to 64 characters of letters, digits, `.`, `_` or `-`",
                scenario.chars().take(32).collect::<String>()
            ));
        }
        let name = text(row, "name")?;
        if !plain_name(name) {
            return Err(format!(
                "metric name `{}` must be 1 to 64 characters of a-z, 0-9, `.` or `_`",
                name.chars().take(32).collect::<String>()
            ));
        }
        let value = row
            .get("value")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .ok_or_else(|| format!("metric `{name}` needs a finite number as `value`"))?;
        out.push(json!({"run_id": run_id, "scenario": scenario, "name": name, "value": value}));
    }
    let fact = json!({"sha": sha, "machine_class": machine_class, "run_id": run_id, "rows": out})
        .to_string();
    if fact.len() > MAX_BODY {
        return Err(format!(
            "the metrics take {} bytes, at most {MAX_BODY} fit in one message: send fewer rows",
            fact.len()
        ));
    }
    Ok((sha.to_owned(), machine_class.to_owned(), fact))
}

fn add(ctx: &mut OpContext<'_>, body: &Value) -> Result<Map<String, Value>, String> {
    if ctx.caller.role != Role::Orchestrator {
        return Err("metric.add needs an orchestrator token".into());
    }
    let (sha, machine_class, fact) = fact_body(body)?;
    let rows = body["rows"].as_array().map_or(0, Vec::len);
    let id = ctx.emit(Message {
        id: 0,
        ts: rfc3339(ctx.now_ms),
        from: "hub".into(),
        role: Role::Hub,
        kind: Kind::Fact,
        topic: format!("metric/{sha}/{machine_class}"),
        body: fact,
        refs: vec![],
        to: vec![],
    })?;
    let mut out = Map::new();
    out.insert("msg".into(), json!(id));
    out.insert("rows".into(), json!(rows));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::regress::parse_fact_metric_rows;

    #[test]
    fn a_good_request_becomes_rows_the_projection_reads() {
        let body = json!({"sha": "abc1234", "machine_class": "m4-macos26", "run_id": "r1",
            "rows": [{"scenario": "dock.trees", "name": "spikes", "value": 3.0},
                     {"scenario": "dock", "name": "fps_median", "value": 31.5}]});
        let (sha, mc, fact) = fact_body(&body).unwrap();
        assert_eq!((sha.as_str(), mc.as_str()), ("abc1234", "m4-macos26"));
        let rows = parse_fact_metric_rows("metric/abc1234/m4-macos26", &fact, 0, 7).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].scenario, "dock.trees");
        assert_eq!(rows[0].name, "spikes");
        assert_eq!(rows[1].value, 31.5);
        assert!(rows.iter().all(|r| r.run_id == "r1" && r.machine_class == "m4-macos26"));
    }

    #[test]
    fn bad_requests_are_refused_with_one_line() {
        let good = json!({"sha": "abc1234", "machine_class": "m4",
            "rows": [{"scenario": "s", "name": "n", "value": 1.0}]});
        let mut cases = Vec::new();
        for (k, v) in [
            ("sha", json!("xyz")),
            ("machine_class", json!("a/b")),
            ("run_id", json!("a b")),
            ("rows", json!([])),
            ("rows", json!([{"scenario": "s", "name": "Bad Name", "value": 1.0}])),
            ("rows", json!([{"scenario": "s/x", "name": "n", "value": 1.0}])),
            ("rows", json!([{"scenario": "s", "name": "n", "value": "x"}])),
        ] {
            let mut b = good.clone();
            b[k] = v;
            cases.push(b);
        }
        let many: Vec<Value> = (0..MAX_ROWS + 1)
            .map(|i| json!({"scenario": format!("s{i}"), "name": "n", "value": 1.0}))
            .collect();
        let mut b = good.clone();
        b["rows"] = json!(many);
        cases.push(b);
        for b in cases {
            let err = fact_body(&b).expect_err(&b.to_string());
            assert!(!err.contains('\n'), "{err}");
        }
        assert!(fact_body(&good).is_ok());
    }
}
