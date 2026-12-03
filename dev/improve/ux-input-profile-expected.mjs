// The readings that each window size's input profile gives a page, which the fake-page and real-browser tests both
// expect. A phone size reads a coarse pointer with no hover; a desktop size reads a fine pointer that hovers.

export const DESKTOP = {
  '(hover: hover)': true,
  '(hover: none)': false,
  '(pointer: fine)': true,
  '(pointer: coarse)': false,
};
export const PHONE = {
  '(hover: hover)': false,
  '(hover: none)': true,
  '(pointer: fine)': false,
  '(pointer: coarse)': true,
};
export const EXPECTED = new Map([
  ['1536x900', DESKTOP],
  ['1400x1000', DESKTOP],
  ['390x844', PHONE],
]);

export const sizeKey = ({ width, height }) => `${width}x${height}`;
