import type { ReactNode } from 'react';

/** A shared, signed-out surface. No account data is needed for the portrait. */
export function EntryPanel({ title, children }: { title: string; children: ReactNode }) {
  return (
    <main className="entry-wallpaper flex min-h-dvh items-center justify-center bg-[#061722] bg-[url('/desktop-ocean.webp')] bg-cover bg-center p-4 font-sans">
      <div className="w-full max-w-md rounded-3xl border border-outline-variant bg-surface p-5 text-on-surface shadow-xl sm:p-7">
        <img src="/desktop-companion/pebble/still.png" alt="" width={76} height={76} className="mx-auto mb-2 object-contain" />
        <h1 className="mb-5 text-center font-serif text-3xl tracking-tight">{title}</h1>
        {children}
      </div>
    </main>
  );
}
