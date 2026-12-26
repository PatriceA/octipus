'use client';

import {
  ArrowUp,
  AudioLines,
  FileText,
  Image,
  Mic,
  Music,
  Paperclip,
  Square,
  X,
} from 'lucide-react';
import { composerAction, FOLLOW_UP_DESCRIPTION, FOLLOW_UP_LABEL, type FollowUpDefault, type FollowUpMode, LONG_PRESS_MS, modKeyLabel, MODIFIER_PREVIEW_MS, otherMode } from '@/lib/follow-up';
import { type Ref, useCallback, useEffect, useId, useImperativeHandle, useRef, useState, useSyncExternalStore } from 'react';
import type { RealtimeState } from '@/hooks/useVoiceRealtime';
import { randomId } from '@/lib/random-id';
import { api } from '@/lib/api';
import { useModules } from '@/lib/modules';
import type { TranscribeAnswer } from '@/lib/types/voice';
import { cn } from '@/lib/utils';
import { audioFormatOf, blobToBase64, microphoneError, startClipRecorder } from '@/lib/voice-audio';
import type { ProtectionLevel } from '../../../src/shared/protection';
import { AttachmentSensitivity } from './attachment-sensitivity';
import { AudioWaveform } from './audio-waveform';
import type { LinkDraft } from '@/lib/prompt-link';
import { useChatMemory, useSessionValue } from './use-session-value';

/** The browser's own speech recognition (Chrome, Edge, Safari). What it hears goes to the browser vendor. */
interface BrowserRecognition {
  continuous: boolean;
  interimResults: boolean;
  lang: string;
  onresult: ((event: { resultIndex: number; results: ArrayLike<ArrayLike<{ transcript: string }> & { isFinal: boolean }> }) => void) | null;
  onerror: ((event: { error: string }) => void) | null;
  onend: (() => void) | null;
  start(): void;
  stop(): void;
}
type BrowserRecognitionCtor = new () => BrowserRecognition;
const browserRecognition = (): BrowserRecognitionCtor | undefined => {
  const w = window as unknown as { SpeechRecognition?: BrowserRecognitionCtor; webkitSpeechRecognition?: BrowserRecognitionCtor };
  return w.SpeechRecognition ?? w.webkitSpeechRecognition;
};

const subscribeNoop = () => () => {};
/** What this browser can do for dictation: record a clip for the server, recognise speech itself, both or neither. */
const getDictationAbilities = () => {
  const record = typeof MediaRecorder !== 'undefined';
  const recognise = !!browserRecognition();
  return record && recognise ? 'both' : record ? 'record' : recognise ? 'browser' : 'none';
};
const getDictationAbilitiesServer = () => 'none' as const;

const BROWSER_DICTATION_LABEL = "Dictate with your browser's speech recognition (audio is sent to the browser vendor)";
/** A dictated clip is cut here. */
const DICTATION_MAX_MS = 120_000;

export interface Attachment {
  id: string;
  file: File;
  preview?: string;
  type: 'image' | 'file' | 'audio';
}

/** What a page can do to the composer from outside (an interactive answer's "Edit in composer"). */
export interface PromptInputHandle {
  /** Append `text` on a new line after the draft (never replacing it) and mark it as from that interactive answer. */
  insertDraft: (text: string, source: { inlineUiId: string; title?: string }) => void;
  /** Append a link's text (lib/prompt-link.ts) after the draft, with a note until it is sent or dismissed. */
  insertLink: (draft: LinkDraft) => void;
  /** Append plain `text` on a new line after the draft. */
  appendText: (text: string) => void;
  /** Attach files, as if the person had chosen them. */
  attachFiles: (files: File[]) => void;
}

interface PromptInputProps {
  onSend: (message: string, attachments?: Attachment[], options?: { inlineUiProvenance?: string; attachmentProtectionLevel?: ProtectionLevel; onUnsent?: () => void; followUp?: FollowUpMode }) => void;
  /**
   * A turn of this conversation runs (steering v2, S7): Enter sends with
   * `followUp.mode`, Mod+Enter with the other one, Mod+Shift+Enter steers
   * the first queued message, and Stop is offered.
   */
  turnRunning?: boolean;
  followUp?: FollowUpDefault;
  onFollowUpChange?: (scope: 'device' | 'session', mode: FollowUpMode | null) => void;
  /** Mod+Shift+Enter: steer the first queued message. Absent: none can be. */
  onSteerFirstQueued?: () => void;
  /** Stop the running turn. */
  onStop?: () => void;
  /** Files already attached from the workspace file viewer. */
  hasAttachedFiles?: boolean;
  /** The composer handle (`insertDraft`). */
  composerRef?: Ref<PromptInputHandle>;
  disabled?: boolean;
  /** Keep editing while the selected destination is being opened. */
  sendBlocked?: boolean;
  /** A running turn is steered by text only, so large pastes stay text then. */
  keepPastesInline?: boolean;
  /** The conversation dictated into: its protection level decides which engines may hear it. */
  sessionId?: string | null;
  placeholder?: string;
  /** Why the voice conversation could not start, shown under the input. */
  voiceError?: string | null;
  /**
   * Whether the server can hear (a speech-to-text engine runs): dictation is
   * transcribed there and the conversation toggle is offered. `null` = not
   * known yet, so nothing is offered that might send audio elsewhere.
   */
  voiceAvailable?: boolean | null;
  /** Hands-free voice conversation: talk, and the reply is spoken. */
  realtimeMode?: boolean;
  realtimeState?: RealtimeState;
  realtimePartial?: string;
  realtimeError?: string | null;
  /** Whether replies are spoken; false = no speech engine, replies are only shown. */
  realtimeSpeaks?: boolean | null;
  onToggleRealtimeMode?: () => void;
  /** Stop the reply being spoken. */
  onInterruptRealtime?: () => void;
}

function getAttachmentType(file: File): Attachment['type'] {
  if (file.type.startsWith('image/')) return 'image';
  if (file.type.startsWith('audio/')) return 'audio';
  return 'file';
}

function getAttachmentIcon(type: Attachment['type']) {
  switch (type) {
    case 'image':
      return Image;
    case 'audio':
      return Music;
    default:
      return FileText;
  }
}

function truncateFilename(name: string, maxLen = 20): string {
  if (name.length <= maxLen) return name;
  const ext = name.lastIndexOf('.');
  if (ext === -1) return name.slice(0, maxLen - 3) + '...';
  const extension = name.slice(ext);
  const base = name.slice(0, maxLen - extension.length - 3);
  return base + '...' + extension;
}

const ACCEPTED_TYPES =
  'image/*,audio/*,text/*,.pdf,.doc,.docx,.xls,.xlsx,.ppt,.pptx,.txt,.md,.log,.js,.jsx,.ts,.tsx,.py,.rs,.go,.java,.c,.cpp,.h,.sh,.sql,.json,.yaml,.yml,.toml,.xml,.csv,.tsv,.html,.css';

/** What the server takes per message (`POST /sessions/:id/attachments`). */
const MAX_FILES = 10;
const MAX_FILE_BYTES = 10 * 1024 * 1024;
/** From this size on, pasted text is attached as a file instead of typed in. */
const LARGE_PASTE_BYTES = 32 * 1024;

/** The files the server would take of `files`, with room for `room` more, and why the others were left out. */
function admitFiles(files: File[], room: number): { admitted: File[]; refused: string | null } {
  const reasons: string[] = [];
  const sound = files.filter((file) => {
    if (file.size === 0) reasons.push(`${file.name} is empty.`);
    else if (file.size > MAX_FILE_BYTES) reasons.push(`${file.name} is larger than 10 MB.`);
    else return true;
    return false;
  });
  if (sound.length > room) reasons.push(`A message takes at most ${MAX_FILES} files.`);
  return { admitted: sound.slice(0, Math.max(0, room)), refused: reasons.length ? reasons.join(' ') : null };
}

const MAX_HISTORY = 50;
/** The web client's own command; the server's list is the terminal's too. */
const BTW_COMMAND = { name: 'btw', description: 'Ask a side question: /btw <question>. It stays out of the conversation.' };
const EMPTY_ATTACHMENTS: Attachment[] = [];
const EMPTY_HISTORY: string[] = [];


const REALTIME_STATE_LABEL: Record<RealtimeState, string> = {
  idle: 'starting…',
  connecting: 'connecting…',
  listening: 'listening',
  thinking: 'thinking',
  speaking: 'speaking',
};

export default function PromptInput({
  onSend,
  hasAttachedFiles = false,
  disabled = false,
  sendBlocked = false,
  keepPastesInline = false,
  placeholder = 'Type a message...',
  realtimeMode = false,
  realtimeState = 'idle',
  realtimePartial = '',
  realtimeError = null,
  realtimeSpeaks = null,
  onToggleRealtimeMode,
  onInterruptRealtime,
  voiceError = null,
  voiceAvailable = null,
  composerRef,
  sessionId = null,
  turnRunning = false,
  followUp,
  onFollowUpChange,
  onSteerFirstQueued,
  onStop,
}: PromptInputProps) {
  const followUpMode: FollowUpMode = followUp?.mode ?? 'steer';
  // Holding the modifier shows what Mod+Enter would do (after a short hold,
  // so a shortcut that is only passing through does not flash the button).
  const [modifierHeld, setModifierHeld] = useState(false);
  const [sendMenu, setSendMenu] = useState(false);
  const longPress = useRef<{ timer: ReturnType<typeof setTimeout> | null; fired: boolean }>({ timer: null, fired: false });
  useEffect(() => {
    if (!turnRunning) return;
    let timer: ReturnType<typeof setTimeout> | null = null;
    const down = (event: KeyboardEvent) => {
      if ((event.key === 'Meta' || event.key === 'Control') && !timer) timer = setTimeout(() => setModifierHeld(true), MODIFIER_PREVIEW_MS);
    };
    const up = (event: KeyboardEvent) => {
      if (event.key !== 'Meta' && event.key !== 'Control') return;
      if (timer) clearTimeout(timer);
      timer = null;
      setModifierHeld(false);
    };
    const reset = () => { if (timer) clearTimeout(timer); timer = null; setModifierHeld(false); };
    window.addEventListener('keydown', down);
    window.addEventListener('keyup', up);
    window.addEventListener('blur', reset);
    return () => {
      reset();
      window.removeEventListener('keydown', down);
      window.removeEventListener('keyup', up);
      window.removeEventListener('blur', reset);
    };
  }, [turnRunning]);
  const shownMode: FollowUpMode = modifierHeld ? otherMode(followUpMode) : followUpMode;
  const [text, setText] = useSessionValue('text', sessionId, '');
  // The interactive answer a suggestion in the draft came from; sent with the
  // message (its chip in the transcript). Removable before sending.
  const [inlineUiSource, setInlineUiSource] = useSessionValue<{ inlineUiId: string; title?: string } | null>('inline-source', sessionId, null);
  const [linkNote, setLinkNote] = useSessionValue<Omit<LinkDraft, 'text'> | null>('link-note', sessionId, null);
  const [commands, setCommands] = useState<Array<{ name: string; description: string }>>([]);
  const [commandError, setCommandError] = useState(false);
  const [commandIndex, setCommandIndex] = useState(0);
  const [commandsDismissed, setCommandsDismissed] = useState(false);
  const commandListId = useId();
  const sendHintId = useId();
  const showCommands = !disabled && !commandsDismissed && /^\/[^\s]*$/.test(text);
  const matchingCommands = commands.filter(command => command.name.startsWith(text.slice(1).toLowerCase()));
  const selectedCommand = matchingCommands[commandIndex] ?? matchingCommands[0];
  const [attachments, setAttachments] = useSessionValue('uploads', sessionId, EMPTY_ATTACHMENTS);
  const [attachmentProtectionLevel, setAttachmentProtectionLevel] = useSessionValue<ProtectionLevel | ''>('attachment-protection', sessionId, '');
  const [filesRefused, setFilesRefused] = useState<string | null>(null);
  const hasFiles = attachments.length > 0 || hasAttachedFiles;
  const [previousSession, setPreviousSession] = useState(sessionId);
  // Only while protection levels are on does the level decide anything.
  const modules = useModules();
  const needsSensitivity = hasFiles && (modules.data?.enabled.includes('protection') ?? false);
  const [isDragging, setIsDragging] = useState(false);
  const [isListening, setIsListening] = useState(false);
  const [isTranscribing, setIsTranscribing] = useState(false);
  /** Why dictation did not work, shown under the input until the next attempt. */
  const [dictationError, setDictationError] = useState<string | null>(null);
  const [mediaStream, setMediaStream] = useState<MediaStream | null>(null);
  const [history, setHistory] = useSessionValue('prompt-history', sessionId, EMPTY_HISTORY);
  const [historyIndex, setHistoryIndex] = useState(-1);
  const [browsingHistory, setBrowsingHistory] = useState(false);
  if (previousSession !== sessionId) {
    setPreviousSession(sessionId);
    setHistoryIndex(-1);
    setBrowsingHistory(false);
  }

  useEffect(() => {
    if (!hasFiles) setAttachmentProtectionLevel('');
  }, [hasFiles, setAttachmentProtectionLevel]);

  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const fileInputRef = useRef<HTMLInputElement>(null);
  const recognitionRef = useRef<{ stop(): void } | null>(null);
  const { previewUrls } = useChatMemory();
  const dragCounterRef = useRef(0);
  const containerRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    if (!showCommands) return;
    let cancelled = false;
    api.get<{ commands: Array<{ name: string; description: string }> }>('/chat/commands')
      .then(result => { if (!cancelled) { setCommands([...result.commands, BTW_COMMAND]); setCommandError(false); } })
      .catch(() => { if (!cancelled) setCommandError(true); });
    return () => { cancelled = true; };
  }, [showCommands]);
  const selectCommand = useCallback((name: string) => {
    setText(`/${name} `);
    setBrowsingHistory(false);
    setHistoryIndex(-1);
    textareaRef.current?.focus();
  }, [setText]);

  // Auto-resize textarea
  const resizeTextarea = useCallback(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = 'auto';
    const lineHeight = 24;
    const maxHeight = lineHeight * 8;
    el.style.height = Math.min(el.scrollHeight, maxHeight) + 'px';
    el.style.overflowY = el.scrollHeight > maxHeight ? 'auto' : 'hidden';
  }, []);

  useEffect(() => {
    resizeTextarea();
  }, [text, resizeTextarea]);

  // Auto-focus on mount
  useEffect(() => {
    textareaRef.current?.focus();
  }, []);

  const addFiles = useCallback((files: FileList | File[]) => {
    const { admitted, refused } = admitFiles(Array.from(files), MAX_FILES - attachments.length);
    setFilesRefused(refused);
    if (!admitted.length) return;
    const newAttachments: Attachment[] = admitted.map((file) => {
      const type = getAttachmentType(file);
      const preview = type === 'image' ? URL.createObjectURL(file) : undefined;
      if (preview) previewUrls.add(preview);
      return {
        id: randomId(),
        file,
        preview,
        type,
      };
    });
    setAttachments((prev) => [...prev, ...newAttachments]);
    setAttachmentProtectionLevel('');
  }, [attachments.length, previewUrls, setAttachments, setAttachmentProtectionLevel]);

  const removeAttachment = useCallback((id: string) => {
    setFilesRefused(null);
    setAttachments((prev) => {
      const target = prev.find((a) => a.id === id);
      if (target?.preview) {
        URL.revokeObjectURL(target.preview);
        previewUrls.delete(target.preview);
      }
      return prev.filter((a) => a.id !== id);
    });
  }, [previewUrls, setAttachments]);

  const handleSend = useCallback((followUpChoice?: FollowUpMode) => {
    const trimmed = text.trim();
    if (!trimmed && !hasFiles) return;
    if (disabled || sendBlocked || needsSensitivity && attachmentProtectionLevel === '') return;

    if (trimmed) {
      setHistory((prev) => {
        const updated = [...prev, trimmed];
        return updated.slice(-MAX_HISTORY);
      });
    }
    setHistoryIndex(-1);
    setBrowsingHistory(false);

    onSend(trimmed, attachments.length > 0 ? attachments : undefined, {
      ...(inlineUiSource ? { inlineUiProvenance: inlineUiSource.inlineUiId } : {}),
      ...(needsSensitivity && attachmentProtectionLevel !== '' ? { attachmentProtectionLevel } : {}),
      ...(followUpChoice ? { followUp: followUpChoice } : {}),
      onUnsent: () => queueMicrotask(() => {
        setText(current => trimmed && current ? `${trimmed}\n\n${current}` : trimmed || current);
        setAttachments(current => [...attachments.map(attachment => {
          if (!attachment.preview) return attachment;
          const preview = URL.createObjectURL(attachment.file);
          previewUrls.add(preview);
          return { ...attachment, preview };
        }), ...current]);
        setAttachmentProtectionLevel(current => current || attachmentProtectionLevel);
        setInlineUiSource(current => current ?? inlineUiSource);
      }),
    });
    setText('');
    setFilesRefused(null);
    for (const attachment of attachments) {
      if (!attachment.preview) continue;
      URL.revokeObjectURL(attachment.preview);
      previewUrls.delete(attachment.preview);
    }
    setAttachments(EMPTY_ATTACHMENTS);
    setAttachmentProtectionLevel('');
    setInlineUiSource(null);
    setLinkNote(null);

    setTimeout(() => {
      if (textareaRef.current) {
        textareaRef.current.style.height = 'auto';
        textareaRef.current.focus();
      }
    }, 0);
  }, [text, attachments, disabled, sendBlocked, onSend, inlineUiSource, hasFiles, needsSensitivity, attachmentProtectionLevel, previewUrls, setHistory, setText, setAttachments, setAttachmentProtectionLevel, setInlineUiSource, setLinkNote]);

  useImperativeHandle(composerRef, () => ({
    insertDraft: (inserted, source) => {
      setText((prev) => (prev.trim() ? `${prev}\n${inserted}` : inserted));
      setInlineUiSource(source);
      // The user clicked "Edit in composer": moving focus here is theirs.
      setTimeout(() => textareaRef.current?.focus(), 0);
    },
    appendText: (inserted) => {
      setText((prev) => (prev.trim() ? `${prev}\n${inserted}` : inserted));
      setTimeout(() => textareaRef.current?.focus(), 0);
    },
    insertLink: ({ text: inserted, ...note }) => {
      setText((prev) => (prev.trim() ? `${prev}\n${inserted}` : inserted));
      setLinkNote(note);
    },
    attachFiles: addFiles,
  }), [addFiles, setText, setInlineUiSource, setLinkNote]);

  const handleKeyDown = useCallback(
    (e: React.KeyboardEvent<HTMLTextAreaElement>) => {
      if (e.nativeEvent.isComposing) return;
      if (showCommands) {
        if (e.key === 'Escape') {
          e.preventDefault();
          setCommandsDismissed(true);
          return;
        }
        if (matchingCommands.length && (e.key === 'ArrowDown' || e.key === 'ArrowUp')) {
          e.preventDefault();
          const index = matchingCommands.indexOf(selectedCommand);
          setCommandIndex((index + (e.key === 'ArrowDown' ? 1 : -1) + matchingCommands.length) % matchingCommands.length);
          return;
        }
        if (selectedCommand && (e.key === 'Tab' || (e.key === 'Enter' && !e.shiftKey && text !== `/${selectedCommand.name}`))) {
          e.preventDefault();
          selectCommand(selectedCommand.name);
          return;
        }
      }
      // Enter sends; while a turn runs Mod+Enter does the other follow-up
      // and Mod+Shift+Enter steers the first queued message.
      const action = composerAction(e, turnRunning, followUpMode);
      if (action) {
        e.preventDefault();
        if (action === 'steer-first-queued') onSteerFirstQueued?.();
        else handleSend(action === 'send' ? undefined : action);
        return;
      }

      // History navigation
      if (e.key === 'ArrowUp' && history.length > 0) {
        const el = textareaRef.current;
        const atStart = el?.selectionStart === 0 && el?.selectionEnd === 0;
        const isEmpty = text.length === 0;

        if (isEmpty || atStart) {
          e.preventDefault();
          const newIndex =
            historyIndex === -1
              ? history.length - 1
              : Math.max(0, historyIndex - 1);
          setHistoryIndex(newIndex);
          setText(history[newIndex]);
          setBrowsingHistory(true);
        }
      }

      if (e.key === 'ArrowDown' && browsingHistory) {
        e.preventDefault();
        if (historyIndex < history.length - 1) {
          const newIndex = historyIndex + 1;
          setHistoryIndex(newIndex);
          setText(history[newIndex]);
        } else {
          setHistoryIndex(-1);
          setText('');
          setBrowsingHistory(false);
        }
      }
    },
    [handleSend, history, historyIndex, text, browsingHistory, showCommands, matchingCommands, selectedCommand, selectCommand, setText, turnRunning, followUpMode, onSteerFirstQueued]
  );

  // Pasted files are attached, and so is a large piece of text.
  const handlePaste = useCallback(
    (e: React.ClipboardEvent) => {
      const items = e.clipboardData?.items;
      if (!items) return;

      const files: File[] = [];
      for (let i = 0; i < items.length; i++) {
        const file = items[i].kind === 'file' ? items[i].getAsFile() : null;
        if (file) files.push(file);
      }

      if (files.length > 0) {
        e.preventDefault();
        addFiles(files);
        return;
      }

      // With no room for another file the text is pasted as usual.
      if (keepPastesInline || attachments.length >= MAX_FILES) return;
      const text = e.clipboardData.getData('text/plain');
      // A character is at most 3 bytes of UTF-8 per unit of `length`.
      if (text.length * 3 < LARGE_PASTE_BYTES) return;
      const earlier = attachments.filter((a) => a.file.name.startsWith('pasted-text')).length;
      const file = new File([text], `pasted-text${earlier ? `-${earlier + 1}` : ''}.txt`, { type: 'text/plain' });
      if (file.size < LARGE_PASTE_BYTES) return;
      e.preventDefault();
      addFiles([file]);
    },
    [addFiles, attachments, keepPastesInline]
  );

  // Drag and drop handlers
  const handleDragEnter = useCallback((e: React.DragEvent) => {
    e.preventDefault();
    e.stopPropagation();
    dragCounterRef.current++;
    if (e.dataTransfer.types.includes('Files')) {
      setIsDragging(true);
    }
  }, []);

  const handleDragLeave = useCallback((e: React.DragEvent) => {
    e.preventDefault();
    e.stopPropagation();
    dragCounterRef.current--;
    if (dragCounterRef.current === 0) {
      setIsDragging(false);
    }
  }, []);

  const handleDragOver = useCallback((e: React.DragEvent) => {
    e.preventDefault();
    e.stopPropagation();
  }, []);

  const handleDrop = useCallback(
    (e: React.DragEvent) => {
      e.preventDefault();
      e.stopPropagation();
      dragCounterRef.current = 0;
      setIsDragging(false);

      if (e.dataTransfer.files?.length) {
        addFiles(e.dataTransfer.files);
      }
    },
    [addFiles]
  );

  // Dictation. When the server can hear, the clip is recorded here and
  // transcribed there, by the engine the install chose (which may be a
  // private one). The browser's own recognition sends the audio to the
  // browser vendor, so it is used only when the server has no engine at all,
  // and the button says so.
  const dictationAbilities = useSyncExternalStore(subscribeNoop, getDictationAbilities, getDictationAbilitiesServer);
  const canRecord = dictationAbilities === 'both' || dictationAbilities === 'record';
  const canRecognise = dictationAbilities === 'both' || dictationAbilities === 'browser';
  const dictation: 'server' | 'browser' | 'none' =
    voiceAvailable === true ? (canRecord ? 'server' : 'none')
      : voiceAvailable === false && canRecognise ? 'browser'
        : 'none';

  const dictateWithServer = useCallback(async () => {
    let recorder: Awaited<ReturnType<typeof startClipRecorder>>;
    try {
      recorder = await startClipRecorder(DICTATION_MAX_MS);
    } catch (err) {
      setDictationError(microphoneError(err));
      return;
    }
    setMediaStream(recorder.stream);
    setIsListening(true);
    recognitionRef.current = recorder;
    try {
      const clip = await recorder.done;
      setMediaStream(null);
      setIsListening(false);
      if (clip.size === 0) {
        setDictationError('Nothing was recorded.');
        return;
      }
      setIsTranscribing(true);
      const answer = await api.post<TranscribeAnswer>('/voice/transcribe', {
        audio: await blobToBase64(clip),
        format: audioFormatOf(clip.type),
        ...(sessionId ? { sessionId } : {}),
      });
      // A transcription that failed answers 200 with `error`.
      if (answer.error) setDictationError(`Dictation failed: ${answer.error}`);
      else if (answer.text) setText((prev) => (prev ? `${prev} ${answer.text}` : answer.text ?? ''));
      else setDictationError('No speech was heard in the recording.');
    } catch (err) {
      setDictationError(`Dictation failed: ${err instanceof Error ? err.message : String(err)}`);
    } finally {
      setMediaStream(null);
      setIsListening(false);
      setIsTranscribing(false);
    }
  }, [sessionId, setText]);

  const dictateWithBrowser = useCallback(() => {
    const Recognition = browserRecognition();
    if (!Recognition) {
      setDictationError('This browser has no speech recognition.');
      return;
    }
    const recognition = new Recognition();
    recognition.continuous = true;
    recognition.interimResults = true;
    recognition.lang = navigator.language || 'en-US';

    let finalTranscript = text;
    recognition.onresult = (event) => {
      let interim = '';
      for (let i = event.resultIndex; i < event.results.length; i++) {
        const transcript = event.results[i][0].transcript;
        if (event.results[i].isFinal) finalTranscript += transcript;
        else interim += transcript;
      }
      setText(finalTranscript + interim);
    };
    recognition.onerror = (event) => {
      setIsListening(false);
      // 'no-speech' is the recogniser's own timeout after silence, and 'aborted' is the stop button.
      if (event.error === 'no-speech' || event.error === 'aborted') return;
      setDictationError(event.error === 'not-allowed' || event.error === 'service-not-allowed'
        ? 'The microphone is blocked. Allow it for this site in the browser, then try again.'
        : `The browser's speech recognition failed: ${event.error}`);
    };
    recognition.onend = () => setIsListening(false);

    recognitionRef.current = recognition;
    try {
      recognition.start();
      setIsListening(true);
    } catch (err) {
      setIsListening(false);
      setDictationError(`The browser's speech recognition could not start: ${err instanceof Error ? err.message : String(err)}`);
    }
  }, [text, setText]);

  const toggleVoice = useCallback(() => {
    if (isListening) {
      recognitionRef.current?.stop();
      return;
    }
    setDictationError(null);
    if (dictation === 'server') void dictateWithServer();
    else if (dictation === 'browser') dictateWithBrowser();
  }, [isListening, dictation, dictateWithServer, dictateWithBrowser]);

  // Cleanup speech recognition on unmount
  useEffect(() => {
    return () => {
      recognitionRef.current?.stop();
    };
  }, []);

  const canSend = (text.trim().length > 0 || hasFiles) && !disabled && !sendBlocked && (!needsSensitivity || attachmentProtectionLevel !== '');

  return (
    <div
      ref={containerRef}
      className={cn(
        'session-prompt-input relative rounded-xl ring-1 bg-surface-container-highest p-3 transition-colors',
        browsingHistory
          ? 'ring-primary'
          : 'ring-outline-variant/10',
        disabled && 'opacity-60 pointer-events-none'
      )}
      onDragEnter={handleDragEnter}
      onDragLeave={handleDragLeave}
      onDragOver={handleDragOver}
      onDrop={handleDrop}
    >
      {showCommands && (
        <div className="absolute bottom-full left-0 right-0 z-30 mb-2 rounded-xl bg-surface-container-highest p-2 shadow-lg ring-1 ring-outline-variant/30">
          <div className="px-2 py-1 text-xs text-on-surface-variant">Commands · ↑↓ choose · Tab complete · Esc close</div>
          <div id={commandListId} role="listbox" aria-label="Chat commands" className="max-h-64 overflow-y-auto">
            {matchingCommands.map(command => (
              <button key={command.name} id={`${commandListId}-${command.name}`} type="button" role="option"
                aria-selected={command === selectedCommand} tabIndex={-1}
                ref={element => { if (command === selectedCommand) element?.scrollIntoView({ block: 'nearest' }); }}
                onMouseDown={event => event.preventDefault()}
                onClick={() => selectCommand(command.name)}
                className={cn('flex w-full flex-col rounded-lg px-3 py-2 text-left text-sm', command === selectedCommand && 'bg-primary/10')}
              >
                <span className="font-medium text-on-surface">/{command.name}</span>
                <span className="text-xs text-on-surface-variant">{command.description}</span>
              </button>
            ))}
          </div>
          {(commandError || !matchingCommands.length) && <p role="status" className="px-3 py-2 text-sm text-on-surface-variant">
            {commandError ? 'Could not load commands. Type /help or reopen this menu to retry.' : commands.length ? 'No matching commands.' : 'Loading commands…'}
          </p>}
        </div>
      )}
      {/* Drop zone overlay */}
      {isDragging && (
        <div className="absolute inset-0 z-10 flex items-center justify-center rounded-xl border-2 border-dashed border-primary bg-primary/10">
          <p className="text-sm font-medium text-primary">
            Drop files here
          </p>
        </div>
      )}

      {/* Attachment bar */}
      {inlineUiSource && (
        <div className="mb-2 flex items-center gap-1.5 text-xs text-on-surface-variant" data-testid="composer-inline-ui-source">
          <span className="rounded-full bg-surface-container-high px-2 py-0.5">
            from interactive answer{inlineUiSource.title ? ` “${inlineUiSource.title}”` : ''}
          </span>
          <button type="button" onClick={() => setInlineUiSource(null)} className="underline" aria-label="Remove the interactive-answer source">remove</button>
        </div>
      )}
      {linkNote && (
        <div role="note" className="mb-2 flex flex-wrap items-center gap-1.5 text-xs text-on-surface-variant" data-testid="composer-link-note">
          <span>
            This text came from a link. Read it before you send it.
            {linkNote.hidden > 0 && ` ${linkNote.hidden} hidden ${linkNote.hidden === 1 ? 'character was' : 'characters were'} removed.`}
            {linkNote.cut && ' It was too long and has been cut.'}
          </span>
          <button type="button" onClick={() => setLinkNote(null)} className="underline" aria-label="Dismiss the link note">dismiss</button>
        </div>
      )}
      {filesRefused && <p role="alert" className="mb-2 text-xs text-error">Not attached: {filesRefused}</p>}
      {attachments.length > 0 && (
        <div className="mb-2 flex gap-2 overflow-x-auto pb-1">
          {attachments.map((attachment) => {
            const Icon = getAttachmentIcon(attachment.type);
            return (
              <div
                key={attachment.id}
                className="flex shrink-0 items-center gap-1.5 rounded-lg bg-surface-container-high px-2 py-1 text-xs"
              >
                {attachment.type === 'image' && attachment.preview ? (
                  <img
                    src={attachment.preview}
                    alt={attachment.file.name}
                    className="h-16 w-16 rounded object-cover"
                  />
                ) : (
                  <Icon className="h-4 w-4 text-on-surface-variant" />
                )}
                <span title={attachment.file.name} className="max-w-[120px] truncate text-on-surface-variant">
                  {truncateFilename(attachment.file.name)}
                </span>
                <button
                  type="button"
                  onClick={() => removeAttachment(attachment.id)}
                  aria-label={`Remove ${attachment.file.name}`}
                  className="rounded p-0.5 text-on-surface-variant hover:bg-surface-container-highest hover:text-on-surface"
                >
                  <X className="h-3 w-3" />
                </button>
              </div>
            );
          })}
        </div>
      )}

      {needsSensitivity && (
        <AttachmentSensitivity level={attachmentProtectionLevel} onChange={setAttachmentProtectionLevel}
          status={modules.data?.protection} disabled={disabled} />
      )}

      {/* Input row */}
      <div className="flex items-center gap-2">
        <textarea
          ref={textareaRef}
          value={text}
          aria-controls={showCommands ? commandListId : undefined}
          aria-autocomplete="list"
          aria-activedescendant={showCommands && selectedCommand ? `${commandListId}-${selectedCommand.name}` : undefined}
          onChange={(e) => {
            setText(e.target.value);
            setCommandIndex(0);
            setCommandsDismissed(false);
            if (browsingHistory) {
              setBrowsingHistory(false);
              setHistoryIndex(-1);
            }
          }}
          onKeyDown={handleKeyDown}
          onPaste={handlePaste}
          placeholder={placeholder}
          rows={1}
          className="flex-1 resize-none bg-transparent text-sm text-on-surface outline-hidden placeholder:text-on-surface-variant"
          style={{ overflowY: 'hidden' }}
          disabled={disabled}
        />

        {/* Hidden file input */}
        <input
          ref={fileInputRef}
          type="file"
          accept={ACCEPTED_TYPES}
          multiple
          className="hidden"
          onChange={(e) => {
            if (e.target.files?.length) {
              addFiles(e.target.files);
              e.target.value = '';
            }
          }}
        />

        {/* Paperclip button */}
        <button
          type="button"
          onClick={() => fileInputRef.current?.click()}
          className="rounded-lg p-2 text-on-surface-variant transition-colors hover:bg-surface-container-high hover:text-on-surface"
          title="Attach files"
        >
          <Paperclip className="h-4 w-4" />
        </button>

        {/* Dictation — mic button / waveform+stop / transcribing */}
        {dictation !== 'none' && !isListening && !isTranscribing && (
          <button
            type="button"
            onClick={toggleVoice}
            className="rounded-lg p-2 text-on-surface-variant transition-colors hover:bg-surface-container-high hover:text-on-surface"
            title={dictation === 'browser' ? BROWSER_DICTATION_LABEL : 'Dictate'}
            aria-label={dictation === 'browser' ? BROWSER_DICTATION_LABEL : 'Dictate'}
            data-testid="dictate-button"
            data-dictation={dictation}
          >
            <Mic className="h-4 w-4" />
          </button>
        )}

        {/* Recording: waveform + stop button */}
        {isListening && mediaStream && (
          <div className="flex items-center gap-2">
            <div className="flex items-center gap-1.5 rounded-lg bg-error/10 px-2 py-1">
              <span className="dot dot-err dot-live text-error" />
              <AudioWaveform stream={mediaStream} className="h-8 w-32 opacity-80" />
            </div>
            <button
              type="button"
              onClick={() => recognitionRef.current?.stop()}
              className="rounded-lg bg-error/20 p-2 text-error transition-colors hover:bg-error/30"
              title="Stop recording"
            >
              <Square className="h-4 w-4 fill-current" />
            </button>
          </div>
        )}

        {/* The browser's own recognition is listening — simpler indicator */}
        {isListening && !mediaStream && (
          <button
            type="button"
            onClick={toggleVoice}
            className="relative rounded-lg p-2 text-error hover:bg-error/10"
            title="Stop listening"
          >
            <Mic className="h-4 w-4" />
            <span className="absolute inset-0 animate-ping rounded-lg border border-error opacity-30" />
          </button>
        )}

        {/* Transcribing indicator */}
        {isTranscribing && (
          <div className="flex items-center gap-1.5 rounded-lg bg-primary/10 px-3 py-1.5">
            <span className="dot dot-live text-primary bg-primary h-1.5 w-1.5" />
            <span className="text-xs text-accent animate-pulse">transcribing<span className="term-caret" /></span>
          </div>
        )}

        {/* Voice conversation toggle (hands-free) — offered when the server can hear */}
        {onToggleRealtimeMode && (voiceAvailable === true || realtimeMode) && (
          <button
            type="button"
            onClick={onToggleRealtimeMode}
            className={cn(
              'rounded-lg p-2 transition-colors',
              realtimeMode
                ? 'bg-primary/15 text-primary hover:bg-primary/25'
                : 'text-on-surface-variant hover:bg-surface-container-high hover:text-on-surface'
            )}
            title={realtimeMode ? 'Exit voice conversation' : 'Start voice conversation'}
            aria-label={realtimeMode ? 'Exit voice conversation' : 'Start voice conversation'}
            aria-pressed={realtimeMode}
          >
            <AudioLines className="h-4 w-4" />
          </button>
        )}

        {/* Voice conversation: its state and what is being said, or what went wrong */}
        {realtimeMode && (
          <div
            role="status"
            data-testid="voice-conversation-status"
            data-state={realtimeState}
            className={cn('flex items-start gap-1.5 rounded-lg px-3 py-2 max-w-[32rem]', realtimeError ? 'bg-error/10' : 'bg-primary/10')}
          >
            <span className={cn('dot dot-live h-1.5 w-1.5 mt-1.5 shrink-0', realtimeError ? 'text-error bg-error' : 'text-primary bg-primary')} />
            <span className={cn('text-sm leading-snug line-clamp-4 break-words', realtimeError ? 'text-error' : 'text-accent')}>
              {realtimeError
                || realtimePartial
                || (realtimeState === 'listening' && realtimeSpeaks === false ? 'Listening only — no speech engine' : REALTIME_STATE_LABEL[realtimeState])}
              {!realtimeError && <span className="term-caret" />}
            </span>
            {realtimeState === 'speaking' && onInterruptRealtime && (
              <button
                type="button"
                onClick={onInterruptRealtime}
                className="shrink-0 rounded p-1 text-primary hover:bg-primary/15"
                title="Stop speaking"
                aria-label="Stop speaking"
              >
                <Square className="h-3 w-3 fill-current" />
              </button>
            )}
          </div>
        )}

        {/* Stop the running turn (its unread steers come back to the composer). */}
        {turnRunning && onStop && (
          <button type="button" onClick={onStop} aria-label="Stop" title="Stop the running turn"
            className="rounded-lg p-2 text-on-surface-variant transition-colors hover:bg-surface-container-high hover:text-on-surface">
            <Square className="h-4 w-4 fill-current" aria-hidden />
          </button>
        )}

        {/* What Enter does while a turn runs, and where to change it. */}
        {turnRunning && onFollowUpChange && (
          <FollowUpSetting followUp={followUp} onChange={onFollowUpChange} />
        )}

        {/* Send button. While a turn runs it says what it will do; a long
            press on touch offers both. */}
        <div className="relative">
          <button
            type="button"
            onClick={() => {
              if (longPress.current.fired) { longPress.current.fired = false; return; }
              handleSend(turnRunning ? shownMode : undefined);
            }}
            onPointerDown={(event) => {
              if (!turnRunning || event.pointerType !== 'touch') return;
              longPress.current.fired = false;
              longPress.current.timer = setTimeout(() => { longPress.current.fired = true; setSendMenu(true); }, LONG_PRESS_MS);
            }}
            onPointerUp={() => { if (longPress.current.timer) clearTimeout(longPress.current.timer); longPress.current.timer = null; }}
            onPointerCancel={() => { if (longPress.current.timer) clearTimeout(longPress.current.timer); longPress.current.timer = null; }}
            onContextMenu={(event) => { if (turnRunning) event.preventDefault(); }}
            disabled={!canSend}
            data-follow-up={turnRunning ? shownMode : undefined}
            aria-label="Send message"
            aria-describedby={turnRunning ? sendHintId : undefined}
            className={cn(
              'flex items-center gap-1 rounded-lg p-2 transition-colors',
              canSend
                ? 'bg-primary text-on-primary hover:bg-primary-dim'
                : 'bg-surface-container-high text-on-surface-variant'
            )}
            // Stable: scripts and the live tests find the button by it. What it
            // does while a turn runs is its label and its description.
            title="Send message"
          >
            <ArrowUp className="h-4 w-4" aria-hidden />
            {turnRunning && <span className="pr-0.5 text-xs font-medium" aria-hidden>{FOLLOW_UP_LABEL[shownMode]}</span>}
          </button>
          {turnRunning && <span id={sendHintId} className="sr-only">{`${FOLLOW_UP_LABEL[shownMode]}: ${FOLLOW_UP_DESCRIPTION[shownMode]}. ${modKeyLabel()}+Enter: ${FOLLOW_UP_LABEL[otherMode(shownMode)]}.`}</span>}
          {sendMenu && (
            <div role="menu" aria-label="Send as" className="absolute bottom-full right-0 z-20 mb-2 w-56 rounded-xl border border-outline-variant/40 bg-surface-container-high p-1 shadow-lg">
              {(['steer', 'queue'] as const).map((mode) => (
                <button key={mode} type="button" role="menuitem" disabled={!canSend}
                  onClick={() => { setSendMenu(false); handleSend(mode); }}
                  className="flex w-full flex-col items-start rounded-lg px-3 py-2 text-left hover:bg-surface-container-highest disabled:opacity-50">
                  <span className="text-sm text-on-surface">{FOLLOW_UP_LABEL[mode]}</span>
                  <span className="text-xs text-on-surface-variant">{FOLLOW_UP_DESCRIPTION[mode]}</span>
                </button>
              ))}
              <button type="button" role="menuitem" onClick={() => setSendMenu(false)}
                className="w-full rounded-lg px-3 py-1.5 text-left text-xs text-on-surface-variant hover:bg-surface-container-highest">Cancel</button>
            </div>
          )}
        </div>
      </div>

      {(dictationError || voiceError) && (
        <p role="alert" data-testid="composer-voice-error" className="mt-2 flex items-start gap-2 text-xs text-error">
          <span className="min-w-0 break-words">{dictationError || voiceError}</span>
          {dictationError && (
            <button type="button" onClick={() => setDictationError(null)} className="shrink-0 underline" aria-label="Dismiss the dictation error">dismiss</button>
          )}
        </p>
      )}
    </div>
  );
}

/** What Enter does while a turn runs: on this device, or for this conversation only. */
function FollowUpSetting({ followUp, onChange }: { followUp?: FollowUpDefault; onChange: (scope: 'device' | 'session', mode: FollowUpMode | null) => void }) {
  const [open, setOpen] = useState(false);
  const mode = followUp?.mode ?? 'steer';
  const scope = followUp?.session ? 'session' : 'device';
  return (
    <div className="relative">
      <button type="button" aria-haspopup="dialog" aria-expanded={open} onClick={() => setOpen((v) => !v)}
        title={`While a turn runs, Enter: ${FOLLOW_UP_LABEL[mode]} (${FOLLOW_UP_DESCRIPTION[mode].toLowerCase()}). ${modKeyLabel()}+Enter: ${FOLLOW_UP_LABEL[otherMode(mode)]}.`}
        className="rounded-lg px-2 py-1.5 text-xs text-on-surface-variant transition-colors hover:bg-surface-container-high hover:text-on-surface">
        Enter: {FOLLOW_UP_LABEL[mode]}
      </button>
      {open && (
        <div role="dialog" aria-label="Follow-up default" className="absolute bottom-full right-0 z-20 mb-2 w-72 rounded-xl border border-outline-variant/40 bg-surface-container-high p-3 text-sm shadow-lg"
          onKeyDown={(event) => { if (event.key === 'Escape') setOpen(false); }}>
          <fieldset>
            <legend className="mb-1 text-xs font-medium text-on-surface-variant">While a turn runs, Enter</legend>
            {(['steer', 'queue'] as const).map((value) => (
              <label key={value} className="flex items-start gap-2 py-1">
                <input type="radio" name="follow-up-mode" checked={mode === value}
                  onChange={() => onChange(scope, value)} className="mt-1" />
                <span><span className="text-on-surface">{FOLLOW_UP_LABEL[value]}</span>
                  <span className="block text-xs text-on-surface-variant">{FOLLOW_UP_DESCRIPTION[value]}</span></span>
              </label>
            ))}
          </fieldset>
          <label className="mt-2 flex items-center gap-2 text-xs text-on-surface-variant">
            <input type="checkbox" checked={scope === 'session'}
              onChange={(event) => {
                if (event.target.checked) onChange('session', mode);
                else onChange('session', null);
              }} />
            Only for this conversation
          </label>
          <p className="mt-2 text-xs text-on-surface-variant">{modKeyLabel()}+Enter does the other one. {modKeyLabel()}+Shift+Enter steers the first queued message.</p>
        </div>
      )}
    </div>
  );
}
