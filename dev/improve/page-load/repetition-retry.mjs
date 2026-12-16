// The repetition loop of a page-load row. A repetition is measured, then checked. When the clock check refuses it, the
// repetition is discarded and measured again from its start state, so each discard costs one extra measurement. A row
// makes at most `bound` discards; a clock refusal past that bound ends the row with the check's error. A count refusal,
// a match refusal and every other error end the row at once.
import path from 'node:path';

// Measures `count` repetitions in order. `measure(repetition, attempt)` runs one attempt and resolves to its run, an
// object with its NetLog `file`. `check(run)` runs the clock check and throws the check's gate error when the clock
// refuses. The loop resolves to { repetitions, discarded }: the accepted runs in order, and one { netlog, refusals }
// entry per discarded attempt, where refusals lists the navigations whose offsets failed.
export async function measureRepetitions({ count, bound, measure, check }) {
  const repetitions = [];
  const discarded = [];
  for (let repetition = 0; repetition < count; repetition += 1) {
    for (let attempt = 0; ; attempt += 1) {
      const run = await measure(repetition, attempt);
      try {
        check(run);
      } catch (error) {
        if (error.gate?.kind !== 'clock' || discarded.length === bound) throw error;
        discarded.push({ netlog: path.basename(run.file), refusals: error.gate.refusals });
        continue;
      }
      repetitions.push(run);
      break;
    }
  }
  return { repetitions, discarded };
}

// The output fields of a row's discards: `<name>=<count>`, and when the count is not zero, `<name>_offsets_ms=` with
// each discarded repetition's refused offsets: the repetitions joined by ';', one repetition's navigations by ','.
export function discardFieldsOf(name, discarded) {
  const fields = [`${name}=${discarded.length}`];
  if (discarded.length > 0) {
    const offsets = discarded.map((entry) => entry.refusals.map((refusal) => refusal.offset_ms.toFixed(3)).join(','));
    fields.push(`${name}_offsets_ms=${offsets.join(';')}`);
  }
  return fields.join(' ');
}
