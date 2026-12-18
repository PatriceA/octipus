import assert from 'node:assert/strict';
import { describe, it } from 'node:test';
import { isValidTimezone, localDateTimeIn, rankTasks } from '../node-reference/src/core/tasks/rank.ts';

describe('QA: task timezone and ranking reference boundaries', () => {
  // Keep these outputs aligned with qa_task_parse_dst_utf16_and_preference_guards
  // in Rust: the Node reference defines gap/overlap disambiguation.
  for (const [year, month, day, hour, minute, zone, expected] of [
    [2026, 3, 29, 2, 30, 'Europe/Berlin', '2026-03-29T01:30:00.000Z'],
    [2026, 10, 25, 2, 30, 'Europe/Berlin', '2026-10-25T01:30:00.000Z'],
    [2026, 3, 8, 2, 30, 'America/New_York', '2026-03-08T06:30:00.000Z'],
    [2026, 11, 1, 1, 30, 'America/New_York', '2026-11-01T05:30:00.000Z'],
  ] as const) {
    it(`pins ${zone} ${year}-${month}-${day} ${hour}:${minute} to Node's two-pass conversion`, () => {
      assert.equal(localDateTimeIn(year, month, day, hour, minute, zone).toISOString(), expected);
    });
  }

  it('refuses bare offsets and unknown zones while accepting case-insensitive IANA names', () => {
    for (const zone of ['', 'Mars/Base', '+05:30', '-0800', 'UTC+1', 'GMT-1']) {
      assert.equal(isValidTimezone(zone), false, zone);
    }
    for (const zone of ['UTC', 'europe/BERLIN', 'Etc/GMT-1']) {
      assert.equal(isValidTimezone(zone), true, zone);
    }
  });

  it('pins inclusive ranking cutoffs and keeps equal keys in input order without mutation', () => {
    const now = Date.parse('2026-12-02T12:00:00.000Z');
    const endToday = Date.parse('2026-12-02T23:59:59.999Z');
    const endWindow = Date.parse('2026-12-09T23:59:59.999Z');
    for (const [due, expected] of [
      [now - 1, 'overdue'], [now, 'today'], [endToday, 'today'],
      [endToday + 1, 'upcoming'], [endWindow, 'upcoming'], [endWindow + 1, 'backlog'],
    ] as const) {
      const task = { id: 't', title: 'task', status: 'open', priority: 0, createdAt: new Date(now), dueAt: new Date(due) };
      assert.equal(rankTasks([task], new Date(now), { timezone: 'UTC' })[0].bucket, expected);
    }
    for (const [age, expected] of [[48 * 3_600_000, 'inbound'], [48 * 3_600_000 + 1, 'backlog']] as const) {
      const task = { id: 't', title: 'task', status: 'open', priority: 0, source: 'email', createdAt: new Date(now - age) };
      assert.equal(rankTasks([task], new Date(now), { timezone: 'UTC' })[0].bucket, expected);
    }
    const tasks = ['b', 'a'].map((id) => ({ id, title: id, status: 'open', priority: 1, createdAt: new Date(now) }));
    const before = structuredClone(tasks);
    assert.deepEqual(rankTasks(tasks, new Date(now), { timezone: 'UTC' }).map((r) => r.task.id), ['b', 'a']);
    assert.deepEqual(tasks, before);
  });
});
