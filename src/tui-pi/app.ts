import { readAttachment, readClipboardImage } from './attachments';
import { lacksLocalModel } from '@/shared/attachment-sensitivity';
import type { ChatAttachment } from '@/shared/chat-attachments';
import type { ModulesResponse } from '@/shared/modules';
import type { ProtectionLevel } from '@/shared/protection';
import { fileSize } from '@/shared/user-attachments';
import { handleTerminalCommand } from '@/tui-pi/terminal-actions';
import { ChatFooter, renderChatFrame } from './components/chat-frame';
import { createTranscriptView, type TranscriptScroll } from './components/transcript-view';
import { defaultExportName, exitSummary, transcriptMarkdown, transcriptPlainText } from './transcript-export';
import type { ClipboardResult } from '@/tui-kit';
import type { MouseMode } from './settings';
import { writeFileSync } from 'node:fs';
import { resolve as resolvePath } from 'node:path';
import { DecisionQueue } from '@/tui-pi/decision-queue';
import { QueuedMessages } from './components/queued-messages';
import { FuzzyList } from '@/tui-kit/fuzzy-list';
import type { TranscriptSearch } from '@/tui-kit/transcript-search';
import type { Attention } from './attention';
import { getFuzzyListTheme, getPalette, paletteForBackground, type PaletteName, setPalette, THEME_SETTINGS, type ThemeSetting } from './theme/defaults';
import { DEFAULT_SETTINGS_PATH, FOLLOW_UPS, type FollowUp, readFollowUpSetting, writeSetting } from './settings';
import { SteerReceipts } from '../shared/steer-receipts';
import type { QueuedChatMessage } from '@/shared/gateway-protocol';
import { configureLinks } from './links';
import { hyperlinksEnabled } from '@/tui-kit/hyperlinks';
import { findMessages, type Match, matchItems, matchPreview } from './message-search';
import { isHistoryRow, OlderTurns, toChatMessage } from './older-turns';
import { MentionSource } from './mentions';
import { isModelList, modelCommand, modelItems, type ModelPick, sensitivityItems, sensitivityPreview } from './pickers';
import { isSessionRow, parseSkillList, SKILL_MODES, type SessionRow, sessionItems, sessionPreview, skillCommand, skillItems, type SkillRow } from './pickers';
/**
 * OctipusTuiApp.
 *
 * Composes the chat surface: a scrolling transcript, and below it the
 * activity row, subagents, pi Editor as composer and the status rows, pinned
 * (docs/plans/tui-modernization.md §6). On the alternate screen the
 * transcript is a scroll view and the rest a sticky footer; inline, one
 * full-height frame. Overlays for permission prompts and the command palette
 * (Ctrl+P). Submit handler routes the TUI-local commands (see
 * `source: 'tui'` in slash-commands.ts) and forwards everything else to the
 * gateway adapter.
 *
 * State that belongs to multiple components (cumulative tokens,
 * session list, pending overlays) lives in plain fields here.
 */
import { ChatSessionPresenter, type TurnContext } from './chat-session-presenter';
import { randomUUID } from 'node:crypto';
import { Container, getKeybindings, isViewportTUI, matchesKey, type OverlayHandle, Spacer, type TUI, VStack } from '@/tui-kit';
import { loginWithPassword } from '@/client/cli-login';
import { clearCliSession, readCliSession } from '@/client/cli-session';
import { formatChangesMessage } from './changes-render';
import { ActivityLine } from './components/activity-line';
import { Composer } from './components/composer';
import { SubagentPanel } from './components/subagent-panel';
import { MessagesPane } from './components/messages-pane';
import { StatusBar } from './components/status-bar';
import { ConversationFolder, type Refusal } from './conversation-folder';
import { GatewayAdapter, type AgentSessionEvent } from './gateway-adapter';
import { createOverlayController, type OverlayController } from './overlays/registry';
import { OCTIPUS_APP_KEYBINDINGS } from './keybindings';
import { findSlashCommand, OCTIPUS_SLASH_COMMANDS } from './slash-commands';
import { questionToRetry, storedItems, storedMessages, storedPreview, type StoredMessage } from './stored-messages';
import type { VoiceService } from './voice';
import { inlineUiFallbackText } from '@/shared/inline-ui/fence';

export interface OctipusTuiAppOptions {
  gatewayUrl?: string;
  projectPath?: string;
  /** Resume this session: its transcript is replayed once the gateway connects. */
  sessionId?: string;
  /** Process exit hook (tests swap it out). */
  exit?: (code: number) => void;
  /**
   * Optional shutdown hook. When set, /exit and /quit call this BEFORE
   * exiting the process so the runtime can restore the terminal, print
   * `farewell` (the last exchange and the resume command) to the normal
   * buffer, and drain stdin.
   */
  onShutdown?: (farewell?: string) => Promise<void>;
  /** The clipboard chain (`runtime.copy`); `/copy` falls back to the same chain bound to `tui.terminal`. */
  copy?: (text: string) => Promise<ClipboardResult>;
  /** Show the transcript in the terminal's own scrollback (`runtime.dumpToScrollback`). */
  dumpToScrollback?: (text: string) => Promise<void>;
  /** The mouse mode the runtime set up; it decides the welcome hint and whether Up/Down scroll. */
  mouse?: MouseMode;
  /** The alternate screen's transcript search (`runtime.search`), for `/search`. */
  search?: TranscriptSearch;
  /** Focus, notifications and the window title (`runtime.attention`). */
  attention?: Attention;
  /** `theme` from `~/.octipus/tui.json`; `auto` asks the terminal for its background. */
  theme?: ThemeSetting;
  /** Where `/theme` saves the choice (tests point it elsewhere). */
  settingsPath?: string;
  /** What Enter does while a turn runs; read from the settings file when absent. */
  followUp?: FollowUp;
}

const THEME_DESCRIPTIONS: Record<ThemeSetting, string> = {
  auto: 'Dark or light, from the terminal\'s background',
  dark: 'Light text on a dark background',
  light: 'Dark text on a light background',
  'high-contrast': 'White on black, the strongest colours',
};

/** Input history kept for Ctrl+R: the newest first, no repeats. */
const HISTORY_MAX = 500;

/**
 * What the server answers a `chat.queue.*` frame with when it keeps no queue
 * (no followup store; `chat_queue` in the agent service). A failed read is
 * `missing` too, with another reason, and keeps the queue.
 */
const NO_KEPT_QUEUE = 'Queued messages are not kept on this server.';

/** A message this client sent to wait in the server's queue (S7c). */
interface KeptEntry {
  text: string;
  /** Its place among the messages sent (`ConversationFolder.track`): a refusal takes back only what was sent after it. */
  order: number;
  /** The kept row's id, once the server named it (`chat.delivery`, `chat.queue.updated`). */
  followupId?: string;
  /** A queue update showed it. */
  listed?: boolean;
  /** Taken back before the server named its row: `edit` holds and cancels it then, `stop` cancels it. */
  takeBack?: 'edit' | 'stop';
  /** The server keeps no rows (no followup store): it runs after the turn, but cannot be edited or steered. */
  unmanaged?: boolean;
  /** Sent just before the connection dropped, with no answer: the list after the reconnect says whether it arrived. */
  unsure?: boolean;
  /** Unsure, and the list could not be read: shown, but it holds nothing back, as it may never have arrived. */
  unconfirmed?: boolean;
}

function newSessionId(): string {
  return randomUUID();
}

/** Keybindings the chat shell actually handles (the rest of `app.*` belongs to the editor). */
const CHAT_HOTKEYS = ['app.palette.open', 'app.help.open', 'app.subagents.toggle', 'app.subagents.scrollUp', 'app.subagents.scrollDown', 'app.voice.talk', 'app.transcript.dump', 'app.queue.edit', 'app.tools.toggle', 'app.history.search', 'app.copy.code', 'app.quit'] as const;

/** `level`: its sensitivity; null when protection levels were off, absent while nobody was asked. */
type PendingFile = { marker: string; attachment: ChatAttachment; level?: ProtectionLevel | null };
interface SentMessage { text: string; files: PendingFile[] }
/** How long after the root agent finished the turn waits for its answer before it ends anyway. */
const ANSWER_GRACE_MS = 5000;

/** What `trackTurn` decided: the presenter's part, and how the turn ended if it did. */
interface TurnVerdict extends TurnContext { end?: 'reply' | 'error' | 'stopped' }

/** Turn ids of turns this client gave up on, kept to recognise their late answers. */
const ENDED_TURNS_KEPT = 32;

/** Two Escapes within this long, with no turn running, clear the draft. */
const DOUBLE_ESCAPE_MS = 1500;

/**
 * The turn this client is waiting on: from the message it sent (or the root
 * agent starting, for a turn another tab began) to its reply, an error or
 * the root agent stopping. `rootAgentId` is what Esc stops.
 */
interface RunningTurn {
  rootAgentId: string | null;
  stopping: boolean;
  /**
   * The id this client's `chat.send` carried, echoed on what ends it; null
   * for a turn another tab or the server started (any reply of the session
   * ends that one).
   */
  turnId: string | null;
  /** Esc came before anything of the turn had started on the server: stop the root as soon as it does. */
  stopWhenRootStarts?: boolean;
}

/** A message sent in place of `question`; the transcript changes when the server says it took it (`chat.rewound`). */
interface Replacement { question: StoredMessage; text: string; turnId: string; retry: boolean }

export class OctipusTuiApp {
  readonly tui: TUI;
  private readonly session: ChatSessionPresenter;
  readonly adapter: GatewayAdapter;
  private readonly status = new StatusBar();
  private readonly messages = new MessagesPane();
  private readonly activity: ActivityLine;
  private readonly composer: Composer;
  private readonly subagents = new SubagentPanel();
  /** Older turns of the session, paged in from the server as the reader scrolls up. */
  private readonly older: OlderTurns;
  private lastStatus: string | null = null;
  private readonly overlays: OverlayController;
  /** Mutable: `/resume` re-points every later command and chat at another session. */
  private sessionId: string;
  private sessionList: SessionRow[] = [];
  /** Session to fall back to if the gateway refuses the one `/resume` switched to. */
  private sessionBeforeResume: string | null = null;
  /** The message a search opened this session at: shown once its transcript is replayed. */
  private opensAt: string | null = null;
  /** Replay the resumed session's transcript on the first connect. */
  private resumePending: boolean;
  private readonly exit: (code: number) => void;
  /** Gateway WS URL — also used to derive the HTTP base for status lookups. */
  private readonly gatewayUrl?: string;
  /** The folder this terminal works in: paths, links and the title. */
  private projectPath?: string;
  /** Which folder the server is told, and when. */
  private readonly folder: ConversationFolder<SentMessage>;
  private readonly decisions: DecisionQueue;
  private paletteHandle: OverlayHandle | null = null;
  private loginHandle: OverlayHandle | null = null;
  /** The login prompt opens by itself once per run; after that, /login. */
  private loginPrompted = false;
  private exiting = false;
  private readonly onShutdown?: (farewell?: string) => Promise<void>;
  private readonly copy?: (text: string) => Promise<ClipboardResult>;
  private readonly dumpToScrollback?: (text: string) => Promise<void>;
  private readonly mouse: MouseMode;
  /** The transcript's scroll view on the alternate screen; null inline, where the pane scrolls itself. */
  private readonly transcript: TranscriptScroll | null = null;
  /** A message was sent or a session resumed: the session exists on the server and can be resumed. */
  private sessionUsed = false;
  /** Lazily-built local voice (push-to-talk). Null until first talk-key press. */
  private voice: VoiceService | null = null;
  private voiceInit: Promise<VoiceService | null> | null = null;
  /** Speak the next assistant reply — armed by a voice turn so typed turns stay silent. */
  private speakNextReply = false;
  /** Guards the async windows of toggleTalk (init / transcription) against re-entrant key presses. */
  private talkBusy = false;
  private pendingFiles: PendingFile[] = [];
  /** Messages typed while a turn runs; the first goes out when it ends. */
  private readonly queue = new QueuedMessages<PendingFile[]>(() => getKeybindings().getKeys('app.queue.edit').map(String).join(' / ') || 'Alt+E');
  private turn: RunningTurn | null = null;
  /** Turns of this client that ended before their answer came (stopped, disconnected): that answer is stale. */
  private readonly endedTurnIds: string[] = [];
  /** Ends the turn when its root finished but no answer came (`awaitAnswer`). */
  private answerTimer: ReturnType<typeof setTimeout> | null = null;
  /** When the last Escape was pressed, for the double Escape that clears the draft. */
  private lastEscape = 0;
  /** What was submitted from the composer, newest first (Ctrl+R). */
  private inputHistory: string[] = [];
  /** The picker open now (history, sessions, models, skills), if any. */
  private pickerHandle: OverlayHandle | null = null;
  /** The picker waiting for the gateway's list, if one is. */
  private loading: { command: 'sessions'; list: FuzzyList<SessionRow> } | { command: 'skills'; list: FuzzyList<SkillRow> } | { command: 'model'; list: FuzzyList<ModelPick> } | null = null;
  /** Lists a picker asked for and was closed before they came: their late results are dropped, not shown in the transcript. */
  private readonly cancelledLists: Array<'sessions' | 'skills' | 'model'> = [];
  private readonly search?: TranscriptSearch;
  private readonly attention?: Attention;
  private themeSetting: ThemeSetting;
  /** What Enter does while a turn runs (`/followup`, tui.json); Alt+Enter does the other (S7b). */
  private followUp: FollowUp = 'steer';
  /** Set while Alt+Enter submits: the follow-up for that one message. */
  private followUpOverride: FollowUp | null = null;
  /** This client's steers of the running turn, by `turnId`: their text, and whether the server took them. */
  private readonly steers = new Map<string, { text: string; delivered: boolean }>();
  private steerReceipts = new SteerReceipts();
  /** Messages this client sent to wait in the server's queue (S7c), by `turnId`. */
  private readonly kept = new Map<string, KeptEntry>();
  /** The server's kept messages of this user in this session (`chat.queue.updated`), in order. */
  private serverQueue: QueuedChatMessage[] = [];
  /** Queued turns not run yet, by `turnId`: their text, for when their turn starts. */
  private readonly queuedTurns = new Map<string, string>();
  /**
   * Kept messages this client took back (Esc, edit), by `turnId`, with their
   * text: their `chat.error` says nothing, and if one still starts (the
   * server had claimed it) its turn is taken as this client's all the same.
   */
  private readonly dropped = new Map<string, string>();
  /** `chat.queue.promote` asked, by kept row id. */
  private readonly promoting = new Map<string, { turnId: string; text: string }>();
  /** An edit holds the row first (`chat.queue.edit` hold), by kept row id; the answer decides. */
  private readonly holding = new Map<string, { turnId?: string; text: string }>();
  /** Cancels sent by a stop: their answers say nothing. */
  private readonly stopCancels = new Set<string>();
  /** A queued turn that started while this client's turn still waited for its answer: taken once that one ends. */
  private deferredTurn: string | null = null;
  /** The root agent of the deferred turn, if it started before the turn here ended (`agent.start` has no turn id). */
  private deferredRoot: string | null = null;
  /** Esc came while a queued turn was deferred: it is stopped too. */
  private deferredStop = false;
  /** Whether the server keeps queued messages: a queued delivery with a row id says yes, one without says no. */
  private serverKeepsQueue: boolean | null = null;
  /** A `chat.queue.list` of this client is unanswered. */
  private listing = false;
  /**
   * What came back after refusals, as it stands at the top of the composer:
   * each message with its place among those sent, in that order.
   */
  private returned: Array<{ order: number; text: string }> = [];
  private readonly settingsPath: string;
  private attachBusy = false;
  /** A message with files waits for their sensitivity. */
  private askingSensitivity = false;
  private attachCounter = 0;
  /** The earlier message the composer changes (`/edit`). */
  private editing: StoredMessage | null = null;
  /** Sent in place of an earlier message, not yet taken or refused by the server. */
  private replacement: Replacement | null = null;
  /** A turn that took the place of a message, and whose stored history is to be shown: another client's, or further back than what is here. */
  private replayAfter: string | null = null;

  constructor(tui: TUI, options: OctipusTuiAppOptions) {
    this.tui = tui;
    this.sessionId = options.sessionId ?? newSessionId();
    this.resumePending = options.sessionId !== undefined;
    this.exit = options.exit ?? ((code) => process.exit(code));
    // Scope incoming gateway events to this TUI's own session so we don't
    // surface swarm/agent activity from concurrent web-chat or other-TUI
    // sessions that share the WS connection.
    this.adapter = new GatewayAdapter({
      url: options.gatewayUrl,
      getSessionId: () => this.sessionId,
    });
    this.gatewayUrl = options.gatewayUrl;
    this.projectPath = options.projectPath;
    this.folder = new ConversationFolder(options.projectPath, 'choose another one first with /project <path>');
    if (options.sessionId) this.folder.resume(options.sessionId);
    this.onShutdown = options.onShutdown;
    this.copy = options.copy;
    this.dumpToScrollback = options.dumpToScrollback;
    this.mouse = options.mouse ?? 'app';
    this.search = options.search;
    this.attention = options.attention;
    this.themeSetting = options.theme ?? 'auto';
    this.settingsPath = options.settingsPath ?? DEFAULT_SETTINGS_PATH;
    if (options.followUp) this.followUp = options.followUp;
    else try { this.followUp = readFollowUpSetting(this.settingsPath); } catch { /* an unreadable file keeps the default */ }
    if (this.themeSetting !== 'auto') setPalette(this.themeSetting);
    this.sessionUsed = options.sessionId !== undefined;
    const mentions = new MentionSource(path => this.adapter.getJson(path), () => this.sessionId, text => this.pushMessage('system', `Error: ${text}`),
      () => `${this.adapter.getWorkspace() ?? ''}\u0000${this.adapter.getIdentity()?.userId ?? ''}`);
    this.composer = new Composer(tui, { basePath: options.projectPath ?? process.cwd(), mentions: () => mentions.list() });
    this.activity = new ActivityLine(tui);
    this.overlays = createOverlayController(tui);
    this.decisions = new DecisionQueue(this.overlays, this.adapter, text => this.pushMessage('system', text), () => { if (!tui.hasOverlay?.()) tui.setFocus(this.composer); });
    this.decisions.onChange = () => {
      this.showState();
      if (this.decisions.size) this.attention?.notify('A decision is waiting for you');
    };
    this.older = new OlderTurns(this.messages, path => this.adapter.getJson(path), () => this.sessionId, () => tui.requestRender());
    this.session = new ChatSessionPresenter(tui, this.adapter, this.messages, this.status, this.activity, this.subagents, (role, text) => this.pushMessage(role, text));

    this.showFolder();
    configureLinks({ enabled: hyperlinksEnabled(), cwd: this.projectPath ?? process.cwd() });

    // Layout: transcript, then activity, subagents, composer, status bar LAST.
    // The bar carries counters that have to stay readable — at the top it
    // scrolled off with the first screenful of output, which is exactly when
    // the numbers start being interesting.
    const parts = { messages: this.messages, composer: this.composer, status: this.status, activity: this.activity, subagents: this.subagents, sticky: this.queue };
    this.queue.onEdit = index => this.editQueued(index);
    this.queue.onExpire = () => this.tui.requestRender();
    const rows = () => tui.terminal?.rows ?? 30;
    if (isViewportTUI(tui)) {
      // Alternate screen: every row is positioned absolutely, so a bad row damages only itself.
      this.transcript = createTranscriptView(this.messages);
      this.transcript.requestContent = () => tui.requestRender();
      // The search reads the rendered rows: while it is open, render every message in memory.
      this.transcript.document.showAll = () => this.search?.isOpen() ?? false;
      tui.setLayoutRoot(new VStack([
        { component: this.transcript, basis: 0, grow: 1, minSize: 0 },
        { component: new ChatFooter(parts, rows), basis: 'auto', shrink: 0 },
      ]));
    } else {
      const root = new class extends Container {
        override render(width: number): string[] {
          return renderChatFrame(width, rows(), parts);
        }
      }();
      root.addChild(this.messages);
      root.addChild(new Spacer(1));
      root.addChild(this.activity);
      root.addChild(this.subagents);
      root.addChild(this.composer);
      root.addChild(this.status);
      tui.addChild(root);
    }
    tui.setFocus(this.composer);

    this.composer.onSubmit = (text) => this.handleSubmit(text);

    // Global hotkeys — resolved through the shared KeybindingsManager
    // installed by `createRuntime`. Users override via ~/.octipus/keybindings.json.
    tui.addInputListener((data) => {
      const kb = getKeybindings();
      if (this.tui.hasOverlay?.()) return undefined;
      if (kb.matches(data, 'app.palette.open')) { this.openCommandPalette(); return { consume: true }; }
      if (kb.matches(data, 'app.help.open')) { this.pushMessage('system', this.hotkeysText()); return { consume: true }; }
      if (kb.matches(data, 'app.quit')) { this.quit(); return { consume: true }; }
      if (kb.matches(data, 'app.image.attach')) { void this.attachFile(); return { consume: true }; }
      if (kb.matches(data, 'app.voice.talk')) { void this.toggleTalk(); return { consume: true }; }
      if (kb.matches(data, 'app.subagents.scrollUp')) { if (this.subagents.scroll(-1)) { this.tui.requestRender(); return { consume: true }; } }
      if (kb.matches(data, 'app.subagents.scrollDown')) { if (this.subagents.scroll(1)) { this.tui.requestRender(); return { consume: true }; } }
      if (kb.matches(data, 'app.subagents.toggle')) {
        this.subagents.toggle();
        this.tui.requestRender();
        return { consume: true };
      }
      if (kb.matches(data, 'app.transcript.dump')) { void this.dumpTranscript(); return { consume: true }; }
      if (kb.matches(data, 'app.queue.edit') && this.queue.total) { this.editQueued(); return { consume: true }; }
      if (kb.matches(data, 'app.history.search')) { this.openHistoryPicker(); return { consume: true }; }
      if (kb.matches(data, 'app.copy.code')) { handleTerminalCommand('/copy code', this.tui, this.messages, text => this.pushMessage('system', text), this.copy); return { consume: true }; }
      if (kb.matches(data, 'app.tools.toggle')) {
        this.messages.setDetail(!this.messages.getDetail());
        this.tui.requestRender();
        return { consume: true };
      }
      if (this.turn && kb.matches(data, 'app.followup.other') && !this.composer.isShowingAutocomplete()) { this.submitOtherFollowUp(); return { consume: true }; }
      if (this.turn && kb.matches(data, 'app.queue.steer') && this.queue.total) { this.steerFirstQueued(); return { consume: true }; }
      if (matchesKey(data, 'escape') && !this.composer.isShowingAutocomplete()) return this.escape();
      if (this.transcript) return this.transcriptKey(this.transcript, data);
      if (this.messages.handleScrollInput(data)) {
        this.tui.requestRender();
        return { consume: true };
      }
      return undefined;
    });

    this.status.setUser(readCliSession()?.username ?? null);
    this.status.setHint('/ commands');
    this.welcome();
    this.showState();
    this.adapter.on((event) => this.handleEvent(event));
  }

  async start(): Promise<void> {
    this.tui.start();
    if (this.themeSetting === 'auto') this.detectTheme();
    await this.adapter.connect();
  }

  /**
   * `auto`: ask the terminal for its background (OSC 11) and take the light
   * palette on a light one. A terminal that does not answer keeps dark; one
   * that answers late (over SSH) still switches.
   */
  private detectTheme(): void {
    const apply = (colors: { background?: { r: number; g: number; b: number } }) => {
      if (this.themeSetting === 'auto' && colors.background) this.applyPalette(paletteForBackground(colors.background));
    };
    this.tui.queryTerminalColors({ timeoutMs: 400, onLateReply: apply }).then(apply, (error: unknown) => {
      this.pushMessage('system', `Could not ask the terminal for its colours: ${error instanceof Error ? error.message : String(error)}. Keeping the ${getPalette().name} theme; /theme sets one.`);
    });
  }

  private applyPalette(name: PaletteName): void {
    if (getPalette().name === name) return;
    setPalette(name);
    this.tui.invalidate();
    this.tui.requestRender(true);
  }

  /** `/theme [auto|dark|light|high-contrast]`: switch now and save it in tui.json; alone, a picker. */
  private setTheme(value: string): void {
    if (!value) {
      this.openPicker<ThemeSetting>('Theme', THEME_SETTINGS.map(theme => ({ value: theme, label: theme === this.themeSetting ? `${theme}  (current)` : theme, description: THEME_DESCRIPTIONS[theme] })), theme => this.setTheme(theme));
      return;
    }
    if (!(THEME_SETTINGS as readonly string[]).includes(value)) {
      this.pushMessage('system', `Error: unknown theme "${value}": one of ${THEME_SETTINGS.join(', ')}.`);
      return;
    }
    const theme = value as ThemeSetting;
    this.themeSetting = theme;
    if (theme === 'auto') this.detectTheme();
    else this.applyPalette(theme);
    try {
      writeSetting('theme', theme, this.settingsPath);
    } catch (error) {
      this.pushMessage('system', `Error: theme ${theme} is on for now but was not saved: ${error instanceof Error ? error.message : String(error)}`);
      return;
    }
    this.pushMessage('system', `Theme: ${theme}${theme === 'auto' ? ` (${getPalette().name} for now)` : ''}. Saved in ${this.settingsPath}.`);
  }

  /**
   * Escape with no overlay open: stop the running turn; with no turn running,
   * a second Escape within `DOUBLE_ESCAPE_MS` clears the draft (the first one
   * says so), so one stray key never loses what was typed.
   */
  private escape(): { consume: true } | undefined {
    const now = Date.now();
    const again = now - this.lastEscape < DOUBLE_ESCAPE_MS;
    this.lastEscape = now;
    if (this.turn) { this.interrupt(); return { consume: true }; }
    if (!this.composer.getText()) {
      if (!this.editing) return undefined;
      this.setEditing(null);
      this.tui.requestRender();
      return { consume: true };
    }
    if (again) {
      this.composer.setText('');
      this.setEditing(null);
      this.pendingFiles = [];
      this.lastEscape = 0;
      this.queue.setHint(null);
    } else {
      this.queue.setHint(this.editing ? 'Esc again to leave the message as it was' : 'Esc again to clear the draft', DOUBLE_ESCAPE_MS);
    }
    this.tui.requestRender();
    return { consume: true };
  }

  /**
   * Stop the running turn: `agent.stop` for its root agent, which also drops
   * the turns the server queued behind it; `session.stop` for this session
   * when the root is not known yet — never `/abort`, which stops the user's
   * agents in every session. Messages queued here come back to the composer
   * instead of starting a new turn.
   */
  private interrupt(): void {
    const turn = this.turn;
    if (!turn) return;
    if (turn.stopping) { this.queue.setHint('Already stopping the turn…'); this.tui.requestRender(); return; }
    const sent = turn.rootAgentId ? this.adapter.stopAgent(turn.rootAgentId) : this.adapter.stopSession(this.sessionId);
    if (!sent) {
      this.pushMessage('system', 'Error: Not connected: the turn could not be stopped. The server may still be running it; press Esc again once connected.');
      return;
    }
    turn.stopping = true;
    // A queued turn that started while this one waited for its answer is stopped too.
    if (this.deferredTurn) {
      this.deferredStop = true;
      if (this.deferredRoot) this.adapter.stopAgent(this.deferredRoot);
    }
    this.pushMessage('system', 'Stopping the turn (Esc)…');
    // Steers the agent has not read yet come back too, ahead of the queue.
    const unread = [...this.steers.values()].map(steer => steer.text);
    // They are back already: a late refusal does not bring them a second time.
    for (const turnId of this.steers.keys()) this.folder.drop(turnId);
    this.forgetSteers();
    if (unread.length) this.pushMessage('system', `Not read before the stop, back in the composer:\n${unread.map(text => `> ${text.replace(/\n/g, '\n> ')}`).join('\n')}`);
    // The stop drops the messages the server kept for this session too.
    const kept = [
      ...this.keptRows().filter(row => !row.interrupted).map(row => row.text),
      ...[...this.holding.values()].map(held => held.text),
      ...[...this.kept.values()].filter(entry => entry.takeBack === 'edit').map(entry => entry.text),
    ];
    this.dropKept();
    this.queueToComposer([...unread, ...kept]);
    this.tui.requestRender();
  }

  /** Nothing queued goes out by itself any more: it is the user's to send again. */
  private queueToComposer(ahead: readonly string[] = []): void {
    const queued = this.queue.drain();
    const n = ahead.length + queued.length;
    if (!n) return;
    const draft = this.composer.getText();
    this.composer.setText([...ahead, ...queued.map(item => item.text), ...(draft ? [draft] : [])].join('\n'));
    for (const item of queued) this.pendingFiles.push(...item.extra);
    this.queue.setHint(`${n} message${n === 1 ? ' is' : 's are'} back in the composer`, 3000);
  }

  /** Take a queued message (the newest by default) back into the composer, ahead of what is typed there. */
  private editQueued(index = this.queue.total - 1): void {
    const rows = this.keptRows();
    if (index < rows.length) { this.editKept(rows[index]); return; }
    const item = this.queue.take(index - rows.length);
    if (!item) return;
    const draft = this.composer.getText();
    this.composer.setText(draft ? `${item.text}\n${draft}` : item.text);
    this.pendingFiles.push(...item.extra);
    this.queue.setHint('Edit and send it again, or clear it with Esc Esc', 3000);
    this.tui.setFocus(this.composer);
    this.tui.requestRender();
  }

  /** Alt+Enter while a turn runs: send the draft with the other follow-up. */
  private submitOtherFollowUp(): void {
    const raw = this.composer.getExpandedText();
    if (!raw.trim()) return;
    this.composer.addToHistory(raw);
    this.composer.setText('');
    this.followUpOverride = this.followUp === 'steer' ? 'queue' : 'steer';
    try { this.handleSubmit(raw); } finally { this.followUpOverride = null; }
  }

  /** Alt+G: the first queued message (without files) goes into the running turn now. */
  private steerFirstQueued(): void {
    const row = this.keptRows().find(r => !r.interrupted && !r.hasFiles);
    if (row?.unmanaged) { this.queue.setHint('This server does not keep queued messages: they cannot be steered from the queue', 4000); this.tui.requestRender(); return; }
    if (row) {
      if (!row.id || !this.adapter.queuePromote(this.sessionId, row.id)) { this.queue.setHint('Still being queued; try again in a moment', 3000); this.tui.requestRender(); return; }
      if (row.turnId) this.promoting.set(row.id, { turnId: row.turnId, text: row.text });
      return;
    }
    const index = this.queue.all().findIndex(item => !item.extra.length);
    if (index < 0) { this.queue.setHint('A message with files is never steered; it runs as its own turn', 3000); this.tui.requestRender(); return; }
    const item = this.queue.take(index);
    if (item) this.steer(item.text);
  }

  /**
   * Send `text` into the running turn (`mode: steer`). The server refuses it
   * when the turn takes no steer; it then waits in the queue like any other.
   */
  private steer(text: string): void {
    const turnId = randomUUID();
    if (!this.adapter.sendChat(this.sessionId, text, this.folder.forMessage(this.sessionId), undefined, 'steer', turnId)) {
      this.queue.push({ text, extra: [] });
      this.tui.requestRender();
      return;
    }
    this.folder.track(this.sessionId, turnId, { text, files: [] });
    this.pushMessage('user', text, turnId);
    this.steers.set(turnId, { text, delivered: false });
    this.showSteers();
  }

  /** What the server did with a steer of this client (`chat.delivery`). */
  private steerAnswered(turnId: string, outcome: string, reason?: string, followupId?: string, parked?: boolean): void {
    const steer = this.steers.get(turnId);
    if (!steer) return;
    if (outcome === 'queued' && parked) {
      // The turn is still starting: the server keeps it and steers it in once it runs (S5 point 5).
      this.queue.setHint(reason ?? 'The turn is still starting: your message joins it once it runs.', 5000);
    } else if (outcome === 'queued' && followupId) {
      // Kept by the server, which runs it as its own turn: not sent again.
      this.steers.delete(turnId);
      this.queue.setHint(`${reason ?? 'The running turn takes no steer.'} It waits for the turn to end.`, 5000);
    } else if (outcome === 'steered' && !reason) {
      // Answered once already (a promote's result and its echo): counted once.
      if (steer.delivered) return;
      steer.delivered = true;
      this.steersRead(this.steerReceipts.steered(turnId));
    } else if (outcome === 'steered') {
      this.steers.delete(turnId);
      this.pushMessage('system', `Delivery not confirmed: ${reason}`);
    } else {
      // Refused (the turn takes no steer, or it just ended): it waits its turn.
      this.steers.delete(turnId);
      if (!this.sendKept(steer.text)) this.queue.unshift({ text: steer.text, extra: [] });
      this.queue.setHint(`${reason ?? 'The running turn takes no steer'} It waits for the turn to end.`, 5000);
    }
    this.showSteers();
  }

  /**
   * The turn ended before reading a steer (S8): its line leaves the
   * transcript, and it waits in the queue as its own message, shown again
   * when it starts.
   */
  private steerReturned(messageId: string | undefined, turnId: string | undefined): void {
    const mine = !!turnId && this.steers.delete(turnId);
    if (turnId) this.steerReceipts.forget(turnId);
    const removed = this.messages.remove({ ...(messageId ? { id: messageId } : {}), ...(turnId ? { turnId } : {}) });
    if (mine) this.queue.setHint('The turn ended before reading your steer: it is back in the queue and runs on its own', 5000);
    if (mine || removed) { this.showSteers(); this.tui.requestRender(); }
  }

  private steersRead(turnIds: string[]): void {
    let read = 0;
    for (const id of turnIds) if (this.steers.delete(id)) read++;
    if (read) this.queue.setHint(read === 1 ? 'Sent mid-turn: the agent read it' : `Sent mid-turn: the agent read ${read}`, 3000);
    this.showSteers();
  }

  private forgetSteers(): void {
    this.steers.clear();
    this.steerReceipts = new SteerReceipts();
    this.showSteers();
  }

  /** The line under the queue while steers wait to be read. */
  private showSteers(): void {
    const waiting = this.steers.size;
    this.queue.steerNote = waiting ? `↳ Steer · ${waiting === 1 ? 'waiting' : `${waiting} waiting`} to be read` : null;
    this.tui.requestRender();
  }

  /**
   * The rows of the server's queue, in its order: what it listed, then what
   * this client sent that it has not listed yet. A row that is running
   * (`dispatching`) is a turn, not a row; one being taken back is hidden.
   */
  private keptRows(): Array<{ text: string; id?: string; turnId?: string; hasFiles?: boolean; interrupted?: boolean; unmanaged?: boolean }> {
    const rows: Array<{ text: string; id?: string; turnId?: string; hasFiles?: boolean; interrupted?: boolean; unmanaged?: boolean }> = [];
    for (const item of this.serverQueue) {
      if (item.status === 'dispatching' || this.holding.has(item.id) || (item.turnId && this.dropped.has(item.turnId))) continue;
      rows.push({ text: item.content, id: item.id, hasFiles: item.hasFiles, interrupted: item.status === 'interrupted', ...(item.turnId ? { turnId: item.turnId } : {}) });
    }
    for (const [turnId, entry] of this.kept) {
      if (entry.listed || entry.takeBack || this.dropped.has(turnId) || rows.some(row => row.turnId === turnId)) continue;
      if (entry.followupId && this.holding.has(entry.followupId)) continue;
      rows.push({ text: entry.text, turnId, ...(entry.followupId ? { id: entry.followupId } : {}), ...(entry.unmanaged ? { unmanaged: true } : {}) });
    }
    return rows;
  }

  /** Ask for the server's kept messages; a session nothing was sent in yet does not exist there. */
  private listKept(): void {
    if (this.sessionUsed && this.adapter.queueList(this.sessionId)) this.listing = true;
  }

  /**
   * Something the server runs before what waits here: a row (an interrupted
   * one never runs), or one it is starting (`dispatching`, before its
   * `chat.sent`).
   */
  private serverHolds(): boolean {
    return this.keptRows().some(row => !row.interrupted && !(row.turnId && this.kept.get(row.turnId)?.unconfirmed))
      || this.serverQueue.some(item => item.status === 'dispatching');
  }

  private showKept(): void {
    this.queue.kept = this.keptRows();
    this.tui.requestRender();
  }

  /** Send a message to wait in the server's queue behind the running turn. False: it did not go out. */
  private sendKept(text: string): boolean {
    const turnId = randomUUID();
    if (!this.adapter.sendChat(this.sessionId, text, this.folder.forMessage(this.sessionId), undefined, 'queue', turnId)) return false;
    const order = this.folder.track(this.sessionId, turnId, { text, files: [] });
    this.kept.set(turnId, { text, order });
    this.queuedTurns.set(turnId, text);
    this.showKept();
    return true;
  }

  /** The server's list of kept messages changed, or answered a `chat.queue.list` (both are the whole list). */
  private queueUpdated(items: QueuedChatMessage[]): void {
    this.listing = false;
    // The server keeps even a message that starts at once, for a moment: this client's own turn is not a row.
    const ownTurn = (turnId?: string) => !!turnId && (turnId === this.turn?.turnId || this.endedTurnIds.includes(turnId));
    // A steer the server keeps while the turn starts (S5 point 5) is shown as the steer it is.
    items = items.filter(item => !ownTurn(item.turnId) && !(item.turnId && this.steers.has(item.turnId)));
    this.serverQueue = items;
    const starting: string[] = [];
    for (const item of items) {
      if (!item.turnId) continue;
      // Claimed: its turn starts now, before its `chat.sent`.
      if (item.status === 'dispatching') { if (this.queuedTurns.has(item.turnId) || this.dropped.has(item.turnId)) starting.push(item.turnId); continue; }
      if (item.status === 'pending' && !this.dropped.has(item.turnId)) this.queuedTurns.set(item.turnId, item.content);
      const entry = this.kept.get(item.turnId);
      if (!entry) continue;
      entry.listed = true;
      entry.unsure = false;
      entry.unconfirmed = false;
      this.named(item.turnId, entry, item.id);
    }
    for (const [turnId, entry] of this.kept) {
      const listed = items.some(item => item.turnId === turnId);
      // Listed once and gone now: it ran (its turn started here) or was dropped.
      if (entry.listed && !listed) this.kept.delete(turnId);
      // Sent as the connection went, and not on the server: it never arrived.
      else if (entry.unsure && !listed) {
        this.kept.delete(turnId);
        this.queuedTurns.delete(turnId);
        // A stop put its text in the composer already.
        if (entry.takeBack === 'stop') continue;
        this.backToComposer(entry.text, []);
        this.pushMessage('system', 'A queued message may not have reached the server before the connection dropped. It is back in the composer: check the chat, then send it again.');
      }
    }
    // Not on the server any more and not sent from here: it ran (or was dropped) without this client seeing it start.
    for (const turnId of [...this.queuedTurns.keys()]) {
      if (this.kept.has(turnId) || items.some(item => item.turnId === turnId)) continue;
      this.queuedTurns.delete(turnId);
      if (this.deferredTurn === turnId) this.clearDeferred();
    }
    for (const turnId of starting) this.queuedStarted(turnId);
    this.showKept();
    if (!this.turn && !this.serverHolds() && this.lastStatus === 'connected') this.sendNextQueued();
  }

  /**
   * The server keeps no queue (no followup store): a message sent as the
   * connection went cannot be checked. It comes back to the composer with a
   * note; the rest run after the turn, as messages that cannot be edited.
   */
  private noKeptList(): void {
    for (const [turnId, entry] of this.kept) {
      if (entry.unsure) {
        this.kept.delete(turnId);
        this.queuedTurns.delete(turnId);
        if (entry.takeBack === 'stop') continue;
        this.backToComposer(entry.text, []);
        this.pushMessage('system', 'A queued message may not have reached the server before the connection dropped. It is back in the composer: check the chat, then send it again.');
      } else {
        entry.unmanaged = true;
      }
    }
    this.showKept();
    if (!this.turn && !this.serverHolds() && this.lastStatus === 'connected') this.sendNextQueued();
  }

  /** The server named a kept message's row: carry out a take-back asked before it did. */
  private named(turnId: string, entry: KeptEntry, followupId: string): void {
    entry.followupId = followupId;
    if (entry.takeBack === 'edit') { entry.takeBack = undefined; this.holdToTakeBack(followupId, turnId, entry.text); }
    else if (entry.takeBack === 'stop') { this.kept.delete(turnId); this.stopCancels.add(followupId); this.adapter.queueCancel(this.sessionId, followupId); }
  }

  /** Take a kept message back into the composer: held first, so it cannot start while it is taken back. */
  private editKept(row: { text: string; id?: string; turnId?: string; unmanaged?: boolean; interrupted?: boolean }): void {
    if (row.unmanaged) { this.queue.setHint('This server does not keep queued messages: it runs after the turn and cannot be taken back', 4000); this.tui.requestRender(); return; }
    const entry = row.turnId ? this.kept.get(row.turnId) : undefined;
    if (entry?.unconfirmed && !entry.followupId) { this.editUnconfirmed(entry); return; }
    // An interrupted row never starts again: cancelled at once (a hold refuses it).
    if (row.interrupted && row.id) {
      if (!this.adapter.queueCancel(this.sessionId, row.id)) { this.queue.setHint('Not connected: it stays listed', 3000); this.tui.requestRender(); return; }
      this.serverQueue = this.serverQueue.filter(item => item.id !== row.id);
      if (row.turnId) this.dropped.set(row.turnId, row.text);
      const draft = this.composer.getText();
      this.composer.setText(draft ? `${row.text}\n${draft}` : row.text);
      this.tui.setFocus(this.composer);
      this.showKept();
      return;
    }
    if (row.id) {
      if (!this.holdToTakeBack(row.id, row.turnId, row.text)) { this.queue.setHint('Not connected: it stays queued', 3000); this.tui.requestRender(); return; }
    } else if (entry) {
      // The server has not named its row yet: held and taken back as soon as it does.
      entry.takeBack = 'edit';
    } else {
      return;
    }
    this.queue.setHint('Taking it back…', 3000);
    this.showKept();
  }

  private clearDeferred(): void {
    this.deferredTurn = null;
    this.deferredRoot = null;
    this.deferredStop = false;
  }

  /** Takes-back whose hold (or cancel) may not have arrived before the connection went: held again. */
  private holdAgain(): void {
    for (const id of this.holding.keys()) this.adapter.queueHold(this.sessionId, id);
  }

  /** Not confirmed by the server: it comes back now. If it still runs, its turn is taken all the same. */
  private editUnconfirmed(entry: KeptEntry): void {
    const turnId = [...this.kept].find(([, e]) => e === entry)?.[0];
    if (!turnId) return;
    // Kept, marked: if the server lists it after all, it is cancelled then.
    entry.takeBack = 'stop';
    this.queuedTurns.delete(turnId);
    this.dropped.set(turnId, entry.text);
    this.folder.drop(turnId);
    const draft = this.composer.getText();
    this.composer.setText(draft ? `${entry.text}\n${draft}` : entry.text);
    this.queue.setHint('The server could not confirm it: it may still run. Check the chat before sending it again.', 5000);
    this.tui.setFocus(this.composer);
    this.showKept();
  }

  private holdToTakeBack(id: string, turnId: string | undefined, text: string): boolean {
    if (!this.adapter.queueHold(this.sessionId, id)) return false;
    this.holding.set(id, { ...(turnId ? { turnId } : {}), text });
    return true;
  }

  /** The hold answered: held, it is cancelled and its text comes back; otherwise it had already started. */
  private heldForTakeBack(id: string, result: string): void {
    const asked = this.holding.get(id);
    this.holding.delete(id);
    if (!asked) return;
    if (result !== 'done') {
      this.queue.setHint('Too late to take it back: it had already started', 4000);
      this.showKept();
      return;
    }
    // Held: it cannot start. Not connected now: held again and cancelled on the reconnect.
    if (!this.adapter.queueCancel(this.sessionId, id)) { this.holding.set(id, asked); return; }
    if (asked.turnId) { this.dropped.set(asked.turnId, asked.text); this.queuedTurns.delete(asked.turnId); this.kept.delete(asked.turnId); this.folder.drop(asked.turnId); }
    const draft = this.composer.getText();
    this.composer.setText(draft ? `${asked.text}\n${draft}` : asked.text);
    this.queue.setHint('Edit and send it again, or clear it with Esc Esc', 3000);
    this.tui.setFocus(this.composer);
    this.showKept();
  }

  /**
   * A stop takes the kept messages back: each is cancelled (the server's stop
   * drops them only while the root still runs). Interrupted rows stay: the
   * stop leaves them on the server.
   */
  private dropKept(): void {
    for (const row of this.keptRows()) {
      if (row.interrupted) continue;
      if (row.turnId) { this.dropped.set(row.turnId, row.text); this.queuedTurns.delete(row.turnId); this.folder.drop(row.turnId); }
      if (row.id) { this.stopCancels.add(row.id); this.adapter.queueCancel(this.sessionId, row.id); }
      else if (row.turnId && this.kept.has(row.turnId)) { const entry = this.kept.get(row.turnId); if (entry) entry.takeBack = 'stop'; continue; }
      if (row.turnId) this.kept.delete(row.turnId);
    }
    // An edit waiting for the row's name: cancelled when it is named, its text is back now.
    for (const [turnId, entry] of this.kept) {
      if (entry.takeBack !== 'edit') continue;
      entry.takeBack = 'stop';
      this.dropped.set(turnId, entry.text);
      this.queuedTurns.delete(turnId);
      this.folder.drop(turnId);
    }
    // Being taken back by an edit: cancelled too (a cancel takes a held row).
    for (const [id, held] of this.holding) {
      if (held.turnId) { this.dropped.set(held.turnId, held.text); this.queuedTurns.delete(held.turnId); this.kept.delete(held.turnId); this.folder.drop(held.turnId); }
      this.stopCancels.add(id);
      this.adapter.queueCancel(this.sessionId, id);
    }
    this.serverQueue = this.serverQueue.filter(item => item.status === 'interrupted');
    this.holding.clear();
    this.promoting.clear();
    this.showKept();
  }

  /**
   * Take back what this client sent to the server's queue after a message
   * that was refused (`after`: its order), in the order they were sent: each
   * is cancelled, its text returned. One that had started all the same is
   * taken as the turn, with a note. What went before it stays queued.
   */
  private takeBackOwnKept(after: number): Array<{ order: number; text: string }> {
    const texts: Array<{ order: number; text: string }> = [];
    for (const [turnId, entry] of [...this.kept]) {
      if (entry.order <= after || entry.unmanaged || entry.takeBack === 'stop') continue;
      // An edit in flight: the cancel takes it, held or not, and its text comes back here.
      if (entry.followupId) this.holding.delete(entry.followupId);
      entry.takeBack = undefined;
      texts.push({ order: entry.order, text: entry.text });
      this.dropped.set(turnId, entry.text);
      this.queuedTurns.delete(turnId);
      this.folder.drop(turnId);
      if (entry.followupId) { this.kept.delete(turnId); this.stopCancels.add(entry.followupId); this.adapter.queueCancel(this.sessionId, entry.followupId); }
      else entry.takeBack = 'stop';
    }
    this.showKept();
    return texts;
  }

  /**
   * A queued message's turn started on the server (`chat.sent`, or its row
   * claimed). While this client's own turn still waits for its answer it is
   * taken once that turn ends, so it goes below that reply.
   */
  private queuedStarted(turnId: string): void {
    if (this.turn?.turnId === turnId || this.deferredTurn === turnId) return;
    if (this.turn?.turnId && !this.turn.stopping) { this.deferredTurn = turnId; return; }
    this.adoptQueuedTurn(turnId);
  }

  /** It is the turn now, below the reply it waited for. */
  private adoptQueuedTurn(turnId: string): void {
    const taken = this.dropped.get(turnId);
    const text = this.queuedTurns.get(turnId) ?? taken;
    if (text === undefined) return;
    this.queuedTurns.delete(turnId);
    this.dropped.delete(turnId);
    const deferred = this.deferredTurn === turnId;
    const root = deferred ? this.deferredRoot : null;
    const stop = deferred && this.deferredStop;
    if (deferred) this.clearDeferred();
    if (this.turn?.turnId === turnId) return;
    this.kept.delete(turnId);
    if (this.turn) this.forgetTurn();
    this.pushMessage('user', text, turnId);
    if (taken !== undefined) this.pushMessage('system', stop
      ? 'That message had already started when it was taken back: it is being stopped. Its text is in the composer.'
      : 'That message had already started when it was taken back: it runs now, and its text is in the composer too.');
    this.sessionUsed = true;
    // Esc came while it waited: it is stopped as soon as its root is known.
    this.turn = { rootAgentId: root, stopping: stop, turnId, ...(stop && !root ? { stopWhenRootStarts: true } : {}) };
    this.showState();
    this.showKept();
  }

  /** The answer to this client's `chat.queue.edit`, `chat.queue.cancel` or `chat.queue.promote`. */
  private queueAnswered(op: string, id: string | undefined, result: string, reason?: string): void {
    // The server keeps no queue: what waited for the list's word is settled now.
    if (op === 'chat.queue.list') {
      this.listing = false;
      if (result === 'done') return;
      this.listUnread(reason);
      return;
    }
    if (!id) return;
    this.queueOpAnswered(op, id, result, reason);
  }

  /** The list could not be given: no store on this server, or it could not be read. */
  private listUnread(reason?: string): void {
    // No queue on this server: settled now. A queued delivery without a row id says so; before any, the server's reason.
    // Otherwise the list could not be read: what is unsure stays, as it may still run.
    if (this.serverKeepsQueue === false || (this.serverKeepsQueue === null && reason === NO_KEPT_QUEUE)) { this.noKeptList(); return; }
    for (const entry of this.kept.values()) {
      if (!entry.unsure) continue;
      entry.unconfirmed = true;
      // An edit waiting for its name gets no name now: its text comes back at once.
      if (entry.takeBack === 'edit') { entry.takeBack = undefined; this.editUnconfirmed(entry); }
    }
    const said = (reason ?? 'The queue could not be read.').replace(/[.!]?$/, '.');
    this.queue.setHint(`${said} Queued messages may still run.`, 4000);
    this.showKept();
    if (!this.turn && !this.serverHolds() && this.lastStatus === 'connected') this.sendNextQueued();
  }

  private queueOpAnswered(op: string, id: string, result: string, reason?: string): void {
    if (op === 'chat.queue.edit') { this.heldForTakeBack(id, result); return; }
    if (op === 'chat.queue.promote') {
      const asked = this.promoting.get(id);
      this.promoting.delete(id);
      if (!asked) return;
      if (result === 'done') {
        this.queuedTurns.delete(asked.turnId);
        this.kept.delete(asked.turnId);
        this.pushMessage('user', asked.text);
        this.steers.set(asked.turnId, { text: asked.text, delivered: true });
        this.steersRead(this.steerReceipts.steered(asked.turnId));
      } else {
        this.queue.setHint(result === 'refused' ? `${reason ?? 'The running turn takes no steer.'} It waits for the turn to end.` : 'It had already started', 4000);
      }
      this.showKept();
      return;
    }
    // A stop's cancel that finds nothing: the stop had dropped it already. If it had started, its turn is taken.
    if (op === 'chat.queue.cancel') this.stopCancels.delete(id);
  }

  /** What the server did with a message this client sent to its queue. */
  private keptAnswered(turnId: string, outcome: string, reason?: string, followupId?: string): void {
    const entry = this.kept.get(turnId);
    if (!entry) return;
    if (outcome === 'refused') {
      this.kept.delete(turnId);
      this.queuedTurns.delete(turnId);
      if (entry.takeBack !== 'stop') {
        this.backToComposer(entry.text, []);
        this.pushMessage('system', `Error: Message not queued: ${reason ?? 'the gateway refused it'}. It is back in the composer.`);
      }
    } else if (followupId) {
      this.serverKeepsQueue = true;
      entry.unsure = false;
      this.named(turnId, entry, followupId);
    } else if (outcome === 'queued') {
      // Kept in memory only (no followup store): it runs, but has no row to edit.
      this.serverKeepsQueue = false;
      entry.unsure = false;
      entry.unmanaged = true;
      if (entry.takeBack === 'edit') { entry.takeBack = undefined; this.queue.setHint('This server does not keep queued messages: it runs after the turn and cannot be taken back', 4000); }
    }
    this.showKept();
  }

  /** `/followup [steer|queue]`: what Enter does while a turn runs, saved in tui.json; alone, a picker. */
  private setFollowUp(value: string): void {
    const describe: Record<FollowUp, string> = { steer: 'The agent reads it during the running turn', queue: 'Runs as its own turn after this one' };
    if (!value) {
      this.openPicker<FollowUp>('While a turn runs, Enter', FOLLOW_UPS.map(mode => ({ value: mode, label: mode === this.followUp ? `${mode}  (current)` : mode, description: describe[mode] })), mode => this.setFollowUp(mode));
      return;
    }
    if (!(FOLLOW_UPS as readonly string[]).includes(value)) {
      this.pushMessage('system', `Error: unknown follow-up "${value}": one of ${FOLLOW_UPS.join(', ')}.`);
      return;
    }
    this.followUp = value as FollowUp;
    try {
      writeSetting('followUp', this.followUp, this.settingsPath);
      this.pushMessage('system', `While a turn runs, Enter: ${this.followUp} (${describe[this.followUp].toLowerCase()}). Alt+Enter: the other one.`);
    } catch (error) {
      this.pushMessage('system', `Enter: ${this.followUp} for now; not saved: ${error instanceof Error ? error.message : String(error)}`);
    }
  }

  /** The turn is over (reply, error, stop): say so if nobody is looking, then send the first queued message as the next one. */
  private endTurn(outcome: 'reply' | 'error' | 'stopped' = 'reply'): void {
    if (!this.turn) return;
    // What the turn took as steers it handled, or the server runs next.
    this.forgetSteers();
    this.forgetTurn();
    this.notReplaced(outcome === 'stopped' ? 'it was stopped' : 'the turn failed');
    const deferred = this.deferredTurn;
    // A queued turn that started meanwhile is the turn now.
    if (deferred && (this.queuedTurns.has(deferred) || this.dropped.has(deferred))) { this.adoptQueuedTurn(deferred); return; }
    this.clearDeferred();
    this.showState();
    if (!this.queue.total) this.attention?.notify(outcome === 'reply' ? 'The reply is ready' : outcome === 'error' ? 'The turn failed' : 'The turn was stopped');
    if (this.lastStatus === 'connected') this.sendNextQueued();
  }

  /** The window title (and OSC 7501 status) says whether the chat waits for the user, works, or is idle. */
  private showState(): void {
    this.attention?.setState(this.decisions.size ? 'waiting' : this.turn ? 'working' : 'idle', this.folderName());
  }

  /** Drop the running turn, remembering its id so a late answer to it is recognised as stale. */
  private forgetTurn(): void {
    const id = this.turn?.turnId;
    this.turn = null;
    if (this.answerTimer) { clearTimeout(this.answerTimer); this.answerTimer = null; }
    if (!id) return;
    this.endedTurnIds.push(id);
    if (this.endedTurnIds.length > ENDED_TURNS_KEPT) this.endedTurnIds.shift();
  }

  /**
   * Whose answer a reply or failure of this session (`turnId` as echoed) is:
   * the running turn's (`current`), one of an earlier turn this client already
   * ended (`stale`), or neither — a background reply, another tab's turn.
   */
  private answerOf(turnId: string | undefined): 'current' | 'stale' | 'other' {
    if (turnId && this.endedTurnIds.includes(turnId)) return 'stale';
    if (!this.turn) return 'other';
    if (this.turn.turnId === null) return 'current';
    return turnId === this.turn.turnId ? 'current' : 'other';
  }

  private sendNextQueued(): void {
    // Not past the message whose files are being asked about; `askSensitivity` goes on with the queue.
    if (this.askingSensitivity) return;
    this.queue.waitingFor = this.adapter.isConnected() ? 'turn' : 'connection';
    // What the server keeps runs first; its turns start here as they come.
    if (this.serverHolds()) return;
    const next = this.queue.shift();
    if (!next) return;
    this.sendNow(next.text, next.extra, 'queue');
    this.tui.requestRender();
  }

  /**
   * Send a gateway command; when it cannot go out (not connected), say so
   * instead of waiting for an answer that never comes.
   */
  private command(name: string, args?: Record<string, string>): boolean {
    if (this.adapter.sendCommand(name, args)) return true;
    this.pushMessage('system', `Error: Not connected: /${name} was not sent. Run it again once the status bar says connected.`);
    return false;
  }

  /** A message that could not go out: back to the front of the queue, sent when the connection is back. */
  private holdForConnection(text: string, files: PendingFile[]): void {
    this.queue.unshift({ text, extra: files });
    this.queue.waitingFor = 'connection';
    this.queue.setHint('Not connected: the message waits in the queue and goes out when the connection is back', 4000);
    this.tui.requestRender();
  }

  /**
   * Track the running turn from the gateway's events. Only what is tied to
   * this turn ends it: its reply or failure (by `turnId`), its root agent
   * stopped, this session's stop. Returns what the presenter must know (a
   * stale answer must not wipe the live reply of the next turn) and how the
   * turn ended, if it did: `handleEvent` ends it only AFTER the event is in
   * the transcript, so the next queued message goes below the reply it
   * waited for.
   */
  private trackTurn(event: AgentSessionEvent): TurnVerdict {
    switch (event.kind) {
      case 'agent.start':
        // Only the root agent is the turn; a worker it spawned never takes its place as what Esc stops.
        if (!event.root) return {};
        // A second root while a queued turn waits behind this one: that turn's, kept for when it is taken.
        if (this.deferredTurn && this.turn?.rootAgentId && event.nodeId && event.nodeId !== this.turn.rootAgentId) {
          this.deferredRoot = event.nodeId;
          if (this.deferredStop) this.adapter.stopAgent(event.nodeId);
          return {};
        }
        if (this.turn) this.turn.rootAgentId = event.nodeId ?? this.turn.rootAgentId;
        else this.turn = { rootAgentId: event.nodeId ?? null, stopping: false, turnId: null };
        if (this.turn.stopWhenRootStarts && this.turn.rootAgentId) {
          this.turn.stopWhenRootStarts = false;
          this.adapter.stopAgent(this.turn.rootAgentId);
        }
        this.showState();
        return {};
      case 'session.stopped':
        if (!this.turn) return {};
        if (event.stopped || event.droppedQueued) return { end: 'stopped' };
        // The message is still on its way into the session's queue: nothing
        // of it runs yet, so stop its root the moment it starts.
        if (this.turn.stopping && !this.turn.rootAgentId) {
          this.turn.stopWhenRootStarts = true;
          this.pushMessage('system', 'Nothing of the turn was running yet; it is stopped as soon as it starts.');
        }
        return {};
      case 'message': {
        if (event.role !== 'assistant' || event.progress || event.messageId) return {};
        // A command's own answer ends only the wait for that command, never the turn that runs next to it.
        if (event.control && this.turn && event.turnId !== this.turn.turnId) return { stale: true };
        const whose = this.answerOf(event.turnId);
        return { stale: whose === 'stale', ...(whose === 'current' ? { end: 'reply' as const } : {}) };
      }
      case 'chat.error': {
        // A kept steer the server cancelled (a `/stop`) waits no more.
        if (event.cancelled && event.turnId && this.steers.delete(event.turnId)) this.showSteers();
        const whose = this.answerOf(event.turnId);
        if (whose !== 'current' || !this.turn) return { stale: whose === 'stale' };
        // This client's own send reported it with an `error` frame already;
        // a turn another tab started is told here.
        if (this.turn.turnId === null && !event.cancelled) this.pushMessage('system', `Error: The turn failed: ${event.message}`);
        return { end: this.turn.stopping || event.cancelled ? 'stopped' : 'error' };
      }
      case 'agent.end':
        // A positive match only: an agent the server does not mark as the
        // root (every worker) never ends the turn, whatever its id. Even the
        // root finishing does not end it: its answer (`chat.response`,
        // `chat.error`) follows, and the turn ends on that — ending here sent
        // the next queued message above the reply it waited for. If no
        // answer comes, the turn ends after a grace period.
        if (this.turn && event.root && (this.turn.rootAgentId === null || event.nodeId === this.turn.rootAgentId)) this.awaitAnswer(this.turn);
        return {};
      case 'agent.stopped':
        // The root by id, or — before its id is known — an agent the server
        // marks as a root (the adapter already dropped other sessions').
        if (this.turn && (event.agentId === this.turn.rootAgentId || (event.root === true && this.turn.rootAgentId === null))) return { end: 'stopped' };
        return {};
      case 'error':
        // Only an error frame answering this turn's send ends it; a rate
        // limit, an expired approval, dropped events or a late CHAT_ERROR of a
        // stopped turn are shown and nothing more.
        if (this.turn?.turnId && event.turnId === this.turn.turnId) return { endsTurn: true, end: this.turn.stopping ? 'stopped' : 'error' };
        // A list answered with an error frame (the session could not be checked): as a list that could not be read.
        if (this.listing && event.code === 'SESSION_NOT_FOUND' && !event.turnId && (!event.sessionId || event.sessionId === this.sessionId)) { this.listing = false; this.listUnread(event.message.replace(/^[A-Z_]+: /, '')); return {}; }
        return {};
      case 'steering':
        if (event.stage === 'submitted' && event.id) this.steerReceipts.submitted(event.id, event.count ?? 1);
        if (event.stage === 'read') this.steersRead(this.steerReceipts.read({ id: event.id, count: event.count }));
        if (event.stage === 'returned') this.steerReturned(event.messageId, event.turnId);
        return {};
      case 'queue': this.queueUpdated(event.items); return {};
      case 'queue.result': this.queueAnswered(event.op, event.id, event.result, event.reason); return {};
      case 'sent':
        if (this.queuedTurns.has(event.turnId) || this.dropped.has(event.turnId)) this.queuedStarted(event.turnId);
        return {};
      case 'delivery':
        if (event.turnId && this.steers.has(event.turnId)) { this.steerAnswered(event.turnId, event.outcome, event.reason, event.followupId, event.parked); return {}; }
        if (event.turnId && this.kept.has(event.turnId)) { this.keptAnswered(event.turnId, event.outcome, event.reason, event.followupId); return {}; }
        if (!this.turn?.turnId || event.turnId !== this.turn.turnId) return {};
        // Folded into a turn already running (another tab's): no answer of
        // its own comes; the running turn's answer ends this one.
        if (event.outcome === 'steered') this.turn.turnId = null;
        if (event.outcome === 'refused' && this.replacement) {
          this.notReplaced(event.reason ?? 'the gateway refused it');
          return { end: 'error' };
        }
        if (event.outcome === 'refused') {
          this.pushMessage('system', `Error: Message not delivered: ${event.reason ?? 'the gateway refused it'}.`);
          return { end: 'error' };
        }
        return {};
      case 'status':
        if (event.status === 'connected') { this.queue.waitingFor = 'turn'; this.listKept(); this.holdAgain(); if (!this.turn) this.sendNextQueued(); }
        else {
          this.forgetTurn();
          // Sent with no answer yet: the list after the reconnect says whether it arrived.
          for (const entry of this.kept.values()) if (!entry.followupId && !entry.unmanaged) entry.unsure = true;
          // A turn that waited for the one just forgotten starts here when the list shows it running.
          this.clearDeferred();
          this.listing = false;
          this.notReplaced('the connection was lost while sending. The server may have taken it: check with /history once connected');
          this.queue.waitingFor = 'connection';
        }
        return {};
      default:
        return {};
    }
  }

  /** The root finished; its answer is on the way. End the turn anyway if it never comes (events dropped). */
  private awaitAnswer(turn: RunningTurn): void {
    if (this.answerTimer) clearTimeout(this.answerTimer);
    this.answerTimer = setTimeout(() => {
      this.answerTimer = null;
      if (this.turn === turn) this.endTurn();
    }, ANSWER_GRACE_MS);
    this.answerTimer.unref?.();
  }

  private quit(): void {
    void this.stop(exitSummary(this.messages.entries(), this.sessionUsed ? this.sessionId : null)).then(() => this.exit(0));
  }

  /**
   * Keys for the alternate-screen transcript that the scroll view does not
   * take itself (it has PageUp/PageDown and Ctrl+Home/End): End returns to
   * the latest while reading history; with `tui.mouse: native` the wheel
   * arrives as Up/Down, which scroll while the composer is empty.
   */
  private transcriptKey(transcript: TranscriptScroll, data: string): { consume: true } | undefined {
    if (matchesKey(data, 'end') && !transcript.isFollowingEnd) { transcript.scrollToEnd(); return { consume: true }; }
    if (this.mouse === 'native' && this.composer.getText() === '' && !this.composer.isShowingAutocomplete()) {
      if (matchesKey(data, 'up')) { transcript.scrollBy(-3); return { consume: true }; }
      if (matchesKey(data, 'down')) { transcript.scrollBy(3); return { consume: true }; }
    }
    return undefined;
  }

  /** The transcript in the terminal's own scrollback, for its search and selection; any key comes back. */
  private async dumpTranscript(): Promise<void> {
    if (!this.dumpToScrollback) { this.pushMessage('system', 'This terminal session cannot show the transcript in scrollback.'); return; }
    await this.dumpToScrollback(transcriptPlainText(this.messages.entries()));
  }

  /** `/export [path]`: the transcript as Markdown, never over an existing file. */
  private exportTranscript(path: string): void {
    const target = resolvePath(this.projectPath ?? process.cwd(), path || defaultExportName(this.sessionId, new Date()));
    const entries = this.messages.entries();
    try {
      writeFileSync(target, transcriptMarkdown(entries, this.sessionId, new Date()), { flag: 'wx' });
    } catch (error) {
      const code = (error as NodeJS.ErrnoException).code;
      this.pushMessage('system', `Error: transcript not exported: ${code === 'EEXIST' ? `${target} already exists; give another path` : error instanceof Error ? error.message : String(error)}.`);
      return;
    }
    const { dropped } = this.messages.size();
    this.pushMessage('system', `Exported ${entries.length} message${entries.length === 1 ? '' : 's'} to ${target}${dropped ? ` (${dropped} older ones were no longer in memory)` : ''}.`);
  }

  private hotkeysText(): string {
    const kb = getKeybindings();
    const rows: Array<[string, string]> = CHAT_HOTKEYS.map((id) => [kb.getKeys(id).map(String).join(' / '), OCTIPUS_APP_KEYBINDINGS[id].description]);
    rows.push(['Enter / Alt+Enter', `During a turn: ${this.followUp} / ${this.followUp === 'steer' ? 'queue' : 'steer'} (/followup); Alt+G steers the first queued`],
      ['Esc', 'Stop the running turn; with none running, twice clears the draft'], ['PageUp / PageDown', 'Scroll the transcript'], ['Up / Down', 'Composer input history'], ['\\ then Enter', 'Newline in the composer']);
    if (this.transcript) rows.push(['Ctrl+F / Ctrl+Shift+F', 'Search the transcript: Enter / Shift+Enter next / previous, Esc returns to where you were'], ['Drag', 'Select and copy transcript text (Shift+drag: the terminal selects)']);
    const w = Math.max(...rows.map(([k]) => k.length));
    return `Hotkeys (override in ~/.octipus/keybindings.json):\n${rows.map(([k, d]) => `  ${k.padEnd(w)}  ${d}`).join('\n')}`;
  }

  /** Replace the transcript with a session's stored conversation (`/history`, `/resume`, `--session`). */
  private renderHistory(data: unknown): void {
    const opensAt = this.opensAt;
    this.opensAt = null;
    const rows = Array.isArray(data) ? data.filter(isHistoryRow) : [];
    this.messages.reset();
    this.subagents.reset();
    const messages = rows.map(toChatMessage);
    for (const m of messages) this.messages.push(m);
    this.older.replayed(rows);
    void this.older.loadImages(messages);
    this.messages.scrollToBottom();
    this.pushMessage('system', `Session ${this.sessionId.slice(0, 8)} · ${rows.length} message${rows.length === 1 ? '' : 's'} replayed.`);
    if (opensAt) void this.showMessage(opensAt);
  }

  /** Derive the HTTP API base from the gateway WS URL (ws://host:port/gateway
   *  → http://host:port). Returns null if no gateway URL is known. */
  private httpBase(): string | null {
    if (!this.gatewayUrl) return null;
    try {
      const u = new URL(this.gatewayUrl);
      u.protocol = u.protocol === 'wss:' ? 'https:' : 'http:';
      u.pathname = '';
      u.search = '';
      u.hash = '';
      return u.toString().replace(/\/$/, '');
    } catch {
      return null;
    }
  }

  async stop(farewell?: string): Promise<void> {
    if (this.exiting) return;
    this.exiting = true;
    this.activity.dispose();
    this.forgetTurn();
    this.decisions.dispose();
    this.queue.dispose();
    this.session.dispose();
    if (this.voice) { void this.voice.dispose().catch(() => { /* best-effort */ }); }
    try { this.adapter.disconnect(); } catch { /* already disconnected */ }
    // Hand off to the runtime so the terminal is restored and stdin is
    // drained. Without this the shell's next prompt redraws on top of the
    // TUI border instead of starting on a fresh line.
    if (this.onShutdown) {
      try { await this.onShutdown(farewell); } catch (error) {
        process.stderr.write(`Shutdown did not finish: ${error instanceof Error ? error.message : String(error)}\n`);
      }
    }
  }

  // ── UI plumbing ────────────────────────────────────────────────

  private welcome(): void {
    const projectName = this.folderName();
    const greeting = projectName
      ? `Welcome to Octipus. Project: ${projectName}`
      : 'Welcome to Octipus.';
    const mouse = this.mouse === 'off' ? '' : !this.transcript ? 'Wheel: scroll · Shift+drag: select · '
      : this.mouse === 'app' ? 'Wheel: scroll · drag: select and copy · ' : 'Wheel: scroll · select as usual · ';
    this.pushMessage('system', `${greeting}  Type a message or /help. ${mouse}/copy last: copy reply.`);
  }

  private pushMessage(role: 'user' | 'assistant' | 'system', content: string, turnId?: string): void {
    // Live-tail rule: only auto-pin to the bottom when the user is
    // already there. Mid-scroll messages stay out of view until the
    // user explicitly returns to the latest.
    const wasAtBottom = this.messages.getScrollOffset() === 0;
    // Interactive answers render only in the web app: a plain line here.
    const text = role === 'assistant' ? inlineUiFallbackText(content) : content;
    this.messages.push({ role, content: text.replace(/^Error: /, ''), tone: /^Error:|^✗/.test(content) ? 'error' : 'notice', timestamp: new Date(), ...(turnId ? { turnId } : {}) });
    if (wasAtBottom) this.messages.scrollToBottom();
    this.tui.requestRender();
  }

  // ── Event handling ─────────────────────────────────────────────

  private handleEvent(event: AgentSessionEvent): void {
    if (event.kind === 'message' && !event.progress && event.role === 'assistant' && this.speakNextReply) {
      this.speakNextReply = false;
      void this.voice?.say(event.content).catch(() => {});
    }
    const refusal = this.folder.handleEvent(event, this.sessionId);
    // A send to the queue answered by an error frame: not kept. A refusal brings it back below; otherwise it comes back here.
    if (event.kind === 'error' && event.turnId && this.kept.has(event.turnId)) {
      if (refusal) { this.kept.delete(event.turnId); this.queuedTurns.delete(event.turnId); this.showKept(); }
      else this.keptAnswered(event.turnId, 'refused', event.message.replace(/^[A-Z_]+: /, ''));
    }
    // A kept message dropped before it ran (Esc, edit, another tab's /stop): its `chat.error` is not a turn failing.
    if (event.kind === 'chat.error' && event.turnId && !this.endedTurnIds.includes(event.turnId) && this.turn?.turnId !== event.turnId
      && (this.queuedTurns.has(event.turnId) || this.dropped.has(event.turnId))) {
      const text = this.queuedTurns.get(event.turnId);
      this.queuedTurns.delete(event.turnId);
      this.kept.delete(event.turnId);
      if (this.deferredTurn === event.turnId) this.clearDeferred();
      if (!this.dropped.delete(event.turnId) && text !== undefined) this.pushMessage('system', `A queued message did not run: ${event.message}\n> ${text.replace(/\n/g, '\n> ')}`);
      this.showKept();
      return;
    }
    // A reply to a queued message whose start was not seen: it was the turn.
    if (event.kind === 'message' && event.role === 'assistant' && event.turnId && (this.queuedTurns.has(event.turnId) || this.dropped.has(event.turnId))) this.adoptQueuedTurn(event.turnId);
    const turn = this.trackTurn(event);
    this.present(refusal && event.kind === 'error' ? { ...event, message: this.refusalText(refusal) } : event, turn);
    if (refusal) {
      if (event.kind === 'error' && event.turnId && this.steers.delete(event.turnId)) this.showSteers();
      this.notTaken(refusal);
    }
    // After the event is shown: the next queued message goes below the reply.
    if (turn.end) this.endTurn(turn.end);
  }

  private refusalText({ sessionId, reason, next, message }: Refusal<SentMessage>): string {
    if (sessionId === this.sessionId) return `${reason} The message was not sent; it is back in the composer. ${next}`;
    const key = getKeybindings().getKeys('app.history.search').map(String).join(' / ');
    return `In the chat you left (${sessionId.slice(0, 8)}): ${reason} Your message there was not sent; it is in the input history (${key}).${message.files.length ? ' Its files have to be attached again.' : ''}`;
  }

  /** The server did not take a message: it comes back with those queued behind it, so that none of them overtakes it. */
  private notTaken({ sessionId, message: refused, order }: Refusal<SentMessage>): void {
    // The composer and the queue belong to the chat that is open now.
    if (sessionId !== this.sessionId) { this.remember(refused.text); return; }
    this.speakNextReply = false;
    // What this client queued behind it on the server comes back too, right below it, so that none of it overtakes it.
    const behind = this.takeBackOwnKept(order);
    const local = this.queue.size;
    this.queueToComposer();
    const back = local + behind.length;
    if (back) this.queue.setHint(`${back} queued message${back === 1 ? ' is' : 's are'} back in the composer too`, 3000);
    // What came back before, still on top of the composer, and this: in the order they were sent, whatever the order of the answers.
    const draft = this.composer.getText();
    const prefix = this.returned.map(block => block.text).join('\n');
    // Only while those lines stand as they came back (a line typed onto is the user's now).
    const keep = this.returned.length > 0 && (draft === prefix || draft.startsWith(`${prefix}\n`));
    const blocks = [...(keep ? this.returned : []), { order, text: refused.text }, ...behind].sort((a, b) => a.order - b.order);
    const rest = keep ? draft.slice(prefix.length).replace(/^\n/, '') : draft;
    const top = blocks.map(block => block.text).join('\n');
    this.composer.setText(rest ? `${top}\n${rest}` : top);
    this.pendingFiles.push(...refused.files);
    this.tui.requestRender();
    this.returned = blocks;
    this.sessionUsed = this.folder.hasStarted(sessionId);
    this.showFolder();
    if (this.folder.of(sessionId) === undefined) void this.learnFolder();
  }

  private folderName(): string | undefined { return this.folder.of(this.sessionId)?.split(/[/\\]/).pop(); }

  /** The status row names the folder the chat works in, nothing while that is not known. */
  private showFolder(): void { this.status.setProject(this.folderName()); }

  /** Ask the server for the folder of the open chat; the reason when it cannot be read. */
  private async learnFolder(): Promise<string | null> {
    const id = this.sessionId;
    try {
      const { context } = await this.adapter.getJson<{ context?: { projectPath?: string | null } | null }>(`/sessions/${encodeURIComponent(id)}`);
      this.folder.learn(id, context?.projectPath || null);
    } catch (error) {
      // Nothing is shown then; `/project` asks again and says why.
      return error instanceof Error ? error.message : String(error);
    }
    this.showFolder();
    this.showState();
    this.tui.requestRender();
    return null;
  }

  private async tellFolder(): Promise<void> {
    const id = this.sessionId;
    const problem = this.folder.of(id) === undefined ? await this.learnFolder() : null;
    if (this.sessionId !== id) return;
    this.pushMessage('system', problem ? `Error: The project folder of this chat could not be read: ${problem}` : `Current project: ${this.folder.of(id) ?? '(none)'}`);
  }

  private present(event: AgentSessionEvent, turn: TurnContext): void {
    if (this.session.handleEvent(event, turn)) return;
    switch (event.kind) {
      case 'status':
        // Reconnect bookkeeping (subagent reset, plan poll) lives in the presenter.
        if (event.status === 'connected' && this.resumePending) this.resumePending = !this.adapter.sendCommand('history');
        this.lastStatus = event.status;
        return;
      case 'rewound': this.rewound(event.messageId, event.turnId); return;
      case 'sent':
        this.messages.identify(event.turnId, event.messageId);
        if (this.replayAfter === event.turnId) this.replay();
        return;
      case 'permission.resolved': this.decisions.resolve(event.requestId, event.status); return;
      case 'login_required':
        // No stored login, or the gateway rejected it. Ask once; if the user
        // dismisses the prompt, /login brings it back.
        if (this.loginPrompted) {
          this.pushMessage('system', `${event.reason}. Use /login to sign in.`);
          return;
        }
        this.loginPrompted = true;
        this.pushMessage('system', `${event.reason}. Sign in with your Octipus account to continue.`);
        this.openLoginPrompt();
        return;
      case 'permission':
        this.decisions.push(event);
        return;
      case 'approval':
        this.decisions.push(event);
        return;
      case 'command.result': {
        if (event.name === 'history') {
          if (!event.error && Array.isArray(event.data)) {
            this.sessionBeforeResume = null;
            this.renderHistory(event.data);
            this.adapter.sendCommand('work-plan-status');
            if (this.folder.of(this.sessionId) === undefined) void this.learnFolder();
            return;
          }
          // Refused or unknown: nothing may be sent under that id.
          const fallback = this.sessionBeforeResume ?? newSessionId();
          this.sessionBeforeResume = null;
          this.pushMessage('system', `Could not open session ${this.sessionId.slice(0, 8)}: ${event.error ?? String(event.result)} — continuing in ${fallback.slice(0, 8)}.`);
          if (fallback !== this.sessionId) this.folder.forget(this.sessionId);
          this.sessionId = fallback;
          this.sessionUsed = this.folder.hasStarted(fallback);
          this.showFolder();
          this.adapter.sendCommand('work-plan-status');
          return;
        }
        const cancelled = this.cancelledLists.indexOf(event.name as 'sessions' | 'skills' | 'model');
        if (cancelled >= 0) {
          // The picker that asked was closed: keep the session list for `/resume <n>`, show nothing.
          this.cancelledLists.splice(cancelled, 1);
          if (event.name === 'sessions' && Array.isArray(event.data)) this.sessionList = event.data.filter(isSessionRow);
          return;
        }
        if (this.loading && event.name === this.loading.command) {
          this.fillPicker(event);
          return;
        }
        if (event.name === 'sessions' && Array.isArray(event.data)) {
          this.sessionList = event.data.filter(isSessionRow);
          if (this.sessionList.length) {
            this.pushMessage('system', `/sessions:\n${String(event.result)}\n  /resume <n> reopens one.`);
            return;
          }
        }
        // The gateway's roster only knows its own commands; add the ones handled here.
        if (findSlashCommand(event.name)?.name === 'help' && !event.error && typeof event.result === 'string') {
          const local = OCTIPUS_SLASH_COMMANDS.filter((c) => c.source === 'tui')
            .map((c) => `  /${c.name}${c.argumentHint ? ` ${c.argumentHint}` : ''} — ${c.description}`).join('\n');
          this.pushMessage('system', `/help: ${event.result}\n\nTUI commands:\n${local}`);
          return;
        }

        if (event.name === 'clear' && !event.error) {
          // Inline, the terminal's screen holds the old frame: erase it. On
          // the alternate screen the renderer owns every row and redraws only
          // the changed ones — an ESC[2J under it left the composer and the
          // status rows blank — so redraw the whole screen instead.
          if (this.transcript) this.tui.requestRender(true);
          else this.tui.terminal.clearScreen();
          this.messages.reset();
          this.older.reset();
          this.setEditing(null);
          // Turns counted in THIS client reset; tokens and cost do not. They
          // come from the session's cost log, which /clear does not touch, so
          // zeroing them here just made the next turn's `session.stats` snap
          // the number back up — a counter that lies until you blink.
          this.session.cumulative = { ...this.session.cumulative, turns: 0 };
          this.status.setStats(this.session.cumulative);
          this.status.setContext(null);
          this.subagents.reset();
          this.pushMessage('system', 'Chat cleared.');
          return;
        }
        // Render the workspace changes list / file diff as a monospace code
        // fence rather than a wrapped `/changes: …` system line.
        if (event.name === 'changes' && !event.error && typeof event.result === 'string') {
          const { role, content } = formatChangesMessage(event.result);
          this.pushMessage(role, content);
          return;
        }
        const content = event.error || (typeof event.result === 'string' ? event.result : JSON.stringify(event.result));
        this.pushMessage('system', `${event.error ? 'Error: ' : ''}/${event.name}: ${content}`);
        return;
      }
      case 'agent.write':
      case 'agent.edit':
      case 'agent.stopped':
      case 'session.stopped':
      case 'delivery':
      case 'steering':
        return;
    }
  }

  // ── Submit / commands ──────────────────────────────────────────

  private handleSubmit(rawText: string): void {
    this.remember(rawText);
    if (rawText.trim().startsWith('/') && handleTerminalCommand(rawText, this.tui, this.messages, text => this.pushMessage('system', text), this.copy)) return;
    const text = rawText.trim();
    if (!text) return;

    // A new submission disarms any stale voice-reply flag, so a voice turn that
    // errored (no assistant message) can't cause a later TYPED turn to be spoken.
    // The voice path re-arms it right after calling this.
    this.speakNextReply = false;

    if (text.startsWith('/')) {
      this.pushMessage('user', text);
      this.handleCommand(text.slice(1));
      return;
    }
    // One message waits for its answer: this one must not overtake it.
    if (this.askingSensitivity) {
      this.backToComposer(rawText, []);
      this.queue.setHint('The message before this one is still being sent', 3000);
      this.tui.requestRender();
      return;
    }
    if (this.editing) { this.sendInPlaceOf(this.editing, text, false); return; }
    const files = this.pendingFiles.filter(file => text.includes(file.marker));
    this.pendingFiles = [];
    // Not connected: asked when it goes out (`sendNow`).
    if (files.length && this.adapter.isConnected()) {
      void this.askSensitivity(text, files, asked => this.deliver(text, asked));
      return;
    }
    this.deliver(text, files);
  }

  /** Send a chat message, or hold it until the running turn ends or the connection is back. */
  private deliver(text: string, files: PendingFile[]): void {
    // A turn is running: steer it (the default), or hold the message,
    // visibly, until it ends. A message with files is never a steer.
    if (this.turn) {
      if ((this.followUpOverride ?? this.followUp) === 'steer' && !files.length && !this.turn.stopping && this.adapter.isConnected()) {
        this.steer(text);
        return;
      }
      // The server keeps it: it runs after the turn even if this terminal
      // closes. One with files waits here (its upload starts the turn).
      if (!files.length && !this.turn.stopping && this.sendKept(text)) return;
      this.queue.push({ text, extra: files });
      this.tui.requestRender();
      return;
    }
    // Not connected: a frame sent now is dropped by the socket. Hold it,
    // visibly, and send it when the connection is back.
    if (!this.adapter.isConnected()) {
      this.queue.push({ text, extra: files });
      this.queue.waitingFor = 'connection';
      this.queue.setHint('Not connected: the message goes out when the connection is back', 4000);
      this.tui.requestRender();
      return;
    }
    // Between two kept messages: behind them, not ahead.
    if (this.serverHolds()) {
      if (!files.length && this.sendKept(text)) return;
      this.queue.push({ text, extra: files });
      this.tui.requestRender();
      return;
    }
    this.sendNow(text, files);
  }

  /** Send a chat message now; it starts the turn this client waits on. `queue` never steers a turn another tab started. */
  private sendNow(text: string, files: PendingFile[], mode?: 'queue'): void {
    if (files.some(file => file.level === undefined)) {
      // A turn another tab started meanwhile does not hold it: `mode` says what to do then.
      void this.askSensitivity(text, files, asked => {
        if (this.adapter.isConnected()) this.sendNow(text, asked, mode);
        else this.holdForConnection(text, asked);
      });
      return;
    }
    const turnId = randomUUID();
    if (files.length) {
      this.startTurn(text, turnId);
      void this.sendWithFiles(text, files, turnId, mode);
      return;
    }
    if (!this.adapter.sendChat(this.sessionId, text, this.folder.forMessage(this.sessionId), undefined, mode, turnId)) { this.notSent(text, files); return; }
    this.folder.track(this.sessionId, turnId, { text, files });
    this.startTurn(text, turnId);
  }

  private startTurn(text: string, turnId: string): void {
    this.pushMessage('user', text, turnId);
    this.sessionUsed = true;
    this.turn = { rootAgentId: null, stopping: false, turnId };
    this.showState();
  }

  /**
   * `sendChat` did not put the message on the wire. Disconnected: it waits in
   * the queue for the connection. Connected: the client refused it (over the
   * frame cap, and said so) — it goes back to the composer to shorten.
   */
  private notSent(text: string, files: PendingFile[]): void {
    if (!this.adapter.isConnected()) { this.holdForConnection(text, files); return; }
    this.backToComposer(text, files);
  }

  /** Put an unsent message back into the composer, ahead of what is typed there. */
  private backToComposer(text: string, files: PendingFile[]): void {
    const draft = this.composer.getText();
    this.composer.setText(draft ? `${text}\n${draft}` : text);
    this.pendingFiles.push(...files);
    this.tui.requestRender();
  }

  /**
   * How sensitive the message's files are, asked while protection levels are
   * on, as the web composer does: the server refuses files without a level.
   * `send` gets the files with the answer. Without one (Esc, a level that
   * needs a missing local model, the server not answering) the message goes
   * back to the composer.
   */
  private async askSensitivity(text: string, files: PendingFile[], send: (asked: PendingFile[]) => void): Promise<void> {
    this.askingSensitivity = true;
    const from = this.sessionId;
    const answer = (level: ProtectionLevel | null) => {
      this.askingSensitivity = false;
      send(files.map(file => ({ ...file, level })));
    };
    const unsent = (why?: string) => {
      this.askingSensitivity = false;
      if (why) this.pushMessage('system', `Message not sent: ${why}`);
      this.backToComposer(text, files);
      if (!this.turn && this.adapter.isConnected()) this.sendNextQueued();
    };
    let modules: ModulesResponse;
    try {
      modules = await this.adapter.getJson<ModulesResponse>('/modules');
    } catch (error) {
      unsent(`whether protection levels are on could not be checked (${error instanceof Error ? error.message : String(error)}). It is back in the composer.`);
      return;
    }
    if (this.sessionId !== from) { unsent('you switched to another session. It is back in the composer.'); return; }
    if (!modules.enabled.includes('protection')) { answer(null); return; }
    const status = modules.protection;
    const picker = this.openPicker<ProtectionLevel>(
      files.length === 1 ? files[0].attachment.mimeType.startsWith('image/') ? 'How sensitive is the image?' : 'How sensitive is the file?' : 'How sensitive are the files? Choose by the most sensitive one',
      sensitivityItems(status),
      level => { if (lacksLocalModel(level, status)) unsent(status?.missing ?? undefined); else answer(level); },
      level => sensitivityPreview(level, status), undefined, () => unsent());
    if (!picker) unsent('another list was open, so the sensitivity of its files could not be asked. Send it again.');
  }

  /**
   * Upload the message's files over REST, then send the turn naming them
   * (`fileRefs`), as the web does: the gateway frame carries no file bytes,
   * so its size cap does not limit the file. A session the server has not
   * seen yet is created by the upload, and the TUI continues in it.
   */
  private async sendWithFiles(text: string, files: PendingFile[], turnId: string, mode?: 'queue'): Promise<void> {
    const from = this.sessionId;
    let prepared: Awaited<ReturnType<GatewayAdapter['uploadAttachments']>>;
    try {
      prepared = await this.adapter.uploadAttachments(from, files.map(file => file.attachment), text);
    } catch (error) {
      this.pushMessage('system', `Message not sent: the upload failed (${error instanceof Error ? error.message : String(error)}). Attach ${files.length === 1 ? 'the file' : 'the files'} again.`);
      this.endTurn('error');
      return;
    }
    if (this.sessionId !== from) return; // switched sessions while uploading
    this.sessionId = prepared.sessionId;
    if (prepared.sessionId !== from) {
      // The upload made a session, which is not in the mode of the one before.
      this.status.setMode(null);
      this.adapter.sendCommand('work-plan-status');
    }
    const level = files[0]?.level;
    const refs = prepared.uploaded.map(file => ({ path: file.path, ...(level && { protectionLevel: level }) }));
    // The upload may have made the session; it takes its folder from the first message all the same.
    if (this.adapter.sendChat(prepared.sessionId, text, this.folder.forMessage(prepared.sessionId), refs, mode, turnId)) {
      this.folder.track(prepared.sessionId, turnId, { text, files });
      return;
    }
    // The connection went while uploading: the turn never started here.
    if (this.turn?.turnId === turnId) { this.turn = null; this.showState(); }
    this.pushMessage('system', 'Not sent yet: the connection went while its files uploaded.');
    this.notSent(text, files);
  }

  // ── Edit, try again, branch ────────────────────────────────────

  /** `/edit`: pick one of the user's own messages and change it in the composer. */
  private openEditPicker(): void {
    if (!this.mayReplace()) return;
    this.pickStored('Edit a message', message => message.replaceable, 'Enter edits it. Sending it takes this message and everything after it out of the chat.', 'No message of yours here can be edited.', message => {
      const draft = this.composer.getText().trim();
      if (draft) this.remember(draft);
      this.pendingFiles = [];
      this.setEditing(message);
      this.composer.setText(message.content);
      if (draft) this.queue.setHint('Your draft is in the input history (Ctrl+R)', 4000);
      this.tui.requestRender();
    });
  }

  /** `/retry`: the last question once more, in its own place. */
  private async tryAgain(): Promise<void> {
    if (!this.mayReplace()) return;
    const from = this.sessionId;
    try {
      const question = questionToRetry(await storedMessages(path => this.adapter.getJson(path), from));
      if (this.sessionId !== from || !this.mayReplace()) return;
      if (!question) throw new Error('the chat does not end with a message of yours and its answer');
      this.sendInPlaceOf(question, question.content, true);
    } catch (error) {
      this.pushMessage('system', `Error: Could not try again: ${error instanceof Error ? error.message : String(error)}.`);
    }
  }

  /** `/branch`: a new chat with this one's conversation up to a message, which opens here. */
  private openBranchPicker(): void {
    if (!this.sessionUsed) { this.pushMessage('system', 'Nothing was said in this chat yet.'); return; }
    this.pickStored('Branch from', () => true, 'Enter starts a new chat with the conversation up to here. This one stays as it is.', 'No messages yet.', message => { void this.branchFrom(message); });
  }

  private async branchFrom(message: StoredMessage): Promise<void> {
    const from = this.sessionId;
    try {
      const branch = await this.adapter.postJson<{ id: string; title: string | null }>(`/sessions/${encodeURIComponent(from)}/branch`, { messageId: message.id });
      const name = `"${branch.title || 'New Chat'}"`;
      if (this.sessionId !== from) { this.pushMessage('system', `Branched as ${name}: /resume ${branch.id} opens it.`); return; }
      this.resumeSession(branch.id);
      this.queue.setHint(`Now in ${name}; /resume ${from} goes back`, 8000);
      this.tui.requestRender();
    } catch (error) {
      this.pushMessage('system', `Error: Could not branch: ${error instanceof Error ? error.message : String(error)}.`);
    }
  }

  /** A picker over the stored messages `offered`, newest first. */
  private pickStored(title: string, offered: (message: StoredMessage) => boolean, enter: string, none: string, choose: (message: StoredMessage) => void): void {
    const from = this.sessionId;
    const list = this.openPicker<StoredMessage>(title, [], message => { if (this.sessionId === from) choose(message); }, message => storedPreview(message, enter), 'Loading messages…');
    if (!list) return;
    storedMessages(path => this.adapter.getJson(path), from)
      .then(messages => list.setItems(storedItems(messages.filter(offered)), none))
      .catch((error: unknown) => list.setItems([], `Could not load the messages: ${error instanceof Error ? error.message : String(error)}`))
      .finally(() => this.tui.requestRender());
  }

  // ── Find ───────────────────────────────────────────────────────

  /** `/find <words>`: pick a message that contains them, in any chat; its chat opens there. */
  private openFindPicker(words: string): void {
    if (words.length < 2) { this.pushMessage('system', 'Usage: /find <words>. It finds messages with every word in all your chats; "in quotes" is one phrase. /search looks through this transcript.'); return; }
    const list = this.openPicker<Match>(`Find: ${words}`, [], match => {
      if (match.sessionId !== this.sessionId) {
        this.resumeSession(match.sessionId);
        this.opensAt = match.messageId ?? null;
      } else if (match.messageId) this.goTo(match.messageId);
    }, matchPreview, 'Searching…');
    if (!list) return;
    findMessages(path => this.adapter.getJson(path), words)
      .then(({ matches, hasMore }) => {
        list.setItems(matchItems(matches, this.sessionId), 'No chat contains this.');
        if (hasMore) this.queue.setHint('More chats match: add a word to /find to narrow it', 6000);
      })
      .catch((error: unknown) => list.setItems([], `Could not search: ${error instanceof Error ? error.message : String(error)}`))
      .finally(() => this.tui.requestRender());
  }

  /** Go to a stored message of this session. An answer that arrived live is not known by its id: the replay names it. */
  private goTo(id: string): void {
    if (this.messages.has(id) || this.turn || !this.adapter.sendCommand('history')) { void this.showMessage(id); return; }
    this.opensAt = id;
  }

  /** Scroll to a stored message of this session, loading older turns until it is there. */
  private async showMessage(id: string): Promise<void> {
    const from = this.sessionId;
    this.queue.setHint('Going to the message…', 4000);
    this.tui.requestRender();
    const reached = await this.older.reach(id);
    if (this.sessionId !== from) return;
    if (!reached) {
      const older = this.messages.getOlder();
      this.pushMessage('system', `Error: Could not go to the message: ${older.state === 'failed' ? older.reason : 'it is not in this transcript'}.`);
      return;
    }
    this.queue.setHint('The message found is at the top · End returns to the latest', 6000);
    if (this.transcript) this.transcript.target = id;
    else this.messages.scrollToMessage(id);
    this.tui.requestRender();
  }

  /** Can a message be sent in place of an earlier one now? Says why not. */
  private mayReplace(): boolean {
    const why = !this.sessionUsed ? 'Nothing was said in this chat yet.'
      : !this.adapter.isConnected() ? 'Not connected: try again once the status bar says connected.'
        : this.turn ? 'The chat is still working: wait for the answer, or stop it with Esc first.' : null;
    if (why) this.pushMessage('system', why);
    return !why;
  }

  private setEditing(message: StoredMessage | null): void {
    this.editing = message;
    this.queue.notice = message && `✎ Editing an earlier message · Enter: send it, dropping everything after it${message.files.length ? ' (its files go along)' : ''} · Esc Esc: leave it`;
  }

  /** Send `text`, with the files of `question`, in its place. */
  private sendInPlaceOf(question: StoredMessage, text: string, retry: boolean): void {
    const turnId = randomUUID();
    if (!this.mayReplace() || !this.adapter.sendChat(this.sessionId, text, undefined, question.files.map(path => ({ path })), undefined, turnId, question.id)) {
      if (!retry) this.backToComposer(text, []);
      return;
    }
    this.setEditing(null);
    this.replacement = { question, text, turnId, retry };
    this.turn = { rootAgentId: null, stopping: false, turnId };
    this.showState();
    this.tui.requestRender();
  }

  /** The replacement on its way, if any, did not go through: the chat is as it was, and an edited text is back in the composer. */
  private notReplaced(reason: string): void {
    const replacement = this.replacement;
    if (!replacement) return;
    this.replacement = null;
    this.pushMessage('system', `Error: ${replacement.retry ? 'Could not try again' : 'Message not changed'}: ${reason.replace(/\.$/, '')}.`);
    if (replacement.retry) return;
    this.setEditing(replacement.question);
    this.backToComposer(replacement.text, []);
  }

  /** A message was replaced, here or by another client: it and what follows leave the transcript. */
  private rewound(messageId: string, turnId: string | undefined): void {
    const mine = this.replacement && this.replacement.turnId === turnId ? this.replacement : null;
    if (mine) this.replacement = null;
    if (this.editing?.id === messageId) {
      this.setEditing(null);
      this.queue.setHint('The message you were editing was replaced: what you send now is a new message', 5000);
    }
    const found = this.messages.rewind(messageId);
    if (mine) this.pushMessage('user', mine.text, mine.turnId);
    if (!mine || !found) this.replayAfter = turnId ?? null;
    this.tui.requestRender();
  }

  /** Show the stored conversation again. */
  private replay(): void {
    this.replayAfter = null;
    // Refused, it stays this session.
    this.sessionBeforeResume = this.sessionId;
    this.command('history');
  }

  private async attachFile(path?: string): Promise<void> {
    if (this.attachBusy) return;
    if (this.editing) { this.pushMessage('system', 'An edited message keeps the files it had; it takes no new ones. Send it, or leave it with Esc Esc.'); return; }
    if (this.pendingFiles.length >= 10) { this.pushMessage('system', 'Attach at most 10 files per message.'); return; }
    this.attachBusy = true;
    const sessionId = this.sessionId;
    try {
      const attachment = path ? await readAttachment(path, this.projectPath ?? process.cwd()) : await readClipboardImage();
      if (this.sessionId !== sessionId) return;
      const image = attachment.mimeType.startsWith('image/');
      const marker = `[${image ? 'image' : 'file'}${++this.attachCounter}]`;
      this.pendingFiles.push({ marker, attachment });
      this.composer.insertTextAtCursor(marker + ' ');
      this.pushMessage('system', `${marker} received: ${attachment.name}${image ? '' : ` (${fileSize(Buffer.byteLength(attachment.data, 'base64'))})`}. Send your message to pass it to the agent.`);
      // Drawn where the terminal draws images; a line naming it elsewhere.
      if (image) this.messages.pushItem({ kind: 'image', name: attachment.name, mimeType: attachment.mimeType, data: attachment.data });
      if (this.messages.getScrollOffset() === 0) this.messages.scrollToBottom();
      this.tui.requestRender();
    } catch (error) {
      this.pushMessage('system', `Not attached: ${error instanceof Error ? error.message : String(error)}`);
    } finally { this.attachBusy = false; }
  }

  // ── Voice (push-to-talk) ───────────────────────────────────────

  /**
   * Talk-key handler. First press starts capture; second press stops, transcribes,
   * and submits the transcript through the SAME path as typed text (`handleSubmit`
   * → sendChat), so voice reuses the normal root agent turn. The reply to that
   * turn is spoken back when TTS is configured.
   * ponytail: half-duplex, one turn per press; barge-in/streaming is Phase 4.
   */
  private async toggleTalk(): Promise<void> {
    // Ignore presses during an async window (engine build or transcription) so a
    // double-tap can't start-then-instantly-stop a capture. The idle wait BETWEEN
    // the start press and the stop press is not busy, so the stop press still lands.
    if (this.talkBusy) return;

    // START: not yet recording (voice may be null before first build).
    if (!this.voice?.recording) {
      this.talkBusy = true;
      try {
        const voice = await this.ensureVoice();
        if (!voice) return;
        voice.startRecording();
        this.pushMessage('system', '🎤 Listening… press the talk key again to send.');
      } catch (err) {
        this.pushMessage('system', `Voice capture failed: ${(err as Error).message} (needs arecord / Linux ALSA).`);
      } finally {
        this.talkBusy = false;
      }
      return;
    }

    // STOP: second press → transcribe + submit through the normal typed path.
    this.talkBusy = true;
    try {
      this.pushMessage('system', 'Transcribing…');
      const transcript = await this.voice.stopRecordingAndTranscribe();
      if (!transcript) {
        this.pushMessage('system', "Didn't catch anything — try again.");
        return;
      }
      this.handleSubmit(transcript);
      this.speakNextReply = true; // after handleSubmit (which clears it) — speak THIS turn's reply
    } catch (err) {
      this.pushMessage('system', `Transcription failed: ${(err as Error).message}`);
    } finally {
      this.talkBusy = false;
    }
  }

  /**
   * Build the voice service on first use (keeps voice deps off the TUI
   * startup path): local recording and playback, the server's speech lanes.
   * Returns null — with a one-line reason — when the server has no
   * speech-to-text configured.
   */
  private async ensureVoice(): Promise<VoiceService | null> {
    if (this.voice) return this.voice;
    if (this.voiceInit) return this.voiceInit;
    this.voiceInit = (async () => {
      try {
        // Recorded and played here; transcribed and spoken by the engines the
        // install binds to the Transcription and Speech lanes (/api/voice).
        const base = this.httpBase();
        const token = readCliSession()?.token;
        if (!base || !token) {
          this.pushMessage('system', 'Voice needs a signed-in connection to the server.');
          return null;
        }
        const target = { baseUrl: base, token };
        const status = await fetch(`${base}/api/voice/status`, { headers: { Authorization: `Bearer ${token}` } })
          .then((r) => r.json() as Promise<{ sttAvailable?: boolean; sttReason?: string | null; ttsAvailable?: boolean }>)
          .catch(() => null);
        if (!status?.sttAvailable) {
          this.pushMessage('system', `Voice unavailable: ${status?.sttReason ?? 'the server could not be asked'}`);
          return null;
        }
        const { VoiceService } = await import('./voice');
        this.voice = new VoiceService(target, status.ttsAvailable === true);
        return this.voice;
      } catch (err) {
        this.pushMessage('system', `Voice init failed: ${(err as Error).message}`);
        return null;
      } finally {
        // Clear the in-flight promise so a FAILED init can be retried on the next
        // press (e.g. after the user runs `octi setup`). On success this.voice is
        // set, so the cache-hit at the top short-circuits before this matters.
        this.voiceInit = null;
      }
    })();
    return this.voiceInit;
  }

  // ── Overlays ───────────────────────────────────────────────────

  /**
   * Sign in and reconnect as that user. The gateway connection carries the
   * principal, so the new identity only takes effect on a fresh connect.
   */
  private openLoginPrompt(): void {
    if (this.loginHandle) return;
    if (!this.gatewayUrl) {
      this.pushMessage('system', 'No gateway URL — cannot reach the login endpoint.');
      return;
    }
    const gatewayUrl = this.gatewayUrl;

    const close = () => {
      if (!this.loginHandle) return;
      this.loginHandle.hide();
      this.loginHandle = null;
      this.tui.setFocus(this.composer);
    };

    const { handle, prompt } = this.overlays.showLoginPrompt({
      username: readCliSession()?.username,
      onCancel: close,
      onSubmit: (credentials) => {
        loginWithPassword(gatewayUrl, credentials).then((result) => {
          if (!result.ok) {
            prompt.setError(result.error, { totpRequired: result.requiresTOTP });
            this.tui.requestRender();
            return;
          }
          close();
          this.pushMessage('system', `Signed in as ${result.session.username}. Reconnecting…`);
          // Past `close()` the overlay is gone, so a failure here has to reach
          // the transcript — reported into a hidden box it would leave the user
          // staring at "Reconnecting…" forever.
          this.adapter.reauthenticate()
            .then(() => this.pushMessage('system', 'Connected — this session now uses your account.'))
            .catch((err: unknown) => this.pushMessage(
              'system', `Signed in, but reconnecting failed: ${(err as Error).message}`));
        }).catch((err: unknown) => {
          prompt.setError((err as Error).message);
          this.tui.requestRender();
        });
      },
    });
    this.loginHandle = handle;
  }

  private remember(text: string): void {
    const entry = text.trim();
    if (!entry) return;
    this.inputHistory = [entry, ...this.inputHistory.filter(item => item !== entry)].slice(0, HISTORY_MAX);
  }

  /** Open a picker; one at a time. `onChoose` or `onCancel` runs after it closed. */
  private openPicker<T>(title: string, items: Array<{ value: T; label: string; description?: string }>, onChoose: (value: T) => void, preview?: (value: T) => string, emptyText?: string, onCancel?: () => void): FuzzyList<T> | null {
    if (this.pickerHandle) return null;
    const close = () => {
      this.pickerHandle?.hide();
      this.pickerHandle = null;
      // Closed while its list was still on the way: that answer is no longer wanted.
      if (this.loading) this.cancelledLists.push(this.loading.command);
      this.loading = null;
      this.tui.setFocus(this.composer);
      this.tui.requestRender();
    };
    const list = new FuzzyList<T>({
      title, items, emptyText, theme: getFuzzyListTheme(),
      preview: preview ? item => preview(item.value) : undefined,
      onSelect: item => { close(); onChoose(item.value); },
      onCancel: () => { close(); onCancel?.(); },
    });
    this.pickerHandle = this.overlays.showPicker(list);
    return list;
  }

  /** Re-point every later command and chat at another session and replay its transcript. */
  private resumeSession(id: string): void {
    this.sessionBeforeResume = this.sessionId;
    this.pendingFiles = [];
    this.replacement = null;
    this.replayAfter = null;
    this.setEditing(null);
    this.opensAt = null;
    this.forgetTurn();
    if (this.queue.size) this.pushMessage('system', `${this.queue.drain().length} queued message(s) dropped: they were for the previous session.`);
    const kept = this.keptRows().length + this.holding.size + [...this.kept.values()].filter(entry => entry.takeBack === 'edit').length;
    if (kept) this.pushMessage('system', `${kept} queued message(s) stay queued in the previous session and run there, also ones being taken back.`);
    // A take-back in flight: let the row start again there, not wait out its hold.
    for (const id of this.holding.keys()) this.adapter.queueRelease(this.sessionId, id);
    this.kept.clear(); this.serverQueue = []; this.queuedTurns.clear(); this.promoting.clear(); this.holding.clear(); this.dropped.clear(); this.stopCancels.clear(); this.clearDeferred(); this.listing = false; this.showKept();
    this.sessionId = id;
    this.folder.resume(id);
    this.showFolder();
    this.sessionUsed = true;
    this.listKept();
    this.older.reset();
    this.session.reset();
    // Not connected: replayed on connect instead.
    this.resumePending = !this.adapter.sendCommand('history');
  }

  /** `/sessions` or `/resume` alone: pick a session to resume; it opens at once and fills when the list arrives. */
  private openSessionPicker(): void {
    const list = this.openPicker<SessionRow>('Sessions', [], row => {
      if (row.id === this.sessionId) { this.pushMessage('system', 'That is this session.'); return; }
      this.resumeSession(row.id);
    }, sessionPreview, 'Loading sessions…');
    if (!list) return;
    if (!this.adapter.sendCommand('sessions')) { list.setItems([], 'Not connected: the sessions cannot be listed now.'); return; }
    this.loading = { command: 'sessions', list };
  }

  /** `/skills` alone: pick a skill, then how it is used. */
  private openSkillPicker(): void {
    const list = this.openPicker<SkillRow>('Skills', [], skill => {
      this.openPicker('How to use: ' + skill.name, SKILL_MODES.map(entry => ({ value: entry.mode, label: entry.label, description: entry.description })), mode => {
        this.pushMessage('user', `/skills ${skillCommand(skill, mode)}`);
        this.command('skills', { value: skillCommand(skill, mode) });
      });
    }, skill => `${skill.name}\nId: ${skill.id}\nNow: ${skill.mode}${skill.available ? '' : '\nNot available to you any more.'}\nEnter chooses Automatic, Always or This session.`, 'Loading skills…');
    if (!list) return;
    if (!this.adapter.sendCommand('skills')) { list.setItems([], 'Not connected: the skills cannot be listed now.'); return; }
    this.loading = { command: 'skills', list };
  }

  /** `/model` alone: pick the root agent's model for this session (the gateway's `/model <name>`). */
  private openModelPicker(): void {
    const list = this.openPicker<ModelPick>('Model for this session', [], choice => {
      this.pushMessage('user', `/model ${modelCommand(choice)}`);
      this.command('model', { value: modelCommand(choice) });
    }, choice => choice.kind === 'clear'
      ? 'Drop this session\'s choice: the root agent uses the configured default again.'
      : `${choice.model.name}\nModel: ${choice.model.modelId}\nProvider: ${choice.model.provider}${choice.model.isDefault ? '\nThe configured default.' : ''}\nEnter switches the root agent to it for this session; agents it delegates to keep their lane's model.`, 'Loading models…');
    if (!list) return;
    if (!this.adapter.sendCommand('model')) { list.setItems([], 'Not connected: the models cannot be listed now.'); return; }
    this.loading = { command: 'model', list };
  }

  /** The list a picker was waiting for arrived (or failed). */
  private fillPicker(event: Extract<AgentSessionEvent, { kind: 'command.result' }>): void {
    const loading = this.loading;
    this.loading = null;
    if (!loading) return;
    if (event.error) { loading.list.setItems([], `Could not load: ${event.error}`); this.tui.requestRender(); return; }
    if (loading.command === 'sessions') {
      this.sessionList = Array.isArray(event.data) ? event.data.filter(isSessionRow) : [];
      loading.list.setItems(sessionItems(this.sessionList, this.sessionId), 'No sessions yet.');
    } else if (loading.command === 'model') {
      if (isModelList(event.data)) loading.list.setItems(modelItems(event.data), 'No models you can use are enabled. Add one on the Models page.');
      else loading.list.setItems([], typeof event.result === 'string' && event.result ? event.result : 'The server sent no model list: it may be older than this terminal client.');
    } else {
      const parsed = parseSkillList(typeof event.result === 'string' ? event.result : '');
      if ('unreadable' in parsed) loading.list.setItems([], parsed.unreadable || 'The server sent no skill list.');
      else loading.list.setItems(skillItems(parsed.rows), 'No skills available.');
    }
    this.tui.requestRender();
  }

  /** Ctrl+R: find something sent before and put it back in the composer. */
  private openHistoryPicker(): void {
    const items = this.inputHistory.map(text => ({ value: text, label: text.split('\n')[0] ?? text, description: text.includes('\n') ? `+${text.split('\n').length - 1} lines` : undefined }));
    this.openPicker('Input history', items, text => { this.composer.setText(text); }, text => text, 'Nothing sent yet in this run');
  }

  private openCommandPalette(): void {
    if (this.paletteHandle) return;
    this.paletteHandle = this.overlays.showCommandPalette({
      onCommand: (commandName) => {
        this.closeCommandPalette();
        this.pushMessage('user', `/${commandName}`);
        this.handleCommand(commandName);
      },
      onCancel: () => this.closeCommandPalette(),
    });
  }

  private closeCommandPalette(): void {
    if (!this.paletteHandle) return;
    this.paletteHandle.hide();
    this.paletteHandle = null;
    this.tui.setFocus(this.composer);
  }

  private handleCommand(commandText: string): void {
    const parts = commandText.split(/\s+/);
    const name = parts[0];
    const value = parts.slice(1).join(' ').trim();
    const args: Record<string, string> | undefined = value ? { value } : undefined;

    // Gateway commands that open a picker when given nothing; with an
    // argument they go to the gateway as text (`/sessions list` lists).
    if (name === 'sessions' && !value) { this.openSessionPicker(); return; }
    if (name === 'skills' && !value) { this.openSkillPicker(); return; }
    if (name === 'model' && !value) { this.openModelPicker(); return; }

    // `/cost` is deliberately absent: it goes to the gateway, which reads the
    // cost log — the same totals the status bar shows, plus the input/output/
    // request split the old TUI-local counter never had.
    switch (name) {
      case 'attach':
        // The path as it was typed: a file name may hold several spaces, or unusual ones.
        void this.attachFile(commandText.slice(name.length).trim() || undefined); return;
      case 'edit':
        this.openEditPicker(); return;
      case 'retry':
        void this.tryAgain(); return;
      case 'branch':
        this.openBranchPicker(); return;
      case 'plan-hide':
        this.status.setPlanDetails(null); this.tui.requestRender(); return;
      case 'exit':
      case 'quit':
        this.quit();
        return;
      case 'hotkeys':
        this.pushMessage('system', this.hotkeysText());
        return;
      case 'export':
        this.exportTranscript(value);
        return;
      case 'scrollback':
        void this.dumpTranscript();
        return;
      case 'theme':
        this.setTheme(value);
        return;
      case 'find':
        this.openFindPicker(value); return;
      case 'followup':
        this.setFollowUp(value);
        return;
      case 'search':
        if (!this.search) { this.pushMessage('system', 'Transcript search needs the alternate screen; it is not available with --inline.'); return; }
        if (!this.search.isOpen()) this.search.toggle();
        return;
      case 'resume': {
        if (!value) { this.openSessionPicker(); return; }
        const n = Number(value);
        const row = Number.isInteger(n) && n >= 1
          ? this.sessionList[n - 1]
          : value ? this.sessionList.find((s) => s.id.startsWith(value)) : undefined;
        const id = row?.id ?? (/^[0-9a-f-]{36}$/i.test(value) ? value : undefined);
        if (!id) {
          this.pushMessage('system', `No session matches "${value}" — run /sessions first.`);
          return;
        }
        this.resumeSession(id);
        return;
      }
      case 'login':
        this.openLoginPrompt();
        return;
      case 'logout': {
        const session = readCliSession();
        clearCliSession();
        if (!session) {
          this.pushMessage('system', 'Not signed in. Use /login to sign in.');
          return;
        }
        this.pushMessage('system', `Signed out ${session.username}. Use /login to sign in again.`);
        // Drop the connection: it still carries the old principal.
        this.adapter.disconnect();
        return;
      }
      case 'whoami': {
        const session = readCliSession();
        this.pushMessage('system', session
          ? `${session.username}${session.isAdmin ? ' (admin)' : ''} · ${session.userId}`
            + (session.expiresAt ? ` · session expires ${new Date(session.expiresAt).toLocaleString()}` : '')
          : 'Not signed in. Use /login to sign in.');
        return;
      }
      case 'project': {
        if (!value) {
          void this.tellFolder();
        } else if (this.sessionUsed) {
          this.pushMessage('system', `Error: This conversation has started and keeps its project folder. To work in ${value}, start a new one: octi tui --project ${value}`);
        } else {
          this.projectPath = value;
          this.folder.choose(value);
          this.showFolder();
          configureLinks({ enabled: hyperlinksEnabled(), cwd: value });
          this.pushMessage('system', `Project set to: ${value}`);
        }
        return;
      }
      case 'workspace': {
        const current = this.adapter.getWorkspace();
        if (!value) {
          this.pushMessage('system', `Current workspace: ${current ?? '(default)'}`);
          return;
        }
        const next = value === '-' || value === 'default' ? null : value;
        this.pushMessage('system', `Switching workspace to ${next ?? '(default)'}…`);
        this.adapter.reconnectWithWorkspace(next).then(() => {
          this.pushMessage('system', `Workspace: ${next ?? '(default)'}`);
        }).catch((err: unknown) => {
          this.pushMessage('system', `Workspace switch failed: ${(err as Error).message}`);
        });
        return;
      }
      default:
        this.command(name, args);
    }
  }
}
