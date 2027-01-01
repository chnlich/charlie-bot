// Made-up concurrency histories for the chart's tests: a day-and-night wave, a seeded level that carries over from one
// bucket to the next as a busy stretch does, and short spikes.
const {mulberry32} = require('./mulberry32');

const END = Date.parse('2030-03-15T12:00:00Z');

function historyPoints(count, bucketSeconds, seed) {
  const random = mulberry32(seed);
  let level = 0;
  return Array.from({length: count}, (_, index) => {
    const at = END - (count - 1 - index) * bucketSeconds * 1000;
    const wave = 8 + 6 * Math.sin(2 * Math.PI * at / 86400000);
    const spike = random() < 0.02 ? 10 + Math.floor(random() * 10) : 0;
    level = 0.98 * level + (random() - 0.5) * 3;
    const running = Math.max(0, Math.round(wave + level + (random() - 0.5) * 4)) + spike;
    const manager = Math.floor(running / 4);
    return {t: new Date(at).toISOString(), running, manager, worker: running - manager};
  });
}

function historyAnswer(points, bucketSeconds) {
  const peak = points.reduce((most, point) => (most && most.running >= point.running ? most : point), null);
  return {bucket_seconds: bucketSeconds, points, peak: peak && peak.running ? {t: peak.t, running: peak.running} : null};
}

module.exports = {historyPoints, historyAnswer};
