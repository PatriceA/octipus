'use client';

import Link from 'next/link';
import { OnboardingGuide } from '@/components/onboarding/onboarding-guide';
import { PageHeader } from '@/components/ui/page-header';

/** The setup guide on its own page, to set up more after the first time. */
export default function OnboardingPage() {
  return (
    <main aria-label="Page content" className="min-h-dvh bg-background p-4 text-on-surface sm:p-8">
      <div className="mx-auto w-full max-w-4xl space-y-6 font-sans">
        <PageHeader
          title="Welcome to Octipus"
          description="Connect an AI model, try your first chat, then add what you need."
          actions={<Link href="/" className="text-sm text-primary hover:underline">Back to Desktop</Link>}
        />
        <OnboardingGuide variant="page" />
      </div>
    </main>
  );
}
