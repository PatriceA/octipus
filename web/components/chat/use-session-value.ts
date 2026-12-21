import { useCallback, useState, type SetStateAction } from 'react';

/** A chat composer stays mounted while each session keeps its own draft. */
export function useSessionValue<T>(sessionId: string | null, initial: T) {
  const [values, setValues] = useState(() => new Map<string | null, T>());
  const update = useCallback((action: SetStateAction<T>) => {
    setValues(previous => {
      const current = previous.get(sessionId) ?? initial;
      const next = typeof action === 'function' ? (action as (value: T) => T)(current) : action;
      if (Object.is(current, next)) return previous;
      const result = new Map(previous);
      if (Object.is(initial, next)) result.delete(sessionId);
      else result.set(sessionId, next);
      return result;
    });
  }, [initial, sessionId]);
  return [values.get(sessionId) ?? initial, update] as const;
}
