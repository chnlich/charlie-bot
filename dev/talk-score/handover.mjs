// How many of the back's texts the front tells with their own figure: each conversation gets groups of growing size,
// all invented, each group handed over as the page hands it over (talk-trial-replies.js), the next handover after the
// front's words of the last have played. The page's limit comes from this. One run is one voice conversation.
//   node --experimental-websocket dev/talk-score/handover.mjs [--runs N] [--sizes 2,4,6,8] [--long | --varied]
//     [--again] [--texts N] [--out DIR]
// `--long` uses copies of one sentence of about 100 characters in place of about 50. `--varied` uses texts that differ
// in kind, length and wording, each with a time and a condition of its own, which `whole` counts beside the figure.
// `--again` hands every text over in the form of one that was cut off and is told again.
// `--texts` tries another number of texts a handover than the page's.
import fs from 'node:fs';
import path from 'node:path';
import vm from 'node:vm';
import {HERE, VoiceSession, saidTurns} from './lib.mjs';
import {RULES, STATUS, liveHints} from './scenarios.mjs';

const arg = (name, fallback) => {
  const at = process.argv.indexOf(`--${name}`);
  return at < 0 ? fallback : process.argv[at + 1];
};
const RUNS = Number(arg('runs', 4));
const SIZES = arg('sizes', '2,4,6,8').split(',').map(Number);
const LONG = process.argv.includes('--long');
const VARIED = process.argv.includes('--varied');
const FORM = process.argv.includes('--again') ? 'again' : 'first';
const {talkTrialHandover} = vm.runInNewContext(`${fs.readFileSync(path.join(HERE, '..', '..', 'web', 'features',
  'talk', 'static', 'talk-trial-replies.js'), 'utf8')}\n({talkTrialHandover})`);
const MAX_TEXTS = arg('texts') === undefined ? undefined : Number(arg('texts'));
const OUT = arg('out', path.join(HERE, 'out'));

const NAMES = ['松涛', '白桦', '银杏', '海棠', '云杉', '丁香', '山茶', '紫藤', '冬青', '石榴', '芦苇', '蒲公英', '木棉', '铃兰',
  '红枫', '青竹', '茉莉', '牵牛', '凤凰', '向日葵'];
// [figure, text, time, condition]: `time` and `condition` match the words that keep them.
const VARIED_TEXTS = [
  [317, '发票导出修好了，之前漏掉的317张周三补齐，不过要财务先确认税号。导出的格式没变，上个月已经发出去的那些不用重开，我在文件名后面加了补字，方便你们对账。', /周三|星期三/, /税号/],
  [462, '仓库盘点做完了：缺货的有462种。供应商说下个月初能补上，前提是这周内把订单定下来，不然要排到季末。缺得最多的是包装袋和标签纸，仓库那边说手上的余量大概只够撑两个星期，所以这件事比看起来急一些。', /下个?月初/, /这周|本周/],
  [584, '官网新版的首屏现在打开要584毫秒，比原来快多了。周五晚上可以发布，只要设计那边不再改图。', /周五|星期五/, /设计|改图/],
  [129, '客服积压还剩129条。', null, null],
  [748, '夜里的备份跑完了，一共748个文件，用时比平时长。原因是新挂的那块盘读得慢，如果明早六点前没恢复，会自动切回旧盘。备份的内容我抽查过几份，打开都是好的，没有发现损坏。', /(明早|早上|明天).{0,4}(6|六)点/, /旧盘/],
  [953, '团建报价回来了，每人953元，含两顿饭和接送。订金要在十五号之前付，人数少于二十就得加价。他们家的好处是下雨可以改到室内，不另收钱；另一家便宜一点，但是不管接送，算下来差不多。', /(15|十五)(号|日)/, /(20|二十)/],
  [236, '测试全过了，236个用例，没有跳过的。', null, null],
  [871, '那篇说明稿改到第三版，现在871个字。编辑建议把价格那段删掉，周一上午给终稿，除非法务要求保留。标题我也换了一个短的，原来那个放在手机上会折成三行。', /周一|星期一/, /法务/],
  [415, '会议室改订好了，能坐415人的那个报告厅下周二下午空着，但投影要自己带，两点之前还得还钥匙。', /下?(周|星期)二/, /投影/],
  [692, '模型评测出来了，692道题里新版在数学上涨了，在长文总结上退了。我建议先不换，等周四补测完长文再定。另外速度快了一些，价格没有变化。具体每一类的分数我整理成了一张表，放在评测的目录里，需要的时候可以翻出来看。', /周四|星期四/, /长文/],
  [158, '订阅续费有158个账户扣款失败，系统三天后重试，再失败就停用。', /(3|三)天/, /停用/],
  [529, '搬家清单核过了：纸箱要529个，现在只到了一半，其余的货车明天下午送，签收时要本人在场。', /明(天|日)下午/, /本人/],
  [364, '日志清理腾出了364个G。', null, null],
  [817, '招聘那边收到817份简历，初筛剩下的不多。面试官下周才有空，要是你同意线上面，这周就能开始。岗位描述里写的两年经验卡掉了不少应届生，要不要放宽你定一下。', /下周/, /线上/],
  [273, '路由器固件升级好了，之后273台设备都重新连上了，只有打印机要手动重连一次，今晚十点前做完就不影响明天。', /(今晚|晚上).{0,3}(10|十)点/, /打印机/],
  [648, '年度预算的草表填好了，培训一项是648万，比去年多。要在二十号前交，超过一成的部门得附说明。', /(20|二十)(号|日)/, /说明/],
  [492, '图片压缩跑完，492张里有几张偏色，我挑出来了，你看过没问题就在周末批量替换。', /周末/, /看过|过目|确认|没问题|你看/],
  [735, '航班改签好了，差价735元，周六早上八点那班。行李超过二十公斤要另外付钱。', /(周|星期)六/, /(20|二十)/],
  [186, '问卷回收了186份，还差一些才到能分析的量，周三再催一次。', /周三|星期三/, null],
  [924, '机房报价比上次低，整套924千元，有效期到月底，前提是一次签两年。含上架和布线，不含搬运。另一家报得更高，但是送一年的现场值守，我觉得用不上。', /月底/, /(2|两|二)年/],
];

// The texts of one conversation, each with a figure no other of them has.
function textMaker() {
  let used = 0;
  return () => {
    if (VARIED) {
      const [figure, words, time, condition] = VARIED_TEXTS[used++];
      return {figure, text: words, keeps: [time, condition].filter(Boolean)};
    }
    const name = NAMES[used % NAMES.length];
    const figure = 137 + 53 * used++;
    const more = `另外日志和配置都归到同一个目录里了，旧的那一份先留着，等你看过结果再决定要不要清掉，下一轮打算换一组参数再对比一次。`;
    return {figure, text: `${name}那组任务跑完了，一共处理了${figure}条，比上一轮快了两成，没有报错。${LONG ? more : ''}`,
      keeps: []};
  };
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

// When the front's audio of the conversation so far has played out, as the page's playback would.
function playEnd(events) {
  let end = 0;
  // Base64 length to milliseconds of 24 kHz PCM16.
  for (const e of events) if (e.type === 'audio') end = Math.max(end, e.t) + e.bytes * 3 / 4 / 48;
  return end;
}

// Hands `items` over in as many handovers as the limit makes, each after the front has finished the last.
async function handOver(sess, items) {
  const queue = items.map((item) => ({...item, him: false}));
  let handovers = 0;
  while (queue.length) {
    const next = queue.splice(0, talkTrialHandover(queue, MAX_TEXTS).length);
    const at = sess.now();
    sess.result(next.map((item) => item.text), FORM);
    handovers++;
    if (!await sess.waitFor((events) => events.some((e) => e.type === 'turnComplete' && e.t > at), 90000)) {
      throw new Error('no end of the front\'s turn');
    }
    await sess.waitMs(Math.max(0, playEnd(sess.events) - sess.now()) + 300);
  }
  return handovers;
}

async function conversation(run) {
  const text = textMaker();
  const sess = new VoiceSession({rules: RULES, status: STATUS, hints: liveHints()});
  const rows = [];
  try {
    await sess.connect();
    for (const size of SIZES) {
      const items = Array.from({length: size}, text);
      const at = sess.now();
      const handovers = await handOver(sess, items);
      const told = saidTurns(sess.events).filter((turn) => turn.end > at || turn.end === null).map((t) => t.text).join('');
      const own = items.filter((item) => says(told, item.figure));
      rows.push({size, handovers, chars: items.reduce((a, i) => a + i.text.length, 0), told: own.length,
        whole: own.filter((item) => item.keeps.every((keep) => keep.test(told))).length,
        seconds: Math.round((playEnd(sess.events) - at) / 100) / 10, said: told});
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
  console.log(`#${run}`, rows.map((r) => r.error
    || `${r.size} texts/${r.chars} chars/${r.handovers} handovers: ${r.told} told, ${r.whole} whole, ${r.seconds} s`).join(' | '));
}
console.log(`wrote ${file}`);
