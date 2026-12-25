'use client';

import Link from 'next/link';
import { OnboardingGuide } from '@/components/onboarding/onboarding-guide';
import { PageHeader } from '@/components/ui/page-header';

/** The setup guide on its own page, to set up more after the first time. */
export default function OnboardingPage() {
  return (
    <main aria-label="Page content" className="min-h-dvh bg-background dark:bg-[url('/desktop-ocean.webp')] bg-center bg-cover px-3 py-5 text-on-surface sm:p-8">
      <div className="mx-auto w-full max-w-4xl space-y-5 rounded-3xl bg-surface p-4 shadow-xl sm:p-7 font-sans">
        <PageHeader
          className="[&_h1]:font-serif [&_h1]:text-3xl [&_h1]:font-normal"
          title="Welcome to Octipus"
          description="Connect an AI model, try your first chat, then add what you need."
          actions={<Link href="/" className="text-sm text-primary hover:underline">Back to Desktop</Link>}
        />
        <OnboardingGuide variant="page" />
      </div>
    </main>
  );
}
