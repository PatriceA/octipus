// Preloaded into the Node reference by voice_live_parity.rs (NODE_OPTIONS
// --import): Node's OpenAI and Mistral speech engines hardcode
// https://api.openai.com and https://api.mistral.ai (src/voice/stt.ts,
// src/voice/tts.ts), so their requests and realtime sockets go to the test's
// fake at OCTIPUS_OPENAI_API_BASE / OCTIPUS_MISTRAL_API_BASE instead.
// Nothing else changes.
const hosts = [
  ['api.openai.com', process.env.OCTIPUS_OPENAI_API_BASE],
  ['api.mistral.ai', process.env.OCTIPUS_MISTRAL_API_BASE],
].filter(([, base]) => base);

function rewrite(url) {
  for (const [host, base] of hosts) {
    for (const scheme of ['https://', 'wss://']) {
      const from = scheme + host;
      if (url.startsWith(from)) {
        const to = scheme === 'wss://' ? base.replace(/^http/, 'ws') : base;
        return to + url.slice(from.length);
      }
    }
  }
  return url;
}

if (hosts.length) {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = (input, init) => {
    const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
    const target = rewrite(url);
    return target === url ? originalFetch(input, init) : originalFetch(target, init);
  };
  const OriginalWebSocket = globalThis.WebSocket;
  globalThis.WebSocket = class extends OriginalWebSocket {
    constructor(url, init) {
      super(rewrite(String(url)), init);
    }
  };
}
