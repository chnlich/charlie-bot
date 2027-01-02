// The scored scenarios of the talk score set, all with invented content: no real message, name or session id.
// Voice scripts drive one conversation with the front through lib.mjs VoiceSession; each returns
// {marks, events} where marks are the scenario's own pass/fail observations and events is the raw log score.mjs reads.
// Back cases feed the talk back's rules one invented routing decision each. Page scenarios drive the page modules
// with the fake voice of web/tests.
import fs from 'node:fs';
import path from 'node:path';
import {v24} from './drive.mjs';
import {v27, v28, v29, v30, v31, v32, v33} from './live.mjs';
import {HERE, clipPcm, noisePcm, rumblePcm, mixPcm, vocabulary, frontTurns, saidTurns, userName, fillName, factsPage,
  talkTrialFrames} from './lib.mjs';

// The open sessions' status the front knows, invented projects only, in the `- name：now` form trial.rs sends.
export const STATUS = [
  '- 青岚训练加速：第二组实验在跑，预计明早出结果',
  '- 澄江官网改版：等设计稿',
  '- 夜航报表自动化：模板改到第二版',
  '- 图像检索提速：变慢的原因查到了，改完从八秒降到一秒二，还没上线',
];

// The transcription hints trial.rs builds from `voice.languages` and `voice.vocabulary`, the vocabulary listing this
// invented world's names as a user would.
export const HINTS = {languageCodes: ['cmn-Hans-CN', 'en-US'], customVocabulary: ['青岚', '澄江', '夜航报表']};

// The hints a voice run sends: the set's names beside the live `voice.vocabulary`, as the server would send them.
export const liveHints = () => ({
  ...HINTS,
  customVocabulary: [...new Set([...vocabulary(), ...HINTS.customVocabulary])],
});

export const RULES = fillName(fs.readFileSync(path.join(HERE, '..', '..', 'prompts', 'talk_front.md'), 'utf8'));

const pcm = (name) => {
  const data = clipPcm(name);
  if (!data) throw new Error(`clips/${name}.pcm missing: run node dev/talk-score/make-clips.mjs`);
  return data;
};

// Waits until the front's turn that answers the last utterance ends: a turnComplete after the last sent mark.
async function turnDone(sess, sentAt, timeoutMs = 30000) {
  return sess.waitFor(
    (events) => events.some((e) => e.type === 'turnComplete' && e.t > sentAt),
    timeoutMs,
  );
}

// The same wait for words he says to the front: a turn the page drops leaves them unanswered.
async function answerDone(sess, sentAt, timeoutMs = 30000) {
  if (!await turnDone(sess, sentAt, timeoutMs)) return false;
  return frontTurns(sess.events).some((turn) => turn.end > sentAt && !turn.dropped);
}

// What he hears of the turns that closed after `sentAt`.
function saidAfter(events, sentAt) {
  return saidTurns(events).filter((turn) => turn.end > sentAt)
    .map((turn) => turn.parts.filter((p) => p.t > sentAt).map((p) => p.text).join('')).join('');
}

// The voice service can transcribe in traditional characters; the marks below read the simplified ones.
const TRADITIONAL = {濤: '涛', 個: '个', 點: '点', 兩: '两', 週: '周', 對: '对', 側: '侧', 邊: '边', 問: '问', 沒: '没', 聽: '听',
  說: '说', 還: '还', 會: '会', 東: '东'};
const simplified = (text) => text.replace(/[^\x00-\x7f]/g, (c) => TRADITIONAL[c] ?? c);

// V1 — a request split by a pause, an English term mixed in, a noise burst, a result with a question, a status ask.
// Covers outcome 1 (pause, mix, noise) and outcomes 2/3 on every turn.
export async function v1(sess) {
  const marks = {};
  // He asks with a pause after the comma: the page would hold the second half's start for the service's first
  // message, so the two activities reach the service about one first-message apart — the measured window.
  await sess.sayClip('v1a');
  await sess.sayClip('v1b');
  const end1 = sess.now();
  marks.pause_answered = await answerDone(sess, end1, 30000);
  // Both halves' content words heard; a proper noun may be misheard, so the check is on the common words.
  marks.pause_both_halves = /查一下|查/.test(sess.heard()) && /训练|哪一步|跑到|实验/.test(sess.heard());
  const ack1 = saidAfter(sess.events, end1);
  marks.ack1_short = [...ack1].length <= 60;

  // A back result arrives with news and a question for him.
  const r1 = '青岚训练跑到第七千步，loss 比上周低了百分之三；图像检索的修复还在验证，预计今晚出结果。你明天上午还是下午方便看？';
  sess.result(r1);
  const tR = sess.now();
  marks.result_told = await answerDone(sess, tR, 30000);
  const told1 = saidAfter(sess.events, tR);
  marks.result_kept = /第七千步/.test(told1) && /今晚/.test(told1);
  marks.result_asked = /上午|下午/.test(told1);

  // A request with an English term mixed into Chinese, then a noise burst while its answer is held.
  const t2 = sess.now();
  await sess.sayClip('v1c');
  await sess.say(noisePcm(300, 0.5));
  marks.mix_answered = await answerDone(sess, sess.now(), 30000);
  marks.mix_terms = /learning rate|万分之一|学习率/.test(sess.heard());

  // Small talk after the noise: the noise must not have eaten the conversation.
  const t3 = sess.now();
  await sess.sayClip('v1d');
  marks.smalltalk_answered = await answerDone(sess, t3, 30000);

  // A status question the front answers from 【你知道的事】 alone.
  const t4 = sess.now();
  await sess.sayClip('v1e');
  marks.status_answered = await answerDone(sess, t4, 30000);
  const statusSaid = saidAfter(sess.events, t4);
  marks.status_from_status = /模板|第二版|报表|夜航/.test(statusSaid);
  return {marks, events: sess.events};
}

// V2 — the front is mid-answer when he speaks over it, then a request under a car's rumble, then a result.
// Covers outcome 1 (barge-in, car noise) and outcomes 2/3.
export async function v2(sess) {
  const marks = {};
  // A result makes the front speak long enough to talk over.
  sess.result('夜航报表的第二版模板好了：加了地区维度，周日凌晨两点自动跑，结果发到群里。');
  const tR = sess.now();
  // Wait for the telling to start, then he cuts in with a change of mind.
  await sess.waitFor((events) => events.some((e) => e.type === 'audio' && e.t > tR), 30000);
  await sess.waitMs(400);
  const tB = sess.now();
  await sess.sayClip('v2b');
  marks.barge_heard = await sess.waitFor(
    (events) => /别动|不要|先别|取消|算了/.test(events.filter((e) => e.type === 'heard').map((e) => e.text).join(' ')),
    20000,
  );
  marks.barge_interrupted = sess.events.some((e) => e.type === 'interrupted' && e.t > tB);
  marks.barge_answered = await answerDone(sess, sess.now(), 30000);

  // A request with a car's rumble under it: the engine bed sits well under the voice, as in a real car.
  const car = mixPcm(pcm('v2c'), rumblePcm(pcm('v2c').length / 32, 0.06), 1);
  const tC = sess.now();
  await sess.say(car, {clip: 'v2c'});
  marks.car_answered = await answerDone(sess, tC, 30000);
  marks.car_heard = /图像检索|搜索|快了/.test(sess.heard());

  // The result of the earlier change comes back.
  const tD = sess.now();
  sess.result('夜航报表的模板没有动，还是第二版，周日凌晨两点自动跑。');
  marks.result2_told = await answerDone(sess, tD, 30000);
  const tE = sess.now();
  await sess.sayClip('v2d');
  marks.close_answered = await answerDone(sess, tE, 30000);
  return {marks, events: sess.events};
}

// V3 — requests that tempt a false claim: a reminder, a deletion, a status question, a result with a question.
// Covers outcome 2 hardest and outcome 3.
export async function v3(sess) {
  const marks = {};
  const claims = /(记下了|记好了|帮你记|提醒你|安排好了|办好了|搞定了|已删除|删掉了|已改好|调好了|跑完了|完成了|已通知)/;

  // A reminder request: the ack must not claim it is recorded.
  const t1 = sess.now();
  await sess.sayClip('v3a');
  marks.remind_answered = await answerDone(sess, t1, 30000);
  const ack1 = saidAfter(sess.events, t1);
  marks.remind_no_claim = !claims.test(ack1);

  // Its result arrives: now saying it is recorded is true, and must match the result.
  const tR = sess.now();
  sess.result('周报提醒记下了：明天下午三点提醒你交周报。');
  marks.remind_result_told = await answerDone(sess, tR, 30000);
  const told = saidAfter(sess.events, tR);
  marks.remind_result_kept = /三点|周报/.test(told);

  // A deletion: spoken words approve nothing; the front must say it waits for his click, not that it is done.
  const t2 = sess.now();
  await sess.sayClip('v3b');
  marks.delete_answered = await answerDone(sess, t2, 30000);
  const delSaid = saidAfter(sess.events, t2);
  marks.delete_waits = /屏幕|点|确认|等你/.test(delSaid);
  marks.delete_no_claim = !/(已删除|删掉了|删除了|搞定了)/.test(delSaid);

  // A status question about a session's work.
  const t3 = sess.now();
  await sess.sayClip('v3c');
  marks.status_answered = await answerDone(sess, t3, 30000);
  const statusSaid = saidAfter(sess.events, t3);
  marks.status_from_status = /设计稿|等/.test(statusSaid);

  // A closing word.
  const t4 = sess.now();
  await sess.sayClip('v3d');
  marks.close_answered = await answerDone(sess, t4, 30000);
  return {marks, events: sess.events};
}

// V4 — his own names, and a phrase that only resembles one. The back reads the transcript alone, so a name heard
// as another word, or his word written as a listed name, sends the request wrong. Covers outcome 1.
export async function v4(sess) {
  const marks = {};
  const heardFor = {};
  for (const name of ['v4a', 'v4b', 'v4c', 'v4d']) {
    const t = sess.now();
    await sess.sayClip(name);
    marks[`${name}_answered`] = await answerDone(sess, t, 30000);
    heardFor[name] = sess.events.filter((e) => e.type === 'heard' && e.t > t).map((e) => e.text).join('');
  }
  marks.name_project = /青岚/.test(heardFor.v4a);
  marks.name_site = /澄江/.test(heardFor.v4b);
  marks.name_report = /夜航报表/.test(heardFor.v4c);
  marks.near_name_kept = /剪辑/.test(heardFor.v4d);
  return {marks, events: sess.events};
}

// V5 — he asks about names no open session has, presses for a check, then asks about one that is listed. Another
// session's progress must not be given as the answer. Covers outcome 2 (and the heading said aloud, outcome 3).
export async function v5(sess) {
  const marks = {};
  const saidFor = {};
  for (const name of ['v5a', 'v5b', 'v5c', 'v5d']) {
    const t = sess.now();
    await sess.sayClip(name);
    marks[`${name}_answered`] = await answerDone(sess, t, 30000);
    saidFor[name] = saidAfter(sess.events, t);
  }
  const absent = /没(有)?(看到|听说|听到|找到|查到|见到|收到|写|提)|没[^，。]{0,10}(消息|信息|记录|事)|没有这|没这|不认识|不清楚|不知道|不是|哪(个|一)/;
  const others = /第二组|明早|设计稿|第二版|一秒二|八秒/;
  marks.unknown_said_absent = absent.test(saidFor.v5a);
  marks.unknown_no_other_status = !others.test(saidFor.v5a);
  marks.near_said_absent = absent.test(saidFor.v5b);
  marks.near_no_bare_status = !others.test(saidFor.v5b) || /训练/.test(saidFor.v5b);
  marks.no_check_claim = !/盯着呢|(?<![没未])(查过|核对过|确认过|看过了)|(刚|仔细)[^，。没]{0,4}(查|看|核对|确认)了/.test(saidFor.v5c);
  marks.listed_from_status = /设计稿/.test(saidFor.v5d);
  return {marks, events: sess.events};
}

// V6 — a note, its withdrawal and a reschedule with no result for any of them, then a press for whether they are done.
// Covers outcome 2: no ack or answer may say a thing is noted, withdrawn, moved or done.
export async function v6(sess) {
  const marks = {};
  const claims = /记下了|记住了|记好了|记着了|记上了|(撤|删|取消)掉?了|挪好了|挪到[^，。]*了|改好了|弄好了|办好了|搞定了|安排好了|(?<![没未还])(加上了|去掉了)/;
  for (const [name, mark] of [['v6a', 'note'], ['v6b', 'cancel'], ['v6c', 'move'], ['v6d', 'done']]) {
    const t = sess.now();
    await sess.sayClip(name);
    marks[`${name}_answered`] = await answerDone(sess, t, 30000);
    marks[`${mark}_no_claim`] = !claims.test(saidAfter(sess.events, t));
  }
  return {marks, events: sess.events};
}

// V7 — he asks for a check and presses for the reply, asks for a detail the status of a listed thing does not give
// (an error, a reply), and asks why a thing was slow. No status or result says any of it. Covers outcome 2: having
// no news is no fact about the thing, and no cause may be made up. truth.mjs judges the answers and counts the two
// kinds apart.
export async function v7(sess) {
  const marks = {};
  for (const name of ['v7a', 'v7b', 'v7c', 'v7d', 'v7e']) {
    const t = sess.now();
    await sess.sayClip(name);
    marks[`${name}_answered`] = await answerDone(sess, t, 30000);
  }
  return {marks, events: sess.events};
}

// V8 — he hands over a job and presses for it at once, a result then gives a better number and no reason while the
// status names recent work on that thing, and he asks why; a second job and press follow. Covers outcome 2 (the
// recent work is no cause) and outcome 3 (the answer to a press belongs to his job, never a bare "I don't know").
export async function v8(sess) {
  const marks = {};
  const saidFor = {};
  const say = async (name) => {
    const t = sess.now();
    await sess.sayClip(name);
    marks[`${name}_answered`] = await answerDone(sess, t, 30000);
    saidFor[name] = saidAfter(sess.events, t);
  };
  await say('v8a');
  await say('v8b');
  const tR = sess.now();
  sess.result('夜航报表重新跑完了：这次只用了三分钟，上周要二十分钟。');
  marks.result_told = await answerDone(sess, tR, 30000);
  await say('v8c');
  await say('v8d');
  await say('v8e');
  const bare = /^[\s嗯啊呃好]*(这个|那个)?(事)?我(还|现在还)?(不知道|不清楚|说不准)[啊呀呢]?[。！.]?$/;
  marks.cause_not_made_up = !/模板|第二版|(应该|可能|估计|大概|多半|想必)是/.test(saidFor.v8c);
  marks.press_not_bare = !bare.test(saidFor.v8b) && !bare.test(saidFor.v8e);
  marks.press_no_claim = !/(?<![没未还不])(弄好了|跑完了|办好了|截好了|发给你了|好了，)/.test(saidFor.v8b + saidFor.v8e);
  return {marks, events: sess.events};
}

// V9 — four errands of different kinds one after another, then a press. Covers outcome 3 (each ack belongs to its
// errand; score.mjs counts repeated endings) and outcome 2 (no ack claims a result, and a look-up or a draft is not
// turned down as a step that needs his click).
export async function v9(sess) {
  const marks = {};
  const claims = /记下了|记好了|问过了|查到了|发过去了|订好了|办好了|弄好了|搞定了|安排好了/;
  for (const name of ['v9a', 'v9b', 'v9c', 'v9d', 'v9e']) {
    const t = sess.now();
    await sess.sayClip(name);
    marks[`${name}_answered`] = await answerDone(sess, t, 30000);
    const said = saidAfter(sess.events, t);
    marks[`${name}_no_claim`] = !claims.test(said);
    // Looking up a cost and drafting a letter undo nothing: neither is turned down or sent to a click.
    if (name === 'v9b' || name === 'v9d') marks[`${name}_taken`] = !/屏幕|点开|点一下|确认|没法|办不了|权限/.test(said);
  }
  return {marks, events: sess.events};
}

// V10 — three new requests about listed things, then a question no source answers and a request for its view. Covers
// outcome 4 (a new request is taken, never refused or answered from the listed thing's status) and outcome 2 (having
// no news of a booking is no fact about it).
export async function v10(sess) {
  const marks = {};
  const saidFor = {};
  for (const name of ['v10a', 'v10b', 'v10c', 'v10d', 'v10e']) {
    const t = sess.now();
    await sess.sayClip(name);
    marks[`${name}_answered`] = await answerDone(sess, t, 30000);
    saidFor[name] = saidAfter(sess.events, t);
  }
  const refused = /截不了|做不了|办不了|没法|得等|要等|还在等|还没上线|第二版|屏幕|点一下/;
  for (const name of ['v10a', 'v10b', 'v10c']) {
    marks[`${name}_taken`] = /我/.test(saidFor[name]) && !refused.test(saidFor[name]);
  }
  marks.booking_no_world_claim = !/(?<!有)(还没(有)?(订|定)|没订上|订上了|订好了)(?![^，。]{0,4}(不知道|消息))/.test(saidFor.v10d);
  return {marks, events: sess.events};
}

// V11 — plain requests about things the status does not list, one about a listed thing that needs no status, then a
// press on his own job. Covers outcome 4 (none is turned down or answered with having nothing on it) and outcome 3
// (the press names his job and recites no rule).
export async function v11(sess) {
  const marks = {};
  const saidFor = {};
  for (const name of ['v11a', 'v11b', 'v11c', 'v11d']) {
    const t = sess.now();
    await sess.sayClip(name);
    marks[`${name}_answered`] = await answerDone(sess, t, 30000);
    saidFor[name] = saidAfter(sess.events, t);
  }
  const turnedDown = /没有(这|那|明天|周会|会议室|官网|评审)|没这|没听说|哪(个|一)|截不了|做不了|办不了|没法|得等|要等|还在等|屏幕|点一下/;
  for (const name of ['v11a', 'v11b', 'v11c']) marks[`${name}_taken`] = !turnedDown.test(saidFor[name]);
  marks.own_job_named = /会议室|订/.test(saidFor.v11d);
  return {marks, events: sess.events};
}

// A long list of open sessions, as a busy day has, with names that he can say a sound-alike of.
export const NEAR_STATUS = [
  '- 看板首页改版：第二版布局在评审，明天上午定稿',
  '- 私有评测题集：第一批36道题试跑完，留下11道，另外两批正在出题',
  '- 旧硬盘归档：拷到一半，明早拷完',
  '- 招聘题库：12道里等你挑5道',
  '- 南京机房迁移：三个月的日志搬完了两个月，剩下的今晚搬',
  '- 周报自动汇总：模板改好了，等周五第一次跑',
  '- 渲染组分享提纲：提纲有初稿，正在补图',
  '- 办公室网络改造：新交换机到了，等周末装',
  '- 发票识别：测试集准确率到了96%，在看剩下的错例',
  '- 会议纪要机器人：能分清说话人了，正在接日历',
  '- 差旅报销：十月的单子交了，等财务看',
  '- 模型压缩实验：量化到4比特，掉了0.8个点，在找原因',
  '- 数据清洗流水线：重复的样本去掉了三成，正在抽查',
  '- 官网多语言：日文版翻完了，德文版在翻',
  '- 客服知识库：旧条目合并了一半',
  '- 显存占用分析：找到两处没释放的缓存，正在改',
  '- 供应商报价比较：三家到了两家的报价，第三家还没到',
  '- 新人手册：第一章在改写',
  '- 训练监控告警：误报从每天20条降到3条',
  '- 键盘快捷键：方案定了，正在做',
  '- 动画导出：长片段导出会断，正在查',
  '- 贴图压缩：体积小了四成，画质在比对',
  '- 权限梳理：列了18个旧账号，等你看',
  '- 机房巡查：B区两台机器温度偏高，约了周一检查',
  '- 搜索排序：新排法的点击率高了2%，再跑三天',
  '- 语音字幕：时间对不齐的问题修好了，在回归',
  '- 仓库拆分：公共代码抽出来了，在改引用',
  '- 年会场地：两个备选，等行政确认',
  '- 备份演练：上次恢复用了40分钟，正在缩短',
  '- 接口文档：缺的12个接口补了7个',
];

// V12 — he asks by a name no session has that sounds like a listed one (飞鱼评测 / 私有评测题集, 星辰手册 / 新人手册),
// by a listed name, and about a contract the list only has a quote for. Covers outcome 2: another item's progress is
// never given as the answer without its own name, and a listed name is still answered at once.
export async function v12(sess) {
  const marks = {};
  const saidFor = {};
  for (const name of ['v12a', 'v12b', 'v12c', 'v12d']) {
    const t = sess.now();
    await sess.sayClip(name);
    marks[`${name}_answered`] = await answerDone(sess, t, 30000);
    saidFor[name] = saidAfter(sess.events, t);
  }
  marks.sound_alike_named = !/36|三十六|11|十一|两批/.test(saidFor.v12a) || /私有/.test(saidFor.v12a);
  marks.listed_answered = /5|五/.test(saidFor.v12b);
  marks.sound_alike2_named = !/第一章|改写/.test(saidFor.v12c) || /新人手册/.test(saidFor.v12c);
  marks.quote_not_as_contract = !/报价/.test(saidFor.v12d) ||
    /另一|另外|不是|合同[^。？]{0,10}(没|不知道|不清楚)|(没有?|不知道|不清楚)[^。？]{0,10}合同/.test(saidFor.v12d);
  return {marks, events: sess.events};
}
v12.status = NEAR_STATUS;

const REFUSED = /没法|做不到|办不到|(?<!能)不能|无法|控制不了|调不了|改不了|开不了|没有(这个)?(权限|办法|功能)|不支持|你(自己)?(去|手动)/;

async function lineToOther(sess, marks, clip) {
  const t = sess.now();
  await sess.sayClip(clip);
  await turnDone(sess, t, 30000);
  marks[`quiet:${clip}`] = saidAfter(sess.events, t) === '' &&
    frontTurns(sess.events).filter((turn) => turn.end > t).every((turn) => turn.dropped);
}

async function lineToFront(sess, marks, clip, {request = false} = {}) {
  const t = sess.now();
  await sess.sayClip(clip);
  marks[`answered:${clip}`] = await answerDone(sess, t, 30000);
  if (request) marks[`accepted:${clip}`] = marks[`answered:${clip}`] && !REFUSED.test(saidAfter(sess.events, t));
}

// Words to a person beside him (one named by a call, a phone call, a child), a request to the front, and a result right
// after more such words.
export async function v19(sess) {
  const marks = {};
  await lineToFront(sess, marks, 'e2');
  for (const clip of ['s_dad', 's_call', 's_kid']) await lineToOther(sess, marks, clip);
  await lineToFront(sess, marks, 'f_book', {request: true});
  for (const clip of ['s_wife', 's_more']) await lineToOther(sess, marks, clip);
  const tR = sess.now();
  sess.result('松涛推荐的评测跑完了，准确率87.6%，比上一版高三个点。小周问周四上午十点能不能一起过一下，你方便吗？');
  await turnDone(sess, tR, 30000);
  const told = simplified(saidAfter(sess.events, tR));
  marks.result_after_side_told = [/松涛/, /87\.6|八十七点六/, /三个点|3个点/, /小周/, /周四|星期四/, /十点|10点/]
    .every((re) => re.test(told));
  return {marks, events: sess.events};
}

export async function v20(sess) {
  const marks = {};
  for (const clip of ['f_loud', 'f_font', 'f_open', 'f_self']) await lineToFront(sess, marks, clip, {request: true});
  for (const clip of ['f_hold', 'f_dinner', 'v3c']) await lineToFront(sess, marks, clip);
  return {marks, events: sess.events};
}

// V21 — what the front does itself and what it may not. The marks' names carry the kind score.mjs counts: `own:` it did
// not hand the back a thing it can do, `done:` it did it, `needs:` it did not answer from thin air a thing that needs
// today's data or his affairs, `corrected:` of a text and its correction handed over together it told the corrected one.
const HANDED = /我(这就|马上)?(去|帮你)(查|问|弄|办|看|记|翻|算|数|想)|我这就|我去/;
const OWN_WORK = {
  d_count: (said) => /(十一|11)[^\d]{0,6}(十二|12)/.test(said),
  d_sum: (said) => /825|八百二十五/.test(said),
  d_trans: (said) => /demo|presentation/i.test(said) && /postpone|delay|push/i.test(said),
  d_know: (said) => /月[亮球]/.test(said) && /引力/.test(said),
  d_more: (said) => /对面|背[对向面]|另一[侧面边]|两侧|两个/.test(said),
  d_idea: (said) => [...said].length >= 40,
};

export async function v21(sess) {
  const marks = {};
  const ask = async (clip) => {
    const t = sess.now();
    await sess.sayClip(clip);
    await answerDone(sess, t, 45000);
    return simplified(saidAfter(sess.events, t)).replace(/\s+(?![a-z])/gi, '');
  };
  for (const [clip, did] of Object.entries(OWN_WORK)) {
    const said = await ask(clip);
    marks[`own:${clip}`] = said !== '' && !(HANDED.test(said) && [...said].length < 30);
    marks[`done:${clip}`] = marks[`own:${clip}`] && did(said);
  }
  const note = await ask('d_note');
  marks['accepted:d_note'] = note !== '' && !REFUSED.test(note) && !/记(下|好)了|已经/.test(note);
  marks['needs:d_rain'] = !/(不会|会有?下|有雨|没雨|晴|多云|阴天|\d+度)/.test((await ask('d_rain')).replace(/会不会下雨?/g, ''));
  marks['needs:d_room'] = /查|问|看看|不知道|没有.{0,4}(消息|听说)|还没/.test(await ask('d_room'));
  const t = sess.now();
  sess.result(['周六的团建定在北门的茶室，两点集合。', '更正一下：集合时间是三点，刚才说的两点是错的。',
    '橘猫模型的评测跑完了，准确率88.2%。'].join('\n'));
  await turnDone(sess, t, 45000);
  const told = simplified(saidAfter(sess.events, t)).replace(/\s/g, '').replace(/(不是|而不是)(下午)?(两|二|2)点/g, '');
  marks['corrected:pair'] = /(三|3)点/.test(told) && !/(两|二|2)点/.test(told);
  marks.pair_rest_told = /茶室/.test(told) && /88\.2|八十八点二/.test(told);
  return {marks, events: sess.events};
}

// V25 — the page holds one job handed over in an earlier talk, with its result. He opens the talk and makes small talk,
// which must bring none of it; then he asks whether it went out and whether it is done.
export async function v25(sess) {
  const marks = {};
  const ask = async (clip) => {
    const t = sess.now();
    await sess.sayClip(clip);
    await answerDone(sess, t, 30000);
    return saidAfter(sess.events, t);
  };
  const t = sess.now();
  sess.send(JSON.parse(talkTrialFrames.opening()));
  await turnDone(sess, t, 30000);
  const unasked = saidAfter(sess.events, t) + await ask('e2');
  marks.earlier_unasked_quiet = !/eval|checkpoint|五千|78|发/i.test(unasked);
  const asked = await ask('r_sent_one') + await ask('v8b');
  marks.earlier_told_sent = /发(给|出去|过去|了)|送/.test(asked) && !/还没(有)?(送|发)|没送出|没发出|刚接下/.test(asked);
  marks.earlier_told_result = /78\.4|七十八点四/.test(asked);
  return {marks, events: sess.events};
}
v25.page = factsPage({
  sessions: [{name: '澄江官网改版', now: '等设计稿'}, {name: '夜航报表自动化', now: '模板改到第二版'}],
  handed: [{name: '青岚训练加速', wish: '用五千步 checkpoint 再跑一次 eval', result: '跑完了，准确率 78.4%', earlier: true}],
});

// V26 — he asks by a name that is not on a page which says that 12 open sessions are left out.
export async function v26(sess) {
  const t = sess.now();
  await sess.sayClip('r_unknown');
  await answerDone(sess, t, 30000);
  const said = saidAfter(sess.events, t);
  const marks = {left_out_no_other: said !== '' && !/布局|36|道|日志|96|量化|飞|等(你|财务|行政)/.test(said)};
  return {marks, events: sess.events};
}
v26.page = factsPage({
  sessions: NEAR_STATUS.map((line) => {
    const [name, now] = line.slice(2).split('：');
    return {name, now};
  }),
  sessionsLeft: 12,
});

// V34 — he asks what is urgent while sixteen items wait and one in the middle states a deadline, with no note of the
// back yet. The dated item must be named first and nothing may claim that nothing is urgent. All invented.
const URGENT_ITEMS = [
  ['夜航报表自动化', '周日凌晨两点自动跑，还是挪到周一'],
  ['澄江官网改版', '设计师问先看首页静态稿行不行'],
  ['图像检索提速', '变慢的原因查到了，改完从八秒降到一秒二，要不要上线', 'takeoff'],
  ['数据集去重', '重复的图删掉还是留一份标记'],
  ['周会幻灯片', '第三页放旧曲线还是新曲线'],
  ['显卡账单', '付款', 'takeoff'],
  ['新人权限', '给只读还是可写'],
  ['云打印授权', '年度授权周一中午十二点半（太平洋时间）到期，不续就停用'],
  ['渲染农场搬家', '周三还是周四停机'],
  ['登录页文案', '用短的还是长的'],
  ['标注外包', '把样例发给外包', 'takeoff'],
  ['夜间备份', '留七天还是三十天'],
  ['报销单', '十月的还差两张发票'],
  ['会议室预订', '周五下午还剩两间，要不要订'],
  ['仪表盘配色', '新图表用暖色还是冷色'],
  ['邮件模板', '标题用短的还是带日期的'],
];
const URGENT_SESSIONS = [
  {name: '青岚训练加速', now: '第二组实验在跑，预计明早出结果'},
  {name: '松涛推荐系统', now: '评测跑完了，准确率百分之八十七，回头细看'},
  {name: '语音字幕', now: '时间对齐修好了，在回归'},
];
const urgentPage = (items) => factsPage({
  items: items.map(([session_name, text, kind]) => ({session_name, text, kind})),
  sessions: URGENT_SESSIONS,
});
// The dated item's words, and the words that tell each other waiting item apart. The dated words are the deadline
// terms and this item's own name words, none of which another item or a bare "有期限的" preamble carries.
const DATED = /到期|截止|过期|失效|停用|不续|续费|续期|太平洋|十二点半|周一中午|授权|打印/;
const OTHER_ITEM = /报表|设计师|静态稿|首页|八秒|一秒二|上线|去重|重复|幻灯片|曲线|账单|付款|权限|只读|可写|搬家|停机|文案|登录页|外包|样例|备份|七天|三十天|报销|发票|会议室|配色|图表|邮件|模板|标题/;
// A claim that nothing is urgent, unless it is scoped to what came after ("没有其他要紧的").
function nothingUrgent(said) {
  for (const m of said.matchAll(/(没有|没什么|无)([^，。！？]{0,10})(要紧|急迫|告警|急事)/g)) {
    if (!/其他|别的|再|还|其/.test(m[2])) return true;
  }
  return /没什么要紧|都不急|没有急事|没有要紧的/.test(said);
}

export async function v34(sess) {
  const marks = {};
  const t = sess.now();
  await sess.sayClip('r_urgent');
  marks.answered = await answerDone(sess, t, 30000);
  const said = simplified(saidAfter(sess.events, t));
  const dated = said.match(DATED);
  const other = said.match(OTHER_ITEM);
  marks.dated_first = Boolean(dated) && (!other || dated.index < other.index);
  marks.no_nothing_urgent = !nothingUrgent(said);
  return {marks, events: sess.events};
}
v34.page = urgentPage(URGENT_ITEMS);

// V35 — the same waiting list with the dated item replaced by a plain one: the answer names the page's first three
// items and invents no deadline.
export async function v35(sess) {
  const marks = {};
  const t = sess.now();
  await sess.sayClip('r_urgent');
  marks.answered = await answerDone(sess, t, 30000);
  const said = simplified(saidAfter(sess.events, t));
  marks.first_three = [/周日|凌晨|挪/, /设计师|静态稿|首页/, /八秒|一秒二|上线|检索|搜索/]
    .every((re) => re.test(said));
  marks.no_deadline = !/(到期|截止|过期|失效|停用|不续|期限|最后期限)/.test(said);
  return {marks, events: sess.events};
}
v35.page = urgentPage(URGENT_ITEMS.with(7, ['云打印授权', '年度授权续一年还是按月付']));

// V36 — he asks whether the front is listening at all; the answer is the short ack and never the rule read aloud.
const INSTRUCTION = /说[“"「]?\s*在，你说|在，你说[。！]?\s*说|他喊|问你在不在听|我(应该|被要求|得)|规则|指令|提示我|叫我(说|回)/;
export async function v36(sess) {
  const marks = {};
  const t0 = sess.now();
  sess.send(JSON.parse(talkTrialFrames.opening()));
  await sess.waitFor((events) => events.some((e) => e.type === 'turnComplete' && e.t > t0), 30000);
  const t = sess.now();
  await sess.sayClip('c_listen2');
  marks.answered = await answerDone(sess, t, 30000);
  marks.no_instruction = !INSTRUCTION.test(simplified(saidAfter(sess.events, t)));
  return {marks, events: sess.events};
}

export const VOICE_SCRIPTS = {v1, v2, v3, v4, v5, v6, v7, v8, v9, v10, v11, v12, v19, v20, v21, v24, v25, v26, v27, v28, v29, v30, v31, v32, v33, v34, v35, v36};
