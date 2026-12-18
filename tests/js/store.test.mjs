import test from "node:test";
import assert from "node:assert/strict";
import {
  buildSwarmModel,
  filterSwarmRoots,
  BellEngine,
  filterBoardCards,
  filterWorkspacesByContext,
  workspaceColor,
  dedupeLocalSpaces,
  resolveRunFolder,
  resolveCardSubSessions,
  resolveActiveCardAgent,
  findUnlinkedLiveSessions,
  buildNeedsQueue,
  isSpaceInContext,
  canApproveCard,
  canApproveWithDecisions,
  columnKindGlyph,
  reorderColumns,
  removeColumnWithFallback,
  orderTracks,
  trackDeps,
  gateHookLabel,
  hasPoSummary,
  extractIssueBadge,
  parsePlanLinesToBatch,
  resolveScreenshotPath,
  compactScope,
  extractTicketTokens,
  formatCardPresentation,
  checkoutMachines,
  formatCheckoutSummary,
  wsSyncBadge,
  redactRepoUrl,
  planRunTarget,
  workspaceMatchesSpace,
  orchestrationModeOf,
  modeMeta,
  MODE_IDS,
  openAsks,
  asksNeedingHuman,
  isTerminalLive,
  buildWorkspaceGraph,
  buildSwarmTopology,
  explicitCardTerminals,
} from "../../app/mods/flightdeck/store.js";

test("buildSwarmModel builds recursive trees for both local and remote sub-sessions", () => {
  const spaces = [
    { id: "s1", name: "acme/api", machine: null, branch: "feat/jwt", active: true },
    { id: "vps-1/s2", name: "orders-srv", machine: "vps-1", branch: "fix/retry", active: false },
  ];
  const agents = [
    { address: "t1", space: "s1", space_name: "acme/api", tab: "tab1", tab_name: "ENG-412 auth", status: "working", focused: true },
    { address: "vps-1/t7", space: "vps-1/s2", space_name: "orders-srv", tab: "vps-1/tab7", tab_name: "Retry backoff", status: "blocked", focused: false },
  ];
  const terminals = [
    { address: "t1", state: "live" },
    { address: "t11", parent: "t1", state: "live", name: "c6-fix", status: "working" },
    { address: "vps-1/t7", state: "live" },
    { address: "vps-1/t9", parent: "vps-1/t7", state: "live", name: "worker-bench", status: "working" },
    { address: "vps-1/t10", parent: "vps-1/t9", state: "live", name: "flamegraph", status: "done" },
    { address: "vps-1/t15", parent: "vps-1/t7", state: "exited", name: "stale", status: "done" },
  ];

  const model = buildSwarmModel(agents, terminals, spaces, [{ name: "vps-1" }]);
  assert.equal(model.roots.length, 2);
  const remoteRoot = model.roots[0];
  assert.equal(remoteRoot.address, "vps-1/t7");
  assert.equal(remoteRoot.machine, "vps-1");
  assert.equal(remoteRoot.subCount, 2, "counts nested depth-2 remote sub-sessions and skips exited");
  assert.equal(remoteRoot.children[0].address, "vps-1/t9");
  assert.equal(remoteRoot.children[0].children[0].address, "vps-1/t10");

  assert.equal(filterSwarmRoots(model.roots, "machine:local").length, 1);
  assert.equal(filterSwarmRoots(model.roots, "machine:vps-1").length, 1);
  assert.equal(filterSwarmRoots(model.roots, "space:s1")[0].address, "t1");
});

test("BellEngine coalesces pings, respects per-workspace mute, per-machine opt-out, and pinned mark-unread", () => {
  const bell = new BellEngine({ paneBlockedDebounceMs: 0, subBlockedDebounceMs: 0 });
  const spaces = [
    { id: "s1", name: "acme/api", machine: null },
    { id: "vps-1/s2", name: "orders-srv", machine: "vps-1" },
  ];
  const seed = bell.observeAgents(
    [
      { address: "t1", space: "s1", space_name: "acme/api", tab_name: "Auth", status: "working" },
      { address: "vps-1/t7", space: "vps-1/s2", space_name: "orders-srv", tab_name: "Retry", status: "working" },
    ],
    [],
    spaces,
    { terminal: "t1" },
    1000,
  );
  assert.equal(seed.deliveries.length, 0);

  const r1 = bell.observeAgents(
    [
      { address: "t1", space: "s1", space_name: "acme/api", tab_name: "Auth", status: "working" },
      { address: "vps-1/t7", space: "vps-1/s2", space_name: "orders-srv", tab_name: "Retry", status: "blocked" },
    ],
    [],
    spaces,
    { terminal: "t1" },
    2000,
  );
  assert.equal(r1.deliveries.length, 1);
  assert.equal(r1.deliveries[0].system, true);
  assert.equal(r1.deliveries[0].sound, true);
  assert.equal(bell.counts().unread, 1);
  assert.equal(bell.counts().urgent, 1);

  bell.observeAgents(
    [
      { address: "t1", space: "s1", space_name: "acme/api", tab_name: "Auth", status: "working" },
      { address: "vps-1/t7", space: "vps-1/s2", space_name: "orders-srv", tab_name: "Retry", status: "blocked" },
    ],
    [],
    spaces,
    { terminal: "vps-1/t7" },
    3000,
  );
  assert.equal(bell.counts().unread, 0);

  bell.markUnread("agent:vps-1/t7");
  bell.observeAgents(
    [
      { address: "t1", space: "s1", space_name: "acme/api", tab_name: "Auth", status: "working" },
      { address: "vps-1/t7", space: "vps-1/s2", space_name: "orders-srv", tab_name: "Retry", status: "blocked" },
    ],
    [],
    spaces,
    { terminal: "vps-1/t7" },
    4000,
  );
  assert.equal(bell.counts().unread, 1);

  bell.toggleMuteSpace("s1");
  const r2 = bell.observeAgents(
    [
      { address: "t1", space: "s1", space_name: "acme/api", tab_name: "Auth", status: "done" },
      { address: "vps-1/t7", space: "vps-1/s2", space_name: "orders-srv", tab_name: "Retry", status: "blocked" },
    ],
    [],
    spaces,
    { terminal: "vps-1/t7" },
    5000,
  );
  assert.equal(r2.deliveries.length, 0, "muted workspace suppresses sound/popup");
  assert.equal(bell.counts().unread, 2, "muted workspace still keeps unread dot/count");

  bell.observeAgents([{ address: "t1", space: "s1", space_name: "acme/api", tab_name: "Auth", status: "working" }], [], spaces, null, 6000);
  bell.observeAgents([{ address: "t1", space: "s1", space_name: "acme/api", tab_name: "Auth", status: "done" }], [], spaces, null, 7000);
  assert.equal(bell.items.filter((i) => i.key === "agent:t1").length, 1);

  bell.toggleMuteMachine("vps-1");
  bell.observeAgents([{ address: "vps-1/t7", space: "vps-1/s2", space_name: "orders-srv", tab_name: "Retry", status: "working" }], [], spaces, null, 8000);
  const r3 = bell.observeAgents([{ address: "vps-1/t7", space: "vps-1/s2", space_name: "orders-srv", tab_name: "Retry", status: "blocked" }], [], spaces, null, 9000);
  assert.equal(r3.deliveries.length, 0, "muted machine suppresses delivery");
});

test("BellEngine surfaces T3 routine waiting_approval asks and clears them once answered", () => {
  const bell = new BellEngine();
  bell.observeRoutines({ routines: [] }, 1000);

  const r1 = bell.observeRoutines(
    {
      routines: [
        {
          slug: "dep-audit",
          name: "Dep audit",
          runs: [
            {
              id: "r-1",
              status: "waiting_approval",
              pending_ask: { title: "Upgrade 3 deps?", choices: ["Upgrade", "Skip"], summary: "lodash, chrono", asked_at: 2000 },
            },
          ],
        },
      ],
    },
    2000,
  );
  assert.equal(r1.deliveries.length, 1);
  assert.equal(bell.items[0].kind, "approval");
  assert.deepEqual(bell.items[0].ask.choices, ["Upgrade", "Skip"]);

  bell.observeRoutines(
    {
      routines: [{ slug: "dep-audit", name: "Dep audit", runs: [{ id: "r-1", status: "ok", unread: false, pending_ask: null }] }],
    },
    3000,
  );
  assert.equal(bell.items[0].ask, null);
  assert.equal(bell.items[0].unread, false);
});

test("BellEngine debounces transient blocked false positives and auto-clears when agent resumes working", () => {
  const bell = new BellEngine();
  const spaces = [{ id: "s1", name: "acme/api", machine: null }];
  const root = { address: "t1", space: "s1", space_name: "acme/api", tab_name: "Lead", status: "working" };

  bell.observeAgents([root], [{ address: "t1", state: "live" }, { address: "t13", parent: "t1", state: "live", name: "rev-291", status: "working" }], spaces, { terminal: "t1" }, 1000);

  const f1 = bell.observeAgents(
    [root],
    [{ address: "t1", state: "live" }, { address: "t13", parent: "t1", state: "live", name: "rev-291", status: "blocked", report: "auth" }],
    spaces,
    { terminal: "t1" },
    2000,
  );
  assert.equal(f1.deliveries.length, 0);
  assert.equal(f1.nextCheckInMs, 5000);
  assert.equal(bell.items.length, 0);

  const f2 = bell.observeAgents(
    [root],
    [{ address: "t1", state: "live" }, { address: "t13", parent: "t1", state: "live", name: "rev-291", status: "blocked", report: "auth" }],
    spaces,
    { terminal: "t1" },
    5000,
  );
  assert.equal(f2.deliveries.length, 0);
  assert.equal(f2.nextCheckInMs, 2000);

  const recovered = bell.observeAgents(
    [root],
    [{ address: "t1", state: "live" }, { address: "t13", parent: "t1", state: "live", name: "rev-291", status: "working" }],
    spaces,
    { terminal: "t1" },
    6000,
  );
  assert.equal(recovered.deliveries.length, 0);
  assert.equal(recovered.nextCheckInMs, null);
  assert.equal(bell.items.length, 0);

  bell.observeAgents(
    [root],
    [{ address: "t1", state: "live" }, { address: "t13", parent: "t1", state: "live", name: "rev-291", status: "blocked", report: "auth" }],
    spaces,
    { terminal: "t1" },
    10000,
  );
  const fired = bell.observeAgents(
    [root],
    [{ address: "t1", state: "live" }, { address: "t13", parent: "t1", state: "live", name: "rev-291", status: "blocked", report: "auth" }],
    spaces,
    { terminal: "t1" },
    15000,
  );
  assert.equal(fired.deliveries.length, 1);
  assert.equal(fired.nextCheckInMs, null);
  assert.match(bell.items[0].detail, /\(auth\)/);
  assert.equal(bell.counts().unread, 1);

  const cleared = bell.observeAgents(
    [root],
    [{ address: "t1", state: "live" }, { address: "t13", parent: "t1", state: "live", name: "rev-291", status: "working" }],
    spaces,
    { terminal: "t1" },
    18000,
  );
  assert.equal(cleared.changed, true);
  assert.equal(bell.items.length, 0);
  assert.equal(bell.counts().unread, 0);

  bell.observeAgents([{ ...root, status: "blocked" }], [{ address: "t1", state: "live", report: { reason: "permission" } }], spaces, null, 20000);
  const paneFired = bell.observeAgents([{ ...root, status: "blocked" }], [{ address: "t1", state: "live", report: { reason: "permission" } }], spaces, null, 21500);
  assert.equal(paneFired.deliveries.length, 1);
  assert.match(bell.items[0].detail, /\(permission\)/);
  bell.markUnread("agent:t1");
  bell.observeAgents([root], [{ address: "t1", state: "live" }], spaces, null, 23000);
  assert.equal(bell.items.length, 1, "manually pinned unread item stays");
  assert.equal(bell.counts().unread, 1);
});

test("board helpers filter cards by scope, guard approval on stale/hold/decisions, order tracks, map glyphs, and reorder/remove columns", () => {
  const cards = [
    { id: "BFG-1", col: "gate-po", scopes: ["api", "web"], stale_evidence: false, hold_reason: null },
    { id: "BFG-2", col: "gate-lead", scopes: ["web"], stale_evidence: true, hold_reason: null },
    { id: "BFG-3", col: "gate-lead", scopes: ["ios"], stale_evidence: false, hold_reason: "Waiting on BFG-1" },
  ];

  assert.equal(filterBoardCards(cards, "all").length, 3);
  assert.equal(filterBoardCards(cards, null).length, 3);
  assert.deepEqual(
    filterBoardCards(cards, "web").map((c) => c.id),
    ["BFG-1", "BFG-2"],
  );
  assert.deepEqual(
    filterBoardCards(cards, "ios").map((c) => c.id),
    ["BFG-3"],
  );

  assert.equal(canApproveCard(cards[0]), true);
  assert.equal(canApproveCard(cards[1]), false, "stale_evidence blocks approval");
  assert.equal(canApproveCard(cards[2]), false, "hold_reason blocks approval");
  assert.equal(canApproveCard({ id: "BFG-4", stale_evidence: false, hold_reason: "   " }), true);
  assert.equal(canApproveCard({ id: "BFG-5", stale_evidence: false, hold_reason: null, pending_decisions: 1 }), false, "pending_decisions blocks 1-click approval");
  assert.equal(canApproveCard({ id: "BFG-6", stale_evidence: false, hold_reason: null, decisions: [{ id: "d1", picked: null }] }), false);
  assert.equal(canApproveCard(null), false);

  const poCard = {
    id: "BFG-PO",
    stale_evidence: false,
    hold_reason: "Awaiting PO choice",
    decisions: [{ id: "OD-1", title: "Pricing mode?", options: [{ title: "A" }, { title: "B" }], picked: null }],
  };
  assert.equal(canApproveCard(poCard), false, "1-click approve disabled for undecided PO card");
  assert.equal(canApproveWithDecisions(poCard, {}), false, "detail approve disabled until choice is picked");
  assert.equal(canApproveWithDecisions(poCard, { "OD-1": 1 }), true, "detail approve enabled once PO decision picked");
  assert.equal(canApproveWithDecisions({ ...poCard, stale_evidence: true }, { "OD-1": 1 }), false, "stale_evidence still blocks PO approval");

  const resolvedDecisionsWithOperationalHold = {
    id: "BFG-HOLD",
    stale_evidence: false,
    hold_reason: "PROD FREEZE",
    decisions: [{ id: "OD-1", title: "Pricing mode?", options: [{ title: "A" }], picked: 0 }],
  };
  assert.equal(
    canApproveWithDecisions(resolvedDecisionsWithOperationalHold, { "OD-1": 0 }),
    false,
    "operational hold still blocks card whose decisions were already picked",
  );

  const tracks = [
    { label: "web", repo: "bfg-fo-web", after: ["bfg-fo-api"] },
    { label: "api", repo: "bfg-fo-api", after: [] },
  ];
  assert.deepEqual(
    orderTracks(tracks).map((t) => t.label),
    ["api", "web"],
    "orders tracks when after references repo name as string[]",
  );
  assert.deepEqual(trackDeps(tracks[1]), []);
  assert.deepEqual(trackDeps(tracks[0]), ["bfg-fo-api"]);
  assert.deepEqual(
    orderTracks([
      { label: "a", repo: "r-a", after: ["b"] },
      { label: "b", repo: "r-b", after: ["a"] },
    ]).length,
    2,
    "cycle-safe track ordering",
  );

  assert.equal(columnKindGlyph("queue"), "○");
  assert.equal(columnKindGlyph("active"), "◎");
  assert.equal(columnKindGlyph("gate"), "◆");
  assert.equal(columnKindGlyph("done"), "✓");
  assert.equal(columnKindGlyph("unknown"), "○");

  const cols = [
    { id: "queue", name: "Queue", kind: "queue", approve_to: null, bounce_to: null },
    { id: "build", name: "Build", kind: "active", approve_to: "gate-lead", bounce_to: null },
    { id: "gate-lead", name: "Lead Gate", kind: "gate", approve_to: "done", bounce_to: "build" },
    { id: "done", name: "Done", kind: "done", approve_to: null, bounce_to: null },
  ];

  const movedLeft = reorderColumns(cols, 2, -1);
  assert.deepEqual(
    movedLeft.map((c) => c.id),
    ["queue", "gate-lead", "build", "done"],
  );
  assert.deepEqual(
    cols.map((c) => c.id),
    ["queue", "build", "gate-lead", "done"],
    "reorderColumns is pure",
  );
  assert.deepEqual(
    reorderColumns(cols, 0, -1).map((c) => c.id),
    ["queue", "build", "gate-lead", "done"],
    "out-of-bounds move is a no-op",
  );

  const removed = removeColumnWithFallback(cols, cards, 2);
  assert.equal(removed.removed.id, "gate-lead");
  assert.equal(removed.fallbackId, "build");
  assert.deepEqual(
    removed.columns.map((c) => c.id),
    ["queue", "build", "done"],
  );
  assert.equal(removed.columns[1].approve_to, null, "clears dangling approve_to reference");
  assert.equal(removed.cards[1].col, "build", "migrates orphaned cards to fallback");
  assert.equal(removed.cards[2].col, "build");
  assert.equal(removed.cards[0].col, "gate-po", "leaves cards in other columns untouched");

  const twoCols = cols.slice(0, 2);
  const blockedDelete = removeColumnWithFallback(twoCols, cards, 0);
  assert.equal(blockedDelete.removed, null, "refuses to drop below 2 columns");
  assert.equal(blockedDelete.columns.length, 2);
});

test("BellEngine.observeBoardGates surfaces cross-workspace gates, handles off->system toggle and pending_decisions, clears when resolved, and respects mute", () => {
  const bell = new BellEngine();
  bell.observeBoardGates({ all_gates: [] }, 1000);

  const g1 = {
    workspace_id: "bfg",
    workspace_name: "BFG",
    group: "Company",
    card_id: "BFG-12",
    title: "Settlement rounding guard",
    col_id: "lead-gate",
    col_name: "Lead Merge",
    approve_label: "Approve & Merge",
    stale_evidence: false,
    hold_reason: null,
    pending_decisions: 0,
    brief_first: "All 42 unit tests green",
  };
  const g2 = {
    workspace_id: "shopms",
    workspace_name: "ShopMS",
    group: "Personal",
    card_id: "SHP-7",
    title: "iOS checkout keyboard",
    col_id: "commit-gate",
    col_name: "Commit Gate",
    approve_label: "Commit",
    stale_evidence: true,
    hold_reason: null,
    pending_decisions: 0,
    brief_first: "Maestro pass pending",
  };
  const g3 = {
    workspace_id: "bfg",
    workspace_name: "BFG",
    group: "Company",
    card_id: "BFG-99",
    title: "Pick tax engine",
    col_id: "po-gate",
    col_name: "PO Decision",
    approve_label: "Approve",
    stale_evidence: false,
    hold_reason: null,
    pending_decisions: 2,
    brief_first: "Choose provider",
  };

  const r1 = bell.observeBoardGates({ all_gates: [g1] }, 2000);
  assert.equal(r1.changed, true);
  assert.equal(r1.deliveries.length, 1);
  assert.equal(r1.deliveries[0].system, true);
  assert.equal(r1.deliveries[0].sound, true);
  assert.equal(bell.items.length, 1);
  assert.equal(bell.items[0].key, "board:bfg:BFG-12");
  assert.equal(bell.items[0].source, "board");
  assert.equal(bell.items[0].kind, "approval");
  assert.equal(bell.counts().unread, 1);
  assert.equal(bell.counts().urgent, 1);

  const rDup = bell.observeBoardGates({ all_gates: [g1] }, 2500);
  assert.equal(rDup.changed, false);
  assert.equal(rDup.deliveries.length, 0);
  assert.equal(bell.items.length, 1);

  bell.toggleMuteSpace("board:shopms");
  const r2 = bell.observeBoardGates({ all_gates: [g1, g2] }, 3000);
  assert.equal(r2.changed, true);
  assert.equal(r2.deliveries.length, 0, "muted board workspace suppresses sound/system delivery");
  assert.equal(bell.items.length, 2);
  assert.equal(bell.counts().unread, 2);
  assert.equal(bell.items[0].staleEvidence, true);

  const r3 = bell.observeBoardGates({ all_gates: [g2] }, 4000);
  assert.equal(r3.changed, true);
  assert.equal(bell.items.length, 1);
  assert.equal(bell.items[0].key, "board:shopms:SHP-7");
  assert.equal(bell.counts().unread, 1);

  const r4 = bell.observeBoardGates({ all_gates: [] }, 5000);
  assert.equal(r4.changed, true);
  assert.equal(bell.items.length, 0);
  assert.equal(bell.counts().unread, 0);

  bell.setLevel("board", "off");
  const rOff = bell.observeBoardGates({ all_gates: [g3] }, 6000);
  assert.equal(rOff.changed, false);
  assert.equal(rOff.deliveries.length, 0);
  assert.equal(bell.items.length, 0);

  bell.setLevel("board", "system");
  const rOn = bell.observeBoardGates({ all_gates: [g3] }, 7000);
  assert.equal(rOn.changed, true);
  assert.equal(rOn.deliveries.length, 1, "toggling off->system surfaces active gate without throwing");
  assert.equal(bell.items.length, 1);
  assert.equal(bell.items[0].pendingDecisions, 2);
  assert.match(bell.items[0].detail, /Decision required/);
});

test("filterWorkspacesByContext and workspaceColor partition Company/Personal/ws deterministically", () => {
  const workspaces = [
    { id: "bfg", name: "BFG", group: "Company", root: "/Users/dev/work/bfg" },
    { id: "greennation", name: "Greennation", group: "Company", root: "/Users/dev/work/greennation" },
    { id: "postluma", name: "PostLuma", group: "Personal", root: "/Users/dev/personal/postluma" },
    { id: "osshop", name: "ShopMS", group: "Personal", root: "/Users/dev/personal/osshop" },
  ];

  assert.equal(filterWorkspacesByContext(workspaces, { kind: "all" }).length, 4);
  assert.deepEqual(
    filterWorkspacesByContext(workspaces, { kind: "group", group: "Company" }).map((w) => w.id),
    ["bfg", "greennation"],
  );
  assert.deepEqual(
    filterWorkspacesByContext(workspaces, { kind: "group", group: "personal" }).map((w) => w.id),
    ["postluma", "osshop"],
  );
  assert.deepEqual(
    filterWorkspacesByContext(workspaces, { kind: "ws", wsId: "bfg" }).map((w) => w.id),
    ["bfg"],
  );

  const c1 = workspaceColor(workspaces[0]);
  const c1Again = workspaceColor(workspaces[0]);
  assert.equal(c1, c1Again, "workspaceColor is deterministic");
  assert.match(c1, /^#[0-9a-f]{6}$/i);
  assert.equal(workspaceColor({ id: "custom", color: "#123456" }), "#123456");
});

test("resolveActiveCardAgent joins tracks[].terminal, branches, and card IDs against live Herdr agents and terminals", () => {
  const agents = [
    {
      address: "t12",
      tab_name: "c3-fix",
      status: "working",
      program: { name: "Claude Code" },
      since: 5000,
    },
    {
      address: "vps-1/t8",
      tab_name: "gn-sepa · OP-415",
      status: "done",
      app: "codex",
      since: 4000,
    },
  ];
  const terminals = [
    { address: "t12", state: "live", name: "c3-fix", status: "working" },
    { address: "t19", state: "live", name: "worker-api", branch: "fd/d-103-api", status: "working", program: { name: "Antigravity" } },
    { address: "t99", state: "exited", name: "old-run", status: "done" },
  ];

  const byAddr = resolveActiveCardAgent({ id: "D-101", tracks: [{ label: "api", terminal: "t12" }] }, agents, terminals);
  assert.equal(byAddr.address, "t12");
  assert.equal(byAddr.name, "c3-fix");
  assert.equal(byAddr.tool, "Claude");
  assert.equal(byAddr.working, true);
  assert.equal(byAddr.live, true);

  const byBranch = resolveActiveCardAgent({ id: "D-103", tracks: [{ label: "api", branch: "fd/d-103-api" }] }, agents, terminals);
  assert.equal(byBranch.address, "t19");
  assert.equal(byBranch.tool, "Antigravity");
  assert.equal(byBranch.live, true);

  const byId = resolveActiveCardAgent({ id: "OP-415", tracks: [] }, agents, terminals);
  assert.equal(byId.address, "vps-1/t8");
  assert.equal(byId.machine, "vps-1");
  assert.equal(byId.tool, "Codex");
  assert.equal(byId.working, false);

  const fallback = resolveActiveCardAgent(
    { id: "D-200", last_writer_model: "claude-sonnet", owner_machine: "macbook-pro-2", tracks: [{ label: "web", status: "active", terminal: "c9-demo" }] },
    [],
    [],
  );
  assert.equal(fallback.name, "c9-demo");
  assert.equal(fallback.tool, "Claude");
  assert.equal(fallback.live, false);

  assert.equal(resolveActiveCardAgent({ id: "D-104", tracks: [{ label: "api", status: "pending" }] }, agents, terminals), null);
});

test("buildNeedsQueue groups Decide, Approve, and Fix across all_needs and workspace fallback", () => {
  const boardWithNeeds = {
    workspaces: [
      { id: "bfg", name: "BFG", group: "Company", columns: [], cards: [] },
      { id: "postluma", name: "PostLuma", group: "Personal", columns: [], cards: [] },
    ],
    all_needs: [
      {
        workspace_id: "bfg",
        workspace_name: "BFG",
        workspace_group: "Company",
        card_id: "D-102",
        title: "Pick retry policy",
        col: "po",
        col_name: "Product review",
        pending_decisions: 1,
        needs_kind: "decide",
      },
      {
        workspace_id: "bfg",
        workspace_name: "BFG",
        workspace_group: "Company",
        card_id: "D-099",
        title: "Cursor pagination",
        col: "po",
        col_name: "Product review",
        approve_label: "Approve",
        needs_kind: "approve",
        checks_ok: 2,
        checks_total: 2,
      },
      {
        workspace_id: "bfg",
        workspace_name: "BFG",
        workspace_group: "Company",
        card_id: "D-100",
        title: "Redis crash",
        col: "build",
        col_name: "Building",
        hold_reason: "Staging Redis down",
        needs_kind: "fix",
      },
      {
        workspace_id: "postluma",
        workspace_name: "PostLuma",
        workspace_group: "Personal",
        card_id: "P-14",
        title: "Composer sheet UI",
        col: "ui",
        col_name: "UI check",
        approve_label: "Approve UI",
        needs_kind: "approve",
      },
    ],
  };

  const allQ = buildNeedsQueue(boardWithNeeds, { kind: "all" });
  assert.equal(allQ.counts.total, 4);
  assert.equal(allQ.counts.allTotal, 4);
  assert.equal(allQ.decide.length, 1);
  assert.equal(allQ.approve.length, 2);
  assert.equal(allQ.fix.length, 1);
  assert.equal(allQ.counts.byGroup.Company, 3);
  assert.equal(allQ.counts.byGroup.Personal, 1);

  const coQ = buildNeedsQueue(boardWithNeeds, { kind: "group", group: "Company" });
  assert.equal(coQ.counts.total, 3);
  assert.equal(coQ.counts.allTotal, 4);
  assert.deepEqual(coQ.approve.map((x) => x.card_id), ["D-099"]);

  const fallbackBoard = {
    workspaces: [
      {
        id: "bfg",
        name: "BFG",
        group: "Company",
        columns: [
          { id: "build", name: "Building", kind: "active" },
          { id: "cr", name: "Code review", kind: "gate", approve_label: "Merge" },
        ],
        cards: [
          { id: "D-1", title: "Ready", col: "cr", evidence: [{ text: "tests", ok: true }] },
          { id: "D-2", title: "Still running", col: "cr", tracks: [{ terminal: "t1" }] },
          { id: "D-3", title: "Stale", col: "cr", stale_evidence: true },
          { id: "D-4", title: "Held", col: "build", hold_reason: "Waiting on QA" },
        ],
      },
    ],
  };
  const liveAgents = [{ address: "t1", tab_name: "c4-rev", status: "working" }];
  const fbQ = buildNeedsQueue(fallbackBoard, { kind: "ws", wsId: "bfg" }, liveAgents, []);
  assert.deepEqual(fbQ.approve.map((x) => x.card_id), ["D-1"], "skips gate card with actively working agent");
  assert.deepEqual(fbQ.fix.map((x) => x.card_id).sort(), ["D-3", "D-4"]);
});

test("isSpaceInContext and BellEngine focus filtering mute out-of-focus alerts cleanly", () => {
  const workspaces = [
    { id: "bfg", name: "BFG", group: "Company", root: "/Users/dev/DigiEx/bfg" },
    { id: "postluma", name: "PostLuma", group: "Personal", root: "/Users/dev/Freelancer/postluma" },
  ];

  assert.equal(isSpaceInContext("bfg", workspaces, { kind: "all" }), true);
  assert.equal(isSpaceInContext("bfg", workspaces, { kind: "group", group: "Company" }), true);
  assert.equal(isSpaceInContext("postluma", workspaces, { kind: "group", group: "Company" }), false);
  assert.equal(isSpaceInContext("board:postluma", workspaces, { kind: "group", group: "Personal" }), true);
  assert.equal(isSpaceInContext("board:bfg", workspaces, { kind: "ws", wsId: "bfg" }), true);
  assert.equal(isSpaceInContext("board:postluma", workspaces, { kind: "ws", wsId: "bfg" }), false);
  assert.equal(isSpaceInContext({ spaceName: "PostLuma", group: "Personal" }, workspaces, { kind: "group", group: "Company" }), false);

  const bell = new BellEngine({ paneBlockedDebounceMs: 0, subBlockedDebounceMs: 0 });
  const spaces = [
    { id: "s1", name: "bfg", machine: null },
    { id: "s2", name: "postluma", machine: null },
  ];
  const companyCtx = { ctx: { kind: "group", group: "Company" }, workspaces };

  bell.observeAgents(
    [
      { address: "t1", space: "s1", space_name: "bfg", tab_name: "c3-fix", status: "working" },
      { address: "t2", space: "s2", space_name: "postluma", tab_name: "pl-threads", status: "working" },
    ],
    [],
    spaces,
    null,
    1000,
    companyCtx,
  );

  const next = bell.observeAgents(
    [
      { address: "t1", space: "s1", space_name: "bfg", tab_name: "c3-fix", status: "blocked" },
      { address: "t2", space: "s2", space_name: "postluma", tab_name: "pl-threads", status: "blocked" },
    ],
    [],
    spaces,
    null,
    2000,
    companyCtx,
  );

  assert.equal(next.deliveries.length, 1, "only in-focus Company alert triggers sound/system delivery");
  assert.equal(next.deliveries[0].item.address, "t1");

  const split = bell.splitByContext(workspaces, companyCtx.ctx, { onlyUnread: true });
  assert.equal(split.inFocus.length, 1);
  assert.equal(split.inFocus[0].spaceName, "bfg");
  assert.equal(split.outOfFocus.length, 1);
  assert.equal(split.outOfFocus[0].spaceName, "postluma");

  const counts = bell.countsForContext(workspaces, companyCtx.ctx);
  assert.equal(counts.unread, 1);
  assert.equal(counts.mutedUnread, 1);
  assert.equal(counts.totalUnread, 2);

  const roots = [
    { address: "t1", spaceName: "bfg", spaceId: "s1" },
    { address: "t2", spaceName: "postluma", spaceId: "s2" },
  ];
  assert.deepEqual(
    filterSwarmRoots(roots, "focus", workspaces, companyCtx.ctx).map((r) => r.address),
    ["t1"],
  );
  assert.deepEqual(
    filterSwarmRoots(roots, "group:Personal", workspaces).map((r) => r.address),
    ["t2"],
  );
});

test("dedupeLocalSpaces prefers active Space on duplicate folder and resolveRunFolder avoids local path on remote run", () => {
  const deduped = dedupeLocalSpaces([
    { id: "s1", name: "postluma", folder: "/Users/dev/PostLuma", machine: null, active: false },
    { id: "s2", name: "osshop", folder: "/Users/dev/azluma", machine: null, active: false },
    { id: "s3", name: "bfg", folder: "/Users/dev/azluma", machine: null, active: true },
    { id: "remote/s4", name: "shopms", folder: "/Users/remote/shopms", machine: "remote", active: false },
  ]);
  assert.deepEqual(
    deduped.map((s) => s.name),
    ["postluma", "bfg"],
    "active Space replaces earlier duplicate folder and remote Spaces are excluded",
  );

  const ws = { id: "bfg", root: "/Users/local/bfg" };
  const localPlan = { folder: "/Users/local/bfg/.flightdeck/worktrees/D-1", machine: null };
  assert.equal(resolveRunFolder(localPlan, null, ws, "macbook-pro-2"), "/Users/local/bfg/.flightdeck/worktrees/D-1");

  const remotePlan = { folder: "/Users/local/bfg", machine: "nhons-macbook-pro" };
  assert.equal(
    resolveRunFolder(remotePlan, { id: "nhons-macbook-pro/s1", folder: "/Users/nhon/bfg" }, ws, "macbook-pro-2"),
    "/Users/nhon/bfg",
    "remote run uses matched remote Space folder",
  );
  assert.equal(
    resolveRunFolder(remotePlan, null, ws, "macbook-pro-2"),
    null,
    "remote run omits folder instead of sending local root when no remote Space matches",
  );
});

test("resolveCardSubSessions and resolveActiveCardAgent expose multi-depth sub-sessions with blocked counts and cycle safety", () => {
  const agents = [
    { address: "t1", tab_name: "lead-D-101", status: "working", program: { name: "Claude Code" } },
    { address: "t1b", tab_name: "c3-fix", status: "blocked", program: { name: "Antigravity" } },
  ];
  const terminals = [
    { address: "t1", state: "live", name: "lead-D-101", status: "working" },
    { address: "t1a", parent: "t1", state: "live", name: "c2-fix", status: "working", program: { name: "Claude Code" } },
    { address: "t1b", parent: "t1", state: "live", name: "c3-fix", status: "blocked", program: { name: "Antigravity" } },
    { address: "t1b1", parent: "t1b", state: "live", name: "sub-test", status: "done", program: { name: "Codex" } },
    { address: "t1", parent: "t1b1", state: "live" },
    { address: "t_dead", parent: "t1", state: "exited", name: "old" },
  ];

  const subs = resolveCardSubSessions("t1", agents, terminals);
  assert.deepEqual(
    subs.map((s) => ({ addr: s.address, depth: s.depth, blocked: s.blocked, working: s.working })),
    [
      { addr: "t1a", depth: 1, blocked: false, working: true },
      { addr: "t1b", depth: 1, blocked: true, working: false },
      { addr: "t1b1", depth: 2, blocked: false, working: false },
    ],
  );

  const live = resolveActiveCardAgent({ id: "D-101", tracks: [{ label: "api", terminal: "t1" }] }, agents, terminals);
  assert.equal(live.subCount, 3);
  assert.equal(live.subWorkingCount, 1);
  assert.equal(live.subBlockedCount, 1);
});

test("findUnlinkedLiveSessions filters out card-linked sessions, respects focus context, and preserves sub-sessions", () => {
  const workspaces = [
    {
      id: "bfg",
      name: "BFG",
      group: "Company",
      root: "/Users/dev/work/bfg",
      cards: [{ id: "D-101", tracks: [{ label: "api", terminal: "t1" }] }],
    },
    {
      id: "postluma",
      name: "PostLuma",
      group: "Personal",
      root: "/Users/dev/personal/postluma",
      cards: [],
    },
  ];
  const spaces = [
    { id: "s1", name: "bfg", folder: "/Users/dev/work/bfg", machine: null },
    { id: "s2", name: "postluma", folder: "/Users/dev/personal/postluma", machine: null },
  ];
  const agents = [
    { address: "t1", space: "s1", space_name: "bfg", tab_name: "D-101 work", status: "working", program: { name: "Claude Code" } },
    { address: "t2", space: "s1", space_name: "bfg", tab_name: "Quick Redis debug", status: "working", program: { name: "Claude Code" } },
    { address: "t3", space: "s2", space_name: "postluma", tab_name: "Instagram thread fix", status: "blocked", program: { name: "Codex" } },
  ];
  const terminals = [
    { address: "t1", state: "live" },
    { address: "t1sub", parent: "t1", state: "live", name: "c3-fix", status: "working" },
    { address: "t2", state: "live" },
    { address: "t2sub", parent: "t2", state: "live", name: "redis-probe", status: "blocked" },
    { address: "t3", state: "live" },
  ];

  const all = findUnlinkedLiveSessions(workspaces, { kind: "all" }, agents, terminals, spaces);
  assert.deepEqual(
    all.map((s) => s.address),
    ["t3", "t2"],
    "linked t1 and its child t1sub are excluded; blocked sessions sort first",
  );
  assert.equal(all[0].matchedWorkspaceId, "postluma");
  assert.equal(all[1].matchedWorkspaceId, "bfg");
  assert.equal(all[1].subCount, 1);
  assert.equal(all[1].subBlockedCount, 1);

  const companyOnly = findUnlinkedLiveSessions(workspaces, { kind: "group", group: "Company" }, agents, terminals, spaces);
  assert.deepEqual(companyOnly.map((s) => s.address), ["t2"]);

  const personalOnly = findUnlinkedLiveSessions(workspaces, { kind: "ws", wsId: "postluma" }, agents, terminals, spaces);
  assert.deepEqual(personalOnly.map((s) => s.address), ["t3"]);
});

test("v0.4 helpers map gateHookLabel, detect PO summaries, and extract concise external_ref badges", () => {
  assert.equal(gateHookLabel("commit-trunk"), "Scoped commit on trunk");
  assert.equal(gateHookLabel("gh-merge-squash"), "Squash-merge PR");
  assert.equal(gateHookLabel("gh-merge"), "Merge PR");
  assert.equal(gateHookLabel("gh-close-issue"), "Close GitHub issue");
  assert.equal(gateHookLabel("none"), null);
  assert.equal(gateHookLabel(""), null);
  assert.equal(gateHookLabel(null), null);
  assert.equal(gateHookLabel("unknown-hook"), null);

  assert.equal(hasPoSummary(null), false);
  assert.equal(hasPoSummary({}), false);
  assert.equal(hasPoSummary({ summary_changed: "   ", summary_verified: "", summary_risk: null }), false);
  assert.equal(hasPoSummary({ summary_changed: "Added retry backoff" }), true);
  assert.equal(hasPoSummary({ summary_verified: "cargo test passes" }), true);
  assert.equal(hasPoSummary({ summary_risk: "Needs Redis flush" }), true);

  assert.equal(extractIssueBadge("gh:thanhnhoncntt/shopms#355"), "#355");
  assert.equal(extractIssueBadge("gl:acme/orders!42"), "!42");
  assert.equal(extractIssueBadge("https://github.com/acme/api/issues/88"), "#88");
  assert.equal(extractIssueBadge("https://github.com/acme/api/pull/91"), "#91");
  assert.equal(extractIssueBadge("jira:BFG-412"), "BFG-412");
  assert.equal(extractIssueBadge("#19"), "#19");
  assert.equal(extractIssueBadge("   "), null);
  assert.equal(extractIssueBadge(null), null);
});

test("parsePlanLinesToBatch parses scopes, needs, priority, bullets, blank lines, and caps at 25 items", () => {
  const parsed = parsePlanLinesToBatch([
    "",
    "  Fix login retry [api, web]  ",
    "! Class: unified toast errors [web] (needs: D-101)",
    "- Add keyboard guard [ios, web] (needs: D-101, D-102)",
    "* ! Hotfix invoice rounding [api]",
    "1. Migrate webhook table (needs: D-105)",
    "2) [web] Fix empty state",
    "- [ ] Verify dark mode [web]",
    "   ",
  ].join("\n"));

  assert.deepEqual(parsed, [
    { title: "Fix login retry", scopes: ["api", "web"], needs: [], priority: 0 },
    { title: "Class: unified toast errors", scopes: ["web"], needs: ["D-101"], priority: 1 },
    { title: "Add keyboard guard", scopes: ["ios", "web"], needs: ["D-101", "D-102"], priority: 0 },
    { title: "Hotfix invoice rounding", scopes: ["api"], needs: [], priority: 1 },
    { title: "Migrate webhook table", scopes: [], needs: ["D-105"], priority: 0 },
    { title: "Fix empty state", scopes: ["web"], needs: [], priority: 0 },
    { title: "Verify dark mode", scopes: ["web"], needs: [], priority: 0 },
  ]);

  assert.deepEqual(parsePlanLinesToBatch(""), []);
  assert.deepEqual(parsePlanLinesToBatch(null), []);

  const manyLines = Array.from({ length: 32 }, (_, i) => `${i + 1}. Task ${i + 1}`).join("\n");
  const capped = parsePlanLinesToBatch(manyLines);
  assert.equal(capped.length, 25);
  assert.equal(capped[0].title, "Task 1");
  assert.equal(capped[24].title, "Task 25");

  assert.equal(
    resolveScreenshotPath("/Users/dev/shopms", ".flightdeck/evidence/shot.png"),
    "/Users/dev/shopms/.flightdeck/evidence/shot.png",
  );
  assert.equal(
    resolveScreenshotPath("/Users/dev/shopms/", "./.flightdeck/evidence/shot.png"),
    "/Users/dev/shopms/.flightdeck/evidence/shot.png",
  );
  assert.equal(resolveScreenshotPath("/Users/dev/shopms", "/abs/shot.png"), "/abs/shot.png");
  assert.equal(resolveScreenshotPath("/Users/dev/shopms", "~/shots/a.png", "/Users/dev"), "/Users/dev/shots/a.png");
  assert.equal(resolveScreenshotPath("/Users/dev/shopms", "  "), null);
  assert.equal(resolveScreenshotPath("/Users/dev/shopms", null), null);
});

test("formatCardPresentation extracts issue refs, trims trailing refs from titles, and compacts scopes", () => {
  const a = formatCardPresentation({
    id: "FD-8",
    title: "BL-332 guard: Playwright fails on unexpected 403 #374",
    scopes: ["apps/admin-shadcn"],
  });
  assert.equal(a.cleanTitle, "BL-332 guard: Playwright fails on unexpected 403");
  assert.equal(a.issue, "#374");
  assert.deepEqual(a.issues, ["#374"]);
  assert.deepEqual(a.scopeLabels, ["admin"]);
  assert.equal(a.scopes[0].full, "apps/admin-shadcn");
  assert.deepEqual(a.tickets.map((t) => t.key), ["BL-332"]);

  const b = formatCardPresentation({
    id: "FD-2",
    title: "BL-326/327 document links gating #368 #369",
    external_ref: "github:thanhnhoncntt/shopms#368",
    tracks: [{ label: "apps/admin-shadcn" }, { label: "apps/mobile" }, { label: "packages/database" }],
  });
  assert.equal(b.cleanTitle, "BL-326/327 document links gating");
  assert.deepEqual(b.issues, ["#368", "#369"]);
  assert.deepEqual(b.scopeLabels, ["admin", "mobile", "db"]);
  assert.deepEqual(b.tickets.map((t) => t.key), ["BL-326", "BL-327"]);

  const c = formatCardPresentation({ id: "FD-1", title: "BL-263/257 app products & payroll (fix round 2) #305 #299" });
  assert.equal(c.cleanTitle, "BL-263/257 app products & payroll (fix round 2)");
  assert.equal(c.issue, "#305");

  const plain = formatCardPresentation({ id: "FD-20", title: "Refactor login retry" });
  assert.equal(plain.cleanTitle, "Refactor login retry");
  assert.equal(plain.issue, null);
  assert.deepEqual(plain.scopeLabels, []);
  assert.equal(formatCardPresentation({ id: "X", title: "#374" }).cleanTitle, "#374");

  assert.equal(compactScope("apps/api"), "api");
  assert.equal(compactScope("packages/i18n"), "i18n");
  assert.equal(compactScope("packages/database/"), "db");
  assert.equal(compactScope("web"), "web");
  assert.equal(compactScope(""), "");
  assert.deepEqual(extractTicketTokens("no tickets here").length, 0);
});

test("resolveActiveCardAgent soft-matches ticket tokens like BL-320 to agy-rev320 inside the same workspace", () => {
  const ws = { id: "shopms", name: "ShopMS", root: "/Users/dev/shopms", checkouts: [] };
  const spaces = [
    { id: "s1", name: "shopms", folder: "/Users/dev/shopms" },
    { id: "s2", name: "other", folder: "/Users/dev/other" },
  ];
  const agents = [
    { address: "nhons-macbook-pro/t4", space: "s1", tab_name: "agy-rev320", status: "working", program: { name: "agy" } },
    { address: "t7", space: "s2", tab_name: "bl-263 fix", status: "working" },
    { address: "t9", space: "s1", tab_name: "BL-263 payroll", status: "blocked" },
  ];
  const terminals = [
    { address: "nhons-macbook-pro/t4", state: "live" },
    { address: "nhons-macbook-pro/t4s", parent: "nhons-macbook-pro/t4", state: "live", name: "sub", status: "working" },
    { address: "t7", state: "live" },
    { address: "t9", state: "live" },
  ];

  const hit = resolveActiveCardAgent({ id: "FD-5", title: "BL-320 linked partner balance refresh #335" }, agents, terminals, { ws, spaces });
  assert.equal(hit.address, "nhons-macbook-pro/t4");
  assert.equal(hit.softMatched, true);
  assert.equal(hit.matchedTicket, "BL-320");
  assert.equal(hit.machine, "nhons-macbook-pro");
  assert.equal(hit.subCount, 1);

  const scoped = resolveActiveCardAgent({ id: "FD-1", title: "BL-263/257 app products" }, agents, terminals, { ws, spaces });
  assert.equal(scoped.address, "t9", "agent in another workspace's space is ignored");
  assert.equal(scoped.blocked, true);

  assert.equal(resolveActiveCardAgent({ id: "FD-9", title: "BL-999 nothing running" }, agents, terminals, { ws, spaces }), null);
  assert.equal(resolveActiveCardAgent({ id: "FD-5", title: "BL-320 refresh" }, agents, terminals, { ws, spaces, soft: false }), null);
  assert.equal(
    resolveActiveCardAgent({ id: "FD-5", title: "BL-320 refresh" }, agents, terminals, {
      ws,
      spaces,
      exclude: new Set(["nhons-macbook-pro/t4"]),
    }),
    null,
    "sessions explicitly linked to other cards are never soft-matched",
  );

  const explicit = resolveActiveCardAgent(
    { id: "FD-5", title: "BL-320 refresh", tracks: [{ label: "api", terminal: "t9" }] },
    agents,
    terminals,
    { ws, spaces },
  );
  assert.equal(explicit.address, "t9");
  assert.equal(explicit.softMatched, undefined);

  const workspaces = [
    { ...ws, columns: [{ id: "q", kind: "queue" }, { id: "d", kind: "done" }], cards: [{ id: "FD-5", col: "q", title: "BL-320 refresh" }] },
  ];
  const unlinked = findUnlinkedLiveSessions(workspaces, { kind: "all" }, agents, terminals, spaces);
  assert.ok(!unlinked.some((x) => x.address === "nhons-macbook-pro/t4"), "soft-matched session leaves the unlinked tray");
  const doneOnly = [{ ...workspaces[0], cards: [{ id: "FD-5", col: "d", title: "BL-320 refresh" }] }];
  const stillUnlinked = findUnlinkedLiveSessions(doneOnly, { kind: "all" }, agents, terminals, spaces);
  assert.ok(stillUnlinked.some((x) => x.address === "nhons-macbook-pro/t4"), "done cards do not claim live sessions");
});

test("checkout helpers summarise dual-machine workspaces and sync badges", () => {
  const ws = {
    id: "shopms",
    name: "ShopMS",
    sync_mode: "hybrid",
    sync_state: { repo: "git@github.com:me/fd-state.git", last_sync_ms: 1000, status: "synced", error: null },
    checkouts: [
      { machine: "nhons-macbook-pro", root: "/Users/nhon/shopms", local: false, ws_id: "shopms", online: true },
      { machine: "mac-studio", root: "/Users/dev/osshop", local: true, ws_id: "osshop", online: true },
    ],
  };
  const list = checkoutMachines(ws);
  assert.deepEqual(list.map((m) => m.id), ["local", "nhons-macbook-pro"]);
  assert.equal(list[0].label, "This Mac");
  assert.equal(list[1].wsId, "shopms");
  assert.equal(formatCheckoutSummary(ws), "2 Macs · This Mac, nhons-macbook-pro");
  assert.deepEqual(wsSyncBadge(ws), { kind: "hybrid", label: "Hybrid synced", tone: "green", detail: "git@github.com:me/fd-state.git" });

  assert.equal(wsSyncBadge({ ...ws, sync_state: { status: "error", error: "push rejected" } }).label, "Sync error");
  assert.equal(wsSyncBadge({ ...ws, sync_state: { status: "idle" } }).label, "Hybrid");

  const remote = { id: "r", sync_mode: "remote-bridge", remote_machine: "nhons-macbook-pro" };
  assert.equal(wsSyncBadge(remote).label, "Remote · nhons-macbook-pro");
  assert.equal(wsSyncBadge({ ...remote, remote_offline: true }).label, "Offline");
  assert.equal(formatCheckoutSummary(remote), "nhons-macbook-pro");

  assert.equal(wsSyncBadge({ id: "l", sync_mode: "local" }), null);
  assert.equal(formatCheckoutSummary({ id: "l" }), "");
  assert.equal(formatCheckoutSummary({ id: "one", checkouts: [{ machine: "m", local: true, root: "/x" }] }), "This Mac");
});

test("redactRepoUrl strips credentials from state repo URLs before they reach the UI", () => {
  assert.equal(redactRepoUrl("https://user:ghp_SECRET@github.com/me/state.git"), "https://github.com/me/state.git");
  assert.equal(redactRepoUrl("git@github.com:me/state.git"), "git@github.com:me/state.git");
  assert.equal(redactRepoUrl("push to https://x:tok@host/r.git failed"), "push to https://host/r.git failed");
  assert.equal(redactRepoUrl(null), "");
  const badge = wsSyncBadge({ sync_mode: "hybrid", sync_state: { status: "synced", repo: "https://u:TOKEN@github.com/me/s.git" } });
  assert.ok(!badge.detail.includes("TOKEN"));
  const err = wsSyncBadge({ sync_mode: "hybrid", sync_state: { status: "error", error: "fatal: https://u:TOKEN@h/r.git denied" } });
  assert.ok(!err.detail.includes("TOKEN"));
});

test("planRunTarget picks the remote checkout folder by path, ignores swapped space names, and falls back to space.new", () => {
  const ws = {
    id: "osshop",
    name: "ShopMS",
    root: "/Users/me/osshop",
    checkouts: [
      { machine: "macbook-pro-2", root: "/Users/me/osshop", local: true, ws_id: "osshop", online: true },
      { machine: "nhons-macbook-pro", root: "/Users/nhonnguyen/Projects/shopms", local: false, ws_id: "shopms", online: true },
    ],
  };
  const spaces = [
    { id: "s-local", name: "osshop", folder: "/Users/me/osshop" },
    { id: "nhons-macbook-pro/s1", name: "postluma", folder: "/Users/nhonnguyen/Projects/shopms", machine: "nhons-macbook-pro" },
    { id: "nhons-macbook-pro/s2", name: "shopms", folder: "/Users/nhonnguyen/Projects/postluma", machine: "nhons-macbook-pro" },
  ];

  const remote = planRunTarget({ machine: "nhons-macbook-pro", folder: "/Users/me/osshop" }, ws, spaces, "macbook-pro-2");
  assert.deepEqual(remote, {
    isRemote: true,
    machine: "nhons-macbook-pro",
    folder: "/Users/nhonnguyen/Projects/shopms",
    spaceId: "nhons-macbook-pro/s1",
    command: "tab.new",
  });

  const remoteWt = planRunTarget(
    { machine: "nhons-macbook-pro", folder: "/Users/nhonnguyen/Projects/shopms/.flightdeck/worktrees/FD-5" },
    ws,
    spaces,
    "macbook-pro-2",
  );
  assert.equal(remoteWt.folder, "/Users/nhonnguyen/Projects/shopms/.flightdeck/worktrees/FD-5");
  assert.equal(remoteWt.spaceId, "nhons-macbook-pro/s1");

  const noSpace = planRunTarget({ machine: "nhons-macbook-pro" }, ws, spaces.slice(0, 1), "macbook-pro-2");
  assert.equal(noSpace.command, "space.new");
  assert.equal(noSpace.folder, "/Users/nhonnguyen/Projects/shopms");

  const local = planRunTarget({ machine: "macbook-pro-2", folder: "/Users/me/osshop/.flightdeck/worktrees/FD-1" }, ws, spaces, "macbook-pro-2");
  assert.equal(local.isRemote, false);
  assert.equal(local.folder, "/Users/me/osshop/.flightdeck/worktrees/FD-1");
  assert.equal(local.spaceId, "s-local");
  assert.equal(local.command, "tab.new");

  const agents = [{ address: "nhons-macbook-pro/t1", space: "nhons-macbook-pro/s2", tab_name: "agy-rev320", status: "working" }];
  assert.equal(
    resolveActiveCardAgent({ id: "FD-5", title: "BL-320 x" }, agents, [{ address: "nhons-macbook-pro/t1", state: "live" }], { ws, spaces }),
    null,
    "a remote space named shopms but pointing at postluma is not this workspace",
  );
  const agentsOk = [{ address: "nhons-macbook-pro/t2", space: "nhons-macbook-pro/s1", tab_name: "agy-rev320", status: "working" }];
  assert.equal(
    resolveActiveCardAgent({ id: "FD-5", title: "BL-320 x" }, agentsOk, [{ address: "nhons-macbook-pro/t2", state: "live" }], { ws, spaces }).address,
    "nhons-macbook-pro/t2",
  );
});

test("workspaceMatchesSpace matches checkout roots per machine and resolveRunFolder keeps a remote plan folder", () => {
  const ws = {
    id: "osshop",
    name: "ShopMS",
    root: "/Users/me/osshop",
    checkouts: [
      { machine: "mbp2", root: "/Users/me/osshop", local: true },
      { machine: "nhons-macbook-pro", root: "/Users/nhon/shopms", local: false },
    ],
  };
  assert.equal(workspaceMatchesSpace(ws, { id: "nhons-macbook-pro/s1", name: "postluma", folder: "/Users/nhon/shopms", machine: "nhons-macbook-pro" }), true);
  assert.equal(workspaceMatchesSpace(ws, { id: "other/s1", name: "x", folder: "/Users/nhon/shopms", machine: "other" }), false);
  assert.equal(workspaceMatchesSpace(ws, { id: "s9", name: "x", folder: "/Users/nhon/elsewhere" }), false);

  const plan = { machine: "nhons-macbook-pro", folder: "/Users/nhon/shopms/.flightdeck/worktrees/FD-5" };
  assert.equal(resolveRunFolder(plan, { folder: "/Users/nhon/postluma" }, ws, "mbp2"), "/Users/nhon/shopms/.flightdeck/worktrees/FD-5");
});

test("orchestrationModeOf resolves explicit mode, legacy autopilot flag, and falls back to observer", () => {
  assert.deepEqual(MODE_IDS, ["observer", "coordinator", "autopilot"]);
  assert.equal(orchestrationModeOf(null), "observer");
  assert.equal(orchestrationModeOf({}), "observer");
  assert.equal(orchestrationModeOf({ autopilot: true }), "autopilot");
  assert.equal(orchestrationModeOf({ autopilot: true, orchestration_mode: "coordinator" }), "coordinator");
  assert.equal(orchestrationModeOf({ autopilot: false, orchestration_mode: "autopilot" }), "autopilot");
  assert.equal(orchestrationModeOf({ orchestration_mode: "Observer", autopilot: true }), "observer");
  assert.equal(orchestrationModeOf({ orchestration_mode: "bogus", autopilot: true }), "autopilot");
});

test("modeMeta returns sentence-case labels and hints, defaulting to observer", () => {
  assert.deepEqual(modeMeta("observer"), { id: "observer", label: "Observer", short: "Observe", hint: "Manual / external lead" });
  assert.equal(modeMeta("coordinator").label, "Coordinator");
  assert.equal(modeMeta("coordinator").hint, "AI lead wakes on events");
  assert.equal(modeMeta("autopilot").label, "Autopilot");
  assert.equal(modeMeta("autopilot").hint, "Fast zero-lead dispatch");
  assert.equal(modeMeta("nope").id, "observer");
});

test("openAsks / asksNeedingHuman only surface unanswered questions nobody else will answer", () => {
  const card = {
    id: "FD-1",
    asks: [
      { id: "ask-1", question: "Old", answered_at_ms: 5, answer: "ok" },
      { id: "ask-2", question: "Which API?" },
      { id: "ask-3", question: "Escalated", escalated_to_po: true },
    ],
    decisions: [],
  };
  assert.deepEqual(openAsks(card).map((a) => a.id), ["ask-2", "ask-3"]);
  assert.deepEqual(openAsks({}), []);
  const observer = { orchestration_mode: "observer" };
  assert.deepEqual(asksNeedingHuman(observer, card).map((a) => a.id), ["ask-2", "ask-3"]);
  const ledCoord = { orchestration_mode: "coordinator", coordinator_terminal: "t112" };
  assert.deepEqual(asksNeedingHuman(ledCoord, card).map((a) => a.id), ["ask-3"]);
  const withDecision = { ...card, decisions: [{ id: "dec-ask-3", title: "Escalated", options: [], picked: null }] };
  assert.deepEqual(asksNeedingHuman(ledCoord, withDecision), []);
});

test("isTerminalLive matches agents or live terminals by exact address", () => {
  assert.equal(isTerminalLive(null, [], []), false);
  assert.equal(isTerminalLive("t112", [{ address: "t112" }], []), true);
  assert.equal(isTerminalLive("mac-b/t7", [], [{ address: "mac-b/t7", state: "live" }]), true);
  assert.equal(isTerminalLive("t9", [], [{ address: "t9", state: "exited" }]), false);
  assert.equal(isTerminalLive("t1", [{ address: "mac-b/t1" }], []), false);
});

test("BellEngine.observeBoardGates surfaces worker questions once, merged with an existing gate item", () => {
  const bell = new BellEngine();
  const ws = {
    id: "shopms",
    name: "ShopMS",
    group: "Personal",
    orchestration_mode: "observer",
    columns: [{ id: "doing", name: "Doing", kind: "active" }, { id: "gate", name: "Review", kind: "gate" }],
    cards: [
      { id: "FD-1", title: "Checkout", col: "doing", asks: [{ id: "ask-1", question: "Use Stripe?" }] },
      { id: "FD-2", title: "Login", col: "gate", asks: [{ id: "ask-1", question: "Keep SSO?" }] },
      { id: "FD-3", title: "Done ask", col: "doing", asks: [{ id: "ask-1", question: "x", answered_at_ms: 1 }] },
    ],
  };
  const gate = { workspace_id: "shopms", workspace_name: "ShopMS", card_id: "FD-2", title: "Login", col_name: "Review", pending_decisions: 0 };
  bell.observeBoardGates({ all_gates: [], workspaces: [] }, 1000);
  const r = bell.observeBoardGates({ all_gates: [gate], workspaces: [ws] }, 2000);
  assert.equal(r.deliveries.length, 2);
  const keys = bell.items.map((i) => i.key).sort();
  assert.deepEqual(keys, ["board:shopms:FD-1", "board:shopms:FD-2"]);
  const fd1 = bell.items.find((i) => i.cardId === "FD-1");
  assert.equal(fd1.askId, "ask-1");
  assert.equal(fd1.question, "Use Stripe?");
  assert.match(fd1.detail, /Question: Use Stripe\?/);

  const led = { ...ws, orchestration_mode: "coordinator", coordinator_terminal: "t112" };
  const r2 = bell.observeBoardGates({ all_gates: [gate], workspaces: [led] }, 3000);
  assert.equal(r2.changed, true);
  assert.deepEqual(bell.items.map((i) => i.key), ["board:shopms:FD-2"]);
  assert.equal(bell.items[0].askId, null);
});

function shopmsFixture() {
  const M = "nhons-macbook-pro";
  const ws = {
    id: "shopms",
    name: "ShopMS",
    root: "/Users/me/osshop",
    checkouts: [{ machine: M, root: "/Users/nhon/shopms", local: false, ws_id: "shopms", online: true }],
    columns: [
      { id: "todo", name: "To do", kind: "queue" },
      { id: "doing", name: "Doing", kind: "active" },
      { id: "review", name: "Review", kind: "gate" },
      { id: "done", name: "Done", kind: "done" },
    ],
    cards: [
      { id: "FD-1", col: "doing", title: "BL-263/257 app products #305", scopes: ["apps/mobile"] },
      { id: "FD-2", col: "doing", title: "BL-326/327 partner payouts #312" },
      { id: "FD-6", col: "review", title: "BL-272 checkout totals #318" },
      { id: "FD-8", col: "todo", title: "BL-332 refund flow #322" },
      { id: "FD-10", col: "todo", title: "BL-334 later polish" },
      { id: "FD-11", col: "todo", title: "BL-340 asked something", asks: [{ id: "a1", question: "Which API?", created_at_ms: 1 }] },
      { id: "FD-3", col: "done", title: "BL-200 shipped" },
    ],
  };
  const spaces = [{ id: `${M}/s1`, name: "shopms", folder: "/Users/nhon/shopms", machine: M }];
  const agents = [{ address: `${M}/t112`, space: `${M}/s1`, tab_name: "Claude Code", status: "working", program: { name: "claude" } }];
  const kid = (n, name, status = "working") => ({ address: `${M}/t${n}`, parent: `${M}/t112`, state: "live", name, status, program: { name: "agy" } });
  const terminals = [
    { address: `${M}/t112`, state: "live", space: `${M}/s1` },
    kid(201, "agy-bl263b-r"),
    kid(202, "agy-rev326-r"),
    kid(203, "agy-bl272b-r", "idle"),
    kid(204, "agy-bl332-r"),
    kid(205, "agy-bl337"),
    kid(206, "agy-bl339", "blocked"),
    { address: `${M}/t301`, parent: `${M}/t201`, state: "live", name: "verifier", status: "working" },
  ];
  return { M, ws, spaces, agents, terminals };
}

test("soft-matching maps real lead-spawned worker names (agy-bl263b-r, agy-rev326-r, ...) onto their BL tickets", () => {
  const { M, ws, spaces, agents, terminals } = shopmsFixture();
  const at = (id) => resolveActiveCardAgent(ws.cards.find((c) => c.id === id), agents, terminals, { ws, spaces });
  assert.equal(at("FD-1").address, `${M}/t201`);
  assert.equal(at("FD-1").matchedTicket, "BL-263");
  assert.equal(at("FD-1").softMatched, true);
  assert.equal(at("FD-1").subCount, 1, "verifier under agy-bl263b-r counts as its sub-session");
  assert.equal(at("FD-2").address, `${M}/t202`, "rev326 matches BL-326");
  assert.equal(at("FD-2").matchedTicket, "BL-326");
  assert.equal(at("FD-6").address, `${M}/t203`);
  assert.equal(at("FD-8").address, `${M}/t204`);
  assert.equal(at("FD-10"), null, "BL-334 has no worker");

  assert.ok(extractTicketTokens("BL-263/257 x").some((t) => t.re1.test("agy-bl263b-r")));
  assert.ok(!extractTicketTokens("BL-26 x")[0].re1.test("agy-bl263b-r"), "BL-26 must not prefix-match bl263");

  const other = [{ id: "x", name: "other", folder: "/elsewhere", machine: M }];
  const agentsElsewhere = [{ ...agents[0], space: "x" }];
  assert.equal(
    resolveActiveCardAgent({ id: "FD-1", title: "BL-263 x" }, agentsElsewhere, terminals, { ws, spaces: other }),
    null,
    "children of a lead in another workspace are never claimed",
  );
  assert.equal(
    resolveActiveCardAgent({ id: "FD-1", title: "BL-263 x" }, agents, terminals, { ws, spaces, exclude: new Set([`${M}/t112`]) }),
    null,
    "subtree of an explicitly linked session is never soft-claimed",
  );
});

test("buildWorkspaceGraph detects the live parent lead, branches matched workers per card and lists unlinked children", () => {
  const { M, ws, spaces, agents, terminals } = shopmsFixture();
  const g = buildWorkspaceGraph(ws, agents, terminals, spaces);
  assert.equal(g.root.kind, "detected-lead");
  assert.equal(g.root.label, "Detected lead");
  assert.equal(g.root.address, `${M}/t112`);
  assert.equal(g.root.live, true);

  const ids = g.branches.map((b) => b.card.id);
  assert.deepEqual(ids.slice(0, 3).sort(), ["FD-1", "FD-2", "FD-8"], "live-working branches first");
  assert.ok(ids.includes("FD-6") && ids.includes("FD-11"));
  assert.ok(!ids.includes("FD-10") && !ids.includes("FD-3"));
  assert.ok(ids.indexOf("FD-11") < ids.indexOf("FD-6") || ids.indexOf("FD-6") < 6);

  const fd1 = g.branches.find((b) => b.card.id === "FD-1");
  assert.equal(fd1.workers.length, 1);
  assert.equal(fd1.workers[0].name, "agy-bl263b-r");
  assert.equal(fd1.workers[0].softMatched, true);
  assert.equal(fd1.workers[0].children[0].name, "verifier");
  assert.equal(fd1.edgeLabel, "working");
  assert.equal(g.branches.find((b) => b.card.id === "FD-6").edgeLabel, "gate");
  assert.equal(g.branches.find((b) => b.card.id === "FD-11").edgeLabel, "ask");

  assert.deepEqual(g.unlinked.map((u) => u.name), ["agy-bl339", "agy-bl337"], "blocked unlinked first");
  assert.ok(g.unlinked.every((u) => u.unlinked && u.address !== `${M}/t112`));
  assert.deepEqual(g.queuedCards.map((e) => e.card.id), ["FD-10"]);
  assert.deepEqual(g.doneCards.map((e) => e.card.id), ["FD-3"]);
  assert.equal(g.stats.liveWorkers, 7);
  assert.equal(g.stats.linkedCards, 4);
  assert.equal(g.stats.gateCount, 1);
  assert.equal(g.stats.askCount, 1);
  assert.equal(g.stats.unlinkedCount, 2);
  assert.equal(g.stats.queuedCount, 1);
  assert.equal(g.stats.doneCount, 1);

  assert.equal(buildWorkspaceGraph(ws, agents, terminals, spaces), g, "memoized per live snapshot");

  const all = buildWorkspaceGraph(ws, agents, terminals, spaces, { showAllCards: true, hideDone: false });
  assert.ok(all.branches.some((b) => b.card.id === "FD-10"));
  assert.equal(all.branches[all.branches.length - 1].card.id, "FD-3", "done branches last");
  assert.equal(all.queuedCards.length, 0);
  assert.equal(all.doneCards.length, 0);
});

test("buildWorkspaceGraph promotes coordinator_terminal, honours explicit tracks and stays cycle-safe", () => {
  const { M, ws, spaces, agents, terminals } = shopmsFixture();
  const coordWs = {
    ...ws,
    orchestration_mode: "coordinator",
    coordinator_terminal: `${M}/t112`,
    cards: ws.cards.map((c) => (c.id === "FD-10" ? { ...c, col: "doing", tracks: [{ label: "apps/web", terminal: `${M}/t205` }] } : c)),
  };
  const g = buildWorkspaceGraph(coordWs, agents, terminals, spaces);
  assert.equal(g.root.kind, "coordinator");
  assert.equal(g.root.mode, "coordinator");
  assert.equal(g.root.live, true);
  const fd10 = g.branches.find((b) => b.card.id === "FD-10");
  assert.equal(fd10.workers[0].address, `${M}/t205`);
  assert.equal(fd10.workers[0].kind, "track");
  assert.equal(fd10.workers[0].trackLabel, "web");
  assert.deepEqual(g.unlinked.map((u) => u.name), ["agy-bl339"]);

  const offline = buildWorkspaceGraph({ ...coordWs, coordinator_terminal: "gone/t9" }, agents, terminals, spaces);
  assert.equal(offline.root.kind, "coordinator");
  assert.equal(offline.root.live, false);

  const hub = buildWorkspaceGraph({ ...ws, id: "empty", cards: [] }, [], [], []);
  assert.equal(hub.root.kind, "hub");
  assert.equal(hub.root.label, "ShopMS");
  assert.equal(hub.root.subtitle, "Observer");

  const cyclic = [
    { address: "a", state: "live", parent: "b", name: "BL-500 a", status: "working" },
    { address: "b", state: "live", parent: "a", name: "b", status: "working" },
  ];
  const cg = buildWorkspaceGraph(
    { id: "c", name: "C", columns: [{ id: "x", kind: "active" }], cards: [{ id: "C-1", col: "x", title: "BL-500 loop", tracks: [{ terminal: "a" }] }] },
    [],
    cyclic,
    [],
  );
  assert.equal(cg.branches[0].workers[0].children.length, 1);
  assert.equal(cg.branches[0].workers[0].children[0].children.length, 0, "cycle a->b->a terminates");

  const nested = buildWorkspaceGraph(
    {
      ...ws,
      cards: [
        { id: "P-1", col: "doing", title: "parent" },
        { id: "P-2", col: "doing", title: "child", parent_card_id: "P-1" },
        { id: "P-3", col: "doing", title: "loop a", parent_card_id: "P-4" },
        { id: "P-4", col: "doing", title: "loop b", parent_card_id: "P-3" },
      ],
    },
    [],
    [],
    [],
  );
  assert.deepEqual(nested.branches.find((b) => b.card.id === "P-1").childBranches.map((b) => b.card.id), ["P-2"]);
  assert.ok(nested.branches.some((b) => b.card.id === "P-3") && nested.branches.some((b) => b.card.id === "P-4"), "parent cycles stay top-level");
});

test("buildSwarmTopology attaches linked and soft-matched board cards onto swarm nodes", () => {
  const { M, ws, spaces, agents, terminals } = shopmsFixture();
  const wsLinked = { ...ws, coordinator_terminal: `${M}/t112`, cards: [...ws.cards, { id: "FD-12", col: "doing", title: "manual", tracks: [{ terminal: `${M}/t206` }] }] };
  const topo = buildSwarmTopology(agents, terminals, spaces, [], [wsLinked], { focusCtx: { kind: "all" } });
  assert.equal(topo.roots.length, 1);
  const lead = topo.roots[0];
  assert.deepEqual(lead.leadOf, { wsId: "shopms", wsName: "ShopMS" });
  assert.equal(lead.cardRef, null);
  const byName = new Map(lead.children.map((c) => [c.title, c]));
  assert.equal(byName.get("agy-bl263b-r").cardRef.cardId, "FD-1");
  assert.equal(byName.get("agy-bl263b-r").cardRef.softMatched, true);
  assert.equal(byName.get("agy-bl263b-r").cardRef.colName, "Doing");
  assert.equal(byName.get("agy-rev326-r").cardRef.cardId, "FD-2");
  assert.equal(byName.get("agy-bl339").cardRef.cardId, "FD-12");
  assert.equal(byName.get("agy-bl339").cardRef.softMatched, false);
  assert.equal(byName.get("agy-bl337").cardRef, null);
  assert.equal(topo.linkedCount, 5);
  assert.deepEqual([...explicitCardTerminals([wsLinked])], [`${M}/t206`]);

  const hidden = buildSwarmTopology(agents, terminals, spaces, [], [wsLinked], { hideDoneSubs: true });
  assert.ok(!hidden.roots[0].children.some((c) => c.title === "agy-bl272b-r"), "idle subs hidden");
  const scoped = buildSwarmTopology(agents, terminals, spaces, [], [wsLinked], { machineScope: "machine:local" });
  assert.equal(scoped.roots.length, 0);
});
