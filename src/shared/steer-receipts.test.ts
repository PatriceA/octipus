import { describe, expect, test } from 'vitest';
import { SteerReceipts } from './steer-receipts';

describe('SteerReceipts', () => {
  test('a CLI batch is read by its id', () => {
    const r = new SteerReceipts();
    expect(r.steered('t1')).toEqual([]);
    expect(r.steered('t2')).toEqual([]);
    r.submitted('b1', 2);
    expect(r.read({ id: 'b1' })).toEqual(['t1', 't2']);
    expect(r.drain()).toEqual([]);
  });

  test('the built-in loop reads by count, oldest first', () => {
    const r = new SteerReceipts();
    r.steered('t1');
    r.steered('t2');
    expect(r.read({ count: 1 })).toEqual(['t1']);
    expect(r.drain()).toEqual(['t2']);
  });

  test('a read that comes before its delivery answer waits for it', () => {
    const r = new SteerReceipts();
    expect(r.read({ count: 1 })).toEqual([]);
    expect(r.steered('t1')).toEqual(['t1']);
    r.submitted('b2', 1);
    expect(r.read({ id: 'b2' })).toEqual([]);
    expect(r.steered('t2')).toEqual(['t2']);
  });

  test('a read of a batch never submitted takes the oldest steer', () => {
    const r = new SteerReceipts();
    r.steered('t1');
    r.steered('t2');
    expect(r.read({ id: 'unknown' })).toEqual(['t1']);
    expect(r.drain()).toEqual(['t2']);
  });

  test('a steer that went back to the queue takes no receipt', () => {
    const r = new SteerReceipts();
    r.steered('t1');
    r.steered('t2');
    r.forget('t1');
    expect(r.read({ count: 1 })).toEqual(['t2']);
    r.steered('t3');
    r.submitted('b1', 1);
    r.forget('t3');
    expect(r.drain()).toEqual([]);
  });
});
