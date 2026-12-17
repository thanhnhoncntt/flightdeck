import net from "net";
import { appHome, readTextFile, exec, checking } from "herdr";

const BUILD_ID = Symbol("flightdeck-client");
const KEEPALIVE_STALE_MS = 22_000;
const CONNECT_TIMEOUT_MS = 4_000;
const ACT_TIMEOUT_MS = 10_000;
const INITIAL_BACKOFF_MS = 400;
const MAX_BACKOFF_MS = 10_000;

const utf8 = typeof TextDecoder === "function" ? new TextDecoder() : null;
const decode = (bytes) =>
  utf8 ? utf8.decode(bytes) : decodeURIComponent(Array.from(bytes, (b) => `%${b.toString(16).padStart(2, "0")}`).join(""));

const isIdleRead = (e) => /resource temporarily unavailable|would ?block|os error (35|11)\b/i.test(String(e?.message ?? e ?? ""));

function afterMs(cx, ms, fn) {
  const delay = Math.max(0, Math.round(ms));
  if (cx?.timer) {
    const task = cx.timer.after(delay, fn);
    return () => {
      try {
        task?.cancel?.();
      } catch {}
    };
  }
  if (typeof setTimeout === "function") {
    const id = setTimeout(fn, delay);
    return () => clearTimeout(id);
  }
  fn();
  return () => {};
}

function sleep(cx, ms, signal = null) {
  return new Promise((resolve) => {
    let done = false;
    let cancelTimer = () => {};
    const finish = () => {
      if (done) return;
      done = true;
      cancelTimer();
      if (signal && signal.wakers) signal.wakers.delete(finish);
      resolve();
    };
    if (signal) {
      if (!signal.wakers) signal.wakers = new Set();
      signal.wakers.add(finish);
    }
    cancelTimer = afterMs(cx, ms, finish);
  });
}

function wakeSleepers(signal) {
  if (!signal?.wakers?.size) return;
  for (const fn of [...signal.wakers]) {
    try {
      fn();
    } catch {}
  }
}

function withTimeout(promise, cx, ms, label, onTimeout = null) {
  if (!Number.isFinite(ms) || ms <= 0) return promise;
  return new Promise((resolve, reject) => {
    let settled = false;
    const cancel = afterMs(cx, ms, () => {
      if (settled) return;
      settled = true;
      try {
        onTimeout?.();
      } catch {}
      reject(new Error(`${label} timed out`));
    });
    Promise.resolve(promise).then(
      (v) => {
        if (settled) return;
        settled = true;
        cancel();
        resolve(v);
      },
      (e) => {
        if (settled) return;
        settled = true;
        cancel();
        reject(e);
      },
    );
  });
}

class LineReader {
  constructor(socket, cx) {
    this.socket = socket;
    this.cx = cx;
    this.buf = new Uint8Array(0);
  }

  async next(timeoutMs = 0) {
    const deadline = timeoutMs > 0 ? Date.now() + timeoutMs : 0;
    for (;;) {
      const nl = this.buf.indexOf(10);
      if (nl >= 0) {
        const line = decode(this.buf.subarray(0, nl));
        this.buf = this.buf.slice(nl + 1);
        return line;
      }
      let chunk;
      for (;;) {
        const rem = deadline > 0 ? deadline - Date.now() : 0;
        if (deadline > 0 && rem <= 0) throw new Error("hub socket read timed out");
        try {
          const readPromise = this.socket.read(65536);
          chunk =
            deadline > 0
              ? await withTimeout(readPromise, this.cx, rem, "hub socket read", () => {
                  try {
                    this.socket.close();
                  } catch {}
                })
              : await readPromise;
          break;
        } catch (e) {
          if (!isIdleRead(e)) throw e;
          const wait = deadline > 0 ? Math.min(50, Math.max(1, deadline - Date.now())) : 50;
          await sleep(this.cx, wait);
        }
      }
      if (chunk === null) return null;
      const merged = new Uint8Array(this.buf.length + chunk.length);
      merged.set(this.buf, 0);
      merged.set(chunk, this.buf.length);
      this.buf = merged;
    }
  }
}

export async function readDescriptor() {
  if (checking()) return null;
  try {
    const text = await readTextFile(`${appHome()}/flightdeck.json`);
    return text ? JSON.parse(text) : null;
  } catch {
    return null;
  }
}

export async function runCli(args) {
  if (checking()) return { code: 1, stdout: "", stderr: "checking" };
  const desc = await readDescriptor();
  const bin = desc?.bin || "flightdeck";
  return exec(bin, args);
}

async function readHubInfo(desc) {
  try {
    const text = await readTextFile(`${desc.cache}/hub.json`);
    return text ? JSON.parse(text) : null;
  } catch {
    return null;
  }
}

async function isStoppedOnPurpose(desc) {
  try {
    const text = await readTextFile(`${desc.cache}/hub.stopped`);
    return text !== null;
  } catch {
    return false;
  }
}

export async function ensureHub({ explicit = false } = {}) {
  const desc = await readDescriptor();
  if (!desc?.cache) throw new Error("flightdeck.json not found — run `flightdeck app install`");
  if (!explicit) {
    const existing = await readHubInfo(desc);
    if (existing?.port && existing?.token) return { desc, info: existing };
    if (await isStoppedOnPurpose(desc)) throw new Error("Flightdeck hub is stopped (run `flightdeck hub start`)");
  }
  const res = await exec(desc.bin || "flightdeck", ["hub", "start"]);
  if (res.code !== 0) throw new Error(res.stderr?.trim() || "Could not start flightdeck hub");
  const info = JSON.parse(res.stdout);
  return { desc, info };
}

async function connectAndPing(cx, target, desc, timeoutMs = CONNECT_TIMEOUT_MS) {
  let socket = null;
  try {
    socket = await withTimeout(
      net.connect(target.host || "127.0.0.1", target.port),
      cx,
      timeoutMs,
      "hub connect",
    );
    const lines = new LineReader(socket, cx);
    await withTimeout(
      socket.write(JSON.stringify({ op: "ping", token: target.token }) + "\n"),
      cx,
      timeoutMs,
      "hub ping write",
      () => {
        try {
          socket?.close();
        } catch {}
      },
    );
    const pong = JSON.parse((await lines.next(timeoutMs)) || "{}");
    if (pong?.ok === true) return { socket, lines, token: target.token, desc };
    try {
      socket.close();
    } catch {}
    throw new Error("Flightdeck hub did not answer ping");
  } catch (e) {
    try {
      socket?.close();
    } catch {}
    throw e;
  }
}

async function openSocket(cx, { fresh = false, explicit = false, timeoutMs = CONNECT_TIMEOUT_MS } = {}) {
  const { desc, info } = await ensureHub({ explicit: explicit || fresh });
  try {
    return await connectAndPing(cx, info, desc, timeoutMs);
  } catch (e) {
    if (fresh) throw e;
  }
  if (!explicit && (await isStoppedOnPurpose(desc))) {
    throw new Error("Flightdeck hub is stopped");
  }
  const started = await ensureHub({ explicit: true });
  return connectAndPing(cx, started.info, desc, timeoutMs);
}

export async function act(action, args = {}, cx = null, { timeoutMs = ACT_TIMEOUT_MS } = {}) {
  if (checking()) return { ok: false, error: "checking" };
  const conn = await openSocket(cx, { timeoutMs: Math.min(CONNECT_TIMEOUT_MS, timeoutMs) });
  try {
    await withTimeout(
      conn.socket.write(JSON.stringify({ op: "act", token: conn.token, action, args }) + "\n"),
      cx,
      timeoutMs,
      `hub act ${action} write`,
      () => {
        try {
          conn.socket.close();
        } catch {}
      },
    );
    const raw = await conn.lines.next(timeoutMs);
    return raw ? JSON.parse(raw) : { ok: false, error: "empty response" };
  } finally {
    try {
      conn.socket.close();
    } catch {}
  }
}

function createHub() {
  return {
    buildId: BUILD_ID,
    subs: new Set(),
    nextId: 1,
    state: "idle",
    running: false,
    ownerId: 0,
    socket: null,
    lastActivityAt: 0,
    sleepSignal: { wakers: new Set() },
  };
}

// Each Herdr hot-reload re-evaluates this module with a fresh BUILD_ID; replace any hub owned by an older build.
function getSharedHub() {
  const cur = globalThis.__flightdeckHub;
  if (cur && cur.buildId === BUILD_ID && cur.subs instanceof Set) return cur;
  if (cur) {
    cur.ownerId = 0;
    cur.running = false;
    try {
      cur.socket?.close();
    } catch {}
    cur.socket = null;
    wakeSleepers(cur.sleepSignal);
    if (cur.subs instanceof Set) {
      for (const sub of cur.subs) {
        sub.stopped = true;
        try {
          sub.wake?.();
        } catch {}
      }
      cur.subs.clear();
    }
  }
  const hub = createHub();
  globalThis.__flightdeckHub = hub;
  return hub;
}

function pushToAll(hub, event) {
  for (const sub of [...hub.subs]) {
    if (sub.stopped) {
      hub.subs.delete(sub);
      continue;
    }
    sub.push(event);
  }
}

function emitState(hub, st) {
  hub.state = st;
  pushToAll(hub, { kind: "state", value: st });
}

function emitView(hub, view, value) {
  pushToAll(hub, { kind: view, value });
}

function isHubStale(hub, now = Date.now()) {
  if (!hub.running || !hub.ownerId) return true;
  const ownerAlive = [...hub.subs].some((s) => !s.stopped && s.id === hub.ownerId);
  if (!ownerAlive) return true;
  if (hub.lastActivityAt > 0 && now - hub.lastActivityAt > KEEPALIVE_STALE_MS) return true;
  return false;
}

function handoffOwner(hub) {
  const nextOwner = [...hub.subs].find((s) => !s.stopped);
  if (nextOwner) nextOwner.push({ kind: "takeover" });
}

function startHubLoop(hub, owner, ownerCx) {
  if (owner.stopped || hub.buildId !== BUILD_ID) return;
  const prevSocket = hub.socket;
  hub.socket = null;
  if (prevSocket) {
    try {
      prevSocket.close();
    } catch {}
  }
  hub.running = true;
  hub.ownerId = owner.id;
  hub.lastActivityAt = Date.now();
  wakeSleepers(hub.sleepSignal);

  const runLoop = async (cx) => {
    let backoff = INITIAL_BACKOFF_MS;
    try {
      while (!owner.stopped && hub.buildId === BUILD_ID && hub.subs.size > 0 && hub.ownerId === owner.id) {
        hub.lastActivityAt = Date.now();
        emitState(hub, "connecting");
        let localSocket = null;
        try {
          const conn = await openSocket(cx, { timeoutMs: CONNECT_TIMEOUT_MS });
          localSocket = conn.socket;
          if (owner.stopped || hub.buildId !== BUILD_ID || hub.subs.size === 0 || hub.ownerId !== owner.id) {
            try {
              localSocket.close();
            } catch {}
            break;
          }
          hub.socket = localSocket;
          hub.lastActivityAt = Date.now();
          backoff = INITIAL_BACKOFF_MS;
          await withTimeout(
            localSocket.write(JSON.stringify({ op: "subscribe", token: conn.token }) + "\n"),
            cx,
            CONNECT_TIMEOUT_MS,
            "hub subscribe write",
            () => {
              try {
                localSocket?.close();
              } catch {}
            },
          );
          emitState(hub, "live");
          for (;;) {
            if (owner.stopped || hub.buildId !== BUILD_ID || hub.subs.size === 0 || hub.ownerId !== owner.id) break;
            const line = await conn.lines.next(KEEPALIVE_STALE_MS);
            hub.lastActivityAt = Date.now();
            if (line === null) break;
            if (!line.trim()) continue;
            const msg = JSON.parse(line);
            if (msg.view === "routines" && msg.value) {
              globalThis.__flightdeckRoutines = msg.value;
              emitView(hub, "routines", msg.value);
            } else if (msg.view === "board" && msg.value) {
              globalThis.__flightdeckBoard = msg.value;
              emitView(hub, "board", msg.value);
            }
          }
        } catch (e) {
          if (!owner.stopped && hub.buildId === BUILD_ID && hub.subs.size > 0 && hub.ownerId === owner.id) {
            emitState(hub, `error: ${e?.message ?? e}`);
          }
        } finally {
          try {
            localSocket?.close();
          } catch {}
          if (hub.socket === localSocket) hub.socket = null;
        }
        if (!owner.stopped && hub.buildId === BUILD_ID && hub.subs.size > 0 && hub.ownerId === owner.id) {
          hub.lastActivityAt = Date.now();
          await sleep(cx, backoff, hub.sleepSignal);
          backoff = Math.min(backoff * 2, MAX_BACKOFF_MS);
        }
      }
    } finally {
      if (hub.ownerId === owner.id) {
        hub.running = false;
        hub.ownerId = 0;
        handoffOwner(hub);
      }
    }
  };

  try {
    ownerCx.spawn(runLoop);
  } catch {
    if (hub.ownerId === owner.id) {
      hub.running = false;
      hub.ownerId = 0;
      owner.stopped = true;
      hub.subs.delete(owner);
      handoffOwner(hub);
    }
  }
}

export function subscribeHub(cx, { onRoutines = null, onBoard = null, onState = () => {} } = {}) {
  if (checking()) {
    onState("checking", cx);
    return { stop() {} };
  }
  const hub = getSharedHub();
  let wakeFn = null;
  const entry = {
    id: hub.nextId++,
    stopped: false,
    pending: [],
    wake() {
      if (wakeFn) {
        const fn = wakeFn;
        wakeFn = null;
        fn();
      }
    },
    push(ev) {
      if (this.stopped) return;
      this.pending.push(ev);
      this.wake();
    },
    wait() {
      return new Promise((resolve) => {
        if (this.stopped || this.pending.length > 0) {
          resolve();
          return;
        }
        wakeFn = resolve;
      });
    },
  };
  hub.subs.add(entry);

  const shouldTakeOver = isHubStale(hub);
  if (!shouldTakeOver && hub.state !== "live") {
    wakeSleepers(hub.sleepSignal);
  }

  // Each subscriber runs its own live AsyncContext loop; callbacks never reuse another view's or an expired cx.
  cx.spawn(async (subCx) => {
    try {
      if (shouldTakeOver || isHubStale(hub)) {
        startHubLoop(hub, entry, subCx);
      }
      if (!entry.stopped && hub.state !== "idle") {
        onState?.(hub.state, subCx);
      }
      if (!entry.stopped && globalThis.__flightdeckRoutines) {
        onRoutines?.(globalThis.__flightdeckRoutines, subCx);
      }
      if (!entry.stopped && globalThis.__flightdeckBoard) {
        onBoard?.(globalThis.__flightdeckBoard, subCx);
      }
      while (!entry.stopped && hub.buildId === BUILD_ID) {
        await entry.wait();
        if (entry.stopped || hub.buildId !== BUILD_ID) break;
        const batch = entry.pending.splice(0);
        for (const ev of batch) {
          if (entry.stopped || hub.buildId !== BUILD_ID) break;
          if (ev.kind === "takeover") {
            if (isHubStale(hub)) startHubLoop(hub, entry, subCx);
          } else if (ev.kind === "state") {
            onState?.(ev.value, subCx);
          } else if (ev.kind === "routines") {
            onRoutines?.(ev.value, subCx);
          } else if (ev.kind === "board") {
            onBoard?.(ev.value, subCx);
          }
        }
      }
    } catch {
      entry.stopped = true;
    } finally {
      hub.subs.delete(entry);
      if (hub.ownerId === entry.id) {
        const sock = hub.socket;
        hub.socket = null;
        hub.running = false;
        hub.ownerId = 0;
        try {
          sock?.close();
        } catch {}
        handoffOwner(hub);
      }
    }
  });

  return {
    stop() {
      entry.stopped = true;
      entry.wake();
      hub.subs.delete(entry);
      if (hub.ownerId === entry.id) {
        const sock = hub.socket;
        hub.socket = null;
        hub.running = false;
        hub.ownerId = 0;
        try {
          sock?.close();
        } catch {}
        wakeSleepers(hub.sleepSignal);
        handoffOwner(hub);
      } else if (hub.subs.size === 0) {
        const sock = hub.socket;
        hub.socket = null;
        try {
          sock?.close();
        } catch {}
        wakeSleepers(hub.sleepSignal);
      }
    },
  };
}

export function subscribeRoutines(cx, onValue, onState = () => {}) {
  return subscribeHub(cx, { onRoutines: onValue, onState });
}

export function subscribeBoard(cx, onValue, onState = () => {}) {
  return subscribeHub(cx, { onBoard: onValue, onState });
}

export async function startHubNow() {
  const res = await ensureHub({ explicit: true });
  wakeSleepers(getSharedHub().sleepSignal);
  return res;
}
