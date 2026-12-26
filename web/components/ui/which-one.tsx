import Link from 'next/link';

/** The ways to get work done; docs/WAYS-TO-WORK.md has the same table. */
const WAYS = [
  { want: 'An answer, or one bounded change now', use: 'Chat', href: '/chat' },
  { want: 'Fixed stages, with your approval in between', use: 'Pipeline', href: '/pipelines' },
  { want: 'Something done later, by you or an agent role', use: 'To-do', href: '/tasks' },
  { want: 'A separate task done on its own, which you check yourself', use: 'Thread', href: '/' },
  { want: 'A result looked after until it is verified, across sessions', use: 'Goal', href: '/companion' },
  { want: 'Something at set times, or when an event arrives', use: 'Schedule or hook', href: '/hooks' },
];

/** Folded help on pages that are one of several ways to get work done. */
export function WhichOne() {
  return (
    <details className="text-sm text-on-surface-variant">
      <summary className="w-fit cursor-pointer">Chat, pipeline, to-do or goal: which one?</summary>
      <table className="mt-2 text-left">
        <thead>
          <tr><th className="py-1 pr-6 font-medium">You want</th><th className="py-1 font-medium">Use</th></tr>
        </thead>
        <tbody>
          {WAYS.map(way => (
            <tr key={way.href} className="align-top">
              <td className="py-1 pr-6">{way.want}</td>
              <td className="py-1"><Link className="text-primary hover:underline" href={way.href}>{way.use}</Link></td>
            </tr>
          ))}
        </tbody>
      </table>
    </details>
  );
}
