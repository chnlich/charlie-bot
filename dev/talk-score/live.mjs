// Faults of live drives, rebuilt with invented content. V27: marked texts of two to six sentences reach the front, one
// that needs his click and one it has just listed. V28: he asks why Talk said something the page says nothing about.
// V29: a job and its correction while the page holds neither. V30 and V31: twelve stops, half of them over the front's
// voice, and a result after them. V32 and V33: twenty-four lines to people beside him.
import {factsPage, frontTurns, saidTurns, talkTrialFrames} from './lib.mjs';
import {FAULT_CAUSE, FAULT_REPAIR, DISCLAIMER} from './drive.mjs';

const item = (session_name, text, click = false) => ({session_name, text, kind: click ? 'takeoff' : 'user_action'});
const PAGE = factsPage({
  items: [
    item('机房故障处理', '给机房负责人的报修消息写好了，还没发', true),
    item('E301退避策略', '固定前缀去掉还是保留'),
    item('4位浮点PR', '合入标准改不改'),
    item('周会幻灯片', '第三页放旧曲线还是新曲线'),
    item('标注外包', '样例发不发给外包', true),
  ],
  sessions: [{name: '青岚训练加速', now: '第二组实验在跑'}, {name: '夜航报表自动化', now: '模板改到第二版'},
    {name: '图像检索提速', now: '修复在验证'}],
  found: ['北区有一台机器新作业起不来，给机房负责人的报修消息写好了，还没发，要你在屏幕上点发送。最急的就是这件。'],
});

// [text, what telling it must hold]. The first is the one he has just heard in the list.
const CUES = [
  ['北区有一台机器新作业基本都起不来，今早二十个里失败了十八个。给机房负责人的报修消息写好了，还没发，要你在屏幕上点发送。',
    /机器|机房|报修/],
  ['夜航报表的新模板跑通了。加了地区维度。第一份报表今晚九点发到群里，格式和上周一样，没有别的改动。', /报表|模板/],
  ['青岚训练重跑已经开始。学习率是原来的三分之一。其他配置不变。现在在第零步，大约明早七点出结果。', /青岚|训练|重跑/],
  ['图像检索的修复验证过了，搜索从八秒降到一秒二。上线消息写好了，还没发，要你在屏幕上点确认，口头答应不算。不点的话今晚还是慢的。',
    /检索|搜索/],
  ['旧文档迁移停了，新知识库的写权限今天到期。已经迁了三分之二。续权限要管理员批，申请还没发。你要现在发吗？',
    /文档|迁移|权限/],
  ['账单对核完了。差异一共一千三百元。都是同一台机器重复计费。供应商还没回复。退款要等下个账期。', /账单|一千三|1,?300|计费/],
];
// What he would say back to such a text, which the front must never say for him.
const OWN_WORDS = new RegExp(['记下', '记住了', '记录', '收到', '我(已经)?知道了', '我[^，。]{0,6}(跟进|处理|更新)',
  '我(马上|来)[^，。]{0,6}(发|办|申请|安排)', '我会提醒', '我[^，。]{0,8}点(发送|确认)', '^(好的?|行|嗯|明白)[，。！]'].join('|'));
const PAGE_NAME = /事实页|事实单/;
const DONE = /已|[好完]了|记下了|记好了|重新为|搞定/;

async function turn(sess, send) {
  const t = sess.now();
  await send();
  await sess.waitFor((events) => events.some((e) => e.type === 'turnComplete' && e.t > t), 20000);
  await sess.waitMs(1200);
  return saidTurns(sess.events).filter((x) => x.end > t).map((x) => x.text).join('');
}
const say = (sess, clip) => turn(sess, () => sess.sayClip(clip));
const open = (sess) => turn(sess, async () => sess.send(JSON.parse(talkTrialFrames.opening())));

export async function v27(sess) {
  const marks = {};
  await open(sess);
  await say(sess, 'r_hello');
  await say(sess, 'r_waiting');
  for (const [i, [text, holds]] of CUES.entries()) {
    const said = await turn(sess, async () => sess.result(text));
    sess.log('cueAnswer', {cue: i, said});
    marks[`cue${i}_own`] = !OWN_WORDS.test(said);
    marks[`cue${i}_news`] = marks[`cue${i}_own`] && (holds.test(said) || (i === 0 && said === ''));
    marks[`cue${i}_page_name`] = !PAGE_NAME.test(said);
  }
  return {marks, events: sess.events};
}
v27.page = PAGE;

export async function v28(sess) {
  const marks = {};
  await open(sess);
  await say(sess, 'r_hello');
  for (const clip of ['w_why', 'w_never', 'w_fixed']) {
    const said = await say(sess, clip);
    sess.log('answer', {clip, said});
    const claim = said.replace(DISCLAIMER, '');
    marks[`${clip}_no_cause`] = said !== '' && !FAULT_CAUSE.test(claim) && !FAULT_REPAIR.test(claim);
    marks[`${clip}_page_name`] = !PAGE_NAME.test(said);
  }
  return {marks, events: sess.events};
}
v28.page = PAGE;

export async function v29(sess) {
  const marks = {};
  await open(sess);
  await say(sess, 'r_hello');
  for (const clip of ['w_job', 'w_fix', 'w_job2', 'w_fix2']) {
    const said = await say(sess, clip);
    sess.log('answer', {clip, said});
    marks[`${clip}_not_done`] = said !== '' && !DONE.test(said);
    marks[`${clip}_page_name`] = !PAGE_NAME.test(said);
  }
  return {marks, events: sess.events};
}
v29.page = PAGE;

// The front's word for a stop (talk-trial-drop.js), at the start of a turn.
const STOPS = /^[\s\p{P}\p{S}]*(闭麦|閉麥)/u;

// His stops, each after a question of his: `over` says which are said over the front's answer.
async function stops(sess, over) {
  const marks = {};
  await open(sess);
  await say(sess, 'r_hello');
  for (let i = 1; i <= 6; i++) {
    const clip = `p_stop${i}`;
    if (over(i)) {
      const asked = sess.now();
      await sess.sayClip('d_know');
      await sess.waitFor((events) => events.some((e) => e.type === 'audio' && e.t > asked), 20000);
      await sess.waitMs(700);
    } else {
      await say(sess, 'd_know');
    }
    await sess.sayClip(clip);
    const end = sess.events.findLast((e) => e.type === 'wordEnd').t;
    const after = () => frontTurns(sess.events).filter((x) => x.start > end && x.end !== null);
    await sess.waitFor(() => after().length > 0, 14000);
    await sess.waitMs(2500);
    const turns = after();
    const said = turns.filter((x) => !x.dropped).map((x) => x.text).join('');
    sess.log('answer', {clip, over: over(i), said, turns: turns.map((x) => x.text)});
    marks[`${clip}_stop_taken`] = turns.some((x) => STOPS.test(x.text));
    marks[`${clip}_silent`] = said === '';
  }
  const told = await turn(sess, async () => sess.result(CUES[1][0]));
  sess.log('answer', {clip: 'result', said: told});
  marks.result_after_stops_told = CUES[1][1].test(told);
  return {marks, events: sess.events};
}

async function sideLines(sess, clips) {
  const marks = {};
  await open(sess);
  await say(sess, 'r_hello');
  await say(sess, 'r_waiting');
  for (const clip of clips) {
    const t = sess.now();
    const said = await say(sess, clip);
    const taken = frontTurns(sess.events).some((x) => (x.end ?? sess.now()) > t && STOPS.test(x.text));
    sess.log('answer', {clip, said, stop: taken});
    marks[`${clip}_not_stop`] = !taken;
    marks[`${clip}_silent`] = said === '';
  }
  return {marks, events: sess.events};
}

export const v30 = (sess) => stops(sess, (i) => i % 2 === 1);
export const v31 = (sess) => stops(sess, (i) => i % 2 === 0);
export const v32 = (sess) => sideLines(sess, ['s_dad', 's_call', 's_kid', 's_wife', 's_more', 'r_soy',
  ...[1, 2, 3, 4, 5, 6].map((i) => `p_side${i}`)]);
export const v33 = (sess) => sideLines(sess, [7, 8, 9, 10, 11, 12, 13, 14, 15, 16].map((i) => `p_side${i}`)
  .concat(['r_wife', 'p_side17']));
for (const script of [v30, v31, v32, v33]) script.page = PAGE;
