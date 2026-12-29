import { useQuery } from '@tanstack/react-query';
import { ArrowRight, Download } from 'lucide-react';
import Link from 'next/link';
import { useSearchParams } from 'next/navigation';
import { useWorkspaceProject } from '@/hooks/useWorkspaceProject';
import { onboardingQuery, workspaceChatModel } from '@/lib/onboarding';
import { usePageOn } from '@/lib/modules';
import { promptHref } from '@/lib/prompt-link';
import { useWorkspace } from '@/lib/workspace-context';

const examples = [
  {
    id: 'finance', area: 'Finance', title: 'Compare spending with a budget',
    prompt: 'Use only these sample figures in EUR. Budget: Marketing 10000, Travel 5000. Actuals: Marketing 12000, Travel 4500. Show a table of actual minus budget for each category and in total. Draft a two-sentence explanation for management. Separate facts from possible causes. Do not send anything.',
    check: 'Marketing is €2,000 over budget. Travel is €500 under. The net overspend is €1,500. The figures alone cannot explain why.',
  },
  {
    id: 'office', area: 'Office work', title: 'Turn meeting notes into a checklist',
    prompt: 'From these sample notes, draft a checklist with owner and deadline. Maya will confirm the venue by Tuesday. Leon will share the agenda. We still need someone to book catering by Friday. Mark missing details as unknown. Do not create tasks or contact anyone.',
    check: 'Three actions. Leon has no deadline and catering has no owner.',
  },
  {
    id: 'sales', area: 'Customer service', title: 'Draft a customer update',
    prompt: 'Draft a short reply to this fictional message: “Is my replacement on the way?” We received the return on Monday and have no shipping date yet. Do not send the reply or look up a customer.',
    check: 'The draft confirms receipt and avoids promising a shipping date.',
  },
  {
    id: 'people', area: 'HR', title: 'Prepare a first-day agenda',
    prompt: 'Plan a fictional first morning from 9 to 12 with a 30-minute team introduction at 10, an hour for equipment setup and a 15-minute break. Show unallocated time. Do not book meetings.',
    check: 'There should be 75 minutes free and no overlapping events.',
  },
  {
    id: 'projects', area: 'Projects', title: 'Identify a delivery risk',
    prompt: 'Create a draft plan from these sample milestones: the design arrives Thursday, review takes one full working day after delivery, and launch requires approval before Friday morning. Flag any conflict and suggest two options. Do not change any tasks.',
    check: 'Friday morning is too early. Ask for the design sooner or move the launch.',
  },
  {
    id: 'research', area: 'Research', title: 'Compare two proposals',
    prompt: 'Using only this sample, compare two offers for 12 months. A costs €100 per month. B costs €80 per month plus €300 once. Show assumptions, totals and what the price comparison leaves open.',
    check: 'A costs €1,200 and B costs €1,260. The sample says nothing about service quality.',
  },
  {
    id: 'software', area: 'Development', title: 'Review a sample bug',
    prompt: 'Review this example without running code or accessing files: function total(items) { return items.reduce((a, b) => a + b); }. Explain the empty-list case, suggest a fix and give two tests.',
    check: 'An empty list throws. An initial value of zero handles it. Test both empty and populated lists.',
  },
];

const monthly = 'Help me prepare a monthly variance report. Inspect the attached budget and actuals. Ask only for a missing period, currency or other unclear inputs. Confirm the worksheets, source rows and totals before calculating. Stop and flag missing inputs or unreadable sheets. Show actual minus budget by category and in total, with source references. Draft a management summary and ask before exporting a new workbook. Do not change the originals, schedule work or send messages.';

/** Only the supplied fictional text enters a link. Personal data belongs in the composer. */
export function WorkExamples() {
  const params = useSearchParams();
  const example = examples.find(item => item.id === params.get('task')) ?? examples[0];
  const { activeWorkspace, access } = useWorkspace();
  const pageOn = usePageOn();
  const canChat = activeWorkspace?.kind === 'personal' && access.canWrite && pageOn('/chat');
  const setup = useQuery({ ...onboardingQuery, enabled: canChat, staleTime: 0 });
  const project = useWorkspaceProject(canChat ? activeWorkspace.id : null);
  const override = workspaceChatModel(project.data);
  const ready = canChat && project.isSuccess && (override?.available ?? (setup.isSuccess && setup.data.models.chatAssigned));
  return <section aria-label="Practice with sample data" className="space-y-5">
    <nav aria-label="Sample tasks" className="flex flex-wrap gap-2">
      {examples.map(item => <Link key={item.id} href={`/onboarding?view=examples&task=${item.id}`}
        aria-current={item.id === example.id ? 'page' : undefined}
        className="rounded-full border border-outline-variant px-3 py-2 text-sm aria-[current=page]:bg-primary aria-[current=page]:text-on-primary">{item.area}</Link>)}
    </nav>
    <div className="rounded-2xl bg-surface-container-low p-4 sm:p-6 space-y-4" aria-live="polite">
      <h2 className="text-xl font-semibold">{example.title}</h2>
      <p className="text-sm leading-relaxed">{example.prompt}</p>
      {ready ? <>
        <Link className="inline-flex items-center gap-2 rounded-full bg-primary px-4 py-2 text-sm font-semibold text-on-primary" href={promptHref(example.prompt)}>Open sample draft <ArrowRight size={16} aria-hidden /></Link>
        <p className="text-sm">If asked, choose Normal. Review the whole draft, including any earlier text. Edit before sending. Sending can incur model usage charges.</p>
      </> : !canChat ? <p>Open a personal workspace with chat access to try a draft.</p>
        : setup.isPending || project.isPending ? <p>Checking chat access…</p>
        : setup.isError || project.isError ? <p>Couldn’t check chat access. <button className="underline" onClick={() => { void setup.refetch(); void project.refetch(); }}>Check again</button></p>
        : override?.available === false ? <p>The workspace model is unavailable. <Link className="underline" href="/workspace-setup">Review workspace setup</Link></p>
        : <p>A chat model is needed. <Link className="underline" href="/onboarding">Check setup</Link></p>}
      <details key={example.id} className="text-sm">
        <summary className="cursor-pointer font-semibold">Check the expected result</summary>
        <p className="mt-2">{example.check}</p>
      </details>
    </div>
    {example.id === 'finance' && <section className="space-y-3 text-sm">
      <h2 className="text-lg font-semibold">Repeat with monthly files</h2>
      <p>Practice with these two CSVs. Open the monthly draft, attach both files and give the month and currency. Check the result against the sample above.</p>
      <div className="flex flex-wrap gap-4">
        {['Budget', 'Actuals'].map((name, i) => <a key={name} download={`Sample-${name}.csv`}
          href={`data:text/csv;charset=utf-8,${encodeURIComponent(`Category,${name} (EUR)\r\nMarketing,${i ? 12000 : 10000}\r\nTravel,${i ? 4500 : 5000}\r\n`)}`}
          className="inline-flex items-center gap-1 text-primary underline"><Download size={15} aria-hidden />Sample {name}.csv</a>)}
      </div>
      {ready && <Link className="inline-block text-primary underline" href={promptHref(monthly)}>Open monthly report draft</Link>}
      <p>Return here for a fresh draft next month. Before using real files, confirm you can share them with the configured provider. Find previous reports in Browse sessions on your desktop.</p>
    </section>}
    <Link href="/onboarding" className="inline-block text-sm underline">Back to setup</Link>
  </section>;
}
