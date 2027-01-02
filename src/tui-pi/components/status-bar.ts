/**
 * Status rows: app name, connection dot, project label, cumulative
 * token/cost/turn counters, optional active expert, plan and model. Wraps
 * to several rows (`setMaxRows` caps them); the chat frame puts them at
 * the bottom of the screen, the editor at the top.
 */
import { type Component, truncateToWidth, wrapTextWithAnsi, displayLine, displayText, visibleWidth } from '@/tui-kit';
import type { ConnectionStatus } from '@/client/gateway-client';
import { chalk, getPalette } from '../theme/defaults';
import { getGlyphs } from '../theme/glyphs';

export interface CumulativeStats { tokens: number; cost: number; turns: number }

/** Last prompt's context fill. `window` absent ⇒ the model's size is unknown. */
export interface ContextFill { used: number; window?: number }

export interface McpSummary { connected: number; total: number }

export class StatusBar implements Component {
  private maxRows = 12;
  setMaxRows(rows: number): void { this.maxRows = Math.max(1, rows); }
  private status: ConnectionStatus = 'disconnected';
  private project?: string;
  private expert: string | null = null;
  private stats: CumulativeStats = { tokens: 0, cost: 0, turns: 0 };
  private mcp: McpSummary | null = null;
  private context: ContextFill | null = null;
  private user: string | null = null;
  private model: string | null = null;
  private mode: string | null = null;
  private hint: string | null = null;
  private plan: string | null = null;
  private planDetails: string | null = null;
  setPlanDetails(text: string | null): void { this.planDetails = text === null ? null : displayText(text); }
  isPlanExpanded(): boolean { return this.planDetails !== null; }
  setPlan(plan: string | null): void { this.plan = plan === null ? null : displayLine(plan); if (plan === null) this.planDetails = null; }

  setStatus(status: ConnectionStatus): void { this.status = status; }
  setProject(project: string | undefined): void { this.project = project === undefined ? undefined : displayLine(project); }
  setExpert(expert: string | null): void { this.expert = expert === null ? null : displayLine(expert); }
  setStats(stats: CumulativeStats): void { this.stats = stats; }
  setMcp(summary: McpSummary | null): void { this.mcp = summary; }
  setContext(fill: ContextFill | null): void { this.context = fill; }
  /** Signed-in username, or null while signed out. */
  setUser(user: string | null): void { this.user = user === null ? null : displayLine(user); }
  /** Model of the current or last root turn. Kept after the turn ends: the
   *  activity line that used to carry it disappears with the turn, so which
   *  model answered was only visible while it was still answering. */
  setModel(model: string | null): void { this.model = model === null ? null : displayLine(model); }
  /** What the session may do when that is not the normal: `plan mode`. Null hides it. */
  setMode(mode: string | null): void { this.mode = mode; }
  /** Dim reminder at the end of the row, only where all of it fits. */
  setHint(hint: string | null): void { this.hint = hint; }

  invalidate(): void { /* no cached state */ }

  render(width: number): string[] {
    const palette = getPalette();
    const dot = this.status === 'connected'
      ? chalk.hex(palette.ok)('●')
      : this.status === 'connecting' || this.status === 'authenticating'
        ? chalk.hex(palette.warn)('●')
        : chalk.hex(palette.error)('●');
    const title = chalk.bold.hex(palette.accent)('Octipus');
    const parts: string[] = [`${dot} ${title}`, chalk.hex(palette.dim)(this.status)];
    if (this.mode) parts.push(chalk.hex(palette.warn)(`[${this.mode}]`));
    // Whose account this terminal is acting as. `local` is not a user: it
    // reaches no personal memories, vault secrets or account settings, so the
    // difference has to be visible without asking.
    parts.push(this.user
      ? chalk.hex(palette.ok)(`@${this.user}`)
      : chalk.hex(palette.dim)('@local'));
    if (this.project) parts.push(chalk.hex(palette.statusFg)(`${getGlyphs().project}${this.project}`));
    if (this.expert)  parts.push(chalk.hex(palette.accent)(`⟨${this.expert}⟩`));
    if (this.mcp && this.mcp.total > 0) {
      const colour = this.mcp.connected === this.mcp.total ? palette.ok
                   : this.mcp.connected === 0              ? palette.error
                   :                                         palette.warn;
      parts.push(chalk.hex(colour)(`mcp:${this.mcp.connected}/${this.mcp.total}`));
    }
    if (this.stats.tokens > 0 || this.stats.turns > 0) {
      const summary = `${formatTokens(this.stats.tokens)} · ${this.stats.turns} turns`
        + (this.stats.cost > 0 ? ` · $${this.stats.cost.toFixed(4)}` : '');
      parts.push(chalk.hex(palette.statusFg)(summary));
    }
    if (this.context && this.context.used > 0) {
      // Percentage when the window is known, raw size otherwise — an unknown
      // window is common for a self-hosted model with no metadata, and a made-up
      // denominator would read as a real one.
      if (this.context.window && this.context.window > 0) {
        const pct = Math.round((this.context.used / this.context.window) * 100);
        const colour = pct >= 90 ? palette.error : pct >= 70 ? palette.warn : palette.statusFg;
        parts.push(chalk.hex(colour)(`ctx ${pct}% (${formatTokens(this.context.used)})`));
      } else {
        parts.push(chalk.hex(palette.statusFg)(`ctx ${formatTokens(this.context.used)}`));
      }
    }
    // Last on the line on purpose: a narrow terminal truncates from the right,
    // and a long slug must not push the context-fill warning off the edge.
    if (this.model) parts.push(chalk.hex(palette.dim)(this.model));
    const hint = this.hint ? chalk.hex(palette.dim)(this.hint) : null;
    if (hint && visibleWidth([...parts, hint].join('  ')) <= width) parts.push(hint);
    const planLine = this.plan ? [truncateToWidth(chalk.hex(palette.accent)(`Plan · ${this.plan}`), width)] : [];
    if (this.planDetails) {
      const source = this.planDetails.split('\n');
      const steps = source.filter(line => /^\[(?:x|>|!| |-|done|active|pending)\]/.test(line));
      const active = steps.findIndex(line => /^\[(?:>|!|active)\]/.test(line));
      const visible = steps.length ? steps.slice(Math.max(0, active - 1), Math.max(0, active - 1) + 4) : source.slice(0, 4);
      planLine.push(...visible.flatMap(line => wrapTextWithAnsi(line, Math.max(1, width))).slice(0, 5).map(line => chalk.hex(palette.statusFg)(line)));
    }
    if (this.plan || this.planDetails) planLine.push(truncateToWidth(chalk.hex(palette.dim)(this.planDetails ? '/plan-hide · /plan-feedback <change>' : '/work-plan · /plan-feedback <change>'), width));
    return fitStatusRows([...planLine, truncateToWidth(parts.join('  '), width)], this.maxRows);
  }
}

function formatTokens(tokens: number): string {
  if (tokens >= 1_000_000) return `${(tokens / 1_000_000).toFixed(1)}M tok`;
  if (tokens >= 1_000)     return `${(tokens / 1_000).toFixed(1)}k tok`;
  return `${tokens} tok`;
}

/** Keep plan identity, its actions, and connection visible when details shrink. */
export function fitStatusRows(lines: string[], rows: number): string[] {
  if (lines.length <= rows) return lines;
  if (rows <= 1) return lines.slice(-1);
  if (rows === 2) return [lines[0], lines[lines.length - 1]];
  return [lines[0], ...lines.slice(1, -2).slice(0, rows - 3), ...lines.slice(-2)];
}
