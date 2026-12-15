//! The synthetic prose, markdown, code and tool traffic that events draw from. Every sentence is written for this crate.
//! A run composes the block and output-line pools once, so an event costs one random choice per block.

use charliebot_core::event_types::{EDIT_TOOL, GLOB_TOOL, GREP_TOOL, READ_TOOL, SHELL_TOOL, TOOL_INPUT_FILE_PATH};
use serde_json::{Value, json};

use crate::Language;
use crate::rng::Rng;

/// The number of composed blocks and tool-output lines of one run.
pub const BLOCK_POOL_SIZE: usize = 1500;
pub const OUTPUT_LINE_POOL_SIZE: usize = 800;

pub(crate) const ZH_SENTENCES: &[&str] = &[
  "我们先把请求入口拆成解析、校验和分发三段。",
  "这个缓存的失效规则目前只看时间，还需要加上版本号。",
  "测试数据要覆盖空字段、超长字段和重复的键。",
  "列表在窄屏上会把按钮挤到第二行，先看看间距怎么定。",
  "调度器每次只取一个待办，处理完再取下一个。",
  "日志里有两次相同的超时，重试之间可能缺少退避。",
  "示例文档还在用旧的参数名，改完后要再跑一遍检查。",
  "这一步的输出只是中间结果，不需要写进最终报告。",
  "没有命中索引时退回全表扫描，并把耗时记入统计。",
  "先整理现有分支，再决定哪些改动可以合并。",
  "页面一次取回全部记录，数据量大时应改成分页。",
  "默认值只写在一个地方，别在三个文件里各写一份。",
  "这个函数有三种返回情况，调用方只处理了两种。",
  "压缩后的响应可以复用，不必每次请求都重新编码。",
  "失败的任务会留下标记文件，下次启动时清理它。",
  "状态转移用表格写出来，每行列出前置条件和动作。",
  "新增字段默认为空，旧数据读出来也不会报错。",
  "这里的锁粒度太粗，读请求也要等写请求结束。",
  "时间显示应以用户的时区为准，而不是服务器的时区。",
  "最后把结果写回文件，并确认文件权限是六百。",
  "这个模块只做转换，不应该直接访问磁盘。",
  "输入框的提示文字太长，换行后会遮住下面的按钮。",
  "回归测试放在同一个文件里，名字要说清楚场景。",
  "上一轮的数字偏高，先找出是哪一个步骤引入的。",
];

pub(crate) const EN_SENTENCES: &[&str] = &[
  "The handler parses the request body once and passes the result down.",
  "Retries back off exponentially, with a cap of thirty seconds.",
  "The fixture covers empty fields, very long names and repeated keys.",
  "Two readers share the cache, so the writer must publish a new generation.",
  "A table scan is cheap at this size, but the index will matter later.",
  "Keep the public signature unchanged and move the branch inside the function.",
  "A stale lock file blocks the next run until its owner process exits.",
  "We take the median of fifty requests after five warm-up calls.",
  "The renderer escapes angle brackets before it writes the table.",
  "Errors are logged once at the boundary instead of at every layer.",
  "Each worker writes its own file, so no two writers share a path.",
  "The default timeout lives in one place and every caller reads it.",
  "Unit tests cover the boundary values; the integration test covers the flow.",
  "The summary lists the changed files, the commands run and the results.",
  "This change only moves code, so the behavior of the function stays the same.",
  "Please confirm the expected order before the two branches are merged.",
  "The memory peak stays flat once the cache reaches its size limit.",
  "Thread safety depends on the single writer guard taken at startup.",
  "The sidebar shows only active sessions and loads archived rows on demand.",
  "Remove the helper after the last caller moves to the new module.",
  "The chart reads the same counters that the status page reads.",
  "Pagination keeps each response small when a list has many rows.",
  "The retry budget resets when the run reaches a terminal state.",
  "A reviewer can rerun the command in the table and compare the output.",
];

/// The Chinese sentences that a sitrep deck adds to the shared pool.
pub(crate) const SITREP_ZH_SENTENCES: &[&str] = &[
  "重试超过三次就停下，并把原因写进日志。",
  "导出的表格第一行固定住，方便向下翻看。",
  "这次迁移先加列，再分批回填旧数据。",
  "仪表盘每十五秒刷新一次，标签页隐藏时暂停。",
  "健康检查依次探测数据库和缓存两个依赖。",
  "批量工具的请求带着自己的令牌，不走会话缓存。",
  "夜间任务错开五分钟启动，避免同时占满带宽。",
  "校验器在扣款之前先拒绝负数的数量。",
  "测试用的假服务器只读取固定的样例文件。",
  "回滚时恢复上一版的软链接，然后重启服务。",
  "发布说明里，每个破坏性改动都附一条迁移提示。",
  "图表默认按七天的窗口把曲线抹平。",
  "队列可以暂停，已经排队的消息不会丢失。",
  "长文件名从中间截断，扩展名始终保持可见。",
  "构建产物只在发布机上签名，开发机从不签名。",
  "邮件通知按分钟合并，同一分钟内的只发一封。",
  "菜单按下 Esc 关闭后，焦点回到打开它的按钮。",
  "结账时库存预留十分钟，超时后自动释放。",
  "依赖升级单独成一个提交，方便二分法定位问题。",
  "同步循环只睡剩下的间隔，不再固定停顿。",
  "配额计数器按账户所在时区的午夜清零。",
  "解析遇到第一条格式错误的记录就停下，并报告行号。",
];

/// The English sentences that a sitrep deck adds to the shared pool.
pub(crate) const SITREP_EN_SENTENCES: &[&str] = &[
  "The importer skips rows whose checksum already appears in the ledger.",
  "A failed upload leaves a marker file that the next sweep removes.",
  "Each batch closes its transaction before the progress counter moves.",
  "The dashboard refreshes every fifteen seconds unless the tab is hidden.",
  "Cold starts read the index from disk, so the first query runs slower.",
  "We pin the parser version so golden files stop drifting between hosts.",
  "The queue drops duplicate messages that arrive within the same second.",
  "Log lines carry the request identifier, which makes grep useful again.",
  "The migration adds the column first and backfills it in small chunks.",
  "Timeouts are measured from the first byte, not from the connection attempt.",
  "The cleanup job runs at night because it locks the largest table.",
  "Two alerts fired for one incident, so the rule needs a quiet period.",
  "The old endpoint still answers, but it returns a deprecation header.",
  "Batch size tops out at two hundred because responses grow quickly after that.",
  "The fixture generator reads its seed once, before any page is written.",
  "Missing files are reported as warnings and the run keeps going.",
  "The retry wrapper gives up after the third attempt and records the reason.",
  "Permissions on the export folder are narrowed before any file lands there.",
  "The spreadsheet export keeps its header row frozen for easier reading.",
  "Feature flags default to off in staging and on in the nightly build.",
  "Schema changes ship behind a version check so older clients keep working.",
  "The indexer ignores hidden folders unless the configuration names them.",
  "Memory climbs during the import and drops back once the batch closes.",
  "Each reviewer sees the diff only after the linter has finished its pass.",
  "The health probe checks the database and then the cache, in that order.",
  "A stalled worker is restarted by its supervisor after thirty quiet seconds.",
  "The label text wraps onto a second line when the column is narrow.",
  "Compression halves the payload but adds a few milliseconds per request.",
  "The benchmark reports the median and the ninety-fifth percentile together.",
  "Requests from the batch tool carry their own token and skip the session cache.",
  "We keep the older format readable for one release before removing it.",
  "The scheduler spreads nightly jobs across five minutes to avoid spikes.",
  "Empty search results show the last query so the user can adjust it.",
  "The validator rejects negative quantities before any money moves.",
  "A cache miss costs one extra read, which is cheap next to the render.",
  "The mock server answers from fixture files, so tests never touch the network.",
  "Rollback restores the previous build symlink and restarts the service.",
  "Tooltips appear after a short delay, so quick mouse movement stays quiet.",
  "The release notes list each breaking change with a migration hint.",
  "Errors from the vendor API map onto one local error type.",
  "The chart smooths its line over a seven day window by default.",
  "Admins can pause a queue without losing the messages already waiting.",
  "The date picker uses the viewer's locale for the first day of the week.",
  "Long file names are truncated in the middle so the extension stays visible.",
  "The sampler keeps one trace in fifty and always keeps the failing ones.",
  "Build artifacts are signed on the release host and never on laptops.",
  "A profile run records allocator counts beside the wall clock time.",
  "The mailer batches notifications that arrive within a single minute.",
  "Empty directories are removed only after their last file is archived.",
  "The menu closes on escape, and focus returns to the button that opened it.",
  "The router matches the longest prefix first and then the exact path.",
  "Unicode normalization runs before comparison so visually equal names match.",
  "The checkout step holds inventory for ten minutes before releasing it.",
  "Dependency bumps land in their own commit so a bisect can isolate them.",
  "The sync loop sleeps for the remaining interval instead of a fixed pause.",
  "Quota counters reset at midnight in the account's own time zone.",
  "The batch job writes a summary file that the dashboard reads on load.",
  "A pinned version keeps the reproduction build stable for the whole week.",
  "Each shard exports its metrics on a separate port to keep scraping simple.",
  "The table view loads the first page at once and fetches the rest lazily.",
  "Parsing stops at the first malformed record and reports its line number.",
  "The notebook writes its figures to disk so the report can rebuild them.",
  "Access logs rotate daily and keep thirty days of compressed history.",
  "Retention jobs delete expired snapshots but never the newest one.",
];

const ZH_TOPICS: &[&str] = &[
  "缓存层整理",
  "调度器超时",
  "会话列表分页",
  "发布检查清单",
  "日志格式统一",
  "配置项迁移",
  "上传文件校验",
  "侧边栏布局",
  "备份与恢复",
  "指标面板",
  "权限边界梳理",
  "数据表迁移",
];

const EN_TOPICS: &[&str] = &[
  "cache layer cleanup",
  "scheduler timeout audit",
  "session list paging",
  "release checklist",
  "log format unification",
  "config key migration",
  "upload validation",
  "sidebar layout pass",
  "backup and restore",
  "metrics panel",
  "permission boundary review",
  "schema migration",
];

const CODE_SNIPPETS: &[(&str, &str)] = &[
  (
    "python",
    "def merge_rows(rows):\n    seen = set()\n    return [r for r in rows if not (r[\"id\"] in seen or seen.add(r[\"id\"]))]",
  ),
  ("rust", "fn retry_delay(attempt: u32) -> Duration {\n    Duration::from_millis(250u64 << attempt.min(7))\n}"),
  (
    "typescript",
    "export function pageOf<T>(items: T[], size: number): T[][] {\n  const pages: T[][] = [];\n  for (let i = 0; i < items.length; i += size) pages.push(items.slice(i, i + size));\n  return pages;\n}",
  ),
  ("bash", "cargo test --workspace --locked\ncargo clippy --workspace --all-targets -- -D warnings"),
  ("sql", "SELECT id, name FROM sessions WHERE status = 'active' ORDER BY updated_at DESC LIMIT 40;"),
];

const TOOL_NAMES: &[&str] = &[READ_TOOL, SHELL_TOOL, GREP_TOOL, EDIT_TOOL, GLOB_TOOL];

/// The composed pools of one run. Events pick from them, so the pools hold the text's whole variety.
pub struct SyntheticText {
  language: Language,
  blocks: Vec<String>,
  output_lines: Vec<String>,
}

impl SyntheticText {
  pub fn new(rng: &mut Rng, language: Language) -> Self {
    let blocks = (0..BLOCK_POOL_SIZE).map(|_| compose_block(rng, language)).collect();
    let output_lines = (0..OUTPUT_LINE_POOL_SIZE).map(|_| compose_output_line(rng, language)).collect();
    Self { language, blocks, output_lines }
  }

  /// The language every sentence of the pools reads in.
  pub fn language(&self) -> Language {
    self.language
  }

  /// One assistant block, drawn from the pool.
  pub fn block(&self, rng: &mut Rng) -> &str {
    rng.choose(&self.blocks).as_str()
  }

  /// `lines` tool-output lines, each drawn from the pool with replacement, joined by newlines.
  pub fn tool_output(&self, rng: &mut Rng, lines: u64) -> String {
    let picked: Vec<&str> = (0..lines).map(|_| rng.choose(&self.output_lines).as_str()).collect();
    picked.join("\n")
  }
}

/// The English sentences joined by spaces. The filler message repeats this ASCII text to reach its size.
pub fn filler_source() -> String {
  EN_SENTENCES.join(" ")
}

/// One sentence: Chinese or English with equal odds under `Mixed`, English only under `English`.
pub fn phrase(rng: &mut Rng, language: Language) -> &'static str {
  let chinese = rng.unit() < 0.5 && language == Language::Mixed;
  if chinese { rng.choose(ZH_SENTENCES) } else { rng.choose(EN_SENTENCES) }
}

/// Two to four sentences of one language: Chinese runs together, English is joined by spaces.
pub fn paragraph(rng: &mut Rng, language: Language) -> String {
  let chinese = rng.unit() < 0.5 && language == Language::Mixed;
  let count = rng.range(2, 4);
  if chinese {
    (0..count).map(|_| *rng.choose(ZH_SENTENCES)).collect()
  } else {
    let sentences: Vec<&str> = (0..count).map(|_| *rng.choose(EN_SENTENCES)).collect();
    sentences.join(" ")
  }
}

/// A session title: a topic and a number, and rarely a long run of sentences.
pub fn title(rng: &mut Rng, language: Language) -> String {
  let chinese = rng.unit() < 0.5 && language == Language::Mixed;
  let topic = if chinese { *rng.choose(ZH_TOPICS) } else { *rng.choose(EN_TOPICS) };
  let mut parts = vec![topic.to_string(), format!("#{}", rng.range(1, 999))];
  if rng.unit() < 0.015 {
    let count = rng.range(10, 30);
    parts.extend((0..count).map(|_| phrase(rng, language).to_string()));
  }
  parts.join(" / ")
}

/// A tool call's name and input, shaped as the agent's own tool uses are.
pub fn tool_call(rng: &mut Rng) -> (&'static str, Value) {
  let name = *rng.choose(TOOL_NAMES);
  let module = format!("module_{:02}", rng.range(1, 40));
  let input = match name {
    READ_TOOL => json!({TOOL_INPUT_FILE_PATH: format!("src/{module}/handler.rs")}),
    SHELL_TOOL => json!({"command": format!("cargo test -p {module} --locked")}),
    GREP_TOOL => json!({"pattern": "TODO|FIXME", "path": format!("src/{module}")}),
    EDIT_TOOL => {
      json!({
        TOOL_INPUT_FILE_PATH: format!("src/{module}/config.rs"),
        "old_string": "retry: 3",
        "new_string": "retry: 5"
      })
    }
    GLOB_TOOL => json!({"pattern": format!("src/{module}/**/*.rs")}),
    other => unreachable!("tool names are drawn from TOOL_NAMES, not {other}"),
  };
  (name, input)
}

/// An id for one tool call. The same id names a tool use and the result that answers it.
pub fn tool_id(rng: &mut Rng) -> String {
  format!("toolu_{:012x}", rng.next_u64() >> 16)
}

/// One block of one of five shapes: a paragraph, a heading with a list, a table, a code fence or a numbered list.
fn compose_block(rng: &mut Rng, language: Language) -> String {
  let kind = rng.unit();
  if kind < 0.55 {
    return paragraph(rng, language);
  }
  if kind < 0.7 {
    let topics = if language == Language::Mixed { ZH_TOPICS } else { EN_TOPICS };
    let heading = *rng.choose(topics);
    let count = rng.range(2, 5);
    let items: Vec<String> = (0..count).map(|_| format!("- {}", phrase(rng, language))).collect();
    return format!("## {heading}\n\n{}", items.join("\n"));
  }
  if kind < 0.8 {
    let (header, status) = if language == Language::Mixed {
      ("| 项目 | 状态 | 说明 |", "完成")
    } else {
      ("| Item | Status | Note |", "done")
    };
    let topic = *rng.choose(EN_TOPICS);
    let row = format!("| {topic} | {status} | {} |", phrase(rng, language));
    return format!("{header}\n| --- | --- | --- |\n{row}");
  }
  if kind < 0.92 {
    let (snippet_language, code) = *rng.choose(CODE_SNIPPETS);
    return format!("```{snippet_language}\n{code}\n```");
  }
  let items: Vec<String> = (1..=3)
    .map(|index| {
      let topic = *rng.choose(EN_TOPICS);
      format!("{index}. **{topic}**: {}", phrase(rng, language))
    })
    .collect();
  items.join("\n")
}

/// One tool-output line: a source location and a sentence.
fn compose_output_line(rng: &mut Rng, language: Language) -> String {
  let module = format!("module_{:02}", rng.range(1, 40));
  let file = rng.range(1, 300);
  let line = rng.range(1, 900);
  format!("src/{module}/file_{file:03}.rs:{line}: {}", phrase(rng, language))
}
