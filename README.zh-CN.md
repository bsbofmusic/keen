<div align="center">

<img src="docs/assets/keen-logo.png" width="92" height="92" alt="keen logo" />

# keen

**给你的本地 Markdown 文件夹装上一把极快的搜索刀。人敲命令行搜，AI Agent 靠 MCP 搜。**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-3fb950?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20就绪-a371f7?style=flat-square)](#3-接入-ai-agentmcp)

[English](README.md) · **简体中文** · [更新日志](CHANGELOG.md) · [架构与完整参考](docs/ARCHITECTURE.md)

</div>

传统的本地搜索（`grep`、`ripgrep`）只认死字眼，稍微忘了当初怎么写的，就什么也搜不出来。而市面上的重型 RAG 或记忆平台虽然懂语义，却动辄要求你装 Docker、养 PostgreSQL，或者挂着后台常驻进程吃掉几个 GB 内存。

**`keen` 站在最克制的中间点：** 把你手头现成的 Markdown 文件夹（Obsidian 笔记库、项目文档、导出的聊天与会话归档）直接变成秒开可搜的本地索引。

- **笔记永远属于你：** 对 `.md` 文件夹 100% 只读。索引只是放在本地 SQLite 里的派生缓存，删掉随时重建，绝不把数据锁进黑盒数据库。
- **单文件、零常驻：** 只有一个约 17 MB 的原生可执行文件，覆盖 Linux、macOS 和 Windows。用完即退，平时 **0 MB 内存常驻**。
- **不花钱离线也能用，接模型立刻满血：** 不填 API Key 就能免费跑离线关键词、短语与 YAML 属性检索；填上任意 OpenAI 兼容的 Embedding / Rerank 接口（云端或本地 Ollama/vLLM），立刻解锁语义理解与精准重排。
- **为 AI Agent 而生，绝不抢主模型的活：** 不在搜索引擎里硬塞几 GB 的本地小 LLM 替你瞎思考。思考和扩词交给上游强模型，`keen` 专注把召回精度、速度和防幻觉护栏做到极致，每个命令都吐干净 JSON。

---

## 快速上手（3 步跑通）

### 1. 安装

macOS / Linux：

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.sh | sh
```

Windows（x86-64 PowerShell）：

```powershell
irm https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.ps1 | iex
```

Linux（`x86_64` / `aarch64` 静态 musl）、macOS（Intel / Apple Silicon）与 Windows 五端原生包及 SHA-256 校验文件均在 [最新 Release 页面](https://github.com/bsbofmusic/keen/releases/latest)。如果当前终端还没识别 `~/.local/bin`，重开一个终端即可。也支持源码编译：`cargo install --locked --path crates/keen-cli`（需 Rust 1.90+ 与 C 工具链）。

### 2. 指一个目录，立刻开搜

```bash
keen init --path "$HOME/notes"
keen search --query "现金流" --limit 3
```

`keen init` 会自动写好配置并建完离线关键词索引（对同一目录重复执行也是安全、增量的）。所有命令直接输出干净 JSON，脚本和 Agent 拿来即用：

```json
{
  "hits": [
    {
      "collection": "notes",
      "path": "concepts/现金流.md",
      "heading": "现金流 > 经营现金流",
      "line_start": 12,
      "line_end": 28,
      "score": 0.9118,
      "snippet": "..."
    }
  ]
}
```

### 3. 接入 AI Agent（MCP）

`keen mcp` 基于官方 Rust MCP SDK（`rmcp`）运行，纯 `stdio` 零杂音。复制到 Claude Code、Cursor、Codex 或任意 MCP 宿主即可：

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

*（如果 MCP 宿主没有继承终端 `PATH`，把 `command` 写成 `keen` 可执行文件的绝对路径。）*

内置 5 个纯只读工具，互相配合覆盖“找得到、读得准、查得清”：

| MCP 工具 | Agent 拿它干什么 |
| :--- | :--- |
| `keen_search` | 跨集合混合或词法搜索，返回排序后的片段、路径和行号，并可在不阻塞当前回答的情况下触发后台静默增量刷新。 |
| `keen_get` | 按切片 ID 取回正文，或按精确行号窗口（`from_line` / `max_lines`）直读当前磁盘上的 Markdown 原文（文件若已改动会标 `stale: true`）。 |
| `keen_metadata` | 探查集合里实际有哪些 YAML 文件头字段和取值分布，让 Agent 写过滤条件时不用瞎猜。 |
| `keen_status` | 快速查看每个集合的文档数、切片数、向量覆盖率与配置指纹。 |
| `keen_doctor` | 一键体检：核验凭证可读性、模型接口连通性与各集合索引健康度。 |

---

## 两种开法，丰俭由人

随时可在 `config.toml` 里切换，也可以在单次搜索时用 `--mode` 指定：

| | 免费离线模式（`--mode lexical`） | 满血混合模式（`full_blood = true`） |
| :--- | :--- | :--- |
| **花费与门槛** | **0 元**，无需 API Key，纯断网可用 | 接任意 OpenAI 兼容的 Embedding / Rerank 接口（云端或本地 Ollama/vLLM） |
| **实际体感** | 像带脑子的 `ripgrep`：支持 `"精确短语"`、`-排除词`、YAML 属性过滤、`[[双向链接]]` 加权、业务日期衰减 | 忘了原词也能按意思捞出核心笔记，自动精排去重，并在偏题时提醒 Agent 别瞎编 |
| **实盘速度（2.1 万篇 / 45.8 万切片）** | 单次 **17 ms** · 8 并发 **355 ms p50** · 峰值内存 **16.1 MB** | 4 并发满血 **556 ms p50** · 闲置 **0 MB** 内存 |

---

## 完整配置模板（离线一键升满血）

默认路径：Linux / macOS 位于 `~/.config/keen/config.toml` 与 `~/.local/state/keen`；Windows 位于 `%APPDATA%\keen` 与 `%LOCALAPPDATA%\keen`。可用 `KEEN_CONFIG` 和 `KEEN_INDEX_DIR` 覆盖。

下面是一份可直接复制修改的完整 `config.toml`。纯离线保持 `kind = "none"`；要开语义搜索和重排，填上 `[provider]` 和 `[reranker]` 即可：

```toml
[provider]
# 纯离线填 "none"；开语义检索填 "openai-compatible"
kind = "openai-compatible"
base_url = "https://api.openai.com/v1"     # 本地 Ollama 填 http://127.0.0.1:11434/v1
model = "text-embedding-3-large"           # 或 bge-m3 / Qwen3-Embedding 等
native_dims = 3072                         # 需与所选模型输出维度一致
api_key_file = "~/.config/keen/api.key"    # 本地无鉴权服务（如 Ollama）可省略

[reranker]
enabled = false                            # 设为 true 即可接入任意兼容 /rerank 接口
base_url = "https://api.siliconflow.cn/v1"
model = "Qwen/Qwen3-Reranker-4B"
endpoint_path = "/rerank"                  # 阿里云百炼 DashScope 填 "/reranks"
api_key_file = "~/.config/keen/api.key"

[search]
full_blood = true   # true = 一键开启全部已接线能力；false = 单独微调 18 项开关
limit = 10
context_chunks = 0  # 设为 1 或 2 可自动带出命中段落的上下文切片
auto_sync = true    # 检索后按需触发无窗口后台增量刷新，永不阻塞本次搜索

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
quantization = "int8"                      # "int8"（省 4 倍体积，默认）或 "f32"
```

从离线切到 `openai-compatible` 后，跑一次 `keen index` 即可补齐向量（未改动段落会自动复用已有向量，绝不重复花钱）。

<details>
<summary>展开查看 <code>full_blood = true</code> 自动开启的核心能力（及 18 项开关文档入口）</summary>

开启 `full_blood = true`（默认）后，`keen` 会自动拉满所有已接线的检索机制（绝不伪造未配置的外部凭证）：BM25F 字段加权、CJK 与代码标识符分词、原文引号短语与排除符、`sqlite-vec` 原生元数据前筛、`[[双向链接]]` 加权、业务日期衰减、RRF 融合、MMR 多样性去重、单文档配额、邻接切片合并、AutoCut 悬崖截断、偏题防幻觉信号、查询缓存、零依赖多核并发搜索与后台无窗口静默刷新。

将 `full_blood` 设为 `false` 即可独立控制全部 18 项开关。各厂商端点示例（OpenAI、DashScope、SiliconFlow、Ollama）与底层架构不变量详见 **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)**。

</details>

---

## 全部命令速查

所有 CLI 命令标准输出均为 JSON，错误以 `{"ok":false,"error":"..."}` 输出到 `stderr`（退出码：`0` 正常、`1` 运行错误、`2` 参数错误）：

| 命令 | 干什么用 |
| :--- | :--- |
| `keen init --path <目录>` | 为 Markdown 目录生成配置并建好首次关键词索引（支持幂等重跑）。 |
| `keen search --query <词>` | 检索集合（支持 `--mode`、`--filter`、`--lex`、`--collections`、`--context-chunks`、`--explain`）。 |
| `keen get` | 按路径和行号窗口精读原文（`--collection <c> --path <p> --from-line 1 --max-lines 80`）或按切片 ID 取正文。 |
| `keen index` | 全量或增量刷新索引（`--collection all`，或单文件精准重刷 `--path <文件> --force`）。 |
| `keen miss` | 诊断某篇笔记为什么没出现在搜索结果里（被过滤、被排除词挡掉、未入索引或分数不足）。 |
| `keen status` | 查看各集合文档数、切片数、向量数与配置指纹。 |
| `keen doctor` | 全面体检配置、凭证、接口连通性与索引健康度（支持 `--smoke-query` 端到端实测）。 |
| `keen prune` | 列出（加 `--apply` 删除）已移除集合留下的孤儿 SQLite 索引文件。 |
| `keen mcp` | 启动纯只读 `stdio` MCP 服务。 |

日常高频示例：

```bash
# 按 YAML 文件头元数据筛选（已下推至 sqlite-vec 原生前筛）
keen search --query "架构" --filter "status == 'stable' && has:tags"

# 原文精确短语与排除词（对照原文校验，搜 "C++" 绝不误中普通 C）
keen search --query '"C++" -草稿' --mode lexical

# 附带额外词法提示（同义词或跨语种翻译）一起召回
keen search --query "cashflow" --lex "现金流" --lex "营运资金"

# 按行号精准直读命中笔记的第 1 到 80 行
keen get --collection notes --path concepts/现金流.md --from-line 1 --max-lines 80

# 排查为什么某篇笔记搜不到
keen miss --collection notes --path concepts/现金流.md --query "毛利率"

# 带端到端实测的一键体检
keen doctor --smoke-query "现金流"
```

---

## 为什么这么轻、几乎零维护税

`keen` 遵循**「公版造底盘，薄胶水做检索大脑」**的原则，所有底层脏活都交给 Rust 生态头部稳定公版：

| 底层模块 | 选用公版 | 干什么用 |
| :--- | :--- | :--- |
| 命令行与扫盘 | `clap` · `ignore` | 参数校验与兼容 `.gitignore` 的高速并发扫盘 |
| YAML 与 Markdown | `serde-saphyr` · `pulldown-cmark` · `text-splitter` | 安全解析文件头、代码围栏防误判、可选结构切块 |
| 存储、全文与向量 | `rusqlite` · SQLite FTS5 · `sqlite-vec` | 单文件 ACID 索引、原生前筛 KNN、闲置 0 MB 内存 |
| MCP 与网络 | `rmcp` · `ureq` · `rustls` | 官方 MCP `stdio` 服务与轻量同步 HTTP/TLS 客户端 |

仓库已配每周 Dependabot 自动巡检上游稳定版。

### 待公版优化上线与退役清单

当前残留的自研胶水与构建垫片均已挂单追踪上游，公版稳定后按清单逐项退役，持续做减法：

1. **退役 musl 静态编译垫片（`scripts/musl-compat.h`）**：追踪 [`asg017/sqlite-vec#314`](https://github.com/asg017/sqlite-vec/issues/314)。待上游修复内嵌 SQLite 在 musl 下缺失 BSD `u_int*_t` 宏的问题后，直接删除垫片与构建期 force-include。
2. **切换上游高精度余弦距离与归一化**：追踪已提交的 [`asg017/sqlite-vec#376`](https://github.com/asg017/sqlite-vec/pull/376)。待上游合入并发布稳定版后直接升级依赖，原生获得 `f64` 累加精度。
3. **突破百万级向量线性扫描上限（启用 `rescore` / `DiskANN`）**：追踪 [`asg017/sqlite-vec` `v0.1.10+` 正式版](https://github.com/asg017/sqlite-vec/releases)（关注 [#308](https://github.com/asg017/sqlite-vec/issues/308) 等 alpha 缺陷收口）。转正后通过 `vector.rs` 适配器平滑启用原生粗排精排或 `DiskANN`，零常驻进程破百万向量。
4. **退役自研默认滑窗分块器（`chunk.rs`）**：追踪 [`benbrandt/text-splitter#1434`](https://github.com/benbrandt/text-splitter/issues/1434)。待上游补齐行号/偏移友好映射与更轻量的 CJK 特性裁剪后，评估收敛至公版分块并退役自研滑窗逻辑。
5. **保留自研 CJK 混合分词器（`tokenize.rs`）**：追踪 [`lindera/lindera-sqlite#91`](https://github.com/lindera/lindera-sqlite/issues/91)。`lindera-sqlite 7.4.2`（`default-features = false`、rusqlite `0.44`）在 `x86_64-unknown-linux-musl` 上支持进程内静态注册 FTS5 分词器，集成路径本身可用。以 17.1 MB 为基线，Jieba 版整文件 69.64 MB（+52,540,288 B），三词典版 +185.7 MB。可内嵌多本词典，但每份配置只选一个主词典，单配置无法同时覆盖中、日、韩。韩文主词典配置下，中文长查询在新进程中位约 106 ms、峰值 RSS 中位 55,516 KiB。旧 `unicode61` 索引上的 CJK 探针无命中，切换分词器必须重建索引，而 `profile_hash`/`format_rev` 都不覆盖分词器。故保留轻量分词器，待上游给出更轻或共享词典的方案后再评估。
6. **解除 `cargo-dist` 版本锁定（`dist-workspace.toml`）**：待 `cargo-dist 0.34.1+` 修复生成非法 `$/.github` reusable workflow 路径的 bug 后，解除 `0.33.0` 临时锁定。

---

## 更新日志

完整版本演进记录（`v0.1.0` 至 `v0.5.1`）见 **[CHANGELOG.md](CHANGELOG.md)**。

### v0.5.1

- **宽窗口结果带真实来源**：宽窗口检索在剪枝过程中始终保留每个候选的 collection、path 与行范围，防止候选列表尾部丢来源或被误合并。只有最终返回项才需要摘要与请求的上下文。六个索引快照共 42 次探针，没有任何命中缺少来源。无需重建索引，评分公式未变，受影响的结果可能不同。
- **升级 `rusqlite 0.44`**：内嵌 SQLite `3.55.0`。仅依赖对照的静态 musl 包由 17,098,896 B 增至 17,156,368 B（+57,472 B，+0.34%）。存量索引继续可用。

### v0.5.0

- **向量检索原生前筛**：元数据筛选直接下推到 `sqlite-vec` 内部执行，根治窄过滤掉召回问题；`v0.4.5` 存量索引零重建直接可用。
- **Windows / macOS / Linux 三端齐平**：补齐 Windows 原生目录、无窗口后台刷新与三端原生 CI 全量测试。
- **一行脚本原生安装**：统一 `cargo-dist` 发布五端原生包、Shell / PowerShell 安装器及 SHA-256 校验；`keen init` 自动完成首次关键词建索引并支持幂等重跑。

<details>
<summary>历史版本（v0.4.0 – v0.4.5）</summary>

- **v0.4.5**：保留超长 base64 图片行前后的正文；引号短语与排除项按原文核验（搜 `"C++"` 不再误中普通 `C`）；加固模型异常返回处理与单文件增量刷新。
- **v0.4.4**：公开仓示例洁净收口、拆解检索主管道、`keen-core` 零 stderr 输出。
- **v0.4.3**：根治并发测试竞态、加固 `keen init` 边界、全量并发槽位锁防毒化恢复。
- **v0.4.2**：新增 `keen init` 开箱子命令与去宿主化默认配置。
- **v0.4.1**：后台刷新后置至检索完成之后、子进程降权 `nice +10`、补齐输入边界硬上限。
- **v0.1.0 – v0.4.0**：完整版本演进详见 [CHANGELOG.md](CHANGELOG.md)。

</details>

## 开源协议

[MIT](LICENSE)
