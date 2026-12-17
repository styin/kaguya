import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

// Load the production selector and WS client with the existing Vite compiler dependency.
// Only the browser location constant is substituted; projection and reconnect logic are unchanged.
globalThis.window ??= { location: { host: "127.0.0.1:8080" } };
async function loadModule(relPath) {
  const compiled = await build({
    entryPoints: [fileURLToPath(new URL(relPath, import.meta.url))],
    bundle: true, write: false, format: "esm", platform: "browser",
    define: { "window.location.host": '"127.0.0.1:8080"', "process.env.NODE_ENV": '"production"' },
  });
  return import(`data:text/javascript;base64,${Buffer.from(compiled.outputFiles[0].text).toString("base64")}`);
}
const store = await loadModule("../src/store.ts");
const project = events => store.projectTranscript([], new Map(), events);
const telemetry = await loadModule("../src/telemetry.ts");

test("telemetry is bounded, scoped, deduplicated and correlated using opaque IDs", () => {
  const scope = { instance_id: "i", session_id: "s" };
  const event = telemetry.parseEvent(JSON.stringify({ ...scope, id: 1, timestamp: "now",
    source: "gateway", kind: "rag.retrieve.completed", input_id: "input", fields: {} }));
  const rows = telemetry.appendEvent([], event, 2, scope);
  assert.equal(telemetry.appendEvent(rows, event, 2, scope), rows);
  assert.equal(telemetry.appendEvent(rows, { ...event, id: 2, session_id: "other" }, 2, scope), rows);
  const next = telemetry.appendEvent(rows, { ...event, id: 2 }, 2, scope);
  assert.deepEqual(telemetry.appendEvent(next, { ...event, id: 3 }, 2, scope).map(e => e.id), [2, 3]);
  assert.equal(telemetry.matchesEntry(event, { kind: "user", input_id: "input" }), true);
  assert.equal(telemetry.matchesEntry(event, { kind: "assistant", generation_id: "g",
    triggered_by: [{ id: "input" }] }), true);
  assert.equal(telemetry.matchesEntry(event, { kind: "user", input_id: "different" }), false);
  assert.throws(() => telemetry.parseEvent('{"id":1}'));
  const sandbox = { ...event, kind: "sandbox.exec.completed", request_id: "req", input_id: undefined };
  const link = { ...sandbox, kind: "tool.request.recorded", generation_id: "gen" };
  assert.deepEqual(telemetry.relatedEvents([sandbox, event, link],
    { kind: "assistant", generation_id: "gen", triggered_by: [] }), [sandbox, link]);
});

test("metrics distinguish no samples, zero latency, and real retrieval hit rate", () => {
  const sample = { instance_id: "i", session_id: "s", total_events: 0,
    rag: { hits: 0, retrievals: 0, last_duration_ms: null },
    talker: { last_first_output_ms: 0, last_first_sentence_ms: null },
    sandbox: { executions: 0, failures: 0, timeouts: 0, cancellations: 0, last_backend: null },
    process: { samples: 0, last_total_cpu_percent: 0, last_total_rss_bytes: 0 } };
  const labels = Object.fromEntries(telemetry.metricLabels(telemetry.parseMetrics(sample)));
  assert.equal(labels["First output"], "0 ms");
  assert.equal(labels["RAG hit rate"], "—");
  sample.rag = { hits: 1, retrievals: 4, last_duration_ms: 10 };
  assert.equal(Object.fromEntries(telemetry.metricLabels(sample))["RAG hit rate"], "25.0% · 1/4");
  assert.throws(() => telemetry.parseMetrics({ ...sample, process: {} }));
});

test("control failures include HTTP 200 rejections and unconfirmed network outcomes", async t => {
  const { sendControl } = await loadModule("../src/control.ts");
  const request = t.mock.method(globalThis, "fetch", async () => Response.json({ ok: false }));
  const results = [];
  const send = () => sendControl("/api/app/start", "Start", msg => results.push(msg));
  await send();
  assert.match(results.at(-1), /rejected/);
  request.mock.mockImplementation(async () => { throw Error("offline"); });
  await send();
  assert.match(results.at(-1), /Could not confirm/);
  request.mock.mockImplementation(async () => Response.json({ ok: true }));
  await send();
  assert.equal(results.at(-1), null);
});
const { createWsClient } = await loadModule("../src/ws.ts");
const incoming = (ts, event_type, data) => ({ kind: "ws_in", ts, msg: { event_type, data } });
const outgoing = (ts, msg) => ({ kind: "ws_out", ts, msg });

test("queued output stays associated with its originating generation", () => {
  const entries = project([
    incoming(1, "response_started", { seq: 10, generation_id: "g1", triggered_by: [{ id: "inp_1", kind: "user_input" }] }),
    incoming(2, "response_started", { seq: 11, generation_id: "g2", triggered_by: [{ id: "inp_2", kind: "user_input" }] }),
    incoming(3, "sentence", { generation_id: "g1", text: "delayed g1" }),
    incoming(4, "emotion", { generation_id: "g2", emotion: "calm" }),
    incoming(5, "sentence", { generation_id: "unknown", text: "unrelated" }),
    incoming(6, "sentence", { text: "missing provenance" }),
    incoming(7, "emotion", { generation_id: "unknown", emotion: "unrelated" }),
    incoming(8, "response_complete", { seq: 10, generation_id: "g1", outcome: "interrupted" }),
    incoming(9, "sentence", { generation_id: "g1", text: "known late output" }),
    incoming(10, "response_complete", { seq: 11, generation_id: "g2", outcome: "completed" }),
    incoming(11, "response_started", { seq: 12, generation_id: "g3", triggered_by: [{ id: "inp_3", kind: "user_input" }] }),
    incoming(12, "response_complete", { seq: 12, generation_id: "g3", outcome: "failed" }),
  ]);
  assert.deepEqual(entries.map((entry) => entry.generation_id), ["g1", "g2", "g3"]);
  assert.deepEqual(entries[0].sentences.map((sentence) => sentence.text), ["delayed g1", "known late output"]);
  assert.deepEqual(entries[0].completion, { outcome: "interrupted", completed_at: 8 });
  assert.equal(store.generationDurationMs(entries[0]), 7);
  assert.equal(entries[0].emotion, undefined);
  assert.deepEqual(entries[0].triggered_by, [{ id: "inp_1", kind: "user_input" }]);
  assert.deepEqual(entries[1].sentences, []);
  assert.equal(entries[1].emotion, "calm");
  assert.deepEqual(entries[1].completion, { outcome: "completed", completed_at: 10 });
  assert.equal(store.generationDurationMs(entries[1]), 8);
  assert.deepEqual(entries[2].completion, { outcome: "failed", completed_at: 12 });
});

test("user rows render strictly from server-echoed user_input and deduplicate by input_id", () => {
  const entries = project([
    outgoing(1, { type: "text", content: "optimistic unpersisted", client_msg_id: "c1" }),
    incoming(2, "user_input", { seq: 1, input_id: "inp_1", text: "persisted typed", channel: "typed" }),
    incoming(3, "user_input", { seq: 1, input_id: "inp_1", text: "persisted typed", channel: "typed" }),
    incoming(4, "user_input", { seq: 2, input_id: "inp_2", text: "voice hello", channel: "voice" }),
  ]);
  assert.equal(entries.length, 2);
  assert.deepEqual(
    entries.map((e) => ({ input_id: e.input_id, seq: e.seq, text: e.text, channel: e.channel })),
    [
      { input_id: "inp_1", seq: 1, text: "persisted typed", channel: "typed" },
      { input_id: "inp_2", seq: 2, text: "voice hello", channel: "voice" },
    ],
  );
});

test("transcript_replay hydrates history and updates in-flight generations on reconnect without duplicating", () => {
  const events = [
    incoming(100, "user_input", { seq: 5, input_id: "inp_5", text: "hi", channel: "typed" }),
    incoming(101, "response_started", { seq: 6, generation_id: "gen_6", triggered_by: [{ id: "inp_5", kind: "user_input" }] }),
    incoming(102, "sentence", { generation_id: "gen_6", text: "part 1" }),
  ];
  assert.equal(store.selectReconnectSinceSeq(project(events), 6), 5);

  const afterReconnect = [
    ...events,
    incoming(200, "transcript_replay", {
      up_to_seq: 6,
      entries: [
        { kind: "user_input", seq: 5, input_id: "inp_5", text: "hi", channel: "typed", created_at_ms: 100 },
        {
          kind: "generation",
          seq: 6,
          generation_id: "gen_6",
          triggered_by: [{ id: "inp_5", kind: "user_input" }],
          content: "part 1 part 2",
          emotions: ["joy"],
          outcome: "completed",
          created_at_ms: 101,
          completed_at_ms: 150,
        },
        {
          kind: "generation",
          seq: 7,
          generation_id: "gen_7",
          triggered_by: [{ id: "sil_1", kind: "silence_trigger" }],
          content: null,
          emotions: [],
          outcome: "abandoned",
          created_at_ms: 160,
          completed_at_ms: 180,
        },
      ],
    }),
  ];
  const entries = project(afterReconnect);
  assert.equal(entries.length, 3);
  assert.equal(entries[1].generation_id, "gen_6");
  assert.deepEqual(entries[1].completion, { outcome: "completed", completed_at: 150 });
  assert.equal(entries[1].emotion, "joy");
  assert.deepEqual(entries[1].sentences.map((s) => s.text), ["part 1 part 2"]);
  assert.deepEqual(entries[2].completion, { outcome: "abandoned", completed_at: 180 });
  assert.equal(store.selectReconnectSinceSeq(project(afterReconnect), 7), 7);
});

test("terminal replayed generations with null completed_at_ms stay terminal with null duration", () => {
  const events = [
    incoming(300, "transcript_replay", {
      up_to_seq: 9,
      entries: [
        {
          kind: "generation",
          seq: 8,
          generation_id: "gen_abandoned",
          triggered_by: [{ id: "inp_8", kind: "user_input" }],
          content: null,
          emotions: [],
          outcome: "abandoned",
          created_at_ms: 200,
          completed_at_ms: null,
        },
        {
          kind: "generation",
          seq: 9,
          generation_id: "gen_failed",
          triggered_by: [{ id: "inp_9", kind: "user_input" }],
          content: "partial",
          emotions: [],
          outcome: "failed",
          created_at_ms: 250,
          completed_at_ms: null,
        },
      ],
    }),
  ];

  const entries = project(events);
  assert.equal(entries.length, 2);
  assert.deepEqual(entries[0].completion, { outcome: "abandoned", completed_at: null });
  assert.deepEqual(entries[1].completion, { outcome: "failed", completed_at: null });
  assert.equal(store.generationDurationMs(entries[0]), null);
  assert.equal(store.generationDurationMs(entries[1]), null);
  assert.equal(store.selectStreamingGeneration(entries), null);
  assert.equal(store.selectReconnectSinceSeq(project(events), 9), 9);
  assert.equal(store.entryKey(entries[0]), "assistant:gen_abandoned");
  assert.equal(store.entryBody(entries[1]), "partial");
});

test("response_complete reconciles missing pre-connect sentences and emotions without dropping full stream timestamps", () => {
  const fullStream = project([
    incoming(10, "response_started", { seq: 1, generation_id: "g_full", triggered_by: [{ id: "inp_1", kind: "user_input" }] }),
    incoming(15, "sentence", { generation_id: "g_full", text: "One." }),
    incoming(25, "sentence", { generation_id: "g_full", text: "Two." }),
    incoming(30, "emotion", { generation_id: "g_full", emotion: "calm" }),
    incoming(40, "response_complete", { seq: 1, generation_id: "g_full", outcome: "completed", content: "One. Two.", emotions: ["calm"] }),
  ]);
  assert.deepEqual(fullStream[0].sentences, [
    { text: "One.", ts: 15 },
    { text: "Two.", ts: 25 },
  ]);
  assert.equal(fullStream[0].emotion, "calm");

  const midConnect = project([
    incoming(100, "transcript_replay", {
      up_to_seq: 2,
      entries: [
        {
          kind: "generation",
          seq: 2,
          generation_id: "g_mid",
          triggered_by: [{ id: "inp_2", kind: "user_input" }],
          content: null,
          emotions: [],
          outcome: null,
          created_at_ms: 90,
          completed_at_ms: null,
        },
      ],
    }),
    incoming(110, "sentence", { generation_id: "g_mid", text: "Second sentence after connect." }),
    incoming(120, "response_complete", {
      seq: 2,
      generation_id: "g_mid",
      outcome: "completed",
      content: "First sentence before connect. Second sentence after connect.",
      emotions: ["joy"],
    }),
  ]);
  assert.deepEqual(midConnect[0].sentences, [
    { text: "First sentence before connect. Second sentence after connect.", ts: 120 },
  ]);
  assert.equal(midConnect[0].emotion, "joy");
});

test("reconnecting Console to a new session resets cursor to since_seq=0 and hydrates new session entries", async () => {
  class FakeWebSocket {
    static OPEN = 1;
    static instances = [];
    static sessions = [];
    static activeIndex = 0;

    constructor(url) {
      this.url = url;
      this.readyState = FakeWebSocket.OPEN;
      this.binaryType = "";
      this.onopen = null;
      this.onmessage = null;
      this.onclose = null;
      this.onerror = null;
      FakeWebSocket.instances.push(this);

      queueMicrotask(() => {
        if (!this.onmessage) return;
        this.onopen?.();
        const parsed = new URL(this.url);
        const sinceSeq = Number(parsed.searchParams.get("since_seq") ?? "0");
        const session = FakeWebSocket.sessions[FakeWebSocket.activeIndex];
        this.deliver({
          event_type: "session_init",
          data: { instance_id: session.instance_id, session_id: session.session_id },
        });
        if (!this.onmessage) return;
        const upToSeq = session.entries.reduce((m, e) => Math.max(m, e.seq), 0);
        this.deliver({
          event_type: "transcript_replay",
          data: {
            up_to_seq: upToSeq,
            entries: session.entries.filter((e) => e.seq > sinceSeq && e.seq <= upToSeq),
          },
        });
      });
    }

    deliver(msg) {
      this.onmessage?.({ data: JSON.stringify(msg) });
    }

    simulateDrop() {
      this.readyState = 3;
      this.onclose?.({ code: 1006 });
    }

    send() {}
    close() {
      this.readyState = 3;
    }
  }

  FakeWebSocket.sessions = [
    {
      instance_id: "11111111-1111-4111-8111-111111111111",
      session_id: "22222222-2222-4222-8222-222222222222",
      entries: [],
    },
    {
      instance_id: "33333333-3333-4333-8333-333333333333",
      session_id: "44444444-4444-4444-8444-444444444444",
      entries: [
        { kind: "user_input", seq: 1, input_id: "inp_b1", text: "hello B", channel: "typed", created_at_ms: 1000 },
        {
          kind: "generation",
          seq: 2,
          generation_id: "gen_b2",
          triggered_by: [{ id: "inp_b1", kind: "user_input" }],
          content: "reply B",
          emotions: ["neutral"],
          outcome: "completed",
          created_at_ms: 1010,
          completed_at_ms: 1050,
        },
      ],
    },
  ];

  const prevWs = globalThis.WebSocket;
  globalThis.WebSocket = FakeWebSocket;
  try {
    const client = createWsClient({
      onStatus: store.actions.setWsStatus,
      onMessage: (msg) => store.actions.recordWsIn(msg),
      getSinceSeq: () => {
        const cur = store.getState();
        return store.selectReconnectSinceSeq(cur.transcript, cur.lastSeq);
      },
    });

    await new Promise((r) => setTimeout(r, 20));
    FakeWebSocket.instances[0].deliver({
      event_type: "user_input",
      data: { seq: 10, input_id: "inp_a10", text: "session A", channel: "typed" },
    });
    assert.equal(store.getState().lastSeq, 10);

    FakeWebSocket.activeIndex = 1;
    FakeWebSocket.instances[0].simulateDrop();
    await new Promise((r) => setTimeout(r, 40));

    assert.equal(FakeWebSocket.instances.length, 3);
    assert.equal(FakeWebSocket.instances[1].url, "ws://127.0.0.1:8080/ws?since_seq=10");
    assert.equal(FakeWebSocket.instances[2].url, "ws://127.0.0.1:8080/ws");
    assert.equal(store.getState().transcript.length, 2);
    assert.equal(store.getState().lastSeq, 2);

    client.reconnect();
    await new Promise((r) => setTimeout(r, 20));
    assert.equal(store.getState().transcript.length, 2);
    client.close();

    // Remounting a fresh WS client against the existing singleton store (e.g. StrictMode)
    // still detects a switch back to Session A and resets the cursor to since_seq=0.
    FakeWebSocket.activeIndex = 0;
    FakeWebSocket.sessions[0].entries = [
      { kind: "user_input", seq: 1, input_id: "inp_a1", text: "back to A", channel: "typed", created_at_ms: 2000 },
    ];
    const beforeRemount = FakeWebSocket.instances.length;
    const remounted = createWsClient({
      onStatus: store.actions.setWsStatus,
      onMessage: (msg) => store.actions.recordWsIn(msg),
      getSinceSeq: () => {
        const cur = store.getState();
        return store.selectReconnectSinceSeq(cur.transcript, cur.lastSeq);
      },
    });
    await new Promise((r) => setTimeout(r, 40));
    assert.equal(FakeWebSocket.instances[beforeRemount].url, "ws://127.0.0.1:8080/ws?since_seq=2");
    assert.equal(FakeWebSocket.instances[beforeRemount + 1].url, "ws://127.0.0.1:8080/ws");
    assert.equal(store.getState().transcript.length, 1);
    assert.equal(store.getState().transcript[0].text, "back to A");
    remounted.close();
  } finally {
    globalThis.WebSocket = prevWs;
  }
});

test("ws client ignores malformed JSON without swallowing onMessage errors", () => {
  class SyncSocket {
    static OPEN = 1;
    static last = null;
    constructor(url) {
      this.url = url;
      this.readyState = SyncSocket.OPEN;
      this.onmessage = null;
      this.onclose = null;
      this.onopen = null;
      this.onerror = null;
      SyncSocket.last = this;
    }
    send() {}
    close() {
      this.readyState = 3;
    }
  }
  const prevWs = globalThis.WebSocket;
  globalThis.WebSocket = SyncSocket;
  try {
    const client = createWsClient({
      onStatus: () => {},
      onMessage: () => {
        throw new Error("store failure");
      },
      getSinceSeq: () => 0,
    });
    assert.doesNotThrow(() => {
      SyncSocket.last.onmessage({ data: "{not json" });
    });
    assert.throws(
      () => {
        SyncSocket.last.onmessage({
          data: JSON.stringify({ event_type: "sentence", data: { generation_id: "g1", text: "hi" } }),
        });
      },
      /store failure/,
    );
    client.close();
  } finally {
    globalThis.WebSocket = prevWs;
  }
});

test("diagnostic ring rollover preserves hydrated history and unfinished generation cursor", async () => {
  const { eventBufferCap } = (await loadModule("../src/config.ts")).config;
  const receive = (event_type, data) => store.actions.recordWsIn({ event_type, data });
  receive("session_init", { instance_id: "ins", session_id: "long" });
  receive("transcript_replay", { up_to_seq: 12, entries: [
    { kind: "user_input", seq: 10, input_id: "inp", text: "retained", channel: "typed", created_at_ms: 1 },
    { kind: "generation", seq: 11, generation_id: "gen", content: null, triggered_by: [],
      outcome: null, emotions: [], created_at_ms: 2, completed_at_ms: null },
  ] });
  for (let i = 0; i <= eventBufferCap; i++) receive("emotion", { generation_id: "gen", emotion: "calm" });
  const snapshot = store.getState();
  assert.equal(snapshot.events.length, eventBufferCap);
  assert.equal(snapshot.transcript[0].text, "retained");
  assert.equal(store.selectReconnectSinceSeq(snapshot.transcript, snapshot.lastSeq), 10);
  receive("response_complete", { seq: 11, generation_id: "gen", outcome: "completed", content: "done" });
  assert.equal(snapshot.transcript[1].completion, null);
  assert.equal(store.selectReconnectSinceSeq(store.getState().transcript, 12), 12);
  receive("session_init", { instance_id: "ins", session_id: "another" });
  assert.deepEqual(store.getState().transcript, []);
});
