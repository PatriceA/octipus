//! The widgets' stylesheets, verbatim from src/core/artifacts/toolbox/widgets/*.ts
//! and `DEFAULT_LAYOUT_CSS` (src/core/artifacts/widget-render.ts).

pub(crate) const BAR_CSS: &str = r"
.aw-bar { display: flex; flex-direction: column; gap: 6px; font: 13px/1.4 system-ui, sans-serif; }
.aw-bar-row { display: grid; grid-template-columns: minmax(80px, 160px) 1fr 60px; gap: 12px; align-items: center; }
.aw-bar-key { color: #374151; font-weight: 500; overflow: hidden; text-overflow: ellipsis; white-space: nowrap; }
.aw-bar-track { background: #f3f4f6; border-radius: 4px; height: 14px; overflow: hidden; }
.aw-bar-fill { background: linear-gradient(90deg, #6366f1, #818cf8); height: 100%; border-radius: 4px; }
.aw-bar-value { text-align: right; color: #6b7280; font-variant-numeric: tabular-nums; }
.aw-empty { color: #6b7280; font-style: italic; padding: 16px; }
";
pub(crate) const HM_CSS: &str = r"
.aw-hm { display: grid; gap: 2px; font: 11px system-ui, sans-serif; }
.aw-hm-cell { aspect-ratio: 1 / 1; min-width: 14px; border-radius: 2px; background: #f3f4f6; }
.aw-hm-empty { background: #f9fafb; }
.aw-hm-xlabel { text-align: center; color: #6b7280; padding: 2px; transform: rotate(-30deg); transform-origin: center; }
.aw-hm-ylabel { color: #6b7280; padding-right: 6px; text-align: right; align-self: center; }
.aw-hm-corner { background: transparent; }
.aw-empty { color: #6b7280; font-style: italic; padding: 16px; }
";
pub(crate) const JSON_CSS: &str = r"
.aw-json { font: 13px/1.5 ui-monospace, monospace; color: #1f2937; }
.aw-json-node { margin-left: 0; }
.aw-json-node summary { cursor: pointer; color: #6b7280; }
.aw-json-row { margin-left: 16px; }
.aw-json-key { color: #6b7280; }
.aw-json-str { color: #047857; }
.aw-json-num { color: #1d4ed8; }
.aw-json-bool { color: #b91c1c; }
.aw-json-null, .aw-json-empty { color: #9ca3af; font-style: italic; }
";
pub(crate) const KPI_CSS: &str = r"
.aw-kpi { padding: 20px; border: 1px solid #e5e7eb; border-radius: 8px; background: #fff; font: 14px system-ui, sans-serif; }
.aw-kpi-value { font-size: 36px; font-weight: 700; color: #111827; line-height: 1.1; }
.aw-kpi-unit { font-size: 18px; font-weight: 500; color: #6b7280; margin-left: 4px; }
.aw-kpi-delta { font-size: 13px; margin-top: 4px; font-weight: 500; }
.aw-kpi-delta.pos { color: #047857; }
.aw-kpi-delta.neg { color: #b91c1c; }
.aw-kpi-label { font-size: 13px; color: #6b7280; margin-top: 8px; text-transform: uppercase; letter-spacing: 0.04em; }
";
pub(crate) const LIST_CSS: &str = r"
.aw-list { list-style: none; padding: 0; margin: 0; font: 14px/1.5 system-ui, sans-serif; }
.aw-list li { padding: 12px 0; border-bottom: 1px solid #f3f4f6; }
.aw-list-title { font-weight: 600; color: #111827; text-decoration: none; }
.aw-list-title:hover { text-decoration: underline; }
.aw-list-meta { font-size: 12px; color: #6b7280; margin-top: 2px; }
.aw-list-summary { margin: 6px 0 0; color: #374151; }
";
pub(crate) const MD_CSS: &str = r"
.aw-md { font: 14px/1.6 system-ui, sans-serif; color: #1f2937; }
.aw-md h1, .aw-md h2, .aw-md h3, .aw-md h4 { margin: 16px 0 8px; line-height: 1.2; }
.aw-md h1 { font-size: 24px; }
.aw-md h2 { font-size: 20px; }
.aw-md h3 { font-size: 17px; }
.aw-md p { margin: 0 0 8px; }
.aw-md ul { padding-left: 20px; margin: 8px 0; }
.aw-md code { background: #f3f4f6; padding: 2px 5px; border-radius: 3px; font-size: 13px; font-family: ui-monospace, monospace; }
.aw-md pre { background: #1f2937; color: #e5e7eb; padding: 12px; border-radius: 6px; overflow-x: auto; }
.aw-md pre code { background: none; padding: 0; color: inherit; }
.aw-md a { color: #2563eb; }
";
pub(crate) const MERMAID_CSS: &str = r"
.aw-mermaid { margin: 0; padding: 16px; border: 1px solid #e5e7eb; border-radius: 8px; background: #fafafa; }
.aw-mermaid pre { font: 12px/1.4 ui-monospace, monospace; white-space: pre; overflow-x: auto; margin: 0; color: #1f2937; }
.aw-mermaid-caption { font: 13px/1.4 system-ui, sans-serif; color: #6b7280; margin-top: 8px; text-align: center; }
";
pub(crate) const PIE_CSS: &str = r"
.aw-pie { display: flex; align-items: center; gap: 24px; font: 13px/1.5 system-ui, sans-serif; }
.aw-pie svg { width: 140px; height: 140px; flex: 0 0 auto; }
.aw-pie-legend { list-style: none; padding: 0; margin: 0; }
.aw-pie-legend li { display: flex; align-items: center; gap: 8px; padding: 3px 0; color: #374151; }
.aw-pie-swatch { width: 12px; height: 12px; border-radius: 3px; display: inline-block; }
.aw-pie-num { color: #6b7280; margin-left: 8px; font-variant-numeric: tabular-nums; }
.aw-empty { color: #6b7280; font-style: italic; padding: 16px; }
";
pub(crate) const TABLE_CSS: &str = r"
.aw-table-wrap { overflow-x: auto; border: 1px solid #e5e7eb; border-radius: 6px; }
.aw-table { width: 100%; border-collapse: collapse; font: 14px/1.4 system-ui, sans-serif; }
.aw-table th, .aw-table td { text-align: left; padding: 8px 12px; border-bottom: 1px solid #f3f4f6; }
.aw-table thead th { background: #f9fafb; position: sticky; top: 0; font-weight: 600; }
.aw-table tbody tr:hover { background: #f9fafb; }
.aw-empty { color: #6b7280; font-style: italic; padding: 16px; }
";
pub(crate) const DEFAULT_LAYOUT_CSS: &str = r"
.aw-grid { display: grid; grid-template-columns: repeat(4, 1fr); gap: 16px; padding: 16px; }
.aw-cell { min-width: 0; }
.aw-slot { display: block; }
.aw-slot-error { background: #fef2f2; color: #b91c1c; padding: 12px; border: 1px solid #fecaca; border-radius: 6px; }
.aw-slot-error p { margin: 6px 0 0; font-size: 13px; }
";
