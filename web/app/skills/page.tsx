'use client';

import { SkillUsage } from '@/components/skills/skill-usage';
import { AgentPackageDialog } from '@/components/skills/agent-package';
import { ExportSkillsDialog, ImportSkillsDialog } from '@/components/skills/skill-exchange';

import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import {
  BookOpen,
  ChevronDown,
  ChevronRight,
  Download,
  FileText,
  List,
  Loader2,
  Pencil,
  Plus,
  RefreshCw,
  Search,
  Trash2,
  Upload,
  X,
  Package,
} from 'lucide-react';
import Link from 'next/link';
import { useSearchParams } from 'next/navigation';
import { useState } from 'react';
import { AppliesTo, AppliesToSelect, useAppliesTo } from '@/components/applies-to';
import { DesktopPageNav } from '@/components/desktop/page-navigation';
import { PageHeader } from '@/components/ui/page-header';
import { Portal } from '@/components/ui/portal';
import { StatusBadge } from '@/components/ui/status-badge';
import { api } from '@/lib/api';
import { useAuth } from '@/lib/auth-context';
import { trySkillHref } from '@/lib/prompt-link';
import { cn } from '@/lib/utils';
import { useWorkspace } from '@/lib/workspace-context';
import type { ProposalList } from '../../../src/shared/skill-proposals';

interface Skill {
  id: string;
  name: string;
  category: string;
  description: string;
  content?: string;
  principles: string[];
  bestPractices: string[];
  antiPatterns: string[];
  frameworks: string[];
  /** A SKILL.md's `example-prompt`. */
  examplePrompt?: string;
  isSystem: boolean;
  /** Null: used in every workspace. */
  workspaceId: string | null;
  /** The caller may choose where it applies. */
  canMove?: boolean;
  mounted?: boolean;
  canEdit?: boolean;
  canDelete?: boolean;
  removeOnly?: boolean;
  sources?: Array<{ id: string; location: string; path: string }>;
}

// Skill *category* options — a single grouping per skill (the colored chip).
// These mirror the worker role names. NOTE: category ≠ topic. A skill's TOPIC
// assignments (which topics auto-inject it) are a separate many-to-many set and
// come from the canonical backend topic list via useTopicOptions() below — never
// from this constant, so the assignment UI stays in sync with src/models/topics.ts.
const CATEGORIES = [
  'coding',
  'architecture',
  'review',
  'qa',
  'research',
  'design',
  'devops',
  'security',
  'data',
  'ai',
  'finance',
  'automation',
  'pm',
  'writing',
  'communication',
  'general',
];

/** This page looks after the skills of every workspace, whichever is selected. */
const EVERY = 'allWorkspaces=true';

interface TopicOption {
  value: string;
  label: string;
}

/**
 * The list a skill can be assigned to: ROLES, from `GET /roles`.
 *
 * It used to read `GET /topics`, which is the model-LANE list. A lane is a cost
 * class — `build` covers coding, devops, data, security and architecture at once
 * — and both spawn paths look a worker's skills up by its ROLE, so every
 * assignment made here was written under a name no worker ever queried. The
 * backend still matches a lane name as well, so assignments made before this
 * keep working; new ones are made against the thing that actually selects them.
 */
function useTopicOptions(): TopicOption[] {
  const { data } = useQuery<{ roles: Array<{ role: string }> }>({
    queryKey: ['roles'],
    queryFn: async () => {
      try {
        return await api.get<{ roles: Array<{ role: string }> }>('/roles');
      } catch {
        return { roles: [] };
      }
    },
  });
  return (data?.roles ?? []).map((r) => ({ value: r.role, label: r.role }));
}

const CATEGORY_COLORS: Record<string, string> = {
  coding: 'bg-primary-container/60 text-primary',
  architecture: 'bg-sky-900/30 text-sky-300',
  review: 'bg-cyan-900/30 text-primary',
  qa: 'bg-teal-900/30 text-tertiary',
  research: 'bg-violet-900/30 text-primary',
  design: 'bg-purple-900/30 text-primary',
  devops: 'bg-warning-container/60 text-warning',
  security: 'bg-error-container/60 text-error',
  data: 'bg-tertiary-container/60 text-tertiary',
  ai: 'bg-indigo-900/30 text-primary',
  finance: 'bg-emerald-900/30 text-tertiary',
  automation: 'bg-amber-900/30 text-warning',
  pm: 'bg-warning-container/60 text-warning',
  writing: 'bg-rose-900/30 text-error',
  communication: 'bg-pink-900/30 text-error',
  general: 'bg-slate-900/30 text-slate-300',
};

function getCategoryColor(category: string): string {
  return CATEGORY_COLORS[category] || 'bg-surface-container-high text-on-surface-variant';
}

// --- Array field input component ---
function ArrayFieldInput({
  label,
  items,
  onAdd,
  onRemove,
}: {
  label: string;
  items: string[];
  onAdd: (item: string) => void;
  onRemove: (index: number) => void;
}) {
  const [value, setValue] = useState('');

  const handleAdd = () => {
    const trimmed = value.trim();
    if (trimmed) {
      onAdd(trimmed);
      setValue('');
    }
  };

  return (
    <div>
      <label className="block text-sm font-medium text-on-surface/80 mb-1">{label}</label>
      <div className="flex gap-2 mb-2">
        <input
          type="text"
          value={value}
          onChange={(e) => setValue(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              handleAdd();
            }
          }}
          placeholder={`Add ${label.toLowerCase()}...`}
          className="flex-1 px-3 py-2 bg-surface-container border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary text-on-surface"
        />
        <button
          type="button"
          onClick={handleAdd}
          className="px-3 py-2 bg-surface-container-high text-on-surface/80 rounded-lg text-sm hover:bg-surface-container-high cursor-pointer"
        >
          Add
        </button>
      </div>
      {items.length > 0 && (
        <div className="space-y-1">
          {items.map((item, i) => (
            <div key={i} className="flex items-center gap-2 text-sm text-on-surface/80 bg-surface-container-low rounded-lg px-3 py-1.5">
              <span className="flex-1">{item}</span>
              <button
                type="button"
                onClick={() => onRemove(i)}
                className="text-on-surface-variant hover:text-error cursor-pointer"
              >
                <X className="w-3.5 h-3.5" />
              </button>
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

// --- Mode toggle for Markdown vs Structured ---
function ModeToggle({ mode, onChange }: { mode: 'markdown' | 'structured'; onChange: (m: 'markdown' | 'structured') => void }) {
  return (
    <div className="flex rounded-lg bg-surface-container-high p-0.5">
      <button
        type="button"
        onClick={() => onChange('markdown')}
        className={cn(
          'flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium rounded-md cursor-pointer transition-colors',
          mode === 'markdown' ? 'bg-surface-container-high text-on-surface shadow-xs' : 'text-on-surface-variant'
        )}
      >
        <FileText className="w-3.5 h-3.5" /> Markdown
      </button>
      <button
        type="button"
        onClick={() => onChange('structured')}
        className={cn(
          'flex items-center gap-1.5 px-3 py-1.5 text-xs font-medium rounded-md cursor-pointer transition-colors',
          mode === 'structured' ? 'bg-surface-container-high text-on-surface shadow-xs' : 'text-on-surface-variant'
        )}
      >
        <List className="w-3.5 h-3.5" /> Structured
      </button>
    </div>
  );
}

// --- Create Skill Dialog ---
function CreateSkillDialog({ onClose }: { onClose: () => void }) {
  const queryClient = useQueryClient();
  const [error, setError] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const [mode, setMode] = useState<'markdown' | 'structured'>('markdown');

  const [name, setName] = useState('');
  const [category, setCategory] = useState('general');
  const [description, setDescription] = useState('');
  const [appliesTo, setAppliesTo] = useState<string | null>(null);
  const [content, setContent] = useState('');
  const [principles, setPrinciples] = useState<string[]>([]);
  const [bestPractices, setBestPractices] = useState<string[]>([]);
  const [antiPatterns, setAntiPatterns] = useState<string[]>([]);
  const [frameworks, setFrameworks] = useState<string[]>([]);
  // Topics drive runtime injection — independent from `category`, which is
  // just the UI grouping. Allow users to attach topics on create so they
  // don't have to open the edit dialog as a second step.
  const [topics, setTopics] = useState<string[]>([]);
  const topicOptions = useTopicOptions();
  // Topic assignments are install-wide; only an admin sets them.
  const isAdmin = !!useAuth().user?.isAdmin;

  const toggleTopic = (t: string) => {
    setTopics((prev) => (prev.includes(t) ? prev.filter((x) => x !== t) : [...prev, t]));
  };

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!name.trim()) {
      setError('Name is required');
      return;
    }
    if (mode === 'markdown' && !content.trim()) {
      setError('Markdown content is required');
      return;
    }
    setError('');
    setSubmitting(true);
    try {
      const created = await api.post<{ id: string }>('/skills', {
        name: name.trim(),
        category,
        workspaceId: appliesTo,
        description: description.trim() || (mode === 'markdown' ? content.trim().split('\n')[0].replace(/^#\s*/, '').slice(0, 200) : ''),
        content: mode === 'markdown' ? content : '',
        principles: mode === 'structured' ? principles : [],
        bestPractices: mode === 'structured' ? bestPractices : [],
        antiPatterns: mode === 'structured' ? antiPatterns : [],
        frameworks: mode === 'structured' ? frameworks : [],
      });
      // Attach selected topics. Failures here don't roll back skill creation —
      // the user can still adjust topics from the edit dialog.
      if (isAdmin && created?.id && topics.length > 0) {
        await Promise.all(
          topics.map((topic) =>
            api.post(`/skills/topics?${EVERY}`, { skillId: created.id, topic, isActive: true }).catch(() => null),
          ),
        );
      }
      queryClient.invalidateQueries({ queryKey: ['skills'] });
      onClose();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to create skill');
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Portal>
    <div className="fixed inset-0 bg-black/50 flex items-center justify-center z-50" onClick={onClose}>
      <div
        className="bg-surface-container rounded-xl shadow-xl w-full max-w-2xl mx-4 max-h-[90vh] overflow-y-auto"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center justify-between p-4 border-b border-outline-variant/10">
          <h2 className="text-lg font-semibold text-on-surface">Create Skill</h2>
          <div className="flex items-center gap-3">
            <ModeToggle mode={mode} onChange={setMode} />
            <button onClick={onClose} className="text-on-surface-variant hover:text-on-surface cursor-pointer">
              <X className="w-5 h-5" />
            </button>
          </div>
        </div>

        <form onSubmit={handleSubmit} className="p-4 space-y-4">
          {error && (
            <div className="text-sm text-error bg-error-container/60 rounded-lg px-3 py-2">
              {error}
            </div>
          )}

          <div className="grid grid-cols-2 gap-4">
            <div>
              <label className="block text-sm font-medium text-on-surface/80 mb-1">Name</label>
              <input
                type="text"
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="Skill name"
                className="w-full px-3 py-2 bg-surface-container border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary text-on-surface"
              />
            </div>
            <div>
              <label className="block text-sm font-medium text-on-surface/80 mb-1">Category</label>
              <select
                value={category}
                onChange={(e) => setCategory(e.target.value)}
                className="w-full px-3 py-2 bg-surface-container border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary text-on-surface"
              >
                {CATEGORIES.map((cat) => (
                  <option key={cat} value={cat}>{cat}</option>
                ))}
              </select>
              <p className="text-xs text-on-surface-variant mt-1">UI grouping — does not affect agent discovery.</p>
            </div>
          </div>

          <div>
            <label htmlFor="new-skill-applies-to" className="block text-sm font-medium text-on-surface/80 mb-1">Applies to</label>
            <AppliesToSelect id="new-skill-applies-to" value={appliesTo} onChange={setAppliesTo}
              className="w-full px-3 py-2 bg-surface-container border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary text-on-surface" />
          </div>

          {isAdmin && <div>
            <label className="block text-sm font-medium text-on-surface/80 mb-1">
              Topics
              <span className="ml-2 text-xs font-normal text-on-surface-variant">
                Controls when this skill is injected into an agent prompt
              </span>
            </label>
            <div className="grid grid-cols-3 gap-1.5 p-2 bg-surface-container border border-outline-variant/10 rounded-lg max-h-40 overflow-y-auto">
              {topicOptions.map((opt) => {
                const t = opt.value;
                const selected = topics.includes(t);
                return (
                  <button
                    key={t}
                    type="button"
                    onClick={() => toggleTopic(t)}
                    title={opt.label}
                    className={cn(
                      'px-2 py-1 text-xs rounded-md text-left cursor-pointer transition-colors',
                      selected
                        ? 'bg-primary text-on-surface'
                        : 'bg-surface-container-high text-on-surface/70 hover:bg-surface-container-high',
                    )}
                  >
                    {selected ? '✓ ' : ''}{t}
                  </button>
                );
              })}
            </div>
          </div>}

          <div>
            <label className="block text-sm font-medium text-on-surface/80 mb-1">Description</label>
            <input
              type="text"
              value={description}
              onChange={(e) => setDescription(e.target.value)}
              placeholder={mode === 'markdown' ? 'Short description (auto-generated from content if empty)' : 'Skill description'}
              className="w-full px-3 py-2 bg-surface-container border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary text-on-surface"
            />
          </div>

          {mode === 'markdown' ? (
            <div>
              <label className="block text-sm font-medium text-on-surface/80 mb-1">
                Markdown Content
                <span className="ml-2 text-xs font-normal text-on-surface-variant">Paste a Claude Code skill (.md) or write your own</span>
              </label>
              <textarea
                value={content}
                onChange={(e) => setContent(e.target.value)}
                placeholder={"# My Skill\n\nInstructions for the AI agent...\n\n## Guidelines\n- Do this\n- Don't do that\n\n## Examples\n..."}
                rows={16}
                className="w-full px-3 py-2 bg-surface-container border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary text-on-surface resize-y font-mono"
              />
            </div>
          ) : (
            <>
              <ArrayFieldInput
                label="Principles"
                items={principles}
                onAdd={(item) => setPrinciples([...principles, item])}
                onRemove={(i) => setPrinciples(principles.filter((_, idx) => idx !== i))}
              />
              <ArrayFieldInput
                label="Best Practices"
                items={bestPractices}
                onAdd={(item) => setBestPractices([...bestPractices, item])}
                onRemove={(i) => setBestPractices(bestPractices.filter((_, idx) => idx !== i))}
              />
              <ArrayFieldInput
                label="Anti-Patterns"
                items={antiPatterns}
                onAdd={(item) => setAntiPatterns([...antiPatterns, item])}
                onRemove={(i) => setAntiPatterns(antiPatterns.filter((_, idx) => idx !== i))}
              />
              <ArrayFieldInput
                label="Frameworks"
                items={frameworks}
                onAdd={(item) => setFrameworks([...frameworks, item])}
                onRemove={(i) => setFrameworks(frameworks.filter((_, idx) => idx !== i))}
              />
            </>
          )}

          <div className="flex justify-end gap-2 pt-2">
            <button
              type="button"
              onClick={onClose}
              className="px-4 py-2 text-sm text-on-surface/80 bg-surface-container-high rounded-lg hover:bg-surface-container-high cursor-pointer"
            >
              Cancel
            </button>
            <button
              type="submit"
              disabled={submitting}
              className="px-4 py-2 text-sm bg-primary text-on-primary rounded-xl hover:bg-primary-dim disabled:opacity-50 cursor-pointer"
            >
              {submitting ? 'Creating...' : 'Create Skill'}
            </button>
          </div>
        </form>
      </div>
    </div>
    </Portal>
  );
}

// --- Edit Skill Dialog ---
// --- Topic assignments panel ---
interface TopicAssignment {
  id: string;
  skillId: string;
  topic: string;
  isActive: boolean;
}

function TopicAssignmentsPanel({ skillId }: { skillId: string }) {
  const queryClient = useQueryClient();
  const { data, isLoading } = useQuery<{ assignments: TopicAssignment[] }>({
    queryKey: ['skill-topic-assignments', skillId],
    queryFn: async () => api.get(`/skills/topics?skillId=${encodeURIComponent(skillId)}&${EVERY}`),
  });
  const [pending, setPending] = useState<string | null>(null);
  const topicOptions = useTopicOptions();
  // Assignments apply to every user's workers: read-only unless admin.
  const isAdmin = !!useAuth().user?.isAdmin;

  const assignments = data?.assignments ?? [];
  const byTopic = new Map(assignments.map((a) => [a.topic, a]));

  const handleToggle = async (topic: string) => {
    setPending(topic);
    try {
      const existing = byTopic.get(topic);
      if (!existing) {
        await api.post(`/skills/topics?${EVERY}`, { skillId, topic, isActive: true });
      } else if (existing.isActive) {
        // Active → inactive
        await api.patch(`/skills/topics/${existing.id}`, { isActive: false });
      } else {
        // Inactive → remove entirely
        await api.delete(`/skills/topics/${existing.id}`);
      }
      queryClient.invalidateQueries({ queryKey: ['skill-topic-assignments', skillId] });
      queryClient.invalidateQueries({ queryKey: ['skill-topic-assignments-all'] });
    } finally {
      setPending(null);
    }
  };

  const handleBulk = async (isActive: boolean) => {
    // "Enable all" needs the canonical topic list to create missing rows. If
    // /topics hasn't resolved yet, bail rather than silently no-op the ensure
    // loop (which would leave unassigned topics off). The button is also
    // disabled in this state, so this is a belt-and-suspenders guard.
    if (isActive && topicOptions.length === 0) return;
    setPending('__bulk__');
    try {
      // Ensure assignments exist for all topics first, then toggle
      if (isActive) {
        for (const opt of topicOptions) {
          if (!byTopic.has(opt.value)) {
            await api.post(`/skills/topics?${EVERY}`, { skillId, topic: opt.value, isActive: true });
          }
        }
      }
      await api.patch(`/skills/topics/bulk/${encodeURIComponent(skillId)}`, { isActive });
      queryClient.invalidateQueries({ queryKey: ['skill-topic-assignments', skillId] });
      queryClient.invalidateQueries({ queryKey: ['skill-topic-assignments-all'] });
    } finally {
      setPending(null);
    }
  };

  return (
    <div>
      <div className="flex items-center justify-between mb-2">
        <label className="block text-sm font-medium text-on-surface/80">
          Assigned roles
          <span className="ml-2 text-xs font-normal text-on-surface-variant">
            Active roles include this skill in worker prompts
          </span>
        </label>
        {isAdmin ? <div className="flex gap-2">
          <button
            type="button"
            onClick={() => handleBulk(true)}
            disabled={pending !== null || topicOptions.length === 0}
            title={topicOptions.length === 0 ? 'Loading topics…' : undefined}
            className="text-xs px-2 py-1 bg-surface-container-high hover:bg-surface-container-high rounded cursor-pointer disabled:opacity-50"
          >
            Enable all
          </button>
          <button
            type="button"
            onClick={() => handleBulk(false)}
            disabled={pending !== null}
            className="text-xs px-2 py-1 bg-surface-container-high hover:bg-surface-container-high rounded cursor-pointer disabled:opacity-50"
          >
            Disable all
          </button>
        </div> : <span className="text-xs text-on-surface-variant">Only an admin can change role assignments.</span>}
      </div>
      {isLoading ? (
        <div className="text-xs text-on-surface-variant">Loading assignments...</div>
      ) : (
        <div className="grid grid-cols-4 gap-1.5">
          {topicOptions.map((opt) => {
            const topic = opt.value;
            const existing = byTopic.get(topic);
            const state = !existing ? 'off' : existing.isActive ? 'active' : 'attached';
            return (
              <button
                key={topic}
                type="button"
                onClick={() => handleToggle(topic)}
                disabled={!isAdmin || pending !== null}
                title={
                  state === 'active' ? `${opt.label} — Active, click to deactivate`
                  : state === 'attached' ? `${opt.label} — Attached (inactive), click to remove`
                  : `${opt.label} — Not attached, click to attach & activate`
                }
                className={cn(
                  'text-xs px-2 py-1.5 rounded border transition-colors cursor-pointer disabled:opacity-50',
                  state === 'active' && 'bg-primary/40 border-primary-700 text-on-surface',
                  state === 'attached' && 'bg-surface-container-high border-outline-variant/20 text-on-surface-variant',
                  state === 'off' && 'bg-transparent border-outline-variant/10 text-on-surface-variant/50 hover:border-outline-variant/30',
                )}
              >
                {topic}
              </button>
            );
          })}
        </div>
      )}
    </div>
  );
}

function EditSkillDialog({ skill, onClose }: { skill: Skill; onClose: () => void }) {
  const queryClient = useQueryClient();
  const [error, setError] = useState('');
  const [submitting, setSubmitting] = useState(false);
  const hasContent = !!(skill.content?.trim());
  const [mode, setMode] = useState<'markdown' | 'structured'>(hasContent ? 'markdown' : 'structured');

  const [name, setName] = useState(skill.name);
  const [category, setCategory] = useState(skill.category);
  const [description, setDescription] = useState(skill.description);
  const [content, setContent] = useState(skill.content || '');
  const [principles, setPrinciples] = useState<string[]>([...skill.principles]);
  const [bestPractices, setBestPractices] = useState<string[]>([...skill.bestPractices]);
  const [antiPatterns, setAntiPatterns] = useState<string[]>([...skill.antiPatterns]);
  const [frameworks, setFrameworks] = useState<string[]>([...skill.frameworks]);

  const handleSubmit = async (e: React.FormEvent) => {
    e.preventDefault();
    if (!name.trim()) {
      setError('Name is required');
      return;
    }
    setError('');
    setSubmitting(true);
    try {
      await api.patch(`/skills/${skill.id}?${EVERY}`, {
        name: name.trim(),
        category,
        description: description.trim(),
        content: mode === 'markdown' ? content : '',
        principles: mode === 'structured' ? principles : [],
        bestPractices: mode === 'structured' ? bestPractices : [],
        antiPatterns: mode === 'structured' ? antiPatterns : [],
        frameworks: mode === 'structured' ? frameworks : [],
      });
      queryClient.invalidateQueries({ queryKey: ['skills'] });
      onClose();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to update skill');
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <Portal>
    <div className="fixed inset-0 bg-black/50 flex items-center justify-center z-50" onClick={onClose}>
      <div
        className="bg-surface-container rounded-xl shadow-xl w-full max-w-2xl mx-4 max-h-[90vh] overflow-y-auto"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center justify-between p-4 border-b border-outline-variant/10">
          <h2 className="text-lg font-semibold text-on-surface">Edit Skill</h2>
          <div className="flex items-center gap-3">
            <ModeToggle mode={mode} onChange={setMode} />
            <button onClick={onClose} className="text-on-surface-variant hover:text-on-surface cursor-pointer">
              <X className="w-5 h-5" />
            </button>
          </div>
        </div>

        <form onSubmit={handleSubmit} className="p-4 space-y-4">
          {error && (
            <div className="text-sm text-error bg-error-container/60 rounded-lg px-3 py-2">
              {error}
            </div>
          )}

          <div className="grid grid-cols-2 gap-4">
            <div>
              <label className="block text-sm font-medium text-on-surface/80 mb-1">Name</label>
              <input
                type="text"
                value={name}
                onChange={(e) => setName(e.target.value)}
                placeholder="Skill name"
                className="w-full px-3 py-2 bg-surface-container border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary text-on-surface"
              />
            </div>
            <div>
              <label className="block text-sm font-medium text-on-surface/80 mb-1">Category</label>
              <select
                value={category}
                onChange={(e) => setCategory(e.target.value)}
                className="w-full px-3 py-2 bg-surface-container border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary text-on-surface"
              >
                {CATEGORIES.map((cat) => (
                  <option key={cat} value={cat}>{cat}</option>
                ))}
              </select>
            </div>
          </div>

          <div>
            <label className="block text-sm font-medium text-on-surface/80 mb-1">Description</label>
            <input
              type="text"
              value={description}
              onChange={(e) => setDescription(e.target.value)}
              placeholder="Skill description"
              className="w-full px-3 py-2 bg-surface-container border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary text-on-surface"
            />
          </div>

          {mode === 'markdown' ? (
            <div>
              <label className="block text-sm font-medium text-on-surface/80 mb-1">
                Markdown Content
                <span className="ml-2 text-xs font-normal text-on-surface-variant">Paste a Claude Code skill (.md) or write your own</span>
              </label>
              <textarea
                value={content}
                onChange={(e) => setContent(e.target.value)}
                placeholder={"# My Skill\n\nInstructions for the AI agent...\n\n## Guidelines\n- Do this\n- Don't do that"}
                rows={16}
                className="w-full px-3 py-2 bg-surface-container border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary text-on-surface resize-y font-mono"
              />
            </div>
          ) : (
            <>
              <ArrayFieldInput
                label="Principles"
                items={principles}
                onAdd={(item) => setPrinciples([...principles, item])}
                onRemove={(i) => setPrinciples(principles.filter((_, idx) => idx !== i))}
              />
              <ArrayFieldInput
                label="Best Practices"
                items={bestPractices}
                onAdd={(item) => setBestPractices([...bestPractices, item])}
                onRemove={(i) => setBestPractices(bestPractices.filter((_, idx) => idx !== i))}
              />
              <ArrayFieldInput
                label="Anti-Patterns"
                items={antiPatterns}
                onAdd={(item) => setAntiPatterns([...antiPatterns, item])}
                onRemove={(i) => setAntiPatterns(antiPatterns.filter((_, idx) => idx !== i))}
              />
              <ArrayFieldInput
                label="Frameworks"
                items={frameworks}
                onAdd={(item) => setFrameworks([...frameworks, item])}
                onRemove={(i) => setFrameworks(frameworks.filter((_, idx) => idx !== i))}
              />
            </>
          )}

          <div className="pt-2 border-t border-outline-variant/10">
            <TopicAssignmentsPanel skillId={skill.id} />
          </div>

          <div className="flex justify-end gap-2 pt-2">
            <button
              type="button"
              onClick={onClose}
              className="px-4 py-2 text-sm text-on-surface/80 bg-surface-container-high rounded-lg hover:bg-surface-container-high cursor-pointer"
            >
              Cancel
            </button>
            <button
              type="submit"
              disabled={submitting}
              className="px-4 py-2 text-sm bg-primary text-on-primary rounded-xl hover:bg-primary-dim disabled:opacity-50 cursor-pointer"
            >
              {submitting ? 'Saving...' : 'Save Changes'}
            </button>
          </div>
        </form>
      </div>
    </div>
    </Portal>
  );
}

// --- Delete Confirm Dialog ---
function DeleteSkillDialog({ skill, onClose }: { skill: Skill; onClose: () => void }) {
  const queryClient = useQueryClient();
  const removeOnly = skill.removeOnly ?? (skill.isSystem || skill.mounted);
  const [error, setError] = useState('');
  const [deleting, setDeleting] = useState(false);

  const handleDelete = async () => {
    setError('');
    setDeleting(true);
    try {
      const result = await api.delete<{ deleted?: boolean; error?: string }>(`/skills/${encodeURIComponent(skill.id)}?${EVERY}`);
      if (!result.deleted) throw new Error(result.error || 'Skill was not removed');
      queryClient.invalidateQueries({ queryKey: ['skills'] });
      queryClient.invalidateQueries({ queryKey: ['skill-usage'] });
      queryClient.invalidateQueries({ queryKey: ['skill-topic-assignments-all'] });
      onClose();
    } catch (err: unknown) {
      setError(err instanceof Error ? err.message : 'Failed to delete skill');
    } finally {
      setDeleting(false);
    }
  };

  return (
    <Portal>
    <div className="fixed inset-0 bg-black/50 flex items-center justify-center z-50" onClick={onClose}>
      <div
        className="bg-surface-container rounded-xl shadow-xl w-full max-w-md mx-4"
        onClick={(e) => e.stopPropagation()}
      >
        <div className="flex items-center justify-between p-4 border-b border-outline-variant/10">
          <h2 className="text-lg font-semibold text-on-surface">{removeOnly ? 'Remove from Octipus' : 'Delete Skill'}</h2>
          <button onClick={onClose} className="text-on-surface-variant hover:text-on-surface cursor-pointer">
            <X className="w-5 h-5" />
          </button>
        </div>

        <div className="p-4 space-y-4">
          {error && (
            <div className="text-sm text-error bg-error-container/60 rounded-lg px-3 py-2">
              {error}
            </div>
          )}

          <p className="text-sm text-on-surface/80">
            {removeOnly ? <>Remove <strong>{skill.name}</strong> from your Octipus skills? It will no longer be suggested or loaded in new agents, and its saved selections will be removed. Shared source files and other users are unaffected.</>
              : <>Are you sure you want to delete <strong>{skill.name}</strong>? It is also removed from the chats and workspaces where it is switched on. This action cannot be undone.</>}
          </p>

          <div className="flex justify-end gap-2">
            <button
              onClick={onClose}
              className="px-4 py-2 text-sm text-on-surface/80 bg-surface-container-high rounded-lg hover:bg-surface-container-high cursor-pointer"
            >
              Cancel
            </button>
            <button
              onClick={handleDelete}
              disabled={deleting}
              className="px-4 py-2 text-sm border border-error/50 bg-error-container/60 text-error rounded-xl hover:bg-error-container disabled:opacity-50 cursor-pointer"
            >
              {deleting ? 'Removing...' : removeOnly ? 'Remove' : 'Delete'}
            </button>
          </div>
        </div>
      </div>
    </div>
    </Portal>
  );
}

/** Where the user's own skill applies. Choosing changes nothing: arrow keys go through the list. "Move" does, and leaves its text alone. */
function PlaceControl({ skill }: { skill: Skill }) {
  const queryClient = useQueryClient();
  const { workspaces } = useWorkspace();
  const where = useAppliesTo();
  const [draft, setDraft] = useState<string | null>();
  const place = draft === undefined ? skill.workspaceId : draft;
  const changed = place !== skill.workspaceId;
  const usage = useQuery({
    queryKey: ['skill-usage', 'all'],
    queryFn: () => api.get<{ skills: { id: string; alwaysEverywhere: boolean; alwaysWorkspaceIds: string[] }[] }>(`/skills/usage?${EVERY}`),
    enabled: changed && place !== null,
  });
  const choice = usage.data?.skills.find(entry => entry.id === skill.id);
  const loading = changed && place !== null && usage.isPending;
  const lost = workspaces.filter(own => own.id !== place && choice?.alwaysWorkspaceIds.includes(own.id)).map(own => own.name);
  const move = useMutation({
    mutationFn: (workspaceId: string | null) => api.patch(`/skills/${encodeURIComponent(skill.id)}?${EVERY}`, { workspaceId }),
    onSuccess: async (_, workspaceId) => {
      await Promise.all(['skills', 'skill-usage', 'skill-proposals'].map(key => queryClient.invalidateQueries({ queryKey: [key] })));
      setDraft(current => current === workspaceId ? undefined : current);
    },
  });
  const idle = !changed || loading || move.isPending;
  return <div className="text-sm">
    <label htmlFor={`applies-to-${skill.id}`} className="section-label mb-2 block">Applies to</label>
    <div className="flex flex-wrap items-center gap-2">
      <AppliesToSelect id={`applies-to-${skill.id}`} value={place} onChange={id => { move.reset(); setDraft(id); }}
        className="max-w-full px-3 py-2 bg-surface-container-low border border-outline-variant rounded-lg text-on-surface" />
      {/* Not `disabled`: that would take the keyboard focus away as soon as it is pressed. */}
      <button type="button" aria-disabled={idle} aria-describedby={`applies-to-${skill.id}-note`} onClick={() => { if (!idle) move.mutate(place); }}
        className="px-3 py-2 rounded-lg border border-outline-variant text-on-surface cursor-pointer aria-disabled:opacity-50 aria-disabled:cursor-default">
        {move.isPending ? 'Moving…' : 'Move'}
      </button>
    </div>
    <p id={`applies-to-${skill.id}-note`} role="status" className="mt-1 text-xs text-on-surface-variant">
      {!changed ? skill.workspaceId === null ? 'Every chat and agent of yours can use it.' : 'Chats and agents of other workspaces do not see it.'
        : place === null ? 'After the move, every chat and agent of yours can use it.'
          : <>
            After the move, chats and agents of other workspaces do not see it.
            {loading && ' Looking for the choices the move removes…'}
            {lost.length > 0 && <strong className="text-warning"> It is set to Always in {lost.join(', ')}. That choice is removed.</strong>}
            {choice?.alwaysEverywhere && <strong className="text-warning"> It is set to Always for every chat. That then counts only in: {where(place).replace(/^Only in /, '')}.</strong>}
            {' '}Choices made for it in chats of other workspaces are removed too.
          </>}
    </p>
    {changed && place !== null && usage.isError && <p role="alert" className="mt-1 text-xs text-error">
      Could not load where this skill is set to Always: {usage.error.message}. Moving it removes such choices without naming them.{' '}
      <button type="button" className="underline cursor-pointer" onClick={() => void usage.refetch()}>Retry</button>
    </p>}
    {move.isError && <p role="alert" className="mt-1 text-error">{move.error.message}</p>}
  </div>;
}

// --- Skill Card ---
function SkillCard({
  skill,
  activeTopics,
  onEdit,
  onDelete,
}: {
  skill: Skill;
  /** Topics this skill is ACTIVELY assigned to (auto-injected). */
  activeTopics: string[];
  onEdit: (skill: Skill) => void;
  onDelete: (skill: Skill) => void;
}) {
  const [expanded, setExpanded] = useState(false);

  return (
    <div className="bg-surface-container rounded-xl ring-1 ring-outline-variant/10">
      <div className="w-full p-4 flex flex-wrap items-center justify-between gap-3">
        <button type="button" onClick={() => setExpanded(!expanded)} aria-expanded={expanded}
          className="flex items-center gap-3 min-w-0 flex-[1_1_16rem] wrap-anywhere text-left cursor-pointer">
          <div className="text-on-surface-variant">
            {expanded ? <ChevronDown className="w-5 h-5" /> : <ChevronRight className="w-5 h-5" />}
          </div>
          <BookOpen className="w-5 h-5 text-primary" />
          <div>
            <h3 className="font-medium text-on-surface">{skill.name}</h3>
            <p className="text-xs text-on-surface-variant mt-0.5">{skill.description}</p>
            {activeTopics.length > 0 && (
              <div className="flex flex-wrap gap-1 mt-1.5">
                {activeTopics.map((t) => (
                  <span
                    key={t}
                    className="px-1.5 py-0.5 text-[10px] leading-none rounded bg-primary/15 text-primary"
                    title={`Active for the "${t}" topic — this skill auto-injects into ${t} worker prompts`}
                  >
                    {t}
                  </span>
                ))}
              </div>
            )}
          </div>
        </button>

        <div className="flex flex-wrap items-center gap-2 wrap-anywhere">
          <AppliesTo id={skill.workspaceId} />
          <span className={cn('px-2 py-0.5 text-xs rounded-full font-medium', getCategoryColor(skill.category))}>
            Category: {skill.category}
          </span>
          {skill.content?.trim() && (
            <span className="px-2 py-0.5 text-xs rounded-full bg-violet-900/20 text-primary">
              md
            </span>
          )}
          {(skill.isSystem || skill.mounted) && (
            <span className="px-2 py-0.5 text-xs rounded-full bg-surface-container-high text-on-surface-variant">
              {skill.mounted ? 'mounted' : 'system'}
            </span>
          )}
          <Link href={trySkillHref(skill.name, skill.examplePrompt)} onClick={e => e.stopPropagation()} className="text-xs text-primary underline">Try skill</Link>
          {(skill.canEdit ?? !skill.mounted) && <button
            onClick={(e) => {
              e.stopPropagation();
              onEdit(skill);
            }}
            className="p-1 text-on-surface-variant hover:text-primary cursor-pointer"
            title="Edit skill"
          >
            <Pencil className="w-4 h-4" />
          </button>}
          {(skill.canDelete ?? true) && (
            <>
              <button
                onClick={(e) => {
                  e.stopPropagation();
                  onDelete(skill);
                }}
                className="p-1 text-on-surface-variant hover:text-error cursor-pointer"
                title={(skill.removeOnly ?? (skill.isSystem || skill.mounted)) ? 'Remove from Octipus' : 'Delete skill'}
              >
                <Trash2 className="w-4 h-4" />
              </button>
            </>
          )}
        </div>
      </div>

      {expanded && (
        <div className="border-t border-outline-variant/10 p-4 space-y-4">
          {skill.canMove && <PlaceControl skill={skill} />}
          {skill.mounted && <TopicAssignmentsPanel skillId={skill.id} />}
          {!!skill.sources?.length && <div className="text-xs text-on-surface-variant space-y-1">
            <h4 className="section-label">{skill.sources.length > 1 ? 'Sources (duplicates combined)' : 'Source'}</h4>
            {skill.sources.map(source => <p key={source.id} className="break-all">{source.location}: {source.path}</p>)}
            <p>Edit mounted skills in their source files.</p>
          </div>}
          {skill.content?.trim() ? (
            <div>
              <h4 className="section-label mb-2">Markdown Content</h4>
              <pre className="text-sm text-on-surface-variant bg-surface-container-low rounded-lg p-3 whitespace-pre-wrap font-mono overflow-x-auto max-h-96 overflow-y-auto">
                {skill.content}
              </pre>
            </div>
          ) : (
            <>
              {skill.principles.length > 0 && (
                <div>
                  <h4 className="section-label mb-2">Principles</h4>
                  <ul className="space-y-1">
                    {skill.principles.map((p, i) => (
                      <li key={i} className="text-sm text-on-surface-variant pl-4 relative before:content-[''] before:absolute before:left-0 before:top-2 before:w-1.5 before:h-1.5 before:rounded-full before:bg-warning">
                        {p}
                      </li>
                    ))}
                  </ul>
                </div>
              )}

              {skill.bestPractices.length > 0 && (
                <div>
                  <h4 className="section-label mb-2">Best Practices</h4>
                  <ul className="space-y-1">
                    {skill.bestPractices.map((p, i) => (
                      <li key={i} className="text-sm text-on-surface-variant pl-4 relative before:content-[''] before:absolute before:left-0 before:top-2 before:w-1.5 before:h-1.5 before:rounded-full before:bg-tertiary">
                        {p}
                      </li>
                    ))}
                  </ul>
                </div>
              )}

              {skill.antiPatterns.length > 0 && (
                <div>
                  <h4 className="section-label mb-2">Anti-Patterns</h4>
                  <ul className="space-y-1">
                    {skill.antiPatterns.map((p, i) => (
                      <li key={i} className="text-sm text-on-surface-variant pl-4 relative before:content-[''] before:absolute before:left-0 before:top-2 before:w-1.5 before:h-1.5 before:rounded-full before:bg-error">
                        {p}
                      </li>
                    ))}
                  </ul>
                </div>
              )}

              {skill.frameworks.length > 0 && (
                <div>
                  <h4 className="section-label mb-2">Frameworks</h4>
                  <div className="flex flex-wrap gap-1.5">
                    {skill.frameworks.map((f, i) => (
                      <span key={i} className="px-2 py-0.5 text-xs rounded-full bg-primary-container/60 text-primary">
                        {f}
                      </span>
                    ))}
                  </div>
                </div>
              )}
            </>
          )}
        </div>
      )}
    </div>
  );
}

export default function SkillsPage() {
  const queryClient = useQueryClient();
  // Reloading mounted skills rescans install folders: admin only.
  const isAdmin = !!useAuth().user?.isAdmin;
  const [reloadingMounted, setReloadingMounted] = useState(false);
  const [reloadResult, setReloadResult] = useState('');
  const [reloadError, setReloadError] = useState('');
  const reloadMounted = async () => {
    setReloadingMounted(true);
    setReloadResult('');
    setReloadError('');
    try {
      await api.post('/skills/reload-mounted');
      await Promise.all(['skills', 'skill-usage', 'skill-topic-assignments', 'skill-topic-assignments-all'].map(key =>
        queryClient.invalidateQueries({ queryKey: [key] }, { throwOnError: true })));
      setReloadResult('Mounted skills reloaded. Updated content is available the next time a skill is loaded; existing agent context stays unchanged.');
    } catch (error) {
      setReloadError(error instanceof Error ? error.message : 'Could not reload mounted skills.');
    } finally { setReloadingMounted(false); }
  };
  const [searchQuery, setSearchQuery] = useState('');
  const [categoryFilter, setCategoryFilter] = useState<string | null>(null);
  const [topicFilter, setTopicFilter] = useState<string>('');
  const { activeWorkspace } = useWorkspace();
  const personalId = activeWorkspace?.kind === 'personal' ? activeWorkspace.id : null;
  const show = useSearchParams().get('show');
  const [placeFilter, setPlaceFilter] = useState<'all' | 'here' | 'only'>(show === 'here' ? 'here' : 'all');
  const [showCreate, setShowCreate] = useState(false);
  const [editingSkill, setEditingSkill] = useState<Skill | null>(null);
  const [deletingSkill, setDeletingSkill] = useState<Skill | null>(null);
  const [exchange, setExchange] = useState<'export' | 'import' | 'package' | null>(null);

  // Pending distilled proposals — surfaced as a count on the Proposals link so
  // the queue is visible from the page people actually open. The Suggestions
  // page reads the same cache entry, so both store the answer as it comes.
  const { data: proposals } = useQuery({
    queryKey: ['skill-proposals'],
    queryFn: () => api.get<ProposalList>(`/skills/proposals?${EVERY}`),
    refetchInterval: 60_000,
  });
  const pendingProposals = proposals?.proposals.length ?? 0;

  const { data, isLoading, error: skillsError } = useQuery({
    queryKey: ['skills', 'all'],
    queryFn: () => api.get<{ skills: Skill[] }>(`/skills?${EVERY}`),
  });

  const topicOptions = useTopicOptions();

  // One bulk fetch of every skill↔topic assignment → an active-topics map keyed
  // by skillId. Lets the list show each skill's topics (and filter by topic)
  // without an N+1 of per-skill requests.
  const { data: assignmentsData } = useQuery<{ assignments: { skillId: string; topic: string; isActive: boolean }[] }>({
    queryKey: ['skill-topic-assignments-all'],
    queryFn: async () => {
      try {
        return await api.get(`/skills/topics?${EVERY}`);
      } catch {
        return { assignments: [] };
      }
    },
  });

  const activeTopicsBySkill = new Map<string, string[]>();
  for (const a of assignmentsData?.assignments ?? []) {
    if (!a.isActive) continue;
    const list = activeTopicsBySkill.get(a.skillId) ?? [];
    list.push(a.topic);
    activeTopicsBySkill.set(a.skillId, list);
  }

  const skills = data?.skills || [];

  const categories = Array.from(new Set(skills.map((s) => s.category))).sort();

  const filtered = skills.filter((s) => {
    if (placeFilter !== 'all' && s.workspaceId !== personalId && (placeFilter === 'only' || s.workspaceId !== null)) return false;
    if (categoryFilter && s.category !== categoryFilter) return false;
    if (topicFilter && !(activeTopicsBySkill.get(s.id) ?? []).includes(topicFilter)) return false;
    if (!searchQuery) return true;
    const q = searchQuery.toLowerCase();
    return (
      s.name.toLowerCase().includes(q) ||
      s.description.toLowerCase().includes(q) ||
      s.category.toLowerCase().includes(q) ||
      s.content?.toLowerCase().includes(q) ||
      s.principles.some((p) => p.toLowerCase().includes(q)) ||
      s.frameworks.some((f) => f.toLowerCase().includes(q)) ||
      (activeTopicsBySkill.get(s.id) ?? []).some((tp) => tp.toLowerCase().includes(q))
    );
  });

  return (
    <div className="space-y-6">
      <PageHeader
        title="skills"
        description="Choose the expertise agents use for each topic."
        badge={
          <StatusBadge variant="neutral">
            {skills.length} skills · {categories.length} categories
          </StatusBadge>
        }
        actions={
          <>
          {isAdmin && <button type="button" onClick={() => void reloadMounted()} disabled={reloadingMounted}
            className="flex items-center gap-1.5 px-4 py-2 text-sm rounded-xl border border-outline-variant/30 disabled:opacity-50"
            title="Read mounted skills from their source folders again">
            <RefreshCw className={cn('w-4 h-4', reloadingMounted && 'animate-spin')} />
            {reloadingMounted ? 'Reloading mounted skills…' : 'Reload mounted skills'}
          </button>}
          <button type="button" onClick={() => setExchange('import')}
            className="flex items-center gap-1.5 px-4 py-2 text-sm rounded-xl border border-outline-variant/30 cursor-pointer"
            title="Import a skill bundle (JSON) or a SKILL.md, previewed before anything is written">
            <Upload className="w-4 h-4" />
            Import
          </button>
          <button type="button" onClick={() => setExchange('export')}
            className="flex items-center gap-1.5 px-4 py-2 text-sm rounded-xl border border-outline-variant/30 cursor-pointer"
            title="Export skills as one JSON bundle">
            <Download className="w-4 h-4" />
            Export
          </button>
          <button type="button" onClick={() => setExchange('package')}
            className="flex items-center gap-1.5 px-4 py-2 text-sm rounded-xl border border-outline-variant/30 cursor-pointer"
            title="Share or install a persona, roles, skills and schedules as one file">
            <Package className="w-4 h-4" />
            Packages
          </button>
          <button
            onClick={() => setShowCreate(true)}
            className="flex items-center gap-1.5 px-4 py-2 text-sm bg-primary text-on-primary rounded-xl hover:bg-primary-dim cursor-pointer"
          >
            <Plus className="w-4 h-4" />
            Create Skill
          </button>
          </>
        }
      />
      <DesktopPageNav label="Skills views" links={[
        { label: 'Skills', href: '/skills', active: true },
        { label: pendingProposals > 0 ? `Suggestions (${pendingProposals})` : 'Suggestions', href: '/skills/proposals' },
      ]} />


      <SkillUsage />
      {reloadResult && <p role="status" className="text-sm text-tertiary">{reloadResult}</p>}
      {(reloadError || skillsError) && <p role="alert" className="text-sm text-error">{reloadError || 'Could not refresh the skill list. Previously loaded skills are kept.'}</p>}

      {/* Search + Category filter */}
      <div className="flex flex-wrap gap-2">
        <div className="relative min-w-0 flex-[1_1_18rem]">
          <Search className="absolute left-3 top-1/2 -translate-y-1/2 w-4 h-4 text-on-surface-variant" />
          <input
            type="text"
            value={searchQuery}
            onChange={(e) => setSearchQuery(e.target.value)}
            aria-label="Search skills"
            placeholder="Search skills, principles, frameworks..."
            className="w-full pl-10 pr-4 py-2 bg-surface-container border border-outline-variant/10 rounded-lg text-sm focus:ring-2 focus:ring-primary text-on-surface"
          />
        </div>
        {/* Topic filter — show only skills actively assigned to a topic. Sourced
            from the canonical /topics list so every real topic is selectable. */}
        <select
          value={topicFilter}
          onChange={(e) => setTopicFilter(e.target.value)}
          title="Filter by assigned topic"
          className="max-w-full px-3 py-1.5 bg-surface-container border border-outline-variant/10 rounded-lg text-xs text-on-surface focus:ring-2 focus:ring-primary cursor-pointer"
        >
          <option value="">All topics</option>
          {topicOptions.map((opt) => (
            <option key={opt.value} value={opt.value}>{opt.label}</option>
          ))}
        </select>
        <select
          value={placeFilter}
          onChange={(e) => setPlaceFilter(e.target.value as typeof placeFilter)}
          aria-label="Filter by workspace"
          className="max-w-full px-3 py-1.5 bg-surface-container border border-outline-variant/10 rounded-lg text-xs text-on-surface focus:ring-2 focus:ring-primary cursor-pointer"
        >
          <option value="all">Skills of any workspace</option>
          <option value="here">Used in this workspace</option>
          {personalId && <option value="only">Only for this workspace</option>}
        </select>
        <div className="flex gap-1.5 flex-wrap">
          <button
            onClick={() => setCategoryFilter(null)}
            className={cn(
              'px-3 py-1.5 rounded-lg text-xs font-medium cursor-pointer transition-colors',
              !categoryFilter
                ? 'bg-primary text-on-surface'
                : 'bg-surface-container-high text-on-surface-variant hover:bg-surface-container-high'
            )}
          >
            All
          </button>
          {categories.map((cat) => (
            <button
              key={cat}
              onClick={() => setCategoryFilter(categoryFilter === cat ? null : cat)}
              className={cn(
                'px-3 py-1.5 rounded-lg text-xs font-medium cursor-pointer transition-colors',
                categoryFilter === cat
                  ? 'bg-primary text-on-surface'
                  : 'bg-surface-container-high text-on-surface-variant hover:bg-surface-container-high'
              )}
            >
              {cat}
            </button>
          ))}
        </div>
      </div>

      {/* Skills list */}
      {isLoading ? (
        <div className="bg-surface-container rounded-xl ring-1 ring-outline-variant/10 p-8 text-center text-on-surface-variant">
          <Loader2 className="w-5 h-5 animate-spin inline mr-2" />
          loading...
        </div>
      ) : filtered.length === 0 ? (
        <div className="bg-surface-container rounded-xl ring-1 ring-outline-variant/10 p-8 text-center animate-enter">
          <p aria-hidden className="text-2xl text-outline-variant mb-2">[ ]</p>
          <p className="text-on-surface-variant">no skills found</p>
          <p className="text-sm text-on-surface-variant mt-1">Click &quot;Create Skill&quot; to add domain knowledge that agents can use during conversations.</p>
        </div>
      ) : (
        <div className="space-y-3 stagger">
          {filtered.map((skill) => (
            <SkillCard
              key={skill.id}
              skill={skill}
              activeTopics={activeTopicsBySkill.get(skill.id) ?? []}
              onEdit={setEditingSkill}
              onDelete={setDeletingSkill}
            />
          ))}
        </div>
      )}

      {/* Dialogs */}
      {showCreate && <CreateSkillDialog onClose={() => setShowCreate(false)} />}
      {editingSkill && <EditSkillDialog skill={editingSkill} onClose={() => setEditingSkill(null)} />}
      {deletingSkill && <DeleteSkillDialog skill={deletingSkill} onClose={() => setDeletingSkill(null)} />}
      {exchange === 'export' && <ExportSkillsDialog skills={filtered} onClose={() => setExchange(null)} />}
      {exchange === 'import' && <ImportSkillsDialog isAdmin={isAdmin} onClose={() => setExchange(null)} />}
      {exchange === 'package' && <AgentPackageDialog skills={skills.filter(s => s.workspaceId === null || s.workspaceId === personalId)} isAdmin={isAdmin} onClose={() => setExchange(null)} />}
    </div>
  );
}
