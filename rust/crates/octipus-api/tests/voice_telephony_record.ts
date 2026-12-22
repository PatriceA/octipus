/**
 * Records `voice_telephony_fixture.json`: what Node's telephony layer
 * (src/voice/telephony) answers for carrier webhooks: signature checks,
 * parsed events and the call flow's XML replies. The Rust port
 * (routes/voice/telephony.rs) replays the same cases in its unit tests.
 *
 * Run from the repository root:
 *   TSX_TSCONFIG_PATH=tsconfig.json node_modules/.bin/tsx \
 *     --import ./scripts/md-loader.mjs rust/crates/octipus-api/tests/voice_telephony_record.ts
 */
import { createHmac, generateKeyPairSync, sign } from 'node:crypto';
import { writeFileSync } from 'node:fs';
import { handleCallEvent } from '@/voice/telephony/call-flow';
import { CallManager, type TelephonyProvider } from '@/voice/telephony/interface';
import { PlivoProvider, plivoV3Signature } from '@/voice/telephony/plivo';
import { TelnyxProvider } from '@/voice/telephony/telnyx';
import { TwilioProvider } from '@/voice/telephony/twilio';

const NOW = 1_765_000_000_000;
const URL_ = 'https://octipus.example/api/voice/webhook/twilio?x=1';
const creds = {
  twilio: { accountSid: 'AC123', authToken: 'twilio-secret' },
  plivo: { authId: 'MA123', authToken: 'plivo-secret' },
};

function make(name: string, publicKey?: string): TelephonyProvider {
  if (name === 'twilio') return new TwilioProvider({ ...creds.twilio, fromNumber: '+15550000000' });
  if (name === 'plivo') return new PlivoProvider({ ...creds.plivo, fromNumber: '+15550000000' });
  return new TelnyxProvider({ apiKey: 'KEY', connectionId: 'conn', fromNumber: '+15550000000', publicKey });
}

// ── signatures ──────────────────────────────────────────────────────────
const verify: unknown[] = [];
const twilioSig = (url: string, body: string, token = creds.twilio.authToken) => {
  const params = new URLSearchParams(body);
  let full = url;
  for (const k of [...params.keys()].sort()) full += k + params.get(k);
  return createHmac('sha1', token).update(full).digest('base64');
};
const form = 'CallSid=CA1&From=%2B4917612345&To=%2B4969000&CallStatus=ringing&Direction=inbound';
for (const [label, headers, body, url] of [
  ['valid', { 'x-twilio-signature': twilioSig(URL_, form) }, form, URL_],
  ['tampered body', { 'x-twilio-signature': twilioSig(URL_, form) }, `${form}&Extra=1`, URL_],
  ['other url', { 'x-twilio-signature': twilioSig(URL_, form) }, form, `${URL_}&y=2`],
  ['wrong token', { 'x-twilio-signature': twilioSig(URL_, form, 'nope') }, form, URL_],
  ['missing header', {}, form, URL_],
] as const) {
  const ok = make('twilio').verifyWebhook?.(headers as Record<string, string>, body, url) ?? false;
  verify.push({ provider: 'twilio', label, headers, body, url, now: NOW, ok });
}

const plivoUrl = 'https://octipus.example/api/voice/webhook/plivo';
const plivoForm = 'CallUUID=pu-1&From=4917612345&To=4969000&CallStatus=ringing&Direction=inbound&Event=StartApp';
const plivoSig = (nonce: string, url = plivoUrl, body = plivoForm) => plivoV3Signature(creds.plivo.authToken, url, new URLSearchParams(body), nonce);
for (const [label, nonce, sig, body, url] of [
  ['valid', 'n-valid-1', plivoSig('n-valid-1'), plivoForm, plivoUrl],
  ['replayed', 'n-valid-1', plivoSig('n-valid-1'), plivoForm, plivoUrl],
  ['one of several', 'n-multi-1', `bogus, ${plivoSig('n-multi-1')}`, plivoForm, plivoUrl],
  ['tampered body', 'n-tamper-1', plivoSig('n-tamper-1'), `${plivoForm}&X=1`, plivoUrl],
  ['other url', 'n-url-1', plivoSig('n-url-1'), plivoForm, `${plivoUrl}?a=1`],
  ['get params signed', 'n-get-1', plivoSig('n-get-1', `${plivoUrl}?b=2&a=1`), plivoForm, `${plivoUrl}?b=2&a=1`],
] as const) {
  const headers = { 'x-plivo-signature-v3': sig, 'x-plivo-signature-v3-nonce': nonce };
  const ok = make('plivo').verifyWebhook?.(headers, body, url, NOW) ?? false;
  verify.push({ provider: 'plivo', label, headers, body, url, now: NOW, ok });
}

const { publicKey, privateKey } = generateKeyPairSync('ed25519');
const spki = publicKey.export({ format: 'der', type: 'spki' }) as Buffer;
const rawKey = spki.subarray(spki.length - 32).toString('base64');
const telnyxBody = JSON.stringify({ data: { event_type: 'call.initiated', payload: { call_control_id: 'v3:1', direction: 'incoming', from: '+4917612345', to: '+4969000' } } });
const ts = String(Math.floor(NOW / 1000));
const tsig = (t: string, body: string) => sign(null, Buffer.from(`${t}|${body}`), privateKey).toString('base64');
for (const [label, key, t, sig, body] of [
  ['valid raw key', rawKey, ts, tsig(ts, telnyxBody), telnyxBody],
  ['valid spki key', spki.toString('base64'), ts, tsig(ts, telnyxBody), telnyxBody],
  ['stale', rawKey, String(Number(ts) - 301), tsig(String(Number(ts) - 301), telnyxBody), telnyxBody],
  ['edge of window', rawKey, String(Number(ts) - 300), tsig(String(Number(ts) - 300), telnyxBody), telnyxBody],
  ['tampered', rawKey, ts, tsig(ts, telnyxBody), telnyxBody.replace('incoming', 'outgoing')],
  ['no key', undefined, ts, tsig(ts, telnyxBody), telnyxBody],
  ['bad key', 'AAAA', ts, tsig(ts, telnyxBody), telnyxBody],
] as const) {
  const headers = { 'telnyx-signature-ed25519': sig, 'telnyx-timestamp': t };
  const ok = make('telnyx', key).verifyWebhook?.(headers, body, '', NOW) ?? false;
  verify.push({ provider: 'telnyx', label, publicKey: key ?? null, headers, body, url: '', now: NOW, ok });
}

// ── parsing ─────────────────────────────────────────────────────────────
const parse: unknown[] = [];
const twilioFields: Record<string, string>[] = [
  { CallSid: 'CA1', From: '+4917612345', To: '+4969000', CallStatus: 'ringing', Direction: 'inbound', StirVerstat: 'TN-Validation-Passed-A' },
  { CallSid: 'CA2', From: '+1', To: '+2', CallStatus: 'ringing', Direction: 'outbound-api' },
  { CallSid: 'CA3', CallStatus: 'in-progress', Direction: 'inbound', SpeechResult: '  hello there ' },
  { CallSid: 'CA4', CallStatus: 'in-progress' },
  { CallSid: 'CA5', CallStatus: 'completed', StirVerstat: 'TN-Validation-Passed-B' },
  { CallSid: 'CA6', CallStatus: 'no-answer' },
  { CallSid: 'CA7', CallStatus: 'queued' },
  { CallSid: 'CA8', CallStatus: 'canceled' },
  {},
];
const plivoFields: Record<string, string>[] = [
  { CallUUID: 'pu-1', From: '49176', To: '4969', CallStatus: 'ringing', Direction: 'inbound', StirVerification: 'Verified' },
  { CallUUID: 'pu-2', RequestUUID: 'rq-2', ALegRequestUUID: 'al-2', Direction: 'outbound', Event: 'StartApp' },
  { CallUUID: 'pu-3', Direction: 'inbound', Event: 'StartApp', STIRVerification: 'Not Verified' },
  { CallUUID: 'pu-4', Speech: ' ja bitte ' },
  { CallUUID: 'pu-5', Event: 'Hangup', CallStatus: 'busy' },
  { CallUUID: 'pu-6', Event: 'Hangup' },
  { CallUUID: 'pu-7', Event: 'Ring', Direction: 'outbound' },
  { CallUUID: 'pu-8', CallStatus: 'completed' },
];
const telnyxFields: unknown[] = [
  JSON.parse(telnyxBody),
  { data: { event_type: 'call.initiated', payload: { call_control_id: 'v3:2', direction: 'outgoing', shaken_stir_attestation: 'A', shaken_stir_validated: true } } },
  { data: { event_type: 'call.answered', payload: { call_control_id: 'v3:3' } } },
  { data: { event_type: 'call.transcription', payload: { call_control_id: 'v3:4', transcription_data: { transcript: ' hi ', is_final: true } } } },
  { data: { event_type: 'call.transcription', payload: { call_control_id: 'v3:5', transcription_data: { transcript: 'hi', is_final: false } } } },
  { data: { event_type: 'call.speak.ended', payload: { call_control_id: 'v3:6', client_state: Buffer.from('hangup').toString('base64') } } },
  { data: { event_type: 'call.playback.ended', payload: { call_control_id: 'v3:7', client_state: Buffer.from('stream').toString('base64') } } },
  { data: { event_type: 'call.speak.ended', payload: { call_control_id: 'v3:8', client_state: 'garbage!' } } },
  { data: { event_type: 'call.hangup', payload: { call_control_id: 'v3:9', hangup_cause: 'USER_BUSY' } } },
  { data: { event_type: 'call.hangup', payload: { call_control_id: 'v3:10', hangup_cause: 'normal_clearing' } } },
  { data: { event_type: 'call.hangup', payload: { call_control_id: 'v3:11', hangup_cause: 'timeout' } } },
  { data: { event_type: 'call.bridged', payload: { call_control_id: 'v3:12' } } },
  { data: 'nope' },
];
for (const [name, list] of [['twilio', twilioFields], ['plivo', plivoFields], ['telnyx', telnyxFields]] as const) {
  for (const fields of list) parse.push({ provider: name, fields, event: make(name, rawKey).parseWebhook(fields as Record<string, unknown>) });
}

// ── call flow (XML carriers) ────────────────────────────────────────────
type Step = Record<string, string>;
const flows: unknown[] = [];
const scenarios: { label: string; settings: Record<string, unknown>; publicBase: string; steps: Step[] }[] = [
  { label: 'policy disabled', settings: {}, publicBase: '', steps: [{ CallStatus: 'ringing', Direction: 'inbound', From: '+49111' }] },
  { label: 'allowlist miss', settings: { 'voice.inboundPolicy': 'allowlist', 'voice.inboundAllowFrom': ['+49222'] }, publicBase: '', steps: [{ CallStatus: 'ringing', Direction: 'inbound', From: '+49111' }] },
  {
    label: 'open, german, speech fails, hangup',
    settings: { 'voice.inboundPolicy': 'open', 'voice.language': 'de' },
    publicBase: '',
    steps: [
      { CallStatus: 'ringing', Direction: 'inbound', From: '+49111' },
      { CallStatus: 'ringing', Direction: 'inbound', From: '+49111' },
      { SpeechResult: 'Hallo', Speech: 'Hallo', CallStatus: 'in-progress' },
      { CallStatus: 'completed', Event: 'Hangup' },
    ],
  },
  {
    label: 'allowlist hit, streaming',
    settings: { 'voice.inboundPolicy': 'allowlist', 'voice.inboundAllowFrom': ['+49222'], 'voice.streaming': 'true' },
    publicBase: 'https://octipus.example/',
    steps: [{ CallStatus: 'ringing', Direction: 'inbound', From: '+49222' }],
  },
  { label: 'unknown call answered', settings: {}, publicBase: '', steps: [{ CallStatus: 'in-progress', Direction: 'outbound-api', Event: 'StartApp' }] },
  { label: 'unknown call status', settings: {}, publicBase: '', steps: [{ CallStatus: 'busy', Event: 'Hangup' }] },
];
for (const name of ['twilio', 'plivo']) {
  for (const [i, s] of scenarios.entries()) {
    const provider = make(name);
    const callManager = new CallManager();
    const callId = `${name}-flow-${i}`;
    const replies: unknown[] = [];
    const events: Record<string, string>[] = [];
    for (const step of s.steps) {
      const fields: Record<string, string> = name === 'twilio'
        ? { ...step, CallSid: callId, To: '+4969000' }
        : { ...step, CallUUID: callId, To: '+4969000', ...(step.CallStatus === 'ringing' ? {} : {}) };
      if (name === 'plivo') {
        delete fields.SpeechResult;
        if (fields.Direction === 'outbound-api') fields.Direction = 'outbound';
      } else {
        delete fields.Speech;
        delete fields.Event;
      }
      events.push(fields);
      const reply = await handleCallEvent(provider.parseWebhook(fields), {
        provider,
        callManager,
        callbackUrl: `https://octipus.example/api/voice/webhook/${name}`,
        publicBase: s.publicBase,
        settings: { get: async (k: string) => s.settings[k] ?? null },
        reply: async () => { throw new Error('no reply engine'); },
        line: async (text: string) => ({ text }),
        mintStreamToken: () => 'TOKEN',
        assistantUser: async () => null,
      });
      replies.push(reply);
    }
    flows.push({ provider: name, label: s.label, settings: s.settings, publicBase: s.publicBase, steps: events, replies });
  }
}

// The logger writes to stdout, so the fixture goes to a file.
writeFileSync(new URL('./voice_telephony_fixture.json', import.meta.url), `${JSON.stringify({ verify, parse, flows }, null, 2)}\n`);
