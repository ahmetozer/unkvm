// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

// Every tunable of the input layer lives here. Lengths are CSS pixels, times milliseconds.
// Tune these after trying the UI on a phone and an iPad; nothing else hard-codes a threshold.

export const Tuning = {
  // --- Touch gestures ---
  /** A finger that moves less than this and lifts within TAP_MAX_MS is a tap. */
  TAP_SLOP: 10,
  /** Longest contact that still counts as a tap. */
  TAP_MAX_MS: 280,
  /** A second touch this soon after a tap's lift (and close to it) starts a double-tap drag. */
  DOUBLE_TAP_MS: 300,
  /** ...and this near, in px. */
  DOUBLE_TAP_RADIUS: 40,
  /** Direct mode: holding still this long is a right click. */
  LONG_PRESS_MS: 500,
  /** Two-finger tap: the second finger must land this soon after the first. */
  TWO_FINGER_JOIN_MS: 180,
  /** Two-finger tap: both fingers must lift within this after the second landed. */
  TWO_FINGER_TAP_MAX_MS: 320,
  /** Two fingers: centroid travel before the gesture locks to scrolling. */
  SCROLL_SLOP: 8,
  /** Two fingers: change of finger distance before the gesture locks to pinch. */
  PINCH_SLOP: 14,
  /** Touch scroll: finger travel per wheel tick. */
  SCROLL_PX_PER_TICK: 28,
  /** Pointer acceleration (touchpad): gain = clamp(GAIN_MIN + speed * GAIN_SLOPE, GAIN_MIN, GAIN_MAX), speed in px/ms. */
  GAIN_MIN: 0.7,
  GAIN_SLOPE: 1.1,
  GAIN_MAX: 3.2,
  /** Vibrate this long on a long-press right click (ms); 0 = off. */
  HAPTIC_MS: 12,
  /**
   * The browser said no finger is on the screen (touchend with no touches) but a finger never got
   * its pointerup: after this long it counts as lifted and a held drag is released.
   */
  TOUCH_LOST_MS: 100,
  /**
   * A new finger lands while every finger of the gesture in progress has been silent this long:
   * those are taken as lifted (their pointerup never came) and a held drag is released first.
   */
  TOUCH_STALE_MS: 1500,

  // --- Pen and touchscreen (digitizer) ---
  /** The control socket counts as backlogged with more than this waiting; then pen and touch moves merge. */
  DIGI_BACKLOG_BYTES: 2048,
  /** ...and is looked at again this often. */
  DIGI_BACKLOG_RETRY_MS: 8,
  /** Palm rejection: fingers stay ignored this long after the pen leaves range. */
  PALM_GRACE_MS: 300,
  /**
   * Palm rejection: a pen in range that sends nothing for this long counts as gone (its leave was
   * lost), so touch cannot stay blocked for good.
   */
  PALM_PEN_STALE_MS: 5000,

  // --- View (zoom) ---
  ZOOM_MAX: 6,
  ZOOM_MIN: 1,
  /** Touchpad mode: the view follows the cursor when it gets this close to an edge of the visible area (fraction). */
  FOLLOW_MARGIN: 0.08,

  // --- Mouse and wheel ---
  /** Desktop wheel: pixel deltaY per tick (deltaMode 0). Line mode counts one tick per WHEEL_LINES_PER_TICK lines. */
  WHEEL_PX_PER_TICK: 100,
  WHEEL_LINES_PER_TICK: 1,
  /** Relative backend with a desktop mouse: multiplier on movementX/Y. */
  REL_MOUSE_GAIN: 1,
  /** Largest relative step in one wire pair (i8 without -128). */
  REL_MAX_STEP: 127,
  /** Pairs per relative message (protocol: 1..64). */
  REL_MAX_PAIRS: 64,

  // --- Keyboard ---
} as const;

export type TouchMode = 'touchpad' | 'direct';
/** What the user can choose for touch: a mouse emulation, or real touch on the target's digitizer. */
export type TouchChoice = TouchMode | 'touchscreen';

/** Phones default to the touchpad, anything with a larger short side (tablets) to direct. */
export function defaultTouchMode(shortSideCssPx: number): TouchMode {
  return shortSideCssPx < 600 ? 'touchpad' : 'direct';
}
