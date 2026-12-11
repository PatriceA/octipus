// Preloaded into the Node reference by voice_call_parity.rs (NODE_OPTIONS
// --import): Node's Telnyx provider hardcodes https://api.telnyx.com/v2
// (src/voice/telephony/telnyx.ts), so its Call Control requests are sent to
// the test's fake API at OCTIPUS_TELNYX_API_BASE instead. Nothing else changes.
const TELNYX = 'https://api.telnyx.com/v2';
const base = process.env.OCTIPUS_TELNYX_API_BASE;
const original = globalThis.fetch;
if (base) {
  globalThis.fetch = (input, init) => {
    const url = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
    return url.startsWith(TELNYX) ? original(base + url.slice(TELNYX.length), init) : original(input, init);
  };
}
