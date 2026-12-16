//! The synthetic prose, markdown, code and tool traffic that events draw from. Every sentence is written for this crate.
//! A run composes the block and output-line pools once, so an event costs one random choice per block.

use charliebot_core::event_types::{
  EDIT_TOOL, GLOB_TOOL, GREP_TOOL, READ_TOOL, SHELL_TOOL, TOOL_INPUT_FILE_PATH,
};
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

/// Extra Chinese sentences used by `page_fill` so a whole page draws without repeating a slot's text.
pub(crate) const PAGE_ZH_SENTENCES: &[&str] = &[
  "工作线程启动后会在两分钟内把热点数据预热完成。",
  "每个队列分区都把当前偏移量记在独立的日志里。",
  "解析器会先跳过空白注释行，再读取后面的头部配置。",
  "两个只读副本负责分担查询，主节点专注处理写入。",
  "后台巡检任务每天凌晨清理过期的临时凭证。",
  "指标采集器每隔五秒把累计计数批量刷出一次。",
  "严格校验会在加载配置前拒绝任何未声明的字段。",
  "每次保存检查点都会同时写入权重和元数据的校验和。",
  "空闲连接在保活窗口到期后会自动关闭释放句柄。",
  "路由器把健康检查请求直接转发到本地监听套接字。",
  "合并小批量写入能减少刷盘次数，同时不增加尾延迟。",
  "单独的读取线程负责清空标准错误流，避免管道阻塞。",
  "清单文件里同时保存每个产物的字节数和内容摘要。",
  "窄屏下操作栏会自动折到主标题下方保持对齐。",
  "快照目录一旦写入完成标记就不再允许原地修改。",
  "调度器把等待中的任务均匀分配到空闲的计算节点。",
  "请求截止时间会从入口网关一路透传到最内层调用。",
  "紧凑索引把会话编号直接映射到对应的存储目录路径。",
  "超过三十天未访问的历史归档会迁移到低频存储区。",
  "差异对比工具会标出移动过的段落，不重复打印上下文。",
  "较短的超时限制能防止上游故障拖垮整个工作池。",
  "数据回填期间每张新表都会保持原有主键顺序不变。",
  "构建脚本在编译前先核对固定工具链的版本号。",
  "优雅停机流程会先刷完缓冲事件，再释放监听端口。",
  "每次发布都会附带一份经过签名的二进制文件清单。",
  "过滤阶段会丢弃同一时间窗内重复到达的事件记录。",
  "测试环境与生产环境使用相互隔离的访问凭证。",
  "预演模式只打印即将修改的文件列表，不实际落盘。",
  "审计日志完整记录了每次部署变更的审批人信息。",
  "列宽对齐能让包含大量数字的宽表更容易快速扫读。",
  "未显式开启开关时，旧的兼容分支默认保持关闭状态。",
  "每个进程都会随步数一并上报当前的内存占用峰值。",
  "配置写入操作通过专用锁防止多个进程同时覆盖。",
  "所有子系统全部正常时，健康检查接口返回零值。",
  "增量备份只复制上次归档之后发生过改动的块。",
  "校验器会对照页面锚点逐一检查内部跳转链接。",
  "异步调用链上的每个跨度都会携带相同的请求编号。",
  "热备节点通过持续同步日志与主节点保持状态一致。",
  "有界通道在下游消费变慢时会向上游施加背压。",
  "清理步骤负责删掉异常中断后遗留的临时目录。",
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

/// Extra English sentences used by `page_fill` so a whole page draws without repeating a slot's text.
pub(crate) const PAGE_EN_SENTENCES: &[&str] = &[
  "A cold cache warms within two minutes after the worker pool starts.",
  "Each queue partition tracks its own offset in a compact journal.",
  "The parser skips blank comment lines before reading the header block.",
  "Two replicas answer read queries while the leader drains pending writes.",
  "A background sweep prunes expired tokens every night at midnight.",
  "The metric collector flushes batched counters at five-second intervals.",
  "Strict schema checks reject unknown keys before the config file loads.",
  "Every checkpoint stores a checksum covering both weights and metadata.",
  "An idle connection closes cleanly once its keep-alive window expires.",
  "The router forwards health probes straight to the local socket.",
  "Batching small updates reduces disk flushes without raising tail latency.",
  "A separate thread drains stderr lines so the pipe never stalls.",
  "The manifest records exact file sizes alongside their content hashes.",
  "Narrow viewports stack the action bar below the primary heading.",
  "Each snapshot directory stays immutable once its final marker lands.",
  "The scheduler balances pending jobs across available compute nodes.",
  "Deadlines propagate from the gateway down to every leaf task.",
  "A compact index maps session identifiers directly to storage paths.",
  "Old archives move to cold storage after thirty days without access.",
  "The diff tool highlights moved blocks without duplicating unchanged lines.",
  "Short timeouts keep failing upstream calls from exhausting worker slots.",
  "Every migrated table retains its primary key order during backfill.",
  "The build script verifies pinned tool versions before compiling crates.",
  "A clean shutdown flushes buffered telemetry before releasing the port.",
  "Each release bundle ships with a signed list of included binaries.",
  "The filter step drops duplicate events arriving within one window.",
  "Separate credentials isolate staging environments from production traffic.",
  "A dry run prints planned file edits without touching the target tree.",
  "The audit log records which operator approved each deployment step.",
  "Aligned column widths keep wide numeric tables easy to scan.",
  "The fallback path stays disabled unless an explicit flag turns it on.",
  "Each worker reports memory usage alongside its current step count.",
  "A dedicated lock guards config writes against concurrent updates.",
  "The status endpoint returns zero when every subsystem reports healthy.",
  "Incremental backups copy only blocks modified since the prior run.",
  "The validator checks link targets against every section anchor.",
  "Each trace span carries the request identifier across async boundaries.",
  "Warm standby instances stay synced through continuous log shipping.",
  "A bounded channel applies backpressure whenever consumers fall behind.",
  "The cleanup pass removes temporary directories left by aborted runs.",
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
  (
    "rust",
    "fn retry_delay(attempt: u32) -> Duration {\n    Duration::from_millis(250u64 << attempt.min(7))\n}",
  ),
  (
    "typescript",
    "export function pageOf<T>(items: T[], size: number): T[][] {\n  const pages: T[][] = [];\n  for (let i = 0; i < items.length; i += size) pages.push(items.slice(i, i + size));\n  return pages;\n}",
  ),
  (
    "bash",
    "cargo test --workspace --locked\ncargo clippy --workspace --all-targets -- -D warnings",
  ),
  (
    "sql",
    "SELECT id, name FROM sessions WHERE status = 'active' ORDER BY updated_at DESC LIMIT 40;",
  ),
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
    let output_lines =
      (0..OUTPUT_LINE_POOL_SIZE).map(|_| compose_output_line(rng, language)).collect();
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
