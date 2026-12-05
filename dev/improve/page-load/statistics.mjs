// The order statistics of the page-load driver: a sorted copy and the median. The clock offset of a navigation and the
// driver's summaries both use them, so they live in one module that neither imports the other from.

export function sortedCopy(values) {
  if (values.length === 0) throw new Error('a statistic needs at least one value');
  return [...values].sort((a, b) => a - b);
}

// The median: the middle value, or the mean of the two middle values when the count is even.
export function median(values) {
  const sorted = sortedCopy(values);
  const middle = Math.floor(sorted.length / 2);
  return sorted.length % 2 === 1 ? sorted[middle] : (sorted[middle - 1] + sorted[middle]) / 2;
}
