(function () {
  const tauri = window.__TAURI__;
  const hasTauri = Boolean(tauri && tauri.core && typeof tauri.core.invoke === "function");

  async function invokeCommand(cmd, args) {
    const start = performance.now();
    if (hasTauri) {
      const res = await tauri.core.invoke(cmd, args || {});
      updateHudLatency(performance.now() - start);
      return res;
    }
    return fallbackInvoke(cmd, args || {});
  }

  const localState = {
    workspace: "/Users/joshreed/Code/builder",
    session_id: "local-demo",
    session_title: "checkout-ui",
    profile: "local",
    model: "claude-sonnet-4",
    approval_mode: "ask",
    trusted: true,
    sessions: [
      { id: "local-demo", title: "checkout-ui", profile: "local", workspace: "/Users/joshreed/Code/builder", updated_at: "now" },
      { id: "auth-retry", title: "auth-retry", profile: "local", workspace: "/Users/joshreed/Code/builder", updated_at: "5m ago" }
    ],
    messages: [],
    notices: [],
    active_agents: [
      {
        call_id: "call_demo_1",
        session_id: "sa_demo_1",
        parent_id: "local-demo",
        description: "Refactor auth retry handler",
        model: "claude-sonnet-4",
        status: "working",
        activity: "reading auth.rs:1-214",
        total_tokens: 2480,
        elapsed_ms: 4200,
        wait_elapsed_ms: 0,
        slot_in_use: null,
        slot_limit: null,
        queue_position: null,
        summary: null,
        error: null
      },
      {
        call_id: "call_demo_2",
        session_id: "sa_demo_2",
        parent_id: "local-demo",
        description: "Verify checkout button styles",
        model: "claude-sonnet-4",
        status: "waiting_for_slot",
        activity: "waiting for slot (#1, 1/1 busy)",
        total_tokens: 0,
        elapsed_ms: 0,
        wait_elapsed_ms: 1350,
        slot_in_use: 1,
        slot_limit: 1,
        queue_position: 1,
        summary: null,
        error: null
      }
    ],
    slot_summary: [
      {
        endpoint_key: "local",
        in_use: 1,
        limit: 1,
        queued: 1
      }
    ],
    inspect: {
      preview_url: "http://127.0.0.1:3000/checkout",
      inspect_mode: true,
      pinned: [
        {
          url: "http://127.0.0.1:3000/checkout",
          source_hint: "PayButton.tsx:42",
          selector: "button.pay-cta",
          tag: "button",
          styles_summary: "button.pay-cta · 14px · #6c8cff",
          text_excerpt: "Pay $29.00 →",
          rect: { x: 0, y: 0, width: 320, height: 40 }
        }
      ]
    }
  };

  function validateLoopback(raw) {
    try {
      const trimmed = String(raw || "").trim();
      if (!trimmed || /[\s\u0000-\u001f]/.test(trimmed)) return null;
      const u = new URL(trimmed);
      if (u.protocol !== "http:") return null;
      if (u.username || u.password) return null;
      const h = u.hostname.toLowerCase();
      if (h !== "localhost" && h !== "127.0.0.1" && h !== "[::1]" && h !== "::1") return null;
      return u.toString();
    } catch (_) {
      return null;
    }
  }

  async function fallbackInvoke(cmd, args) {
    switch (cmd) {
      case "get_workspace_snapshot":
        return JSON.parse(JSON.stringify(localState));
      case "open_session":
        localState.workspace = args.workspace || localState.workspace;
        if (args.session_id) localState.session_id = args.session_id;
        return JSON.parse(JSON.stringify(localState));
      case "send_prompt":
        localState.messages.push({
          seq: localState.messages.length + 1,
          role: "user",
          text: args.prompt,
          tool_calls: []
        });
        return JSON.parse(JSON.stringify(localState));
      case "set_preview_url": {
        const valid = validateLoopback(args.url || "");
        if (!valid) throw new Error("Preview URL must target loopback only (localhost or 127.0.0.1)");
        localState.inspect.preview_url = valid;
        return JSON.parse(JSON.stringify(localState.inspect));
      }
      case "set_inspect_mode":
        localState.inspect.inspect_mode = Boolean(args.enabled);
        return JSON.parse(JSON.stringify(localState.inspect));
      case "pin_inspected_element": {
        const el = args.element;
        localState.inspect.pinned = localState.inspect.pinned.filter((p) => p.selector !== el.selector);
        localState.inspect.pinned.push(el);
        return JSON.parse(JSON.stringify(localState.inspect));
      }
      case "unpin_element":
        if (typeof args.index === "number") {
          localState.inspect.pinned.splice(args.index, 1);
        } else if (args.selector) {
          localState.inspect.pinned = localState.inspect.pinned.filter((p) => p.selector !== args.selector);
        }
        return JSON.parse(JSON.stringify(localState.inspect));
      case "get_gateway_status":
        return {
          protocol_version: 1,
          paired: false,
          gateway_url: null,
          device_name: null,
          paired_devices_count: 0,
          pending_approvals: 0
        };
      case "get_active_agents":
        return {
          session_id: localState.session_id,
          agents: JSON.parse(JSON.stringify(localState.active_agents)),
          slot_summary: JSON.parse(JSON.stringify(localState.slot_summary))
        };
      case "stop_subagent": {
        const target = localState.active_agents.find(
          (a) => a.session_id === args.subagentId || a.call_id === args.subagentId
        );
        let stopped = false;
        if (target && (target.status === "working" || target.status === "waiting_for_slot" || target.status === "needs_approval")) {
          const wasWaiting = target.status === "waiting_for_slot";
          target.status = "cancelled";
          target.activity = "cancelled";
          target.error = "Stopped by user";
          stopped = true;
          if (localState.slot_summary[0]) {
            if (wasWaiting) {
              localState.slot_summary[0].queued = Math.max(0, localState.slot_summary[0].queued - 1);
            } else {
              localState.slot_summary[0].in_use = Math.max(0, localState.slot_summary[0].in_use - 1);
            }
          }
        }
        return {
          stopped,
          session_id: localState.session_id,
          agents: JSON.parse(JSON.stringify(localState.active_agents)),
          slot_summary: JSON.parse(JSON.stringify(localState.slot_summary))
        };
      }
      case "inspect_subagent": {
        const agent = localState.active_agents.find((a) => a.session_id === args.sessionId) || localState.active_agents[0];
        return {
          agent: JSON.parse(JSON.stringify(agent)),
          messages: [
            { seq: 1, role: "user", text: agent.description, tool_calls: [] },
            { seq: 2, role: "assistant", text: `Current step: ${agent.activity}`, tool_calls: [] }
          ]
        };
      }
      default:
        return null;
    }
  }

  const els = {
    btnAgentsPanel: document.getElementById("btn-agents-panel"),
    btnRailAgents: document.getElementById("btn-rail-agents"),
    btnCloseAgents: document.getElementById("btn-close-agents"),
    agentsControlCenter: document.getElementById("agents-control-center"),
    agentsSlotSummary: document.getElementById("agents-slot-summary"),
    agentsDrawerBody: document.querySelector(".agents-drawer-body"),
    agentsList: document.getElementById("agents-list"),
    agentInspector: document.getElementById("agent-inspector"),
    agentInspectorTitle: document.getElementById("agent-inspector-title"),
    agentInspectorMessages: document.getElementById("agent-inspector-messages"),
    btnCloseInspector: document.getElementById("btn-close-inspector"),
    railAgentsSummary: document.getElementById("rail-agents-summary"),
    btnPerfHud: document.getElementById("btn-perf-hud"),
    perfHudBox: document.getElementById("perf-hud-box"),
    hudIpc: document.getElementById("hud-ipc"),
    hudSession: document.getElementById("hud-session"),
    btnGateway: document.getElementById("btn-gateway-status"),
    gatewayBox: document.getElementById("gateway-box"),
    trustBadge: document.getElementById("trust-badge"),
    workspaceForm: document.getElementById("workspace-form"),
    workspaceInput: document.getElementById("workspace-input"),
    btnNewSession: document.getElementById("btn-new-session"),
    sessionList: document.getElementById("session-list"),
    noticesBox: document.getElementById("notices-box"),
    modelBadge: document.getElementById("model-badge"),
    agentStream: document.getElementById("agent-stream"),
    approvalBanner: document.getElementById("approval-banner"),
    pinnedList: document.getElementById("pinned-elements"),
    promptForm: document.getElementById("prompt-form"),
    promptInput: document.getElementById("prompt-input"),
    contextSummary: document.getElementById("context-summary"),
    previewUrlForm: document.getElementById("preview-url-form"),
    previewUrlInput: document.getElementById("preview-url-input"),
    btnInspectToggle: document.getElementById("btn-inspect-toggle"),
    previewError: document.getElementById("preview-error"),
    previewStage: document.getElementById("preview-stage"),
    standalonePreview: document.getElementById("standalone-preview")
  };

  let currentSnapshot = null;
  let streamingBubble = null;

  function updateHudLatency(ms) {
    const formatted = `${ms.toFixed(1)}ms`;
    els.btnPerfHud.textContent = `${formatted} · IPC Ready`;
    els.hudIpc.textContent = `IPC Latency: ${formatted}`;
  }

  function renderSnapshot(snap) {
    if (!snap) return;
    currentSnapshot = snap;
    if (snap.workspace) {
      els.workspaceInput.value = snap.workspace;
    }
    els.modelBadge.textContent = `${snap.profile || "local"}${snap.model ? " / " + snap.model : ""} · ${snap.approval_mode || "ask"}`;
    els.hudSession.textContent = `Session: ${snap.session_id || "standby"}`;

    if (snap.trusted) {
      els.trustBadge.textContent = "Trusted";
      els.trustBadge.classList.remove("hidden");
    } else {
      els.trustBadge.classList.add("hidden");
    }

    if (Array.isArray(snap.notices) && snap.notices.length > 0) {
      els.noticesBox.textContent = snap.notices.join(" · ");
      els.noticesBox.classList.remove("hidden");
    } else {
      els.noticesBox.classList.add("hidden");
    }

    if (Array.isArray(snap.sessions) && snap.sessions.length > 0) {
      els.sessionList.innerHTML = "";
      for (const s of snap.sessions) {
        const card = document.createElement("button");
        card.type = "button";
        card.className = "session-card" + (s.id === snap.session_id ? " active" : "");
        const title = document.createElement("div");
        title.className = "session-title";
        title.textContent = s.title || s.id;
        const meta = document.createElement("div");
        meta.className = "session-meta mono " + (s.id === snap.session_id ? "text-green" : "muted-text");
        meta.textContent = s.id === snap.session_id ? "● Active Session" : `○ ${s.profile || "local"}`;
        card.appendChild(title);
        card.appendChild(meta);
        card.addEventListener("click", () => openWorkspaceSession(s.workspace || els.workspaceInput.value, s.id));
        els.sessionList.appendChild(card);
      }
    }

    if (Array.isArray(snap.messages) && snap.messages.length > 0) {
      els.agentStream.innerHTML = "";
      for (const msg of snap.messages) {
        appendMessageBubble(msg.role, msg.text, msg.tool_calls);
      }
    }

    if (snap.inspect) {
      renderInspectState(snap.inspect);
    }

    renderAgentsState({
      agents: Array.isArray(snap.active_agents) ? snap.active_agents : [],
      slot_summary: Array.isArray(snap.slot_summary) ? snap.slot_summary : []
    });
  }

  function formatDurationMs(ms) {
    const val = Number(ms) || 0;
    if (val < 1000) return `${val}ms`;
    return `${(val / 1000).toFixed(1)}s`;
  }

  function renderAgentsState(state) {
    const agents = Array.isArray(state && state.agents) ? state.agents : [];
    const slots = Array.isArray(state && state.slot_summary) ? state.slot_summary : [];
    const totalInUse = slots.reduce((sum, s) => sum + (s.in_use || 0), 0);
    const totalLimit = slots.reduce((sum, s) => sum + (s.limit || 0), 0);
    const totalQueued = slots.reduce((sum, s) => sum + (s.queued || 0), 0);
    const workingCount = agents.filter((a) => a.status === "working" || a.status === "needs_approval").length;
    const waitingCount = agents.filter((a) => a.status === "waiting_for_slot").length;
    const totalTokens = agents.reduce((sum, a) => sum + (Number(a.total_tokens) || 0), 0);

    const busy = totalLimit > 0 ? totalInUse : workingCount;
    const cap = totalLimit > 0 ? totalLimit : workingCount;
    const queued = totalQueued > 0 ? totalQueued : waitingCount;

    els.btnAgentsPanel.textContent = `Agents · ${busy}/${cap} slots${queued > 0 ? ` · ${queued} waiting` : ""}`;
    els.agentsSlotSummary.textContent = `${busy}/${cap} slots busy · ${queued} waiting · ${totalTokens.toLocaleString()} tok`;

    if (agents.length > 0) {
      const tokLabel = totalTokens >= 1000 ? `${(totalTokens / 1000).toFixed(1)}k` : String(totalTokens);
      els.railAgentsSummary.textContent = `${workingCount} working · ${waitingCount} waiting · ${tokLabel} tok`;
      els.railAgentsSummary.classList.remove("hidden");
    } else {
      els.railAgentsSummary.classList.add("hidden");
    }

    els.agentsList.innerHTML = "";
    if (agents.length === 0) {
      const empty = document.createElement("div");
      empty.className = "muted-text mono";
      empty.textContent = "No active or recent subagents in this session.";
      els.agentsList.appendChild(empty);
      return;
    }

    for (const agent of agents) {
      const card = document.createElement("div");
      card.className = `agent-card status-${agent.status}`;

      const top = document.createElement("div");
      top.className = "agent-card-top";

      const desc = document.createElement("div");
      desc.className = "agent-desc";
      desc.textContent = agent.description || agent.call_id;

      const badge = document.createElement("span");
      if (agent.status === "working") {
        badge.className = "agent-badge agent-badge-working mono";
        badge.innerHTML = `<span class="pulse-dot"></span>Working · ${formatDurationMs(agent.elapsed_ms)}`;
      } else if (agent.status === "waiting_for_slot") {
        badge.className = "agent-badge agent-badge-waiting mono";
        const q = agent.queue_position ? `#${agent.queue_position} · ` : "";
        badge.textContent = `⏳ Waiting for slot (${q}${formatDurationMs(agent.wait_elapsed_ms)})`;
      } else if (agent.status === "needs_approval") {
        badge.className = "agent-badge agent-badge-approval mono";
        badge.textContent = "⚠ Needs Approval";
      } else if (agent.status === "done") {
        badge.className = "agent-badge agent-badge-done mono";
        badge.textContent = `✓ Done · ${formatDurationMs(agent.elapsed_ms)}`;
      } else if (agent.status === "failed") {
        badge.className = "agent-badge agent-badge-failed mono";
        badge.textContent = "✕ Failed";
      } else {
        badge.className = "agent-badge agent-badge-cancelled mono";
        badge.textContent = "■ Cancelled";
      }

      top.appendChild(desc);
      top.appendChild(badge);

      const meta = document.createElement("div");
      meta.className = "agent-meta-row mono";
      const slotText = agent.slot_in_use != null && agent.slot_limit != null
        ? `slot ${agent.slot_in_use}/${agent.slot_limit} · `
        : "";
      const modelSpan = document.createElement("span");
      modelSpan.textContent = agent.model || "local";
      const tokSpan = document.createElement("span");
      tokSpan.textContent = `${slotText}${(Number(agent.total_tokens) || 0).toLocaleString()} tok`;
      meta.appendChild(modelSpan);
      meta.appendChild(tokSpan);

      const activity = document.createElement("div");
      activity.className = "agent-activity mono";
      activity.textContent = agent.error || agent.summary || agent.activity || agent.status;

      const actions = document.createElement("div");
      actions.className = "agent-card-actions";

      const inspectBtn = document.createElement("button");
      inspectBtn.type = "button";
      inspectBtn.className = "mini-btn";
      inspectBtn.textContent = "Inspect";
      inspectBtn.addEventListener("click", () => inspectSubagent(agent.session_id));
      actions.appendChild(inspectBtn);

      if (agent.status === "working" || agent.status === "waiting_for_slot" || agent.status === "needs_approval") {
        const stopBtn = document.createElement("button");
        stopBtn.type = "button";
        stopBtn.className = "mini-btn mini-btn-danger";
        stopBtn.textContent = "Stop";
        stopBtn.addEventListener("click", async () => {
          const updated = await invokeCommand("stop_subagent", { subagentId: agent.session_id });
          renderAgentsState(updated);
        });
        actions.appendChild(stopBtn);
      }

      card.appendChild(top);
      card.appendChild(meta);
      card.appendChild(activity);
      card.appendChild(actions);
      els.agentsList.appendChild(card);
    }
  }

  async function inspectSubagent(sessionId) {
    try {
      const detail = await invokeCommand("inspect_subagent", { sessionId });
      els.agentInspectorTitle.textContent = `${detail.agent.description || detail.agent.session_id} · ${detail.agent.status}`;
      els.agentInspectorMessages.innerHTML = "";
      const msgs = Array.isArray(detail.messages) ? detail.messages : [];
      if (msgs.length === 0) {
        const empty = document.createElement("div");
        empty.className = "muted-text mono";
        empty.textContent = "No transcript messages yet.";
        els.agentInspectorMessages.appendChild(empty);
      } else {
        for (const m of msgs) {
          const row = document.createElement("div");
          row.className = "stream-msg";
          row.textContent = `[${m.role}] ${m.text}`;
          els.agentInspectorMessages.appendChild(row);
        }
      }
      els.agentInspector.classList.remove("hidden");
      if (els.agentsDrawerBody) els.agentsDrawerBody.classList.add("with-inspector");
    } catch (err) {
      els.agentInspectorTitle.textContent = "Inspect failed";
      els.agentInspectorMessages.textContent = String(err);
      els.agentInspector.classList.remove("hidden");
    }
  }

  function toggleAgentsPanel(forceOpen) {
    const isHidden = els.agentsControlCenter.classList.contains("hidden");
    const open = typeof forceOpen === "boolean" ? forceOpen : isHidden;
    els.agentsControlCenter.classList.toggle("hidden", !open);
    if (open) {
      invokeCommand("get_active_agents").then(renderAgentsState).catch(() => {});
    }
  }

  function appendMessageBubble(role, text, toolCalls) {
    const div = document.createElement("div");
    div.className = "stream-msg " + (role === "user" ? "user-msg" : role === "tool" ? "tool-msg mono" : "assistant-msg");
    if (Array.isArray(toolCalls) && toolCalls.length > 0 && !text) {
      div.textContent = `Tools: ${toolCalls.join(", ")}`;
    } else {
      div.textContent = text || "";
    }
    els.agentStream.appendChild(div);
    els.agentStream.scrollTop = els.agentStream.scrollHeight;
    return div;
  }

  function renderInspectState(inspect) {
    if (!inspect) return;
    if (inspect.preview_url) {
      els.previewUrlInput.value = inspect.preview_url;
    }
    const on = Boolean(inspect.inspect_mode);
    els.btnInspectToggle.classList.toggle("active", on);
    els.btnInspectToggle.textContent = on ? "Inspect Mode ON" : "Inspect Mode OFF";
    els.standalonePreview.classList.toggle("inspect-mode-on", on);

    const pinned = Array.isArray(inspect.pinned) ? inspect.pinned : [];
    els.pinnedList.innerHTML = "";
    pinned.forEach((item, index) => {
      const chip = document.createElement("div");
      chip.className = "pinned-chip";

      const top = document.createElement("div");
      top.className = "pinned-chip-top";
      const label = document.createElement("span");
      label.textContent = `🎯 Pinned Element · ${item.source_hint || item.selector}`;
      const unpinBtn = document.createElement("button");
      unpinBtn.type = "button";
      unpinBtn.className = "unpin-btn";
      unpinBtn.textContent = "×";
      unpinBtn.title = "Unpin element";
      unpinBtn.addEventListener("click", async () => {
        const next = await invokeCommand("unpin_element", { index, selector: item.selector });
        renderInspectState(next);
      });
      top.appendChild(label);
      top.appendChild(unpinBtn);

      const details = document.createElement("div");
      details.className = "mono muted-text";
      const summary = item.styles_summary || "";
      const sel = item.selector || item.tag || "";
      details.textContent = summary && sel && summary.startsWith(sel)
        ? summary
        : `${sel}${summary ? " · " + summary : ""}`;

      chip.appendChild(top);
      chip.appendChild(details);
      els.pinnedList.appendChild(chip);
    });

    els.contextSummary.textContent = pinned.length > 0
      ? `+ ${pinned.length} Pinned DOM Context`
      : "+ DOM context ready";
  }

  function showApprovalCard(ev) {
    els.approvalBanner.innerHTML = "";
    els.approvalBanner.classList.remove("hidden");

    const title = document.createElement("div");
    title.className = "mono text-amber";
    title.textContent = `Approval required: ${ev.tool}`;

    const desc = document.createElement("div");
    desc.className = "mono";
    desc.textContent = ev.description;

    const actions = document.createElement("div");
    actions.className = "approval-actions";

    const buttons = [
      { label: "Allow Once", decision: "once", cls: "mini-btn mini-btn-accent" },
      { label: "Deny", decision: "deny", cls: "mini-btn" }
    ];
    if (ev.can_always) {
      buttons.splice(1, 0, { label: "Always", decision: "always", cls: "mini-btn" });
    }
    if (ev.can_prefix && ev.grant_label) {
      buttons.splice(1, 0, { label: `Allow ${ev.grant_label}`, decision: "prefix", cls: "mini-btn" });
    }

    for (const b of buttons) {
      const btn = document.createElement("button");
      btn.type = "button";
      btn.className = b.cls;
      btn.textContent = b.label;
      btn.addEventListener("click", async () => {
        await invokeCommand("respond_approval", {
          approvalId: ev.approval_id,
          decision: b.decision
        });
        els.approvalBanner.classList.add("hidden");
      });
      actions.appendChild(btn);
    }

    els.approvalBanner.appendChild(title);
    els.approvalBanner.appendChild(desc);
    els.approvalBanner.appendChild(actions);
  }

  async function openWorkspaceSession(workspace, sessionId) {
    const snap = await invokeCommand("open_session", {
      workspace: workspace || els.workspaceInput.value,
      sessionId: sessionId || null,
      title: null,
      profile: null,
      approval: "ask"
    });
    renderSnapshot(snap);
  }

  async function refreshGatewayStatus() {
    try {
      const status = await invokeCommand("get_gateway_status");
      if (status.paired) {
        els.btnGateway.textContent = `📱 Gateway Paired (${status.paired_devices_count})`;
        els.gatewayBox.textContent = `📱 Paired to ${status.gateway_url || "gateway"} (${status.device_name || "device"})`;
      } else {
        els.btnGateway.textContent = `📱 Gateway Ready (v${status.protocol_version})`;
        els.gatewayBox.textContent = "📱 No remote device paired yet. Pair via builder remote.";
      }
    } catch (err) {
      els.btnGateway.textContent = "📱 Gateway Unavailable";
    }
  }

  els.btnAgentsPanel.addEventListener("click", () => toggleAgentsPanel());
  els.btnRailAgents.addEventListener("click", () => toggleAgentsPanel());
  els.railAgentsSummary.addEventListener("click", () => toggleAgentsPanel(true));
  els.btnCloseAgents.addEventListener("click", () => toggleAgentsPanel(false));
  els.btnCloseInspector.addEventListener("click", () => {
    els.agentInspector.classList.add("hidden");
    if (els.agentsDrawerBody) els.agentsDrawerBody.classList.remove("with-inspector");
  });

  els.btnPerfHud.addEventListener("click", () => {
    els.perfHudBox.classList.toggle("hidden");
  });

  els.btnGateway.addEventListener("click", async () => {
    await refreshGatewayStatus();
    els.gatewayBox.classList.toggle("hidden");
  });

  els.workspaceForm.addEventListener("submit", (ev) => {
    ev.preventDefault();
    openWorkspaceSession(els.workspaceInput.value.trim(), null);
  });

  els.btnNewSession.addEventListener("click", () => {
    openWorkspaceSession(els.workspaceInput.value.trim(), null);
  });

  els.promptForm.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    const prompt = els.promptInput.value.trim();
    if (!prompt) return;
    els.promptInput.value = "";
    appendMessageBubble("user", prompt);
    streamingBubble = null;
    try {
      const snap = await invokeCommand("send_prompt", { prompt });
      renderSnapshot(snap);
    } catch (err) {
      appendMessageBubble("assistant", `Error: ${err}`);
    }
  });

  els.promptInput.addEventListener("keydown", (ev) => {
    if ((ev.metaKey || ev.ctrlKey) && ev.key === "Enter") {
      ev.preventDefault();
      els.promptForm.requestSubmit();
    }
  });

  els.previewUrlForm.addEventListener("submit", async (ev) => {
    ev.preventDefault();
    els.previewError.classList.add("hidden");
    const url = els.previewUrlInput.value.trim();
    const rect = els.previewStage.getBoundingClientRect();
    const bounds = hasTauri
      ? { x: rect.left, y: rect.top, width: rect.width, height: rect.height }
      : null;
    try {
      const inspect = await invokeCommand("set_preview_url", { url, bounds });
      renderInspectState(inspect);
    } catch (err) {
      els.previewError.textContent = String(err);
      els.previewError.classList.remove("hidden");
    }
  });

  els.btnInspectToggle.addEventListener("click", async () => {
    const nextEnabled = !(currentSnapshot && currentSnapshot.inspect && currentSnapshot.inspect.inspect_mode);
    const inspect = await invokeCommand("set_inspect_mode", { enabled: nextEnabled });
    renderInspectState(inspect);
  });

  // Standalone interactive Click-to-Inspect preview surface
  els.standalonePreview.querySelectorAll(".inspect-el").forEach((el) => {
    el.addEventListener("click", async (ev) => {
      const inspectOn = !(currentSnapshot && currentSnapshot.inspect && currentSnapshot.inspect.inspect_mode === false);
      if (!inspectOn) return;
      ev.preventDefault();
      ev.stopPropagation();
      const rect = el.getBoundingClientRect();
      const element = {
        url: els.previewUrlInput.value.trim() || "http://127.0.0.1:3000/checkout",
        source_hint: el.dataset.src || "",
        selector: el.dataset.selector || "",
        tag: el.dataset.tag || el.tagName.toLowerCase(),
        styles_summary: el.dataset.meta || "",
        text_excerpt: (el.innerText || "").trim().slice(0, 120),
        rect: { x: rect.x, y: rect.y, width: rect.width, height: rect.height },
        screenshot_base64: null
      };
      const inspect = await invokeCommand("pin_inspected_element", { element });
      if (currentSnapshot) currentSnapshot.inspect = inspect;
      renderInspectState(inspect);
    });
  });

  window.addEventListener("message", async (ev) => {
    if (ev.data && ev.data.type === "builder_inspect_pin" && ev.data.element) {
      const inspect = await invokeCommand("pin_inspected_element", { element: ev.data.element });
      if (currentSnapshot) currentSnapshot.inspect = inspect;
      renderInspectState(inspect);
    }
  });

  if (hasTauri && tauri.event && typeof tauri.event.listen === "function") {
    tauri.event.listen("desktop://event", (ev) => {
      const payload = ev.payload;
      if (!payload || !payload.type) return;
      switch (payload.type) {
        case "text_delta":
          if (!streamingBubble) {
            streamingBubble = appendMessageBubble("assistant", "");
          }
          streamingBubble.textContent += payload.text;
          els.agentStream.scrollTop = els.agentStream.scrollHeight;
          break;
        case "tool_started":
          appendMessageBubble("tool", `▸ ${payload.name}: ${payload.detail}`);
          break;
        case "tool_finished":
          appendMessageBubble("tool", `${payload.failed ? "✕" : "✓"} ${payload.name}: ${payload.detail}`);
          break;
        case "approval_requested":
          showApprovalCard(payload);
          break;
        case "turn_finished":
          streamingBubble = null;
          renderSnapshot(payload.snapshot);
          break;
        case "turn_failed":
          streamingBubble = null;
          appendMessageBubble("assistant", `Turn failed: ${payload.error}`);
          break;
        case "agents_updated":
          renderAgentsState(payload);
          break;
        default:
          break;
      }
    });

    tauri.event.listen("desktop://inspect-updated", (ev) => {
      if (currentSnapshot) currentSnapshot.inspect = ev.payload;
      renderInspectState(ev.payload);
    });
  }

  async function init() {
    const snap = await invokeCommand("get_workspace_snapshot", { workspace: null });
    renderSnapshot(snap);
    await refreshGatewayStatus();
    setInterval(() => {
      if (!els.agentsControlCenter.classList.contains("hidden")) {
        invokeCommand("get_active_agents").then(renderAgentsState).catch(() => {});
      }
    }, 600);
  }

  init();
})();
