import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { adaptApiState, redactSnapshotForPublic } from "./adapter";
import { initialDemoSnapshot } from "./demo";
import type {
  AccessRole,
  ApiStateSnapshot,
  BusMessage,
  DataSourceMode,
  FactorySnapshot,
  HubIdentity,
  ProposalItem,
  SchedulerStatus,
  WorkTask,
} from "./types";

export type BriefResult = {
  status: "ok" | "auth-required" | "not-found";
  content: string;
};

export type CreateTaskInput = {
  title: string;
  scope: string;
  done: string;
  priority: string;
  state: "Draft" | "Ready";
  kind?: string;
  risk?: "low" | "normal" | "guarded";
};

export type ProposeInput = {
  title: string;
  kind: string;
  scope: string;
  done: string;
  brief: string;
};

/** The answer of the hub to one request sent by the dashboard. */
export type OpResult = { ok: boolean; error?: string; id?: string };

/** Longest proposal brief the dashboard sends: the request frame of the hub is 8 KiB. */
export const MAX_PROPOSAL_BRIEF_BYTES = 6 * 1024;

function isLiveApiSnapshot(payload: unknown): payload is ApiStateSnapshot {
  if (!payload || typeof payload !== "object") return false;
  const record = payload as Record<string, unknown>;
  if (record.mode === "demo") return false;
  return "hub" in record || "members" in record || "tasks" in record || "recent" in record;
}

function makeWsUrl(sinceId: number): string {
  const proto = window.location.protocol === "https:" ? "wss:" : "ws:";
  const query = new URLSearchParams();
  query.set("since", String(Math.max(1, sinceId)));
  return `${proto}//${window.location.host}/?${query.toString()}`;
}

function parseRole(raw: unknown): AccessRole {
  if (typeof raw !== "string") return "Observer";
  switch (raw.toLowerCase()) {
    case "orchestrator":
      return "Orchestrator";
    case "member":
      return "Member";
    case "observer":
      return "Observer";
    default:
      return "Public";
  }
}

const REFRESH_KINDS = new Set([
  "TASK_UPDATE",
  "TASK",
  "FACT",
  "ALERT",
  "OFFER",
  "READY",
  "LANDED",
  "CLAIM",
  "RELEASE",
  "POLICY",
  "HELLO",
  "STATUS",
]);

export function useSommelierData(previewRole: AccessRole) {
  const [source, setSource] = useState<DataSourceMode>("demo");
  const [liveStatus, setLiveStatus] = useState<"demo" | "connecting" | "connected" | "auth-required">("demo");
  const [snapshot, setSnapshot] = useState<FactorySnapshot>(initialDemoSnapshot);
  const [identity, setIdentity] = useState<HubIdentity | null>(null);
  const [lastError, setLastError] = useState<string>("");
  const [policyMode, setPolicyMode] = useState<SchedulerStatus["mode"] | null>(null);

  const wsRef = useRef<WebSocket | null>(null);
  const hubIdRef = useRef<number>(initialDemoSnapshot.hubId);
  const identityRef = useRef<HubIdentity | null>(null);
  const refreshTimerRef = useRef<number | null>(null);
  const pendingRef = useRef(new Map<string, (result: OpResult) => void>());
  const ridSeqRef = useRef(0);

  useEffect(() => {
    hubIdRef.current = snapshot.hubId;
  }, [snapshot.hubId]);

  useEffect(() => {
    identityRef.current = identity;
  }, [identity]);

  // Scrub any `?token=` accidentally pasted into the browser address bar without reading it.
  useEffect(() => {
    if (typeof window === "undefined") return;
    const url = new URL(window.location.href);
    if (url.searchParams.has("token")) {
      url.searchParams.delete("token");
      window.history.replaceState({}, "", `${url.pathname}${url.search}${url.hash}`);
    }
  }, []);

  const loadLivePolicy = useCallback(async () => {
    try {
      const res = await fetch("/api/policy", {
        headers: { Accept: "application/json" },
        credentials: "same-origin",
        cache: "no-store",
      });
      if (!res.ok) return;
      const json = (await res.json()) as Record<string, unknown>;
      const pol = json.policy as Record<string, unknown> | undefined;
      const mode = typeof pol?.mode === "string" ? pol.mode.toLowerCase() : "";
      if (mode === "off" || mode === "shadow" || mode === "enforce") {
        setPolicyMode(mode);
      }
    } catch {
      // Policy endpoint optional for public readers.
    }
  }, []);

  const loadSessionIdentity = useCallback(async (): Promise<boolean> => {
    try {
      const res = await fetch("/api/session", {
        headers: { Accept: "application/json" },
        credentials: "same-origin",
        cache: "no-store",
      });
      if (!res.ok) {
        if (res.status === 401) {
          setIdentity((prev) => prev ?? { name: "public", role: "Public" });
        }
        return false;
      }
      const sess = (await res.json()) as { authenticated?: boolean; name?: string; role?: string };
      if (sess.authenticated && typeof sess.name === "string") {
        setIdentity({ name: sess.name, role: parseRole(sess.role) });
        return true;
      }
      return false;
    } catch {
      return false;
    }
  }, []);

  const loadLiveState = useCallback(async (): Promise<boolean> => {
    try {
      const res = await fetch("/api/state", {
        headers: { Accept: "application/json" },
        credentials: "same-origin",
        cache: "no-store",
      });
      if (res.status === 401) {
        setLiveStatus("auth-required");
        return false;
      }
      if (!res.ok) return false;
      const ctype = res.headers.get("content-type") ?? "";
      if (!ctype.includes("application/json")) return false;
      const payload: unknown = await res.json();
      if (!isLiveApiSnapshot(payload)) {
        return false;
      }
      const adapted = adaptApiState(payload);
      hubIdRef.current = adapted.hubId;
      setSnapshot(adapted);
      setSource("live");
      setLiveStatus("connected");
      const authed = await loadSessionIdentity();
      if (authed) {
        void loadLivePolicy();
      }
      return true;
    } catch {
      return false;
    }
  }, [loadLivePolicy, loadSessionIdentity]);

  // Probe live hub once on startup. In standalone Vite preview, `/api/state` returns `{ mode: "demo" }`.
  useEffect(() => {
    let cancelled = false;
    void (async () => {
      const ok = await loadLiveState();
      if (cancelled) return;
      if (!ok) {
        setLiveStatus((prev) => (prev === "auth-required" ? "auth-required" : "demo"));
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [loadLiveState]);

  // Live WebSocket stream with exponential backoff reconnect and `since` cursor resume.
  // Authentication uses the same-origin `HttpOnly` session cookie (never query parameters).
  useEffect(() => {
    if (source !== "live") return;
    let closed = false;
    let attempt = 0;
    let reconnectTimer: number | null = null;
    const delays = [1000, 2000, 4000, 8000, 15000];

    function connect() {
      if (closed) return;
      const ws = new WebSocket(makeWsUrl(hubIdRef.current + 1));
      wsRef.current = ws;

      ws.onopen = () => {
        attempt = 0;
        // Anonymous public readers are strictly read-only; sending `whoami` triggers a hub rejection.
        const currentIdentity = identityRef.current;
        if (currentIdentity && currentIdentity.role !== "Public") {
          ws.send(JSON.stringify({ op: "whoami", rid: "ui-whoami" }));
        }
      };

      ws.onmessage = (event) => {
        if (closed || typeof event.data !== "string") return;
        try {
          const frame = JSON.parse(event.data) as Record<string, unknown>;
          if (typeof frame.reply === "string") {
            const settle = typeof frame.rid === "string" ? pendingRef.current.get(frame.rid) : undefined;
            if (settle && typeof frame.rid === "string") {
              pendingRef.current.delete(frame.rid);
              const task = frame.task as Record<string, unknown> | undefined;
              settle({
                ok: frame.ok === true,
                error: typeof frame.error === "string" ? frame.error : undefined,
                id: typeof task?.id === "string" ? task.id : undefined,
              });
              return;
            }
            if (frame.reply === "whoami" && frame.ok === true) {
              setIdentity({
                name: typeof frame.name === "string" ? frame.name : "public",
                role: parseRole(frame.role),
                tier: typeof frame.tier === "number" ? frame.tier : undefined,
              });
            } else if (frame.ok === false && typeof frame.error === "string") {
              // Suppress expected public read-only rejections rather than popping error toasts.
              if (!frame.error.includes("can only read")) {
                setLastError(frame.error);
              }
            }
            return;
          }

          if (typeof frame.id === "number" && typeof frame.kind === "string") {
            const msg: BusMessage = {
              id: frame.id,
              at: typeof frame.ts === "string" && Number.isFinite(Date.parse(frame.ts))
                ? new Date(Date.parse(frame.ts)).toLocaleTimeString("en-GB", { hour12: false })
                : "now",
              from: typeof frame.from === "string" ? frame.from : "hub",
              role:
                frame.role === "hub"
                  ? "Hub"
                  : frame.role === "orchestrator"
                    ? "Orchestrator"
                    : "Member",
              kind: frame.kind,
              topic: typeof frame.topic === "string" ? frame.topic : "-",
              body: typeof frame.body === "string" ? frame.body : "",
              refs: Array.isArray(frame.refs)
                ? frame.refs.filter((r): r is string => typeof r === "string")
                : [],
              to: Array.isArray(frame.to)
                ? frame.to.filter((r): r is string => typeof r === "string")
                : undefined,
            };
            hubIdRef.current = Math.max(hubIdRef.current, msg.id);
            setSnapshot((prev) => ({
              ...prev,
              hubId: Math.max(prev.hubId, msg.id),
              messages: [msg, ...prev.messages.filter((item) => item.id !== msg.id)],
            }));
            if (REFRESH_KINDS.has(msg.kind)) {
              if (refreshTimerRef.current) window.clearTimeout(refreshTimerRef.current);
              refreshTimerRef.current = window.setTimeout(() => {
                void loadLiveState();
              }, 250);
            }
          }
        } catch {
          // Ignore malformed JSON frames cleanly.
        }
      };

      ws.onclose = () => {
        wsRef.current = null;
        if (closed) return;
        const wait = delays[Math.min(attempt, delays.length - 1)];
        attempt += 1;
        reconnectTimer = window.setTimeout(connect, wait);
      };
    }

    connect();

    return () => {
      closed = true;
      if (reconnectTimer) window.clearTimeout(reconnectTimer);
      if (refreshTimerRef.current) window.clearTimeout(refreshTimerRef.current);
      wsRef.current?.close();
      wsRef.current = null;
    };
  }, [source, loadLiveState]);

  const connectLive = useCallback(
    async (nextToken: string): Promise<boolean> => {
      const trimmed = nextToken.trim();
      setLastError("");
      setLiveStatus("connecting");
      if (trimmed) {
        try {
          const res = await fetch("/api/session", {
            method: "POST",
            headers: {
              Accept: "application/json",
              Authorization: `Bearer ${trimmed}`,
            },
            credentials: "same-origin",
            cache: "no-store",
          });
          if (!res.ok) {
            let msg = "Token rejected by hub";
            try {
              const errJson = (await res.json()) as { error?: string };
              if (errJson.error) msg = errJson.error;
            } catch {
              // Keep generic message.
            }
            setLastError(msg);
            setSource("demo");
            setLiveStatus("auth-required");
            setIdentity(null);
            return false;
          }
          const sess = (await res.json()) as { name?: string; role?: string };
          setIdentity({
            name: typeof sess.name === "string" ? sess.name : "member",
            role: parseRole(sess.role),
          });
        } catch {
          setSource("demo");
          setLiveStatus("demo");
          setIdentity(null);
          return false;
        }
      } else {
        try {
          await fetch("/api/session", {
            method: "DELETE",
            credentials: "same-origin",
            cache: "no-store",
          });
        } catch {
          // Standalone Vite preview has no /api/session endpoint.
        }
      }

      const ok = await loadLiveState();
      if (!ok) {
        setSource("demo");
        setIdentity(null);
        return false;
      }
      if (!trimmed) {
        setIdentity({ name: "public", role: "Public" });
      }
      return true;
    },
    [loadLiveState],
  );

  const switchToDemo = useCallback(async () => {
    wsRef.current?.close();
    wsRef.current = null;
    if (source === "live") {
      try {
        await fetch("/api/session", {
          method: "DELETE",
          credentials: "same-origin",
          cache: "no-store",
        });
      } catch {
        // Ignore network errors while signing out.
      }
    }
    setSource("demo");
    setLiveStatus("demo");
    setIdentity(null);
    setPolicyMode(null);
    setLastError("");
    hubIdRef.current = initialDemoSnapshot.hubId;
    setSnapshot(initialDemoSnapshot);
  }, [source]);

  const effectiveRole: AccessRole = source === "live" && identity ? identity.role : previewRole;

  const createTask = useCallback(
    (input: CreateTaskInput): WorkTask | null => {
      if (effectiveRole !== "Orchestrator") return null;
      const customCount = snapshot.tasks.length - initialDemoSnapshot.tasks.length;
      const id = `SOM-${146 + Math.max(0, customCount)}`;
      const newTask: WorkTask = {
        id,
        title: input.title,
        scope: input.scope,
        done: input.done,
        priority: input.priority,
        state: input.state,
        kind: input.kind ?? "fix",
        risk: input.risk ?? "normal",
        minTrust: input.risk === "guarded" ? 2 : 1,
        attempt: 1,
        maxAttempts: 3,
        x: 105 + (Math.max(0, customCount) % 3) * 450,
        y: 640 + Math.floor(Math.max(0, customCount) / 3) * 190,
      };
      setSnapshot((prev) => ({
        ...prev,
        tasks: [...prev.tasks, newTask],
      }));
      if (source === "live" && wsRef.current?.readyState === WebSocket.OPEN) {
        wsRef.current.send(
          JSON.stringify({
            op: "task.add",
            id: newTask.id,
            title: newTask.title,
            kind: newTask.kind ?? "fix",
            scope: newTask.scope,
            done_when: newTask.done,
            priority: newTask.priority?.toLowerCase() ?? "normal",
            state: newTask.state.toLowerCase(),
          }),
        );
      }
      return newTask;
    },
    [effectiveRole, snapshot.tasks.length, source],
  );

  const postMessage = useCallback(
    (topic: string, body: string, recipient: string): BusMessage | null => {
      if (effectiveRole === "Observer" || effectiveRole === "Public") return null;
      const senderName = identity?.name || "mira";
      const newMessage: BusMessage = {
        id: (snapshot.messages[0]?.id ?? snapshot.hubId) + 1,
        at: new Date().toLocaleTimeString("en-GB", { hour12: false }),
        from: senderName,
        role: effectiveRole,
        kind: "CHAT",
        topic,
        body,
        refs: topic.split("/").filter((part) => /^SOM-\d+$/.test(part)),
        to: recipient ? [recipient] : [],
      };
      setSnapshot((prev) => ({
        ...prev,
        hubId: Math.max(prev.hubId, newMessage.id),
        messages: [newMessage, ...prev.messages],
      }));
      if (source === "live" && wsRef.current?.readyState === WebSocket.OPEN) {
        wsRef.current.send(
          JSON.stringify({
            op: "send",
            kind: "CHAT",
            topic: newMessage.topic,
            body: newMessage.body,
            refs: newMessage.refs,
            to: newMessage.to,
          }),
        );
      }
      return newMessage;
    },
    [effectiveRole, identity?.name, snapshot.hubId, snapshot.messages, source],
  );

  const ackAlert = useCallback(
    (key: string) => {
      if (effectiveRole !== "Orchestrator") return;
      setSnapshot((prev) => ({
        ...prev,
        alerts: prev.alerts.map((a) => (a.key === key ? { ...a, acked: true } : a)),
      }));
      if (source === "live" && wsRef.current?.readyState === WebSocket.OPEN) {
        wsRef.current.send(JSON.stringify({ op: "alert.ack", key }));
      }
    },
    [effectiveRole, source],
  );

  const togglePauseAll = useCallback(() => {
    if (effectiveRole !== "Orchestrator") return;
    const isPaused = snapshot.scheduler.activePauses.includes("all");
    setSnapshot((prev) => ({
      ...prev,
      scheduler: {
        ...prev.scheduler,
        activePauses: isPaused
          ? prev.scheduler.activePauses.filter((p) => p !== "all")
          : ["all", ...prev.scheduler.activePauses],
      },
    }));
    if (source === "live" && wsRef.current?.readyState === WebSocket.OPEN) {
      wsRef.current.send(JSON.stringify({ op: isPaused ? "plan.resume" : "plan.pause", scope: "all" }));
    }
  }, [effectiveRole, snapshot.scheduler.activePauses, source]);

  /** Sends one request over the live stream and waits for its answer. */
  const sendOp = useCallback((payload: Record<string, unknown>): Promise<OpResult> => {
    const ws = wsRef.current;
    if (!ws || ws.readyState !== WebSocket.OPEN) {
      return Promise.resolve({ ok: false, error: "Not connected to the hub. Reload and try again." });
    }
    ridSeqRef.current += 1;
    const rid = `ui-op-${ridSeqRef.current}`;
    return new Promise((resolve) => {
      const timer = window.setTimeout(() => {
        pendingRef.current.delete(rid);
        resolve({ ok: false, error: "The hub did not answer in time." });
      }, 10000);
      pendingRef.current.set(rid, (result) => {
        window.clearTimeout(timer);
        resolve(result);
      });
      ws.send(JSON.stringify({ ...payload, rid }));
    });
  }, []);

  const canPropose = effectiveRole === "Member" || effectiveRole === "Orchestrator";

  const proposeTask = useCallback(
    async (input: ProposeInput): Promise<OpResult> => {
      if (!canPropose) return { ok: false, error: "Sign in as a member to propose a task." };
      if (new TextEncoder().encode(input.brief).length > MAX_PROPOSAL_BRIEF_BYTES) {
        return {
          ok: false,
          error: "The brief is too long for one request (6 KB). Link an issue for the details.",
        };
      }
      if (source === "live") {
        return sendOp({
          op: "task.propose",
          title: input.title,
          kind: input.kind,
          scope: input.scope,
          done_when: input.done,
          brief: input.brief,
        });
      }
      const slug =
        input.title
          .toLowerCase()
          .replace(/[^a-z0-9]+/g, "-")
          .replace(/^-+|-+$/g, "")
          .slice(0, 32) || "proposal";
      const id = snapshot.proposals.some((p) => p.id === slug) ? `${slug}-${Date.now() % 1000}` : slug;
      const proposal: ProposalItem = {
        id,
        title: input.title,
        kind: input.kind,
        scope: input.scope,
        done: input.done,
        risk: "normal",
        proposer: identity?.name || "mira",
        proposedAt: "just now",
        state: "open",
        at: Date.now() / 1000,
      };
      setSnapshot((prev) => ({
        ...prev,
        proposals: [proposal, ...prev.proposals],
        briefs: { ...prev.briefs, [id]: input.brief },
      }));
      return { ok: true, id };
    },
    [canPropose, identity?.name, sendOp, snapshot.proposals, source],
  );

  /** Marks a proposal decided in the demo, where no hub answers. */
  const decideLocally = useCallback(
    (id: string, state: ProposalItem["state"], why?: string) => {
      setSnapshot((prev) => {
        const proposal = prev.proposals.find((p) => p.id === id);
        const proposals = prev.proposals.map((p) =>
          p.id === id
            ? { ...p, state, why, decidedBy: identity?.name || "mira", decidedAt: "just now", at: Date.now() / 1000 }
            : p,
        );
        if (state !== "approved" || !proposal) return { ...prev, proposals };
        const customCount = prev.tasks.length - initialDemoSnapshot.tasks.length;
        const task: WorkTask = {
          id: proposal.id,
          title: proposal.title,
          scope: proposal.scope,
          done: proposal.done,
          kind: proposal.kind,
          risk: proposal.risk,
          state: "Ready",
          priority: "Normal",
          minTrust: 2,
          attempt: 1,
          maxAttempts: 3,
          briefAvailable: true,
          x: 105 + (Math.max(0, customCount) % 3) * 450,
          y: 640 + Math.floor(Math.max(0, customCount) / 3) * 190,
        };
        return { ...prev, proposals, tasks: [...prev.tasks, task] };
      });
    },
    [identity?.name],
  );

  const approveProposal = useCallback(
    async (id: string, priority: string): Promise<OpResult> => {
      if (effectiveRole !== "Orchestrator") return { ok: false, error: "Only the owner approves." };
      if (source === "live") return sendOp({ op: "task.approve", id, priority: priority.toLowerCase() });
      decideLocally(id, "approved");
      return { ok: true, id };
    },
    [decideLocally, effectiveRole, sendOp, source],
  );

  const rejectProposal = useCallback(
    async (id: string, why: string): Promise<OpResult> => {
      if (effectiveRole !== "Orchestrator") return { ok: false, error: "Only the owner rejects." };
      if (source === "live") return sendOp({ op: "task.reject", id, why });
      decideLocally(id, "rejected", why);
      return { ok: true, id };
    },
    [decideLocally, effectiveRole, sendOp, source],
  );

  const withdrawProposal = useCallback(
    async (id: string): Promise<OpResult> => {
      if (source === "live") return sendOp({ op: "task.withdraw", id });
      decideLocally(id, "withdrawn");
      return { ok: true, id };
    },
    [decideLocally, sendOp, source],
  );

  const fetchProposalBrief = useCallback(
    async (id: string): Promise<BriefResult> => {
      if (source === "live") {
        try {
          const res = await fetch(`/api/proposal/${encodeURIComponent(id)}`, {
            credentials: "same-origin",
            cache: "no-store",
          });
          if (res.ok) return { status: "ok", content: await res.text() };
          if (res.status === 401 || res.status === 403) {
            return { status: "auth-required", content: "Sign in to read this brief." };
          }
          return { status: "not-found", content: "This proposal has no brief on the hub any more." };
        } catch {
          return { status: "not-found", content: "The hub could not be reached." };
        }
      }
      const text = snapshot.briefs[id];
      return text
        ? { status: "ok", content: text }
        : { status: "not-found", content: "No brief stored for this proposal." };
    },
    [snapshot.briefs, source],
  );

  const fetchBrief = useCallback(
    async (taskId: string): Promise<BriefResult> => {
      if (source === "live") {
        try {
          const res = await fetch(`/api/brief/${encodeURIComponent(taskId)}`, {
            credentials: "same-origin",
            cache: "no-store",
          });
          if (res.ok) {
            return { status: "ok", content: await res.text() };
          }
          if (res.status === 401 || res.status === 403) {
            return {
              status: "auth-required",
              content:
                "Extended task briefs require a member or orchestrator hub session. Sign in with a hub token from the connection menu in the top-right bar.",
            };
          }
          if (res.status === 404) {
            return {
              status: "not-found",
              content: `No extended brief is stored on the hub for ${taskId}.`,
            };
          }
        } catch {
          // Fall through to cached/demo brief.
        }
      }
      if (snapshot.briefs[taskId]) {
        return { status: "ok", content: snapshot.briefs[taskId] };
      }
      return {
        status: "not-found",
        content: `No extended brief stored for ${taskId}.`,
      };
    },
    [snapshot.briefs, source],
  );

  const visibleSnapshot = useMemo(() => {
    const base = policyMode
      ? { ...snapshot, scheduler: { ...snapshot.scheduler, mode: policyMode } }
      : snapshot;
    return effectiveRole === "Public" ? redactSnapshotForPublic(base) : base;
  }, [effectiveRole, policyMode, snapshot]);

  return {
    snapshot: visibleSnapshot,
    source,
    liveStatus,
    identity,
    effectiveRole,
    lastError,
    clearError: () => setLastError(""),
    connectLive,
    switchToDemo,
    refreshLive: () => loadLiveState(),
    createTask,
    postMessage,
    ackAlert,
    togglePauseAll,
    fetchBrief,
    canPropose,
    proposeTask,
    approveProposal,
    rejectProposal,
    withdrawProposal,
    fetchProposalBrief,
  };
}
