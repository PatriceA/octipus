'use client';

import { Check, Copy } from 'lucide-react';
import { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { useQuery } from '@tanstack/react-query';
import ReactMarkdown, { defaultUrlTransform, type Components } from 'react-markdown';
import remarkGfm from 'remark-gfm';
import { api, ApiError } from '@/lib/api';
import { AuthedImage } from '@/components/ui/authed-image';
import { DocumentDownload, documentDownloadId } from '@/components/ui/document-download';
import { copyText } from '@/lib/clipboard';
import { remarkWikilink } from '@/lib/remark-wikilink';
import { remarkTodoMarker } from '@/lib/remark-todo-marker';
import { pointsHere, remoteImage } from '@/lib/remote-content';
import { localFileLink } from '../../../src/shared/local-file-link';
import { taskLineAt } from '../../../src/shared/note-text';
import { cn } from '@/lib/utils';

// ---------------------------------------------------------------------------
// Shared markdown rendering.
//
// Extracted from the chat timeline so every surface that shows markdown —
// chat messages, Deep Research reports, the document/file preview, notes —
// renders it the same way instead of dumping raw `*`/`#`/`|` characters.
// remark-gfm adds tables, task lists, strikethrough and autolinks; code
// fences route through CodeBlock so the copy button stays consistent.
// ---------------------------------------------------------------------------

/** Local paths in an authenticated transcript are checked in that session's file scope. */
export const MarkdownFileSession = createContext<string | undefined>(undefined);

function LocalFileReference({ path, onOpen, children }: { path: string; onOpen: (path: string) => void; children: ReactNode }) {
  const sessionId = useContext(MarkdownFileSession);
  const anchor = useRef<HTMLSpanElement>(null);
  const [visible, setVisible] = useState(false);
  useEffect(() => {
    if (!sessionId || !anchor.current || typeof IntersectionObserver === 'undefined') return;
    const observer = new IntersectionObserver(entries => {
      if (entries.some(entry => entry.isIntersecting)) {
        setVisible(true);
        observer.disconnect();
      }
    });
    observer.observe(anchor.current);
    return () => observer.disconnect();
  }, [sessionId]);

  const { data, isError } = useQuery({
    queryKey: ['session-file-access', api.getWorkspaceId(), sessionId, path],
    queryFn: () => api.get<{ readable: boolean }>(
      `/sessions/${sessionId}/files/access?path=${encodeURIComponent(path)}`,
      { retryRateLimit: false },
    ),
    enabled: !!sessionId && visible,
    retry: (count, error) => count === 0 && error instanceof ApiError && error.status === 429,
    retryDelay: (_, error) => error instanceof ApiError ? error.retryAfterMs : 0,
    staleTime: 30_000,
    refetchOnWindowFocus: false,
  });

  return <span ref={anchor}>
    {!sessionId || data?.readable === true
      ? <button type="button" onClick={() => onOpen(path)} className="text-primary underline hover:opacity-80" title={`Open ${path}`}>{children}</button>
      : <span title={path}>{children}{(data?.readable === false || isError) && (
        <span className="text-xs text-on-surface-variant">{isError ? ' (could not verify access)' : ' (unavailable in this session)'}</span>
      )}</span>}
  </span>;
}

/** Copies `text` and says whether that worked. */
export function CopyButton({ text, label, className }: { text: string; label: string; className?: string }) {
  const [copy, setCopy] = useState<'copied' | 'failed' | null>(null);

  useEffect(() => {
    if (!copy) return;
    const timer = setTimeout(() => setCopy(null), 2000);
    return () => clearTimeout(timer);
  }, [copy]);

  const handleCopy = useCallback(() => {
    copyText(text).then(
      () => setCopy('copied'),
      (error: unknown) => { console.error(`${label} failed`, error); setCopy('failed'); },
    );
  }, [text, label]);

  return (
    <button
      type="button"
      onClick={handleCopy}
      className={cn('flex items-center gap-1 hover:text-on-surface transition-colors', className)}
      aria-label={label}
    >
      {copy === 'copied' ? <Check className="h-3.5 w-3.5" /> : <Copy className="h-3.5 w-3.5" />}
      <span role="status">{copy === 'copied' ? 'Copied' : copy === 'failed' ? 'Could not copy' : 'Copy'}</span>
    </button>
  );
}

export function CodeBlock({ language, code }: { language: string; code: string }) {
  return (
    <div className="relative my-3 rounded-xs bg-surface-container-lowest text-on-surface overflow-hidden">
      <div className="flex items-center justify-between px-4 py-1.5 bg-surface-container-low text-xs text-on-surface-variant">
        <span>{language || 'text'}</span>
        <CopyButton text={code} label="Copy code" />
      </div>
      <pre className="p-4 overflow-x-auto text-sm leading-relaxed">
        <code>{code}</code>
      </pre>
    </div>
  );
}

/** Where the task list item being drawn starts in the source text (its checkbox ticks the task there). */
const TaskOffset = createContext<number | null>(null);
/** The source text being drawn: a checkbox names the line it stands for. */
const TaskSource = createContext('');

/**
 * A task's checkbox: ticks the task in the source when `onToggle` is given,
 * else a quiet read-only mark. Also read-only when no task starts on its
 * item's line in the source (nothing there to tick).
 */
function TaskCheckbox({ checked, onToggle }: { checked: boolean; onToggle?: (offset: number, checked: boolean, seenLine: string) => void }) {
  const offset = useContext(TaskOffset);
  const source = useContext(TaskSource);
  const seenLine = offset === null ? null : taskLineAt(source, offset);
  const live = !!onToggle && offset !== null && seenLine !== null;
  return (
    <input
      type="checkbox"
      checked={checked}
      disabled={!live}
      aria-label={checked ? 'Mark task not done' : 'Mark task done'}
      onChange={live ? () => onToggle(offset, !checked, seenLine) : undefined}
      className={cn('md-task-box mr-2 align-[-2px]', live && 'cursor-pointer')}
    />
  );
}

/** What a reading view of a note does with the task lines made to-dos (`Markdown`'s `todos`). */
export interface MarkdownTodos {
  /** The to-do a line's marker names, as the reader can see it; null when it is not one they can open. */
  of: (anchor: string) => { title: string; status: string } | null;
  open: (anchor: string) => void;
  /** "Make a to-do" of the task item starting at `offset` of the text drawn. Absent: not offered. */
  make?: (offset: number) => void;
}

const TODO_STATE: Record<string, string> = { done: 'Done', archived: 'Deleted', in_progress: 'In progress' };

/** A task line's to-do, after its text: a chip naming it, or the offer to make one. */
function TodoMark({ anchor, offset, todos }: { anchor: string | null; offset: number | null; todos: MarkdownTodos }) {
  if (anchor) {
    const todo = todos.of(anchor);
    const state = todo ? TODO_STATE[todo.status] ?? 'To-do' : 'To-do';
    return (
      <button
        type="button"
        className="md-todo-chip"
        data-state={todo?.status ?? 'unknown'}
        disabled={!todo}
        onClick={() => todos.open(anchor)}
        title={todo ? `Open the to-do “${todo.title}”` : 'A to-do (not one you can open here)'}
        aria-label={todo ? `To-do: ${todo.title} (${state.toLowerCase()}). Open it` : 'Linked to-do'}
      >
        {state}
      </button>
    );
  }
  if (!todos.make || offset === null) return null;
  const make = todos.make;
  return (
    <button type="button" className="md-make-todo" onClick={() => make(offset)} aria-label="Make this line a to-do" title="Make this a to-do">
      + To-do
    </button>
  );
}

/** This page's origin: what text from another install may not point into. */
function here(): string {
  return typeof window === 'undefined' ? '' : window.location.origin;
}

/**
 * Render a markdown string. `className` is applied to the wrapper so callers
 * can tune spacing/typography for their surface (e.g. a denser chat bubble vs
 * a roomier document preview).
 *
 * `untrusted`: the text comes from another install (a space hosted there).
 * Its images are never loaded — an external one would tell its server who
 * read it and when, one of this install's would be fetched with the
 * member's session — but shown as a link (external) or as text (here); its
 * links to this install render as text.
 */
export function Markdown({
  content,
  className,
  onWikilink,
  onTag,
  onOpenFile,
  untrusted = false,
  listing,
  onToggleTask,
  todos,
}: {
  content: string;
  className?: string;
  /**
   * A marketplace listing's README or CHANGELOG (hostile text): no raw HTML
   * (never rendered here anyway), links only when https (opened in a new tab
   * without opener or referrer, else shown as text), and an image only when
   * `image(src)` maps it to a URL the host returned for a listed asset (its
   * proxy URL); any other image is shown as its label.
   */
  listing?: { image: (src: string) => string | null };
  /** Text from another install: no image loads, nothing links into this install. */
  untrusted?: boolean;
  /** When set, `[[wikilinks]]` render as clickable links that open a note by slug. */
  onWikilink?: (slug: string) => void;
  /** When set, inline `#tags` render as clickable chips. */
  onTag?: (tag: string) => void;
  /** Open host file references in the authenticated session file viewer. */
  onOpenFile?: (path: string) => void;
  /**
   * Makes `- [ ]` task checkboxes clickable: called with the offset in
   * `content` where the task's list item starts, the state asked for, and
   * that line as `content` had it (`toggleSeenTask` in
   * src/shared/note-text.ts finds it again in a text changed since).
   * Without it the boxes show their state and cannot be clicked.
   */
  onToggleTask?: (offset: number, checked: boolean, seenLine: string) => void;
  /**
   * A note's reading view: task lines made to-dos show a chip naming the
   * to-do (their ` ^todo-…` marker is not drawn), and the others may offer
   * "make a to-do".
   */
  todos?: MarkdownTodos;
}) {
  const enableInline = !!(onWikilink || onTag);
  // Component identity must survive polling and streaming renders. Defining
  // these functions anew made React replace every paragraph/code DOM node,
  // collapsing a user's multi-line selection while they were copying it.
  const components = useMemo<Components>(() => ({
          code({ inline, className: codeClassName, children, ...props }: {
            inline?: boolean;
            className?: string;
            children?: React.ReactNode;
          } & React.HTMLAttributes<HTMLElement>) {
            const text = String(children ?? '').replace(/\n$/, '');
            // Heuristic — if the model wraps a short single-line token
            // (command, container name, file path) in a fenced block
            // without specifying a language, render it as inline code so
            // prose keeps flowing. Multi-line content, language-tagged
            // blocks, and anything over ~80 chars still go through the
            // full CodeBlock (with copy button).
            const match = /language-(\w+)/.exec(codeClassName || '');
            const looksLikeAccidentalFence =
              !inline &&
              !match &&
              !text.includes('\n') &&
              text.length > 0 &&
              text.length <= 80;
            if (inline || looksLikeAccidentalFence) {
              return (
                <code
                  className="bg-surface-container-highest px-1 py-0.5 rounded font-mono text-sm"
                  {...props}
                >
                  {text}
                </code>
              );
            }
            return <CodeBlock language={match?.[1] || 'text'} code={text} />;
          },
          p({ children }) {
            return <p className="whitespace-pre-wrap">{children}</p>;
          },
          h1({ children }) {
            return <h1 className="text-lg font-semibold mt-3 mb-1">{children}</h1>;
          },
          h2({ children }) {
            return <h2 className="text-base font-semibold mt-3 mb-1">{children}</h2>;
          },
          h3({ children }) {
            return <h3 className="text-sm font-semibold mt-2 mb-1">{children}</h3>;
          },
          blockquote({ children }) {
            return (
              <blockquote className="border-l-2 border-outline-variant/40 pl-3 text-on-surface-variant italic">
                {children}
              </blockquote>
            );
          },
          // GFM tables — overflow-x so wide tables scroll instead of bleeding
          // out of the container. The container caps width via the parent.
          table({ children }) {
            return (
              <div className="overflow-x-auto my-2">
                <table className="border-collapse text-sm">{children}</table>
              </div>
            );
          },
          thead({ children }) {
            return <thead className="bg-surface-container-high">{children}</thead>;
          },
          th({ children }) {
            return (
              <th className="border border-outline-variant/20 px-2 py-1 text-left font-semibold">
                {children}
              </th>
            );
          },
          td({ children }) {
            return <td className="border border-outline-variant/20 px-2 py-1 align-top">{children}</td>;
          },
          a({ href, children }) {
            // In-app wikilink — open the note by slug.
            if (onWikilink && href?.startsWith('wikilink:')) {
              const slug = href.slice('wikilink:'.length);
              return (
                <button
                  type="button"
                  onClick={() => onWikilink(slug)}
                  className="text-primary underline decoration-dotted underline-offset-2 hover:opacity-80"
                >
                  {children}
                </button>
              );
            }
            // Inline tag chip — filter by tag.
            if (onTag && href?.startsWith('tag:')) {
              const tag = href.slice('tag:'.length);
              return (
                <button
                  type="button"
                  onClick={() => onTag(tag)}
                  className="inline-flex items-center rounded bg-primary-container/40 px-1 text-[0.85em] text-primary hover:bg-primary-container/70"
                >
                  {children}
                </button>
              );
            }
            if (listing) {
              let https = false;
              try {
                https = !!href && new URL(href).protocol === 'https:';
              } catch {
                https = false;
              }
              if (!https) return <span>{children}</span>;
              return <a href={href} target="_blank" rel="noopener noreferrer" referrerPolicy="no-referrer" className="text-primary underline hover:opacity-80">{children}</a>;
            }
            const filePath = localFileLink(href, here());
            if (untrusted && (filePath || !href || pointsHere(href, here()))) return <span>{children}</span>;
            if (filePath && onOpenFile) return <LocalFileReference path={filePath} onOpen={onOpenFile}>{children}</LocalFileReference>;
            const documentId = untrusted ? undefined : documentDownloadId(href, here());
            if (documentId) return <DocumentDownload id={documentId}>{children}</DocumentDownload>;
            return (
              <a
                href={href ?? '#'}
                target="_blank"
                rel="noopener noreferrer"
                className="text-primary underline hover:opacity-80"
              >
                {children}
              </a>
            );
          },
          img({ src, alt, title }) {
            if (typeof src !== 'string' || !src) return null;
            if (listing) {
              const proxied = listing.image(src);
              if (!proxied) return <span className="text-on-surface-variant">[image{alt ? `: ${alt}` : ''}]</span>;
              return <AuthedImage src={proxied} alt={alt} title={title} />;
            }
            if (untrusted) {
              const { label, href } = remoteImage(src, alt, here());
              if (!href) return <span className="text-on-surface-variant">{label}</span>;
              return (
                <a href={href} target="_blank" rel="noopener noreferrer nofollow" referrerPolicy="no-referrer" className="text-primary underline hover:opacity-80">
                  {label}
                </a>
              );
            }
            return <AuthedImage src={src} alt={alt} title={title} />;
          },
          ul({ children, className: listClass }) {
            // A task list draws checkboxes, not bullets.
            if (listClass?.includes('contains-task-list')) return <ul className="pl-1 space-y-0.5">{children}</ul>;
            return <ul className="list-disc pl-5 space-y-0.5">{children}</ul>;
          },
          li({ children, className: itemClass, node }) {
            if (!itemClass?.includes('task-list-item')) return <li>{children}</li>;
            const offset = node?.position?.start.offset ?? null;
            const anchor = typeof node?.properties?.dataTodoAnchor === 'string' ? node.properties.dataTodoAnchor : null;
            return (
              <li className={cn('list-none', todos && 'md-task-item')}>
                <TaskOffset.Provider value={offset}>{children}</TaskOffset.Provider>
                {todos && <TodoMark anchor={anchor} offset={offset} todos={todos} />}
              </li>
            );
          },
          input({ type, checked }) {
            if (type !== 'checkbox') return null;
            return <TaskCheckbox checked={!!checked} onToggle={onToggleTask} />;
          },
          ol({ children }) {
            return <ol className="list-decimal pl-5 space-y-0.5">{children}</ol>;
          },
  }), [onWikilink, onTag, onOpenFile, untrusted, listing, onToggleTask, todos]);
  return (
    <div className={cn('space-y-2 text-sm leading-relaxed', className)}>
      <TaskSource.Provider value={content}>
      <ReactMarkdown
        remarkPlugins={[remarkGfm, ...(enableInline ? [remarkWikilink] : []), ...(todos ? [remarkTodoMarker] : [])]}
        urlTransform={(url) => {
          if (enableInline && (url.startsWith('wikilink:') || url.startsWith('tag:'))) return url;
          if (!untrusted && onOpenFile && localFileLink(url, here())) return url;
          return defaultUrlTransform(url);
        }}
        components={components}
      >
        {content}
      </ReactMarkdown>
      </TaskSource.Provider>
    </div>
  );
}
