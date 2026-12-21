// Faked clock for date-stability checks: `--import` this into a Node process to shift every `Date` reading by
// CONFORMANCE_CLOCK_SHIFT_MS (default 0 = no-op). Used on both the harness and the Node backend to record on
// another UTC date without waiting for one (README "Recording on another date").
// ponytail: Postgres now() is not shifted; keep the shift small (hours) so JS/DB skew stays below any TTL compared across them.
const shift = Number(process.env.CONFORMANCE_CLOCK_SHIFT_MS ?? 0);
if (shift) {
  const Real = Date;
  globalThis.Date = new Proxy(Real, {
    construct: (target, args, newTarget) => Reflect.construct(target, args.length ? args : [Real.now() + shift], newTarget),
    apply: () => new Real(Real.now() + shift).toString(),
    get: (target, prop, receiver) => (prop === 'now' ? () => Real.now() + shift : Reflect.get(target, prop, receiver)),
  });
}
