/**
 * MCP server list overlay.
 *
 * Read-only snapshot of the configured MCP servers and their
 * connection state. Useful for spotting "MCP brought down a server"
 * during a long-running session without leaving the TUI.
 *
 * The component takes a small provider interface so it can be tested
 * without a backend; `ApiMcpProvider` reads the backend's REST API.
 */
import {
  type Component,
  type Focusable,
  matchesKey,
} from '@/tui-kit';
import { drawBox, fitBoxWidth } from '@/tui-kit/overlay-frame';
import { chalk, getPalette } from '@/tui-pi/theme/defaults';
import type { ApiClient } from '../api-client';

export type MCPConnectionStatus = 'connected' | 'connecting' | 'disconnected' | 'error';

export interface MCPServerSummary {
  id: string;
  name: string;
  /** Transport label, e.g. 'stdio', 'sse', 'http'. */
  transport?: string;
  status: MCPConnectionStatus;
  toolCount?: number;
  error?: string;
}

export interface MCPServerListProvider {
  list(): readonly MCPServerSummary[];
  /** Optional: triggers a force-reconnect for the highlighted server. */
  reload?(serverId: string): Promise<void>;
}

export interface MCPServerListOptions {
  provider: MCPServerListProvider;
  onClose: () => void;
}

export class MCPServerList implements Component, Focusable {
  focused = false;
  private selected = 0;
  private summaries: readonly MCPServerSummary[] = [];

  constructor(private readonly options: MCPServerListOptions) {
    this.summaries = options.provider.list();
  }

  invalidate(): void {
    this.summaries = this.options.provider.list();
  }

  handleInput(data: string): void {
    if (matchesKey(data, 'escape')) { this.options.onClose(); return; }
    if (matchesKey(data, 'up'))   { this.move(-1); return; }
    if (matchesKey(data, 'down')) { this.move( 1); return; }
    if (matchesKey(data, 'home')) { this.selected = 0; return; }
    if (matchesKey(data, 'end'))  { this.selected = Math.max(0, this.summaries.length - 1); return; }
    if (matchesKey(data, 'r') && this.options.provider.reload) {
      const target = this.summaries[this.selected];
      if (target) void this.options.provider.reload(target.id);
    }
  }

  render(width: number): string[] {
    const palette = getPalette();
    const border = (text: string) => chalk.hex(palette.border)(text);
    const dim = (text: string) => chalk.hex(palette.dim)(text);
    const accent = (text: string) => chalk.hex(palette.accent)(text);

    const summaries = this.summaries;
    const header = accent(`MCP servers · ${summaries.filter((s) => s.status === 'connected').length}/${summaries.length} connected`);
    const help = dim('↑↓ navigate · r reload · Esc close');

    const rows = summaries.length === 0
      ? [dim('No MCP servers configured.')]
      : summaries.map((s, i) => renderRow(s, i === this.selected, palette));

    const body = [header, ...rows, help];
    return drawBox([body], fitBoxWidth(body, width), border);
  }

  private move(delta: number): void {
    if (this.summaries.length === 0) return;
    this.selected = Math.min(this.summaries.length - 1, Math.max(0, this.selected + delta));
  }

  // ── Test helpers ───────────────────────────────────────────────

  getSelectedIndex(): number { return this.selected; }
}

function renderRow(summary: MCPServerSummary, selected: boolean, palette: ReturnType<typeof getPalette>): string {
  const dot = chalk.hex(statusColor(summary.status, palette))('●');
  const name = chalk.hex(palette.fg)(summary.name);
  const meta = chalk.hex(palette.dim)(
    `${summary.transport ?? 'unknown'}${summary.toolCount !== undefined ? ` · ${summary.toolCount} tools` : ''}`
    + (summary.error ? ` · ${summary.error}` : ''),
  );
  const text = `${dot} ${name}  ${meta}`;
  return selected ? chalk.bgHex(palette.selection)(text) : text;
}

function statusColor(status: MCPConnectionStatus, palette: ReturnType<typeof getPalette>): string {
  switch (status) {
    case 'connected':    return palette.ok;
    case 'connecting':   return palette.warn;
    case 'disconnected': return palette.dim;
    case 'error':        return palette.error;
  }
}

/** A server row of the API's `GET /api/mcp/servers`. */
interface McpServerRow { id: string; name?: string; transport?: string; status: MCPConnectionStatus; toolCount?: number; error?: string }

/**
 * The MCP servers the backend holds, read over its REST API
 * (`GET /api/mcp/servers`; `r` posts `/api/mcp/servers/:id/connect`). The
 * list shows the last good read; `refresh` returns why a read failed.
 */
export class ApiMcpProvider implements MCPServerListProvider {
  private rows: MCPServerSummary[] = [];

  constructor(private readonly api: Pick<ApiClient, 'getJson' | 'postJson'>) {}

  list(): readonly MCPServerSummary[] {
    return this.rows;
  }

  async refresh(): Promise<string | null> {
    const result = await this.api.getJson<{ servers?: McpServerRow[] }>('/mcp/servers');
    if (!result.ok) return result.error;
    this.rows = (result.data.servers ?? []).map((s) => ({
      id: s.id,
      name: s.name ?? s.id,
      transport: s.transport,
      status: s.status,
      toolCount: s.toolCount,
      error: s.error,
    }));
    return null;
  }

  async reload(serverId: string): Promise<void> {
    await this.api.postJson(`/mcp/servers/${encodeURIComponent(serverId)}/connect`, {});
    await this.refresh();
  }
}
