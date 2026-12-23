/**
 * "Report a problem": what this tab saw go wrong, and the text of the GitHub
 * issue drafted from it. Nothing here sends anything: the person reads the
 * draft and submits it on GitHub.
 */

const REPO = 'https://github.com/PatriceA/octipus';
export const SECURITY_POLICY_URL = `${REPO}/blob/main/SECURITY.md`;
const MAX_PROBLEMS = 8;
const MAX_LINE = 240;
/** GitHub refuses longer addresses (414); the draft travels in the address. */
const MAX_URL = 7_500;

const problems: Array<{ at: string; text: string }> = [];

/**
 * Takes out what does not belong in a public issue: keys, addresses, ids and
 * the names in home folders. It cannot know what else is private, which is why
 * the draft is shown first.
 */
export function redact(text: string): string {
  return text
    .replace(/-----BEGIN [^-]+-----[\s\S]*?(?:-----END [^-]+-----|$)/g, '<key>')
    .replace(/\b[a-z][a-z0-9+.-]*:\/\/[^\s"'<>)]+/gi, '<url>')
    .replace(/\b(bearer|basic)\s+[\w.~+/=-]+/gi, '$1 <key>')
    .replace(/((?:api[_-]?key|token|secret|password|passwd|authorization)["']?\s*[:=]\s*)(["']?)[^\s"',;<]+\2/gi, '$1<key>')
    .replace(/\b(?:(?:sk|pk|rk|hf|gh[oprsu]|github_pat|glpat|xox[a-z])[-_]|AIza|AKIA|eyJ)[-_A-Za-z0-9.]{12,}/g, '<key>')
    .replace(/[\w.+-]+@[\w-]+(?:\.[\w-]+)+/g, '<email>')
    .replace(/\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b/gi, '<id>')
    .replace(/\b(?:\d{1,3}\.){3}\d{1,3}\b/g, '<ip>')
    .replace(/(\/(?:home|Users)\/|[A-Z]:\\Users\\)[^/\\\s"']+/g, '$1<user>')
    .replace(/\?[^\s"']*=[^\s"']*/g, '?<query>')
    .replace(/\b(?=[\w+=-]*\d)(?=[\w+=-]*[A-Za-z])[\w+=-]{32,}/g, '<key>');
}

/** One redacted line, cut to a readable length. */
export function problemLine(text: string): string {
  const line = redact(text).replace(/\s+/g, ' ').replaceAll('`', "'").trim();
  return line.length > MAX_LINE ? `${line.slice(0, MAX_LINE)}…` : line;
}

/** Keeps the last few errors of this tab, in memory only. */
export function rememberProblem(text: string) {
  const line = problemLine(text);
  const last = problems.at(-1);
  if (last?.text === line) last.at = new Date().toISOString();
  else problems.push({ at: new Date().toISOString(), text: line });
  if (problems.length > MAX_PROBLEMS) problems.shift();
}

/** Also keeps errors of the page itself. Returns the function that stops it. */
export function watchPageErrors(): () => void {
  const onError = (event: ErrorEvent) => rememberProblem(`Page error: ${event.message}`);
  const onRejection = ({ reason }: PromiseRejectionEvent) => {
    // A refused request is already in the list, with its path.
    if (reason instanceof Error && reason.name !== 'ApiError') rememberProblem(`Page error: ${reason.message}`);
  };
  window.addEventListener('error', onError);
  window.addEventListener('unhandledrejection', onRejection);
  return () => {
    window.removeEventListener('error', onError);
    window.removeEventListener('unhandledrejection', onRejection);
  };
}

export const recentProblems = (): string[] => problems.map(({ at, text }) => `${at.slice(0, 16).replace('T', ' ')} UTC ${text}`);

/** The address of a new issue with the draft filled in. Too long a draft loses its end, and `cut` says so. */
export function issueUrl(title: string, description: string, details: string): { url: string; cut: boolean } {
  const build = (what: string, text: string, note = '') => `${REPO}/issues/new?${new URLSearchParams({
    title,
    body: `${what}\n\n### Details\n\n\`\`\`text\n${text}\n\`\`\`\n${note}`,
  })}`;
  let url = build(description, details);
  if (url.length <= MAX_URL) return { url, cut: false };
  const lines = details.split('\n');
  let what = description;
  do {
    if (lines.length > 1) lines.pop();
    else what = what.slice(0, Math.floor(what.length * 0.8));
    url = build(what, lines.join('\n').slice(0, lines.length > 1 ? undefined : MAX_LINE), '\n(shortened)');
  } while (url.length > MAX_URL && what);
  return { url, cut: true };
}
