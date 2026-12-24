'use client';

import { memo, useRef, useState, useSyncExternalStore } from 'react';
import { type CompanionAppearance, type CompanionState, DEFAULT_COMPANION_APPEARANCE, isCompanionAppearance } from '../../../src/shared/companion';
import { companionArtwork } from '../../../src/shared/companion-artwork';
import {
  characters, type CompanionCharacterPreference, useDesktopCompanion,
} from './desktop-presence-store';
import { BLINK_EVERY_MS, useBeat, useBlink, useLean, useOnScreen } from './companion-motion';
import './companion-avatar.css';

export type { CompanionState };

const motionQuery = '(prefers-reduced-motion: reduce)';
const subscribeMotion = (notify: () => void) => {
  const match = matchMedia(motionQuery);
  match.addEventListener('change', notify);
  document.addEventListener('visibilitychange', notify);
  return () => {
    match.removeEventListener('change', notify);
    document.removeEventListener('visibilitychange', notify);
  };
};
const noMotion = () => false;
const noSubscription = () => () => {};
const motionAllowed = () => !document.hidden && !matchMedia(motionQuery).matches;
const motionFrame: Partial<Record<CompanionState, string>> = { working: 'working', listening: 'listening', waiting: 'attention' };

/** The account keeps its custom artwork. This device may show a selected Studio character for its own companion. */
export const CompanionAvatar = memo(function CompanionAvatar({
  state = 'idle', animated = false, size = 36, appearance, own = false, character, followPointer = false,
}: {
  state?: CompanionState;
  animated?: boolean;
  size?: number;
  appearance?: CompanionAppearance;
  own?: boolean;
  character?: CompanionCharacterPreference;
  followPointer?: boolean;
}) {
  const device = useDesktopCompanion(setting => own ? setting.character : 'account');
  const permitsMotion = useDesktopCompanion(setting => !own || !!character || setting.motion);
  const allowMotion = useSyncExternalStore(animated ? subscribeMotion : noSubscription, animated ? motionAllowed : noMotion, noMotion);
  const [unavailable, setUnavailable] = useState<string>();
  const look = isCompanionAppearance(appearance) ? appearance : DEFAULT_COMPANION_APPEARANCE;
  const preference = character ?? device;
  const mascot = preference !== 'account' && characters.includes(preference) ? preference
    : own && look.form === DEFAULT_COMPANION_APPEARANCE.form && look.color === DEFAULT_COMPANION_APPEARANCE.color ? 'pebble' : undefined;
  const image = useRef<HTMLImageElement>(null);
  const onScreen = useOnScreen(image, animated);
  const shouldMove = animated && permitsMotion && allowMotion && onScreen;
  const changed = useBeat(state);
  const beat = shouldMove ? changed : undefined;
  const blinking = useBlink(shouldMove && mascot ? BLINK_EVERY_MS[state] : undefined);
  useLean(image, shouldMove && followPointer);
  // The sparkle of `attention` is the celebration; a blink is the idle loop.
  const sequence = beat === 'celebrate' ? 'attention' : motionFrame[state] ?? (blinking ? 'idle' : undefined);
  const portrait = companionArtwork(look);
  const artwork = mascot ? `/desktop-companion/${mascot}/${shouldMove && sequence ? `${sequence}.webp` : 'still.png'}` : portrait;
  const rendered = artwork === unavailable ? portrait : artwork;
  const studioArtwork = !!mascot && rendered === artwork;
  const animatePortrait = shouldMove && !studioArtwork && (state === 'working' || state === 'listening');
  const moving = animatePortrait || !!beat || (shouldMove && studioArtwork && !!sequence);
  return <img ref={image} src={rendered} width={size} height={size} alt="" aria-hidden="true"
    className={`octi-companion natural-companion${studioArtwork ? ' studio-companion' : ''}${animatePortrait ? ' animated' : ''}`}
    data-state={state} data-form={look.form} data-color={look.color} data-motion={moving ? 'on' : 'off'}
    data-character={studioArtwork ? mascot : undefined}
    data-beat={beat} data-follow={shouldMove && followPointer ? '' : undefined}
    onError={() => { if (rendered === artwork && artwork !== portrait) setUnavailable(artwork); }}
    draggable={false} />;
});
