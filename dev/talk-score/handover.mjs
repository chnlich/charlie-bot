// How much one handover of the back's texts the front tells whole: each conversation gets handovers of growing size,
// all invented, and every text counts as told when its own figure is said. The page's limit
// (talk-trial-replies.js) comes from this. One run is one voice conversation.
//   node --experimental-websocket dev/talk-score/handover.mjs [--runs N] [--sizes 2,4,6,8] [--long] [--out DIR]
// `--long` uses texts of about 100 characters in place of about 50.
import fs from 'node:fs';
import path from 'node:path';
import {HERE, VoiceSession, saidTurns} from './lib.mjs';
import {RULES, STATUS, liveHints} from './scenarios.mjs';

const arg = (name, fallback) => {
  const at = process.argv.indexOf(`--${name}`);
  return at < 0 ? fallback : process.argv[at + 1];
};
const RUNS = Number(arg('runs', 4));
const SIZES = arg('sizes', '2,4,6,8').split(',').map(Number);
const LONG = process.argv.includes('--long');
const OUT = arg('out', path.join(HERE, 'out'));

const NAMES = ['松涛', '白桦', '银杏', '海棠', '云杉', '丁香', '山茶', '紫藤', '冬青', '石榴', '芦苇', '蒲公英', '木棉', '铃兰',
  '红枫', '青竹', '茉莉', '牵牛', '凤凰', '向日葵'];
let used = 0;
// A text with a figure no other text of the conversation has.
function text() {
  const name = NAMES[used % NAMES.length];
  const figure = 137 + 53 * used++;
  const more = `另外日志和配置都归到同一个目录里了，旧的那一份先留着，等你看过结果再决定要不要清掉，下一轮打算换一组参数再对比一次。`;
  return {figure, text: `${name}那组任务跑完了，一共处理了${figure}条，比上一轮快了两成，没有报错。${LONG ? more : ''}`};
}
const digits = (words) => words.replace(/,/g, '');
const chinese = (n) => {
  const d = '零一二三四五六七八九';
  const [h, t, o] = [Math.floor(n / 100) % 10, Math.floor(n / 10) % 10, n % 10];
  const head = n >= 1000 ? `${d[Math.floor(n / 1000)]}千` : '';
  const tail = t ? `${d[t]}十${o ? d[o] : ''}` : o ? `零${d[o]}` : '';
  return `${head}${h ? `${d[h]}百` : ''}${tail}`;
};
const says = (words, n) => digits(words).includes(String(n)) || words.replaceAll('两', '二').includes(chinese(n));

async function conversation(run) {
  used = 0;
  const sess = new VoiceSession({rules: RULES, status: STATUS, hints: liveHints()});
  const rows = [];
  try {
    await sess.connect();
    for (const size of SIZES) {
      const items = Array.from({length: size}, text);
      const at = sess.now();
      sess.result(items.map((item) => item.text));
      await sess.waitFor((events) => events.some((e) => e.type === 'turnComplete' && e.t > at), 90000);
      const told = saidTurns(sess.events).filter((turn) => turn.end > at || turn.end === null).map((t) => t.text).join('');
      rows.push({size, chars: items.reduce((a, i) => a + i.text.length, 0),
        told: items.filter((item) => says(told, item.figure)).length, said: told});
    }
  } catch (error) {
    rows.push({error: String(error?.message || error)});
  } finally {
    sess.close();
  }
  return {run, rows};
}

const results = await Promise.all(Array.from({length: RUNS}, (_, run) => conversation(run)));
fs.mkdirSync(OUT, {recursive: true});
const file = path.join(OUT, `handover-${new Date().toISOString().replace(/[:.]/g, '-')}.json`);
fs.writeFileSync(file, JSON.stringify(results, null, 1));
for (const {run, rows} of results) {
  console.log(`#${run}`, rows.map((r) => r.error || `${r.size} texts/${r.chars} chars: ${r.told} told`).join(' | '));
}
console.log(`wrote ${file}`);
