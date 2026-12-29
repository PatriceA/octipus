import { describe, expect, it } from 'vitest';
import { canHaveDeskPet, deskPetBadge, deskPetLabel, isDrag } from './desk-pet';

describe('the desk pet', () => {
  it('is offered on a computer, not in the phone app', () => {
    expect(canHaveDeskPet('Mozilla/5.0 (Windows NT 10.0; Win64; x64) Edg/120')).toBe(true);
    expect(canHaveDeskPet('Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15')).toBe(true);
    expect(canHaveDeskPet('Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7)')).toBe(true);
    expect(canHaveDeskPet('Mozilla/5.0 (Linux; Android 14; wv) Chrome/120 Mobile')).toBe(false);
  });

  it('shows a badge only while something waits, and stays short', () => {
    expect([0, 1, 9, 10, 120].map(deskPetBadge)).toEqual([null, '1', '9', '9+', '9+']);
  });

  it('says where a click leads', () => {
    expect(deskPetLabel(0)).toBe('Open Octipus');
    expect(deskPetLabel(1)).toBe('1 thing is waiting for you. Open it');
    expect(deskPetLabel(3)).toBe('3 things are waiting for you. Open the first');
  });

  it('takes a shaky press for a click and a move for a drag', () => {
    expect(isDrag({ x: 10, y: 10 }, { x: 12, y: 12 })).toBe(false);
    expect(isDrag({ x: 10, y: 10 }, { x: 14, y: 10 })).toBe(true);
    expect(isDrag({ x: 10, y: 10 }, { x: 7, y: 7 })).toBe(true);
  });
});
