import { useState } from "react";
import type { FormEvent } from "react";
import { Check, Lightbulb, Plus, X } from "@phosphor-icons/react";
import type { BriefResult, OpResult, ProposeInput } from "../api/client";
import type { AccessRole, ProposalItem } from "../api/types";
import { Avatar, Button, CodeChip, MarkdownBrief, StatusLabel } from "../components";
import "./proposals.css";

type Props = {
  proposals: ProposalItem[];
  role: AccessRole;
  currentUser: string;
  canPropose: boolean;
  onPropose: (input: ProposeInput) => Promise<OpResult>;
  onApprove: (id: string, priority: string) => Promise<OpResult>;
  onReject: (id: string, why: string) => Promise<OpResult>;
  onWithdraw: (id: string) => Promise<OpResult>;
  fetchBrief: (id: string) => Promise<BriefResult>;
  onOpenTask: (id: string) => void;
  onNotice: (text: string, tone: "good" | "warning") => void;
};

function initialsFor(name: string): string {
  const clean = name.replace(/^[^a-zA-Z0-9]+/, "");
  return (clean.length >= 2 ? clean.slice(0, 2) : clean || "SM").toUpperCase();
}

/** How many decided proposals stay listed under the open ones. */
const DECIDED_SHOWN = 8;

function outcomeTone(state: ProposalItem["state"]) {
  if (state === "approved") return "good" as const;
  if (state === "rejected") return "danger" as const;
  return "muted" as const;
}

function ProposeForm({
  onPropose,
  onDone,
  onNotice,
}: {
  onPropose: Props["onPropose"];
  onDone: () => void;
  onNotice: Props["onNotice"];
}) {
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");

  async function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const form = event.currentTarget;
    const data = new FormData(form);
    const value = (key: string) => String(data.get(key) ?? "").trim();
    const input: ProposeInput = {
      title: value("title"),
      kind: value("kind") || "fix",
      scope: value("scope"),
      done: value("done"),
      brief: value("brief"),
    };
    if (!input.title || !input.scope || !input.done || !input.brief) {
      setError("Fill in the title, scope, done when and brief.");
      return;
    }
    setBusy(true);
    setError("");
    const result = await onPropose(input);
    setBusy(false);
    if (!result.ok) {
      setError(result.error ?? "The hub refused the proposal.");
      return;
    }
    form.reset();
    onNotice(`${result.id ?? "Proposal"} sent. It waits for the owner.`, "good");
    onDone();
  }

  return (
    <form className="proposal-form" onSubmit={submit}>
      <label>
        Title
        <input name="title" required maxLength={120} placeholder="What should be done?" autoFocus />
      </label>
      <div className="proposal-form-columns">
        <label>
          Scope
          <input name="scope" required placeholder="bus/src/policy.rs" className="mono" />
        </label>
        <label>
          Kind
          <select name="kind" defaultValue="fix">
            <option value="fix">fix</option>
            <option value="review">review</option>
            <option value="scout">scout</option>
            <option value="run">run</option>
          </select>
        </label>
      </div>
      <label>
        Done when
        <input name="done" required placeholder="The check that proves it is done" />
      </label>
      <label>
        Brief
        <textarea
          name="brief"
          required
          rows={5}
          placeholder="What is wrong, what should change, and anything a worker needs to know. Markdown works."
        />
      </label>
      {error && (
        <p className="proposal-form-error" role="alert">
          {error}
        </p>
      )}
      <div className="proposal-form-actions">
        <Button variant="ghost" size="sm" onClick={onDone}>
          Cancel
        </Button>
        <Button variant="primary" size="sm" type="submit" disabled={busy}>
          <Lightbulb size={15} /> {busy ? "Sending…" : "Propose"}
        </Button>
      </div>
    </form>
  );
}

function ProposalCard({
  proposal,
  role,
  currentUser,
  onApprove,
  onReject,
  onWithdraw,
  fetchBrief,
  onNotice,
}: {
  proposal: ProposalItem;
  role: AccessRole;
  currentUser: string;
  onApprove: Props["onApprove"];
  onReject: Props["onReject"];
  onWithdraw: Props["onWithdraw"];
  fetchBrief: Props["fetchBrief"];
  onNotice: Props["onNotice"];
}) {
  const [brief, setBrief] = useState<BriefResult | null>(null);
  const [briefOpen, setBriefOpen] = useState(false);
  const [rejecting, setRejecting] = useState(false);
  const [why, setWhy] = useState("");
  const [priority, setPriority] = useState("Normal");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const isOwner = role === "Orchestrator";
  const isMine = proposal.proposer === currentUser && Boolean(currentUser);

  async function toggleBrief() {
    if (!briefOpen && !brief) setBrief(await fetchBrief(proposal.id));
    setBriefOpen(!briefOpen);
  }

  async function run(action: () => Promise<OpResult>, done: string) {
    setBusy(true);
    setError("");
    const result = await action();
    setBusy(false);
    if (!result.ok) {
      setError(result.error ?? "The hub refused it.");
      return;
    }
    setRejecting(false);
    onNotice(done, "good");
  }

  return (
    <article className="proposal-card">
      <header className="proposal-card-head">
        <div className="proposal-card-title">
          <h3>{proposal.title}</h3>
          <span className="proposal-meta">
            <span className="mono proposal-id">{proposal.id}</span>
            <span aria-hidden="true">·</span>
            <Avatar initials={initialsFor(proposal.proposer)} person={proposal.proposer} size="xs" />
            <span>
              {proposal.proposer} proposed {proposal.proposedAt}
            </span>
          </span>
        </div>
        <div className="proposal-badges">
          <StatusLabel variant="chip" tone="muted">
            {proposal.kind}
          </StatusLabel>
          {proposal.risk === "guarded" && (
            <StatusLabel variant="chip" tone="warning">
              guarded
            </StatusLabel>
          )}
        </div>
      </header>

      <dl className="proposal-facts">
        <dt>Scope</dt>
        <dd>
          <CodeChip small>{proposal.scope}</CodeChip>
          {proposal.feature && <CodeChip small>{proposal.feature}</CodeChip>}
        </dd>
        <dt>Done when</dt>
        <dd>{proposal.done}</dd>
      </dl>

      <button
        type="button"
        className="proposal-brief-toggle"
        aria-expanded={briefOpen}
        onClick={() => void toggleBrief()}
      >
        {briefOpen ? "Hide brief" : "Read brief"}
      </button>
      {briefOpen && brief && (
        <div className="proposal-brief">
          {brief.status === "ok" ? (
            <MarkdownBrief content={brief.content} />
          ) : (
            <p className="proposal-brief-missing">{brief.content}</p>
          )}
        </div>
      )}

      {error && (
        <p className="proposal-form-error" role="alert">
          {error}
        </p>
      )}

      {isOwner && !rejecting && (
        <div className="proposal-actions">
          <label className="proposal-priority">
            <span>Priority</span>
            <select value={priority} onChange={(e) => setPriority(e.target.value)} disabled={busy}>
              <option>Blocker</option>
              <option>High</option>
              <option>Normal</option>
              <option>Filler</option>
            </select>
          </label>
          <Button
            variant="primary"
            size="sm"
            disabled={busy}
            onClick={() =>
              void run(
                () => onApprove(proposal.id, priority),
                `${proposal.id} approved. It is ready for workers.`,
              )
            }
          >
            <Check size={15} /> Approve
          </Button>
          <Button variant="secondary" size="sm" disabled={busy} onClick={() => setRejecting(true)}>
            <X size={15} /> Reject
          </Button>
        </div>
      )}
      {isOwner && rejecting && (
        <form
          className="proposal-reject"
          onSubmit={(event) => {
            event.preventDefault();
            if (!why.trim()) {
              setError("Say why, the proposer reads it.");
              return;
            }
            void run(() => onReject(proposal.id, why.trim()), `${proposal.id} rejected.`);
          }}
        >
          <label>
            Reason for {proposal.proposer}
            <input
              value={why}
              onChange={(e) => setWhy(e.target.value)}
              maxLength={500}
              placeholder="Why this is not going on the backlog"
              autoFocus
            />
          </label>
          <div className="proposal-form-actions">
            <Button variant="ghost" size="sm" onClick={() => setRejecting(false)} disabled={busy}>
              Cancel
            </Button>
            <Button variant="secondary" size="sm" type="submit" disabled={busy}>
              <X size={15} /> Reject proposal
            </Button>
          </div>
        </form>
      )}
      {!isOwner && isMine && (
        <div className="proposal-actions">
          <Button
            variant="ghost"
            size="sm"
            disabled={busy}
            onClick={() => void run(() => onWithdraw(proposal.id), `${proposal.id} withdrawn.`)}
          >
            Withdraw
          </Button>
        </div>
      )}
    </article>
  );
}

export default function ProposalsPanel({
  proposals,
  role,
  currentUser,
  canPropose,
  onPropose,
  onApprove,
  onReject,
  onWithdraw,
  fetchBrief,
  onOpenTask,
  onNotice,
}: Props) {
  const [formOpen, setFormOpen] = useState(false);
  const open = proposals.filter((p) => p.state === "open");
  const decided = proposals.filter((p) => p.state !== "open").slice(0, DECIDED_SHOWN);
  const isOwner = role === "Orchestrator";

  return (
    <div className="proposals-scroll">
      <div className="proposals">
        <header className="proposals-head">
          <div>
            <h2>Proposed tasks</h2>
            <p>
              {isOwner
                ? "Members proposed these. Approve one to put it on the backlog, or reject it with a reason."
                : "Members propose work here. The owner approves it onto the backlog or turns it down. Nobody can claim a proposal."}
            </p>
          </div>
          {canPropose && !formOpen && (
            <Button variant="primary" size="sm" onClick={() => setFormOpen(true)}>
              <Plus size={16} /> Propose a task
            </Button>
          )}
        </header>

        {formOpen && (
          <ProposeForm onPropose={onPropose} onDone={() => setFormOpen(false)} onNotice={onNotice} />
        )}

        {!canPropose && role === "Public" && (
          <p className="proposals-hint">Sign in with a member token to propose a task.</p>
        )}

        {open.length === 0 ? (
          <div className="proposals-empty">
            <strong>No open proposals</strong>
            <span>
              {canPropose ? "Have an idea for the backlog? Propose it." : "Nothing is waiting for the owner."}
            </span>
          </div>
        ) : (
          <div className="proposals-list">
            {open.map((p) => (
              <ProposalCard
                key={p.id}
                proposal={p}
                role={role}
                currentUser={currentUser}
                onApprove={onApprove}
                onReject={onReject}
                onWithdraw={onWithdraw}
                fetchBrief={fetchBrief}
                onNotice={onNotice}
              />
            ))}
          </div>
        )}

        {decided.length > 0 && (
          <section className="proposals-decided" aria-label="Recently decided proposals">
            <h3>Recently decided</h3>
            <ul>
              {decided.map((p) => (
                <li key={p.id}>
                  <StatusLabel variant="chip" tone={outcomeTone(p.state)}>
                    {p.state}
                  </StatusLabel>
                  {p.state === "approved" ? (
                    <button type="button" className="proposal-decided-title" onClick={() => onOpenTask(p.id)}>
                      {p.title}
                    </button>
                  ) : (
                    <span className="proposal-decided-title">{p.title}</span>
                  )}
                  <span className="proposal-decided-meta">
                    by {p.proposer}
                    {p.decidedAt ? ` · ${p.decidedAt}` : ""}
                  </span>
                  {p.why && <span className="proposal-decided-why">{p.why}</span>}
                </li>
              ))}
            </ul>
          </section>
        )}
      </div>
    </div>
  );
}
