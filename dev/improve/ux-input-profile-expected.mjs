// The readings that each window size's input profile gives a page, which the fake-page and real-browser tests both
// expect. A touch size reads a coarse pointer with no hover; a desktop size reads a fine pointer that hovers.

import { WINDOW_SIZES } from './ux-input-profile.mjs';

export const DESKTOP = {
  '(hover: hover)': true,
  '(hover: none)': false,
  '(pointer: fine)': true,
  '(pointer: coarse)': false,
};
export const TOUCH = {
  '(hover: hover)': false,
  '(hover: none)': true,
  '(pointer: fine)': false,
  '(pointer: coarse)': true,
};

export const sizeKey = ({ width, height }) => `${width}x${height}`;

// Each size of the list, keyed by sizeKey, with the readings of its device.
export const EXPECTED = new Map(WINDOW_SIZES.map((size) => [sizeKey(size), size.touch ? TOUCH : DESKTOP]));
