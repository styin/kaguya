import assert from "node:assert/strict";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

// Load the production selector with the existing Vite compiler dependency.
// Only the browser location constant is substituted; projection logic is unchanged.
const compiled = await build({
  entryPoints: [fileURLToPath(new URL("../src/store.ts", import.meta.url))],
  bundle: true, write: false, format: "esm", platform: "browser",
  define: { "window.location.host": '"localhost"', "process.env.NODE_ENV": '"production"' },
});
const store = await import(`data:text/javascript;base64,${Buffer.from(compiled.outputFiles[0].text).toString("base64")}`);
const incoming = (ts, event_type, data) => ({ kind: "ws_in", ts, msg: { event_type, data } });
const outgoing = (ts, msg) => ({ kind: "ws_out", ts, msg });

test("queued output stays associated with its originating generation", () => {
  const entries = store.selectTranscript([
    incoming(1, "response_started", { seq: 10, generation_id: "g1", triggered_by: [{ id: "inp_1", kind: "user_input" }] }),
    incoming(2, "response_started", { seq: 11, generation_id: "g2", triggered_by: [{ id: "inp_2", kind: "user_input" }] }),
    incoming(3, "sentence", { generation_id: "g1", text: "delayed g1" }),
    incoming(4, "emotion", { generation_id: "g2", emotion: "calm" }),
    incoming(5, "sentence", { generation_id: "unknown", text: "unrelated" }),
    incoming(6, "sentence", { text: "missing provenance" }),
    incoming(7, "emotion", { generation_id: "unknown", emotion: "unrelated" }),
    incoming(8, "response_complete", { seq: 10, generation_id: "g1", interrupted: true }),
    incoming(9, "sentence", { generation_id: "g1", text: "known late output" }),
    incoming(10, "response_complete", { seq: 11, generation_id: "g2", interrupted: false }),
  ]);
  assert.deepEqual(entries.map((entry) => entry.generation_id), ["g1", "g2"]);
  assert.deepEqual(entries[0].sentences.map((sentence) => sentence.text), ["delayed g1", "known late output"]);
  assert.equal(entries[0].interrupted, true);
  assert.equal(entries[0].outcome, "interrupted");
  assert.equal(entries[0].complete_at, 8);
  assert.equal(entries[0].emotion, undefined);
  assert.deepEqual(entries[0].triggered_by, [{ id: "inp_1", kind: "user_input" }]);
  assert.deepEqual(entries[1].sentences, []);
  assert.equal(entries[1].emotion, "calm");
  assert.equal(entries[1].outcome, "completed");
  assert.equal(entries[1].complete_at, 10);
});

test("user rows render strictly from server-echoed user_input and deduplicate by input_id", () => {
  const entries = store.selectTranscript([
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
  assert.equal(store.selectReconnectSinceSeq(events, 6), 5);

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
  const entries = store.selectTranscript(afterReconnect);
  assert.equal(entries.length, 3);
  assert.equal(entries[1].generation_id, "gen_6");
  assert.equal(entries[1].outcome, "completed");
  assert.equal(entries[1].emotion, "joy");
  assert.deepEqual(entries[1].sentences.map((s) => s.text), ["part 1 part 2"]);
  assert.equal(entries[2].outcome, "abandoned");
  assert.equal(store.selectReconnectSinceSeq(afterReconnect, 7), 7);
});
