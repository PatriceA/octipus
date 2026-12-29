'use client';

import { CheckCircle2 } from 'lucide-react';
import { useId, type Ref } from 'react';
import { optionsOf } from '../../../src/shared/onboarding/use-cases';
import type { Answers, AnswerValue, OnboardingState, Question, QuestionOption } from '../../../src/shared/onboarding/types';

const input = 'w-full rounded-md border border-outline-variant/40 bg-surface px-3 py-2 text-sm text-on-surface';
const optionFocus = 'peer-focus-visible:outline-2 peer-focus-visible:outline-offset-2 peer-focus-visible:outline-primary';

/** One question of the setup guide, with native controls and field descriptions. */
export function QuestionField({ q, value, answers, state, onChange, error, errorRef }: {
  q: Question;
  value: AnswerValue | undefined;
  answers: Answers;
  state: OnboardingState;
  onChange: (value: AnswerValue | undefined) => void;
  error?: string;
  errorRef?: Ref<HTMLParagraphElement>;
}) {
  const id = useId();
  const done = q.alreadyDone?.(state, answers);
  const label = <span id={`${id}-label`} className="block text-sm font-medium text-on-surface">{q.prompt}</span>;
  const describedBy = [q.help && `${id}-help`, done && `${id}-done`, error && `${id}-error`].filter(Boolean).join(' ');
  const description = <>
    {q.help && <p id={`${id}-help`} className="mt-0.5 text-xs text-on-surface-variant">{q.help}</p>}
    {done && <p id={`${id}-done`} className="mt-1 flex items-center gap-1 text-xs text-tertiary">
      <CheckCircle2 className="w-3.5 h-3.5" aria-hidden />{done}
    </p>}
    {error && <p ref={errorRef} id={`${id}-error`} role="alert" tabIndex={-1}
      className="rounded-lg border border-error/40 bg-error/10 p-2 text-sm text-error">{error}</p>}
  </>;

  if (q.kind === 'yesno' || q.kind === 'choice' || q.kind === 'multi') {
    const yesno = q.kind === 'yesno';
    const multi = q.kind === 'multi';
    const options: QuestionOption[] = yesno ? [{ value: 'true', label: 'Yes' }, { value: 'false', label: 'No' }] : optionsOf(q, state, answers);
    const picked = Array.isArray(value) ? value : [];
    const selected = yesno && typeof value === 'boolean' ? String(value) : value;
    const select = (v: string, checked: boolean) => {
      if (yesno) onChange(v === 'true');
      else if (multi) onChange(checked ? [...picked, v] : picked.filter((item) => item !== v));
      else onChange(v);
    };
    return (
      <fieldset className="space-y-1" data-question={q.id}>
        <legend className="contents">{label}</legend>
        {description}
        {options.length === 0 && <p className="text-xs text-on-surface-variant">There are no options available on this server.</p>}
        <div className={yesno ? 'flex gap-2 pt-1' : 'grid gap-2 pt-1 sm:grid-cols-2'}>
          {options.map((option, index) => {
            const hintId = option.hint ? `${id}-option-${index}-hint` : undefined;
            return <label key={option.value} className="relative block">
              <input
                type={multi ? 'checkbox' : 'radio'}
                name={id}
                value={option.value}
                checked={multi ? picked.includes(option.value) : selected === option.value}
                disabled={option.disabled}
                onChange={(event) => select(option.value, event.target.checked)}
                aria-labelledby={`${id}-option-${index}`}
                aria-describedby={[describedBy, hintId].filter(Boolean).join(' ') || undefined}
                aria-invalid={error ? true : undefined}
                className="peer absolute inset-0 h-full w-full cursor-pointer opacity-0 disabled:cursor-not-allowed"
              />
              <span className={yesno
                ? `block rounded-full border border-outline-variant/50 px-4 py-1.5 text-sm peer-hover:border-primary peer-checked:border-primary peer-checked:bg-primary peer-checked:text-on-primary ${optionFocus}`
                : `block h-full rounded-lg border border-outline-variant/40 px-3 py-2 text-sm peer-hover:border-primary/60 peer-checked:border-primary peer-checked:bg-primary/10 peer-disabled:opacity-40 ${optionFocus}`}>
                <span id={`${id}-option-${index}`}>{option.label}</span>
                {option.hint && <span id={hintId} className="block text-xs text-on-surface-variant">{option.hint}</span>}
              </span>
            </label>;
          })}
        </div>
      </fieldset>
    );
  }

  const text = typeof value === 'string' ? value : Array.isArray(value) ? value.join('\n') : '';
  return (
    <div className="space-y-1" data-question={q.id}>
      <label htmlFor={id}>{label}</label>
      {description}
      {q.kind === 'longtext' || q.kind === 'list' ? (
        <textarea
          id={id}
          value={text}
          rows={3}
          placeholder={q.placeholder}
          onChange={(event) => onChange(q.kind === 'list' ? event.target.value.split('\n') : event.target.value)}
          aria-describedby={describedBy || undefined}
          aria-invalid={error ? true : undefined}
          className={`${input} resize-y`}
        />
      ) : (
        <input
          id={id}
          type={q.kind === 'secret' ? 'password' : 'text'}
          autoComplete={q.kind === 'secret' ? 'off' : undefined}
          value={text}
          placeholder={q.placeholder}
          onChange={(event) => onChange(event.target.value)}
          aria-describedby={describedBy || undefined}
          aria-invalid={error ? true : undefined}
          className={input}
        />
      )}
    </div>
  );
}
