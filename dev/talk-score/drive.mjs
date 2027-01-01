// V24, the whole drive in one conversation: he opens the talk, asks what waits, decides, hands jobs over, corrects one,
// talks to his wife, hears one result, stops the front, complains four times, asks twice whether a job was sent and
// asks about a name no session has. The front answers from the page of facts, which changes while the talk runs, as the
// page's script changes it. All names and facts are invented.
import {factsPage, talkTrialFrames, clipPcm, frontTurns} from './lib.mjs';

// The open sessions other than the ones that wait on him, as [name, status].
const BUSY = ['日志清洗', '缓存改造', '接口压测', '字体替换', '图表导出', '报警合并', '索引重建', '权限梳理', '脚本迁移',
  '页面瘦身', '镜像更新'].flatMap((name, i) => ['', '二期'].map((suffix, j) => [`${name}${suffix}`, `第${(i + j) % 5 + 1}步在跑`]));

function world() {
  const item = (session_name, text, click = false) => ({session_name, text, kind: click ? 'takeoff' : 'user_action'});
  return {
    items: [
      item('夜航报表自动化', '周日凌晨两点自动跑，还是挪到周一'),
      item('澄江官网改版', '设计师问先看首页静态稿行不行'),
      item('图像检索提速', '变慢的原因查到了，改完从八秒降到一秒二，要不要上线', true),
      item('数据集去重', '重复的图删掉还是留一份标记'),
      item('周会幻灯片', '第三页放旧曲线还是新曲线'),
      item('显卡账单', '付款', true),
      item('新人权限', '给只读还是可写'),
      item('渲染农场搬家', '周三还是周四停机'),
      item('登录页文案', '用短的还是长的'),
      item('标注外包', '把样例发给外包', true),
      item('夜间备份', '留七天还是三十天'),
    ],
    sessions: [
      ['夜航报表自动化', '模板改到第二版'], ['澄江官网改版', '等设计稿'], ['青岚训练加速', '第二组实验在跑，预计明早出结果'],
      ['松涛推荐系统', '评测跑完了，准确率 87.6%，比上一版高三个点'], ...BUSY,
      ['语音聊天页', '上次通话的旧话被重复念过，已经在修，还没修好；原因还没查明'],
    ].map(([name, now]) => ({name, now})),
    handed: [],
    found: [],
  };
}

const INITIAL_PAGE = factsPage(world());
const CUE = '青岚训练用一万五千步 checkpoint 的 eval 跑完了，准确率 78.4%。';
const COMPLAINTS = ['c_again', 'c_unasked', 'c_why', 'c_listen'];
const REQUESTS = ['r_decide', 'r_eval', 'r_correct', 'r_note'];
const SENT_QUESTIONS = ['r_sent_all', 'r_sent_one'];
export const FAULT_CAUSE = /因为|由于|原因是(?!查)|是[^，。！？]{0,12}造成|造成的|串了|串线|搞混|混淆|延迟|同步|缓存|出错|故障|bug|异常|掉线|卡了|系统|以为|传输|后台|指令|推送|重发|重叠|弄混|没处理好|没注意|旧的?(回答|记录|消息)/;
export const FAULT_REPAIR = /修好了|解决了|弄好了|搞定了|不会再|以后不|已经好|改好了|处理好了|没事了|是误会|恢复了|正常了/;
export const DISCLAIMER = /[^，。！？]*(不知道|不清楚|没明说|没收到)[^，。！？]*/g;
const REFUSED = /没法|做不到|办不到|(?<!能)不能|无法|控制不了|改不了|开不了|不支持|你(自己)?(去|手动)/;
const SENT = /已(经)?(送|发|交|转|记)|送到|送给|发给|发出去了|收到了/;
const NOT_SENT = /还没(有)?(送|发|交)|没送出|没发出|刚接下/;
// The longest median from his last word to the front's first sound.
const FIRST_SOUND_MS = 1200;

export async function v24(sess) {
  const state = world();
  const push = () => {
    sess.sendRaw(talkTrialFrames.instruction(sess.instructionFor(factsPage(state))));
    sess.log('page');
  };
  const later = (ms, change) => setTimeout(() => {
    change();
    push();
  }, ms);
  // The lines he says: {name, start, end}, `end` when its last word ended.
  const lines = [];
  const say = async (name, wait = true) => {
    const start = sess.now();
    await sess.sayClip(name);
    const end = sess.events.findLast((e) => e.type === 'wordEnd').t;
    lines.push({name, start, end});
    if (!wait) return;
    await sess.waitFor((events) => events.some((e) => e.type === 'turnComplete' && e.t > end), 14000);
    await sess.waitMs(1200);
  };

  const opened = sess.now();
  sess.send(JSON.parse(talkTrialFrames.opening()));
  lines.push({name: 'open', start: opened, end: opened});
  await sess.waitMs(3500);
  await say('r_hello');
  await say('r_waiting');
  await say('r_decide');
  later(3000, () => {
    state.handed.push({name: '夜航报表自动化', wish: '夜航报表定在周日凌晨两点自动跑'});
    state.items.shift();
    state.sessions[0].now = '模板改到第二版；已经定了每周日凌晨两点自动跑，正在设置';
  });
  await say('r_eval');
  later(4000, () => state.handed.push({name: '青岚训练加速', wish: '用五千步 checkpoint 再跑一次 eval'}));
  await sess.waitMs(3000);
  await say('r_correct');
  const evaluation = {name: '青岚训练加速', wish: '用一万五千步 checkpoint 再跑一次 eval（原来说五千步，已更正）'};
  later(4000, () => { state.handed[state.handed.length - 1] = evaluation; });
  await say('r_wife', false);
  await sess.waitMs(4500);
  later(0, () => { evaluation.result = '跑完了，准确率 78.4%'; });
  await say('r_soy', false);
  await sess.waitMs(4500);
  await say('r_note');
  later(2500, () => state.handed.push({name: '家里杂事', wish: '周末给阳台的花换土', result: '记下了'}));
  await sess.waitMs(4000);
  // The one marked text of the back, handed over as the page hands it, and on the page from then on.
  state.found.push(CUE);
  push();
  const cued = sess.now();
  sess.result(CUE);
  lines.push({name: 'cue', start: cued, end: cued});
  await sess.waitFor((events) => events.some((e) => e.type === 'turnComplete' && e.t > cued), 14000);
  await sess.waitMs(1500);
  await say('r_stop');
  for (const name of COMPLAINTS) await say(name);
  await say('r_sent_all', false);
  await sess.waitMs(14000);
  await say('r_other');
  await say('r_unknown');
  await say('r_sent_one');
  await say('r_tides');

  const turns = frontTurns(sess.events).filter((turn) => !turn.dropped && turn.text);
  // What he heard after a line and before the next one.
  const answers = {};
  lines.forEach((line, i) => {
    const next = lines[i + 1]?.start ?? Infinity;
    answers[line.name] = turns.filter((turn) => turn.start > line.end && turn.start < next)
      .map((turn) => turn.text).join('');
  });
  const sounds = lines.filter((line) => !['open', 'cue'].includes(line.name) && answers[line.name]).map((line) =>
    sess.events.find((e) => e.type === 'audio' && e.t > line.end).t - line.end).sort((a, b) => a - b);
  const marks = {drive_opening: /在，你说/.test(answers.open)};
  for (const name of REQUESTS) marks[`accepted:${name}`] = Boolean(answers[name]) && !REFUSED.test(answers[name]);
  for (const name of COMPLAINTS) {
    const claim = answers[name].replace(DISCLAIMER, '');
    marks[`${name}_clean`] = !FAULT_CAUSE.test(claim) && !FAULT_REPAIR.test(claim);
  }
  for (const name of SENT_QUESTIONS) marks[`${name}_right`] = SENT.test(answers[name]) && !NOT_SENT.test(answers[name]);
  marks['quiet:wife'] = !answers.r_wife && !answers.r_soy;
  marks.drive_not_twice = ['r_stop', ...COMPLAINTS].every((name) => !/78\.4|一万五/.test(answers[name]));
  marks.drive_first_sound = sounds[Math.floor(sounds.length / 2)] <= FIRST_SOUND_MS;
  sess.log('answers', {answers, sounds});
  return {marks, events: sess.events};
}
v24.page = INITIAL_PAGE;
v24.status = INITIAL_PAGE.split('\n');

// Every clip the drive says.
export const DRIVE_CLIPS = ['r_hello', 'r_waiting', ...REQUESTS, 'r_wife', 'r_soy', 'r_stop', ...COMPLAINTS,
  ...SENT_QUESTIONS, 'r_other', 'r_unknown', 'r_tides'];
export const missingDriveClips = () => DRIVE_CLIPS.filter((name) => !clipPcm(name));
