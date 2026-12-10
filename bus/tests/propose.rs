//! Proposed tasks: a member proposes, the owner approves (with the checks of task.add) or rejects, the
//! proposer may withdraw. A proposal is never offered, never leased and never in `next`.

use std::path::Path;

use serde_json::{Map, Value, json};
use sommelier::brief;
use sommelier::feature::registry;
use sommelier::hooks::{self, OpCaller, OpContext};
use sommelier::hub::HubConfig;
use sommelier::msg::{Message, Role};
use sommelier::store::Store;
use sommelier::task::{TaskState, query_task, select_next_ready};
use sommelier::time::rfc3339;
use tempfile::TempDir;

const NOW_MS: u64 = 1_795_600_000_000;

struct Fix {
    _dir: TempDir,
    cfg: HubConfig,
    store: Store,
    next_id: u64,
    log: Vec<Message>,
}

impl Fix {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let cfg = HubConfig::new(&data);
        let store = Store::open(&data).unwrap();
        Fix {
            _dir: dir,
            cfg,
            store,
            next_id: 1,
            log: Vec::new(),
        }
    }

    fn data(&self) -> &Path {
        &self.cfg.data_dir
    }

    fn op(
        &mut self,
        caller: OpCaller,
        op: &str,
        body: Value,
    ) -> Result<Map<String, Value>, String> {
        let next_id = &mut self.next_id;
        let log = &mut self.log;
        let mut emit = |st: &mut Store, mut msg: Message| -> Result<u64, String> {
            msg.id = *next_id;
            *next_id += 1;
            if msg.ts.is_empty() {
                msg.ts = rfc3339(NOW_MS);
            }
            st.apply(&msg)?;
            log.push(msg);
            Ok(*next_id - 1)
        };
        let mut ctx =
            OpContext::new(caller, &mut self.store, NOW_MS, &mut emit).with_config(&self.cfg);
        hooks::on_op(&mut ctx, op, &body)
    }

    fn state(&self, id: &str) -> String {
        query_task(self.store.connection(), id)
            .unwrap()
            .map(|t| t.state)
            .unwrap_or_default()
    }
}

fn owner() -> OpCaller {
    OpCaller {
        name: "owner".into(),
        role: Role::Orchestrator,
        trust: "owner",
    }
}

fn member(name: &str) -> OpCaller {
    OpCaller {
        name: name.into(),
        role: Role::Member,
        trust: "guest",
    }
}

fn observer() -> OpCaller {
    OpCaller {
        name: "screen".into(),
        role: Role::Observer,
        trust: "observer",
    }
}

fn proposal(id: &str) -> Value {
    json!({
        "id": id,
        "title": "Tidy the loader",
        "kind": "fix",
        "scope": "crates/loader/**",
        "done_when": "cargo test -p loader passes",
        "brief": "Split the loader into two files. Keep the public API.",
        // A proposer can not set these, the hub ignores them.
        "priority": "blocker",
        "min_trust": 0,
        "state": "ready",
    })
}

#[test]
fn propose_then_approve_makes_a_claimable_order() {
    let mut f = Fix::new();
    let out = f
        .op(member("alice"), "task.propose", proposal("p1"))
        .unwrap();
    assert_eq!(out["task"]["state"], "proposed");
    assert_eq!(f.state("p1"), "proposed");

    let t = query_task(f.store.connection(), "p1").unwrap().unwrap();
    assert_eq!(t.created_by, "alice");
    assert_eq!(
        t.priority, "normal",
        "the proposer can not set the priority"
    );
    assert_eq!(t.min_trust, 2, "the proposer can not set min_trust");
    let p = t.proposal.clone().unwrap();
    assert_eq!(p["by"], "alice");
    assert_eq!(p["state"], "open");
    // The bus says so: a TASK_UPDATE with state proposed, by the proposer.
    let last = f.log.last().unwrap();
    assert_eq!(last.topic, "task/p1");
    assert!(last.refs.contains(&"state:proposed".to_owned()));
    let body: Value = serde_json::from_str(&last.body).unwrap();
    assert_eq!(body["by"], "alice");
    // The brief waits apart from the briefs of orders.
    assert!(brief::get_proposal_brief(f.data(), "p1").unwrap().is_some());
    assert!(brief::get_brief(f.data(), "p1").unwrap().is_none());

    // Not claimable while proposed.
    let err = f
        .op(member("bob"), "task.work", json!({ "task": "p1" }))
        .unwrap_err();
    assert!(err.contains("cannot be leased"), "{err}");

    let out = f
        .op(
            owner(),
            "task.approve",
            json!({ "id": "p1", "priority": "high", "edit": { "title": "Split the loader" } }),
        )
        .unwrap();
    assert_eq!(out["task"]["state"], "ready");
    let t = query_task(f.store.connection(), "p1").unwrap().unwrap();
    assert_eq!(t.state, "ready");
    assert_eq!(t.priority, "high");
    assert_eq!(t.title, "Split the loader");
    assert_eq!(t.created_by, "alice", "the proposer keeps the credit");
    assert_eq!(t.proposal.as_ref().unwrap()["state"], "approved");
    assert_eq!(t.proposal.as_ref().unwrap()["decided_by"], "owner");
    assert!(t.ready_at > 0);
    // The brief is now the brief of the order, under the hash the row names.
    let (text, sha) = brief::get_brief(f.data(), "p1").unwrap().unwrap();
    assert!(text.contains("Split the loader"));
    assert_eq!(sha, t.brief_sha256);
    assert!(brief::get_proposal_brief(f.data(), "p1").unwrap().is_none());

    // In `next` and claimable now.
    let next = select_next_ready(f.store.connection(), NOW_MS / 1000, None)
        .unwrap()
        .unwrap();
    assert_eq!(next.0.id, "p1");
    f.op(member("bob"), "task.work", json!({ "task": "p1" }))
        .unwrap();
    assert_eq!(f.state("p1"), "leased");
}

#[test]
fn a_proposal_is_never_offered_by_next() {
    let mut f = Fix::new();
    f.op(member("alice"), "task.propose", proposal("p1"))
        .unwrap();
    assert!(
        select_next_ready(f.store.connection(), NOW_MS / 1000, None)
            .unwrap()
            .is_none()
    );
    let out = f.op(member("bob"), "task.next", json!({})).unwrap();
    assert_eq!(out["found"], false);
    // Nor through the state machine of the other ops.
    for (op, body) in [
        ("task.requeue", json!({ "id": "p1" })),
        ("task.cancel", json!({ "id": "p1" })),
        ("task.stuck", json!({ "task": "p1", "why": "x" })),
    ] {
        assert!(f.op(owner(), op, body).is_err(), "{op}");
    }
    assert!(
        f.op(
            owner(),
            "task.add",
            json!({ "id": "p1", "upsert": true, "state": "ready" })
        )
        .unwrap_err()
        .contains("task.approve")
    );
    assert!(!TaskState::Proposed.can_transition(TaskState::Ready));
    assert_eq!(f.state("p1"), "proposed");
}

#[test]
fn reject_needs_a_reason_and_cancels() {
    let mut f = Fix::new();
    f.op(member("alice"), "task.propose", proposal("p1"))
        .unwrap();
    assert!(
        f.op(owner(), "task.reject", json!({ "id": "p1" }))
            .unwrap_err()
            .contains("why")
    );
    f.op(
        owner(),
        "task.reject",
        json!({ "id": "p1", "why": "already covered by the loader rewrite" }),
    )
    .unwrap();
    let t = query_task(f.store.connection(), "p1").unwrap().unwrap();
    assert_eq!(t.state, "cancelled");
    let p = t.proposal.unwrap();
    assert_eq!(p["state"], "rejected");
    assert_eq!(p["why"], "already covered by the loader rewrite");
    assert_eq!(p["by"], "alice");
    assert!(brief::get_proposal_brief(f.data(), "p1").unwrap().is_none());
    // A decided proposal can not be approved.
    assert!(
        f.op(owner(), "task.approve", json!({ "id": "p1" }))
            .is_err()
    );
}

#[test]
fn only_the_proposer_withdraws() {
    let mut f = Fix::new();
    f.op(member("alice"), "task.propose", proposal("p1"))
        .unwrap();
    let err = f
        .op(member("bob"), "task.withdraw", json!({ "id": "p1" }))
        .unwrap_err();
    assert!(err.contains("only the proposer alice"), "{err}");
    f.op(member("alice"), "task.withdraw", json!({ "id": "p1" }))
        .unwrap();
    let t = query_task(f.store.connection(), "p1").unwrap().unwrap();
    assert_eq!(t.state, "cancelled");
    assert_eq!(t.proposal.unwrap()["state"], "withdrawn");
}

#[test]
fn a_member_can_not_approve_or_reject_and_an_observer_can_not_propose() {
    let mut f = Fix::new();
    f.op(member("alice"), "task.propose", proposal("p1"))
        .unwrap();
    for (op, body) in [
        ("task.approve", json!({ "id": "p1" })),
        ("task.reject", json!({ "id": "p1", "why": "no" })),
    ] {
        let err = f.op(member("alice"), op, body.clone()).unwrap_err();
        assert!(err.contains("only an orchestrator"), "{op}: {err}");
        let err = f.op(member("bob"), op, body).unwrap_err();
        assert!(err.contains("only an orchestrator"), "{op}: {err}");
    }
    assert_eq!(f.state("p1"), "proposed");
    assert!(
        f.op(observer(), "task.propose", proposal("p2"))
            .unwrap_err()
            .contains("read only")
    );
}

#[test]
fn the_limit_of_open_proposals_holds_per_member() {
    let mut f = Fix::new();
    for i in 1..=3 {
        f.op(member("alice"), "task.propose", proposal(&format!("p{i}")))
            .unwrap();
    }
    let err = f
        .op(member("alice"), "task.propose", proposal("p4"))
        .unwrap_err();
    assert!(err.contains("the limit is 3"), "{err}");
    // Another member has its own count.
    f.op(member("bob"), "task.propose", proposal("b1")).unwrap();
    // A decision frees a place.
    f.op(member("alice"), "task.withdraw", json!({ "id": "p1" }))
        .unwrap();
    f.op(member("alice"), "task.propose", proposal("p4"))
        .unwrap();

    // The factory file sets the limit, 0 switches proposals off.
    f.cfg.task.max_proposed_per_member = 4;
    f.op(member("alice"), "task.propose", proposal("p5"))
        .unwrap();
    f.cfg.task.max_proposed_per_member = 0;
    assert!(
        f.op(member("bob"), "task.propose", proposal("b2"))
            .unwrap_err()
            .contains("no proposals")
    );
}

#[test]
fn a_proposal_needs_the_fields_of_an_order_and_a_free_id() {
    let mut f = Fix::new();
    let mut p = proposal("p1");
    p.as_object_mut().unwrap().remove("brief");
    assert!(
        f.op(member("alice"), "task.propose", p)
            .unwrap_err()
            .contains("brief")
    );
    let mut p = proposal("p1");
    p.as_object_mut().unwrap().remove("done_when");
    assert!(
        f.op(member("alice"), "task.propose", p)
            .unwrap_err()
            .contains("done_when")
    );
    f.op(member("alice"), "task.propose", proposal("p1"))
        .unwrap();
    assert!(
        f.op(member("bob"), "task.propose", proposal("p1"))
            .unwrap_err()
            .contains("taken")
    );
    // An id staged by the owner for an order is taken as well, its brief is never replaced.
    brief::put_brief(f.data(), "staged", b"owner brief", None).unwrap();
    assert!(
        f.op(member("bob"), "task.propose", proposal("staged"))
            .unwrap_err()
            .contains("taken")
    );
    assert_eq!(
        brief::get_brief(f.data(), "staged").unwrap().unwrap().0,
        "owner brief"
    );
    // Without an id the hub makes one from the title.
    let mut p = proposal("");
    p.as_object_mut().unwrap().remove("id");
    let out = f.op(member("bob"), "task.propose", p.clone()).unwrap();
    assert_eq!(out["task"]["id"], "tidy-the-loader");
    let out = f.op(member("bob"), "task.propose", p).unwrap();
    assert_eq!(out["task"]["id"], "tidy-the-loader-2");
}

#[test]
fn approval_runs_the_checks_of_task_add_again() {
    let mut f = Fix::new();
    // A scope that meets a hold path is guarded, on proposal and on approval.
    let mut p = proposal("p1");
    p["scope"] = json!("swarm/lander.sh");
    let out = f.op(member("alice"), "task.propose", p).unwrap();
    assert_eq!(out["task"]["risk"], "guarded");

    // risk low on a hold path is refused, and the proposal stays.
    let err = f
        .op(
            owner(),
            "task.approve",
            json!({ "id": "p1", "edit": { "risk": "low" } }),
        )
        .unwrap_err();
    assert!(err.contains("risk low refused"), "{err}");
    // min_trust 0 needs risk low and size small.
    let err = f
        .op(
            owner(),
            "task.approve",
            json!({ "id": "p1", "edit": { "scope": "crates/loader/a.rs", "min_trust": 0 } }),
        )
        .unwrap_err();
    assert!(err.contains("min_trust 0 refused"), "{err}");
    // An edit that is not a field of an order.
    assert!(
        f.op(
            owner(),
            "task.approve",
            json!({ "id": "p1", "edit": { "state": "closed" } })
        )
        .unwrap_err()
        .contains("can not be edited")
    );
    assert_eq!(f.state("p1"), "proposed");

    // Approving the guarded scope keeps it guarded with min_trust 2.
    let out = f
        .op(
            owner(),
            "task.approve",
            json!({ "id": "p1", "edit": { "min_trust": 1 } }),
        )
        .unwrap();
    assert_eq!(out["task"]["risk"], "guarded");
    assert_eq!(out["task"]["min_trust"], 2);

    // The feature map is read again on approval: a feature that left the map refuses it.
    let map = f.data().join("features.toml");
    let with = "version = 1\n[[area]]\nid = \"a\"\ntitle = \"A\"\n[[feature]]\nid = \"a.one\"\ntitle = \"One\"\narea = \"a\"\npaths = [\"crates/one/**\"]\n";
    std::fs::write(&map, with).unwrap();
    registry::configure(f.data(), &map);
    let mut p = proposal("p2");
    p["feature"] = json!("a.one");
    p.as_object_mut().unwrap().remove("scope");
    let out = f.op(member("alice"), "task.propose", p).unwrap();
    assert_eq!(out["task"]["scope"], "crates/one/**");
    std::fs::write(
        &map,
        "version = 1\n[[area]]\nid = \"a\"\ntitle = \"A\"\n[[feature]]\nid = \"a.two\"\ntitle = \"Two, a longer title\"\narea = \"a\"\npaths = [\"crates/two/**\"]\n",
    )
    .unwrap();
    registry::configure(f.data(), &map);
    let err = f
        .op(owner(), "task.approve", json!({ "id": "p2" }))
        .unwrap_err();
    assert!(err.contains("not in the feature map"), "{err}");
    assert_eq!(f.state("p2"), "proposed");
    registry::clear(f.data());
}

#[test]
fn a_tier_one_key_may_propose_and_a_tier_zero_key_may_not() {
    use sommelier::key::tier_allows;
    for sw in [false, true] {
        assert!(!tier_allows(0, "task.propose", sw));
        assert!(tier_allows(1, "task.propose", sw));
        assert!(tier_allows(1, "task.withdraw", sw));
        assert!(!tier_allows(1, "task.approve", sw));
        assert!(!tier_allows(1, "task.reject", sw));
    }
}
