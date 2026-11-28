import { useState } from "react";
import { useStore } from "../../store";
import type { IngressMessage } from "../../types";

function makeClientMsgId(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  return `msg-${Date.now()}-${Math.random().toString(36).slice(2, 10)}`;
}

export function PromptBar({ onSend }: { onSend: (msg: IngressMessage) => void }) {
  const wsStatus = useStore((s) => s.wsStatus);
  const [text, setText] = useState("");
  const trimmed = text.trim();
  const canSend = wsStatus === "connected" && trimmed.length > 0;

  function submit() {
    if (!canSend) return;
    onSend({ type: "text", content: trimmed, client_msg_id: makeClientMsgId() });
    setText("");
  }

  return (
    <div className="promptbar">
      <span className="prompt-prefix">›</span>
      <input
        className="prompt-input"
        value={text}
        onChange={(e) => setText(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === "Enter" && !e.shiftKey) {
            e.preventDefault();
            submit();
          }
        }}
        placeholder={
          wsStatus === "connected"
            ? "Send a text prompt to Kaguya…"
            : "Disconnected — waiting for Gateway WebSocket…"
        }
      />
      <span className="prompt-hint">⏎ send</span>
      <button
        type="button"
        className="prompt-send"
        disabled={!canSend}
        onClick={submit}
      >
        Send
      </button>
    </div>
  );
}
