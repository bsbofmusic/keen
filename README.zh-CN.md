<div align="center">

# keen

**把本地 Markdown 笔记库秒变「0 内存常驻、开箱即满血」的 CLI / MCP 混合搜索引擎。**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=f0883e)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-3fb950?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-Official%20rmcp%20SDK-a371f7?style=flat-square)](#mcp-接入)

[English](README.md) · **简体中文** · [完整技术参考手册](docs/ARCHITECTURE.md)

</div>

用一句话讲透：`keen` 是一个 **14 MB 的纯 Rust 口袋搜索引擎**，专为 Obsidian 笔记库、个人第二大脑、技术文档和聊天归档而生。
它**不启后台服务（闲置 0 MB 内存）**、**绝不改你的原笔记（100% 只读）**，写完新笔记不用手动敲更新，通过 CLI 或官方 **MCP** 就能直接接进 Claude Code、Cursor、Windsurf。

```mermaid
flowchart LR
    V["Markdown 笔记库<br/>(100% 严格只读)"] --> S["100% 公版基础设施<br/>ignore + serde-saphyr + pulldown-cmark"]
    S --> DB[("分库单文件 SQLite<br/>FTS5 BM25F + sqlite-vec + 双链边表")]
    DB --> B["34 项检索机制怪<br/>一键满血 或 18 项独立开关"]
    B --> O["CLI 与官方 rmcp MCP<br/>(闲置 0 MB 内存)"]
```

---

## 两种开法：纯机械零费用模式 vs 一键满血模式

不需要显卡，也不强求 API Key。你可以随时按场景切换，甚至单次查询用 `--mode` 一键切挡：

| 对比维度 | 纯机械零费用模式（`--mode lexical` 或 `provider.kind = "none"`） | 一键满血模式（`full_blood = true`，默认） |
| :--- | :--- | :--- |
| **大白话体感** | 像带大脑的 `ripgrep`：精准字面、短语匹配、减号排除、元数据过滤、双链加权全都有。 | 忘了原词也能听懂人话，自动语义召回 + 交叉重排 + 离题防幻觉警告。 |
| **费用与联网** | **0 元、100% 纯离线**（零外部请求） | 兼容任意 OpenAI 协议 Embedding / Rerank（百炼、OpenAI、硅基流动或本地 Ollama/vLLM） |
| **实测速度** *(2 核 VPS / 45.8 万块)* | 单次 **17 ms** · 8 并发中位 **355 ms**（17.7 QPS） | 4 并发中位 **556 ms**（4.8 QPS），自带查询缓存与 `margin_bypass` 聪明跳过 |
| **最适合场景** | 搜代码名（`margin_bypass`）、专有名词、离线笔记本、做 A/B 对照基线 | 搜口语长问句、模糊记忆、跨词联想、给 AI Agent 兜底防瞎编 |

---

## 底座公版率 100%（不造底层轮子，把维护税压到地板）

`keen` 遵循**「公版造底盘，薄胶水做检索大脑」**理念：全部底层基础设施均采用 Rust 生态头部稳定公版（**基础组件公版率 100%，14 MB 二进制体量中公版占比超 95%，`Cargo.lock` 依托 275 个成熟 crate**），自研代码只聚焦市面上买不到的检索机制与护栏：

| 模块位置 | 选用公版 | 大白话作用 |
| :--- | :--- | :--- |
| **命令行与防呆校验** | `clap` | Rust CLI 事实标准，根治手写参数解析边界 Bug。 |
| **多线程目录扫盘** | `ignore`（`ripgrep` 同款） | 原生吃 `.gitignore` / `.ignore`，高速并发扫盘。 |
| **YAML / OKF 文件头解析** | `serde-saphyr` | 纯 Rust YAML 1.2（`#![deny(unsafe_code)]`），安全替代已弃用的 `serde_yaml`。 |
| **Markdown 解析与切块** | `pulldown-cmark` + `text-splitter` | 代码围栏内 `#` 绝不误判为标题，支持可选 AST 结构感知切块。 |
| **MCP 协议层** | `rmcp`（官方 Rust MCP SDK） | 自动生成 JSON Schema，严格对齐最新 MCP 协议与纯净 `stdio`。 |
| **存储、全文与向量引擎** | `rusqlite` + SQLite FTS5 + `sqlite-vec` | 单文件 ACID 事务保护，闲置 0 MB 内存，无需运维任何数据库服务。 |
| **网络与加密** | `ureq` + `rustls` | 极简同步 HTTP 客户端，通吃各大模型厂商与本地服务。 |

仓库已启用 **每周 Dependabot 自动巡检**（`.github/dependabot.yml`），自动分组提 PR 并跑 CI 单测跟踪上游稳定版。

### 待公版优化上线与退役清单

当前残留的自研胶水与构建垫片均已挂单追踪上游，公版稳定后按清单逐项退役，持续做减法：

1. **退役 musl 静态编译垫片（`scripts/musl-compat.h`）**：追踪 [`asg017/sqlite-vec#314`](https://github.com/asg017/sqlite-vec/issues/314)。待上游修复内嵌 SQLite 在 musl 下缺失 BSD `u_int*_t` 宏的问题后，直接删除垫片与构建期 force-include。
2. **切换上游高精度余弦距离与归一化**：追踪已提交的 [`asg017/sqlite-vec#376`](https://github.com/asg017/sqlite-vec/pull/376)。待上游合入并发布稳定版后直接升级依赖，原生获得 `f64` 累加精度。
3. **突破百万级向量线性扫描上限（启用 `rescore` / `DiskANN`）**：追踪 [`asg017/sqlite-vec` `v0.1.10+` 正式版](https://github.com/asg017/sqlite-vec/releases)（关注 [#308](https://github.com/asg017/sqlite-vec/issues/308) 等 alpha 缺陷收口）。转正后通过 `vector.rs` 适配器平滑启用原生粗排精排或 `DiskANN`，零常驻进程破百万向量。
4. **退役自研默认滑窗分块器（`chunk.rs`）**：追踪 [`benbrandt/text-splitter#1434`](https://github.com/benbrandt/text-splitter/issues/1434)。待上游补齐行号/偏移友好映射与更轻量的 CJK 特性裁剪后，评估收敛至公版分块并退役自研滑窗逻辑。
5. **退役自研 CJK 混合分词器（`tokenize.rs`）**：追踪 [`lindera/lindera-sqlite#91`](https://github.com/lindera/lindera-sqlite/issues/91)。待上游解决嵌入式轻量词典与静态跨平台编译体积问题后，评估替换自研分词层。
6. **解除 `cargo-dist` 版本锁定（`dist-workspace.toml`）**：待 `cargo-dist 0.34.1+` 修复生成非法 `$/.github` reusable workflow 路径的 bug 后，解除 `0.33.0` 临时锁定。

---

## 真·全动态可控：一键满血总开关 + 18 项独立小开关

- **`full_blood = true`（或 `1`，默认）**：无脑一键满血，自动拉满所有已接线能力（绝不伪造未配置的外部凭证），小白装上即享最佳效果。
- **`full_blood = false`（或 `0`）**：控制权完全交还给 **18 个独立 `0/1`（`true/false`）小开关**，进阶玩家可逐项自由拔插。
- **`keen status` 透明自报**：实时输出 `version`、`full_blood` 状态、全部 **18 项开关**（配置值 / 可用性 / 生效真态 / 是否被总开关覆盖）以及 **34 项机制**。

<details>
<summary><b>点此展开：18 项独立动态开关清单</b></summary>

| 开关名 | 控制什么（大白话） | 满血默认态 |
| :--- | :--- | :--- |
| `vectors` | 语义向量检索（`sqlite-vec`） | 开（配置 Provider 后生效） |
| `rerank` | 交叉编码器二次精排 | 开（配置 Reranker 后生效） |
| `margin_bypass` | 第一名明显拉开第二名时直接跳过重排省时省钱 | 开 |
| `query_cache` | 本地查询向量 LRU 缓存（`query_cache.db`） | 开 |
| `auto_sync` | 答完后再跑的 O(1) 闸门，按需脱钩一个 `keen index --background` 后台刷新（无守护进程、查询零等待） | 开 |
| `backlink_boost` | 根据 `[[双链]]` 与 `sources` 入度给核心总纲页加轻量权重 | 开 |
| `query_operators` | `"精确短语"` 与 `-排除词` 在词法/向量双臂对称生效 | 开 |
| `synonyms` | 个人热词同义词表（命中自动注入阻尼 `lex` 通道） | 开（配了 `[synonyms].groups` 后生效） |
| `proximity_boost` | 查词在原文里挨得越近加分越高（`FTS5 NEAR`） | 开 |
| `autocut` | 悬崖截断，自动切掉低相关凑数尾巴 | 开 |
| `mmr` | 多样性重排，防止高度重复片段霸屏 | 开 |
| `per_document_quota` | 单文档配额限制，防止一篇超长记录占满返回窗口 | 开 |
| `adjacent_dedup` | 自动剔除同一文件里行号紧挨着的重叠块 | 开 |
| `neighbour_readback` | 返回命中块时自动拼回上下文邻块，不截断句子 | 开 |
| `identifier_split` | 自动拆 `snake_case` / `camelCase` / `kebab-case` 同时保留原词 | 开 |
| `cjk_long_query_fallback` | 无空格中文长句按稀有度优先做二元切词回退 | 开 |
| `off_topic_signal` | 绝对向量相似度分档（`high` / `medium` / `low`）提示离题 | 开 |
| `off_topic_lexical_grounding` | 向量命中若零字面支撑，强制压低置信度防 AI 幻觉 | 开 |

</details>

<details>
<summary><b>点此展开：34 项内置检索与工程护栏机制全清单</b></summary>

1. **多字段加权 BM25F**（`path`/`title`/`heading`/`body`/`tags` 独立权重，FTS5 延迟 `JOIN` + 有界零依赖并行检索）
2. **中文逐字切分与短语邻接**（彻底修复 SQLite FTS5 搜不到两字中文词的通病）
3. **无空格中文长句稀有度回退**（把长句 BM25 耗时从 2.5 秒压到百毫秒级）
4. **代码标识符拆分**（搜 `bypass` 能命中 `margin_bypass`，搜全称也精准命中）
5. **精确短语与排除语法**（`"精确短语"` + `-排除词` 双臂对称生效）
6. **个人同义词热加载**（`[synonyms]` 零模型扩展个人黑话）
7. **显式词法提示词**（`--lex` / MCP `lex` 独立阻尼子查询）
8. **元数据预过滤下推**（YAML/OKF 条件过滤同时作用于 BM25 与向量臂）
9. **零模型面包屑头**（`[路径]/[标题]/[日期]/[来源]` 自动拼入块头提升上下文）
10. **代码围栏保护切块**（绝不把代码块拦腰砍断，支持可选 Markdown AST 切块）
11. **内容寻址向量去重**（`vhash` 确保未改段落永不重复算向量）
12. **单轮 `vhash` 幂等与连续报错熔断**（从根源防止内部 Bug 死循环空转烧额度）
13. **可选限额护栏**（默认 `embed_limit = 0` 不挡正常建库，支持 `--embed-limit N` / `--no-embed` 按需开启）
14. **184 倍提速改头差分刷新**（只改 frontmatter 时按 `chunk_id` 原地更新，零向量写入）
15. **单文件外科定向重算**（`keen index --collection X --path file.md --force`）
16. **O(1) `auto_sync` 闸门 + 脱钩后台刷新**（每集合两次 stat + 一次非阻塞锁，随后 `setsid` 拉起一个子进程；查询绝不等待，MCP `stdout` 零污染）
17. **双链图谱加权 `backlink_boost`**（解析 `[[双链]]` 与 `sources`，封顶 `+0.05`，零重嵌成本）
18. **业务日期时效衰减**（优先读 frontmatter `date`/`started_at`/`created`，不被批量重洗 `mtime` 欺骗）
19. **单文件向量检索（`sqlite-vec`）**（封装在独立 `vector.rs` 适配器后，支持嵌入/词法重叠与并行 KNN）
20. **MRL 维度截断**（按分库独立配置向量维度）
21. **标量量化**（支持 `int8` 省 4 倍空间与 `f32`）
22. **查询侧指令前缀**（为 Qwen3 等指令型向量模型按需开启）
23. **查询向量本地 LRU 缓存**（键含模型、端点、维度与指令状态，半容量内免写盘节流）
24. **RRF 候选融合**（带头部排名加成的倒数排名融合）
25. **意图感知凸组合打分**（按查询意图动态分配词法与向量权重）
26. **词距邻近加分**（`FTS5 NEAR` 最高 `+0.06`，只加分不误杀）
27. **可选交叉重排器**（共享 HTTP 长连接池精排，单候选且无阈值截断时自动跳过）
28. **重排聪明跳过（`margin_bypass`）**（第一名断层领先时免去网络重排往返）
29. **MMR 多样性重排**（避免同质片段扎堆）
30. **单文档配额上限**（默认每篇最多占 2 个坑位）
31. **邻块去重**（过滤同一文件里首尾相连的重复切片）
32. **AutoCut 悬崖截断**（自动砍掉分数断崖下跌后的噪音结果）
33. **离题雷达与字面锚定**（专门帮 AI Agent 识别「库里根本没这事」防幻觉）
34. **全套自检工具箱**（O(1) 缓存加速 `keen status`、`keen doctor` 含 `keen.log` 日志、路由耗时含 `embed_ms`/`hydrate_ms`、`keen miss`、`keen prune`）

</details>

---

## 真实生产压测成绩

实测环境：**2 核 / 3.8 GiB Linux VPS**，真实双语笔记库 **21,073 篇文档 / 458,872 个块**（6 个独立 SQLite 分库）：

| 实测场景 | 成绩 | 实测条件 |
| :--- | :--- | :--- |
| **单次纯机械查询**（`--mode lexical`） | **17 ms** | 单线程、0 次外部 API、0 费用 |
| **8 并发纯机械压测**（40 次跨库查询） | **355 ms 中位**（17.7 QPS） | 40/40 通过，0 SQLite 锁表 |
| **4 并发 18/18 满血压测**（16 次混合查询） | **556 ms 中位**（4.8 QPS） | 18/18 开关全开，16/16 通过 |
| **仅改文件头增量刷新**（20.9 万块分库） | **~57,000 块/分钟** | `chunk_id` 差分 + 点查（提速 ~184 倍，0 重嵌） |
| **资源占用** | **0 MB 闲置 · 16.1 MB 峰值** | 14 MB 静态 musl 单文件（通吃主流 Linux） |

---

## 三步快速上手

### 1. 安装

macOS 或 Linux 上运行：

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.sh | sh
```

Windows x86‑64 上使用 PowerShell：

```powershell
irm https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.ps1 | iex
```

[发行页](https://github.com/bsbofmusic/keen/releases/latest)提供 Windows x86‑64、macOS x86‑64/ARM64、Linux x86‑64/ARM64 静态包和 SHA‑256 校验文件。如果当前终端还找不到 `keen`，打开一个新终端。也可用 `cargo install --locked --path crates/keen-cli` 从源码编译，需要 Rust 1.90+ 和 C 工具链。

### 2. 初始化并建索引

```bash
keen init --path "$HOME/notes"
```

Bash 和 PowerShell 都可用这条命令。它生成配置并建好离线关键词索引。用相同目录和集合名重跑会沿用配置并增量建索引。需要语义检索时，初始化加 `--base-url`、`--model` 和 `--dims`，待嵌入服务就绪后运行 `keen index`。

Linux 和 macOS 的配置、索引目录分别为 `~/.config/keen`、`~/.local/state/keen`。Windows 使用 `%APPDATA%\keen` 和 `%LOCALAPPDATA%\keen`。`KEEN_CONFIG` 和 `KEEN_INDEX_DIR` 可覆盖默认路径。若手写配置，运行 `keen index` 建索引。

```toml
[provider]
kind = "none" # 零费用纯离线模式；接入语义向量改为 "openai-compatible"

[search]
full_blood = true # 1/true 一键满血；0/false 独立控制全部 18 个小开关

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
```

### 3. 开跑

```bash
keen search --query "记忆库架构" --filter "status == 'stable'"           # init 后即可查询
keen search --query '"记忆生命周期" -草稿' --mode lexical                 # 极速 0 费用纯机械 + 精确短语/排除
keen index --collection notes --path concepts/example.md --force         # 单文件定向重算（不连坐同库）
keen status && keen doctor                                               # 查看 18 项开关真态与健康检查
```

## MCP 接入

`keen mcp` 基于官方 Rust MCP SDK（`rmcp`）暴露 5 个只读工具（`keen_search`、`keen_get`、`keen_metadata`、`keen_status`、`keen_doctor`），可直接接入 Claude Code、Cursor、Windsurf 或 AgentGateway：

```json
{
  "mcpServers": {
    "keen": {
      "command": "keen",
      "args": ["mcp"]
    }
  }
}
```

如果 MCP 宿主没有继承终端的 `PATH`，把 `command` 设为可执行文件的绝对路径。

完整配置参数、中文分词细节与架构不变量详见 **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)**。

## 更新日志

### v0.5.0

- 在 sqlite-vec 内筛选元数据，再对合格片段取最近邻。v0.4.5 的索引可直接使用。
- 支持 Windows 原生目录和无窗口后台刷新。Linux、macOS、Windows 均运行全量测试。
- 通过 cargo-dist 发布五种原生包、安装器及 SHA‑256 校验文件。`keen init` 自动建关键词索引，同一集合可重复执行。

### v0.4.5

- **保留超长行前后的可检索正文。** 窗口分块不再丢失超长行之前的正文。两种分块方式都在索引中用 `[omitted]` 替换长内嵌图片的 base64 载荷，并保留原文件行号。存量索引可继续使用。已入索引的受影响笔记可用 `keen index --collection <name> --path <relative-path> --force` 单文件重建。
- **按原文匹配引号短语。** 词法和向量检索都对照索引中的原文核验引号短语与引号排除项。搜索 `"C++"` 不再命中只写了 `C` 的笔记。若短语全为标点，查询中还需包含可索引词。
- **处理异常模型返回。** 拒绝返回位置重复的嵌入、截短后不可用的向量，以及缺失或非有限的重排分数。搜索仍返回可用结果。坏的缓存向量会在下次成功请求后替换。`keen doctor --smoke-query` 按生效的检索设置绕过缓存实测，若服务出错但仍有命中则报告 `degraded`。
- **修复索引刷新。** 检测同一秒内的等长编辑。目录遍历失败时保留现有索引，根目录的 `releases/` 也按配置保留最新版本。旧索引首次刷新会核对笔记哈希并补写时间戳，内容未变时复用分块和向量。
- **修正工具与过滤行为。** 五个 MCP 工具均拒绝未知参数。自定义多值 frontmatter 字段有值且没有任何一项等于操作数时才满足 `!=`。`keen miss` 指出命中的排除词，`keen get` 限制源文件读取，过滤器报出具体的无效运算符。仅配置重排阈值仍默认启用 margin bypass，`keen init` 对 `all` 保留字忽略大小写。

### v0.4.4

公开仓示例洁净收口、检索主管道拆解与核心库零 stderr 副作用：

- **清理早期私有痕迹**：移除 `SKIP_DIRS` 中遗留的早期私有隐藏目录项，并将注释、单测、`docs/ARCHITECTURE.md` 与 `skills/keen/SKILL.md` 中的早期私有目录/代号示例全部替换为中性通用示例（`#[ignore]` 解析基准支持通过 `KEEN_BENCH_DIRS` 指定目录）。
- **拆解 `Engine::search_inner`**：将 768 行核心检索编排按自然阶段拆为 `prepare_search`、`recall_candidates`、`fuse_and_score`、`maybe_rerank`、`hydrate_and_prune` 与 `finalize_response`，不改变任何排序打分公式、过滤语义、JSON 输出字段或公开 API。
- **`keen-core` 库层零 `eprintln!`**：清理 `scan.rs` 与 `writer.rs` 中直接写 stderr 的逻辑；扫描警告改为结构化字段 `IndexReport::scan_warnings` 向上传递，由 `keen index` 按需写入 `reports[].scan_warnings`（后台刷新写入 `keen.log`），不再污染 stderr 或 MCP stdio。

### v0.4.3

修复发布流水线测试竞态、补齐开箱边界与并发锁卫生：

- **确定性 CI 测试**：根治 `serial_vs_parallel_equivalence_and_worker_budget` 对进程全局 `ACTIVE_SEARCH_WORKERS` 计数器的并发测试竞争；用同步通道与确定性屏障替换 `provider.rs` 与 `cli_binary.rs` 中的硬编码 sleep 窗口。
- **`keen init` 边界加固**：目录名命中保留字 `all` 时自动回退 `notes`，显式 `--name all` 明确报错；临时配置文件改用 `create_new(true)`（`O_CREAT | O_EXCL`）堵住同路径预置软链接 TOCTOU。
- **容器与路径/环境变量对齐**：`Dockerfile` 内置 `/etc/keen/config.toml` 补齐 `[search] full_blood = true`；`keen mcp` 与 CLI 对齐过滤空串 `--config`/`--index-dir`；`expand_home` 兼容裸 `"~"` 并忽略空白 `HOME=""`。
- **并发槽位锁容错**：`search.rs` 中 6 处 `slots[idx].lock()` 统一改为 poison-safe 恢复，防止单线程异常触发连锁 panic。

## 开源协议

[MIT](LICENSE)
