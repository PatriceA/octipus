'use client';

import Link from 'next/link';
import { useSearchParams } from 'next/navigation';
import { useEffect, useRef } from 'react';
import { WorkExamples } from '@/components/onboarding/work-examples';
import { MemberGuide } from '@/components/onboarding/member-guide';
import { OnboardingGuide } from '@/components/onboarding/onboarding-guide';
import { PageHeader } from '@/components/ui/page-header';
import { WorkspaceGate } from '@/components/workspace-gate';
import { useAuth } from '@/lib/auth-context';

/** Signed-in getting started, with installation setup for administrators. */
export default function OnboardingPage() {
  const { user } = useAuth();
  const params = useSearchParams();
  const examples = params.get('view') === 'examples';
  const personal = !user?.isAdmin && params.get('view') === 'personal';
  const heading = useRef<HTMLHeadingElement>(null);
  useEffect(() => { heading.current?.focus(); }, [personal, examples]);

  return (
    <main aria-label="Page content" className="guide-wallpaper min-h-dvh bg-background dark:bg-[url('/desktop-ocean.webp')] bg-center bg-cover px-3 py-5 text-on-surface sm:p-8">
      <div className="mx-auto w-full max-w-4xl space-y-5 rounded-3xl bg-surface p-4 shadow-xl sm:p-7 font-sans">
        <PageHeader
          className="[&_h1]:font-serif [&_h1]:text-3xl [&_h1]:font-normal"
          headingRef={heading}
          title={examples ? 'Try a sample task' : user?.isAdmin ? 'Setup guide' : personal ? 'Personal setup guide' : 'Getting started'}
          description={examples ? 'Explore fictional examples without connecting files or mail.' : user?.isAdmin ? 'Review and configure your Octipus installation.' : personal ? 'Review optional connections, workspaces and agents for your account.' : undefined}
          actions={<Link href={personal ? '/onboarding' : '/'} className="text-sm text-primary hover:underline">{personal ? 'Back to Getting started' : 'Back to Desktop'}</Link>}
        />
        {examples ? <WorkExamples /> : user?.isAdmin ? <OnboardingGuide variant="page" />
          : personal ? <WorkspaceGate><OnboardingGuide variant="personal" /></WorkspaceGate>
            : <MemberGuide />}
      </div>
    </main>
  );
}
