import type { OnboardingState, UseCaseId } from './types';

/** A first request the guide offers at its end, as a draft for a new chat. */
export interface FirstTask { id: string; title: string; prompt: string }

const MAX_TASKS = 4;

/**
 * Up to four first tasks that this install can really do now: each one needs
 * what it works on to be in place (docs/ONBOARDING.md, "Your first task").
 * Without a chat model there is nothing to offer.
 */
export function firstTasks(state: OnboardingState, useCases: UseCaseId[]): FirstTask[] {
  if (!state.models.chatAssigned) return [];
  const picked = (id: UseCaseId) => useCases.includes(id);
  const tasks: Array<FirstTask | false> = [
    Boolean(state.mailbox && state.modules?.enabled.includes('inbox')) && {
      id: 'brief', title: 'Brief me on today',
      prompt: 'Brief me on today: my meetings, the mail that needs an answer from me, and what is due. Only read; do not send or change anything.',
    },
    Boolean(state.workspaceRoot) && {
      id: 'map', title: 'Explain one of my projects',
      prompt: 'List the projects in my workspace folder and ask me which one to look at. Then explain what it does, how it is built and tested, and where I would start reading. Do not change any files.',
    },
    Boolean(state.workspaceRoot) && picked('development') && {
      id: 'issue', title: 'Fix one open issue',
      prompt: 'Look at the open issues of one of my repositories (ask me which) and suggest a small one to fix. Show me your plan before you change any files. If you cannot read the issues, tell me what is missing.',
    },
    picked('research') && {
      id: 'research', title: 'Research a question',
      prompt: 'I want to research a question. Ask me what it is and what I need the answer for, then compare the best sources and tell me what is certain and what is not.',
    },
    picked('product') && {
      id: 'outline', title: 'Turn an idea into a spec',
      prompt: 'Help me turn a product idea into a one-page spec. Ask me about the idea first, one question at a time.',
    },
    { id: 'week', title: 'Plan my week', prompt: 'Help me plan my week. Ask me what has to happen and what can wait, then suggest a plan.' },
    { id: 'abilities', title: 'See what you can do here', prompt: 'What can you do for me with what is set up here? Give me five useful examples, and say what each would still need.' },
  ];
  return tasks.filter((t): t is FirstTask => t !== false).slice(0, MAX_TASKS);
}
