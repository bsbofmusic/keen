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
| `keen_search` | 跨集合混合或词法搜索，返回排序后的片段、路径和行号，并可在不阻塞当前回答的情况下触发后台静默增量刷新。传 `view="files"` 可只按文件和集合去重返回一份轻量列表。 |
| `keen_get` | 按 ID 或路径取索引切片，也可用 `from_line` / `max_lines` 直读原文。文件有改动会标 `stale: true`。`max_bytes` 限制工具结果的紧凑 JSON 字节数，不含 MCP 协议外层。 |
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
description = "个人知识库"                  # 可选：每个命中集合的一句话说明（纯展示，不参与索引）
dir_descriptions = { policy = "当前有效决策" }  # 可选：按目录的一句话说明（纯展示，不参与索引）
```

从离线切到 `openai-compatible` 后，跑一次 `keen index` 即可补齐向量。未改动的段落会复用兼容的已有向量。

集合和目录说明会在搜索结果的 `contexts` 中分组显示。若 `policy` 和 `policy/archive` 都有说明，命中 `policy/archive/a.md` 时优先显示更具体的目录说明。修改说明不会改变索引或排序。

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
| `keen search --query <词>` | 检索集合（支持 `--mode`、`--filter`、`--lex`、`--collections`、`--context-chunks`、`--explain`，`--files` 只按文件去重返回列表）。 |
| `keen get` | 按 ID 或路径取索引切片，也可指定行号直读原文。`--max-bytes N` 限制成功输出的 UTF-8 字节数，包含末尾换行。 |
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

# 只按文件去重返回一份列表（不返回片段，也不带上下文切片）
keen search --query "架构" --files

# 原文精确短语与排除词（对照原文校验，搜 "C++" 绝不误中普通 C）
keen search --query '"C++" -草稿' --mode lexical

# 附带额外词法提示（同义词或跨语种翻译）一起召回
keen search --query "cashflow" --lex "现金流" --lex "营运资金"

# 按行号精准直读命中笔记的第 1 到 80 行
keen get --collection notes --path concepts/现金流.md --from-line 1 --max-lines 80

# 按真实 UTF-8 字节封顶；被截断时返回续读游标
keen get --collection notes --path concepts/现金流.md --from-line 1 --max-bytes 8192

# 排查为什么某篇笔记搜不到
keen miss --collection notes --path concepts/现金流.md --query "毛利率"

# 带端到端实测的一键体检
keen doctor --smoke-query "现金流"
```

使用 `--files` 时，结果中的 `hits` 换成 `files`。每项保留集合、路径、切片 ID、行号和分数。`--limit` 按文件计数，不同集合里的同名文件分别保留。单独查 `E0425` 或带引号的短语时，keen 可以跳过向量检索和重排。需要混合检索时显式传 `--mode hybrid`。

如果 `get` 返回 `truncated: true`，把 `next_line` 传给 `--from-line` 续读。按 ID 读取时，从 `next_id` 开始传入剩余 ID。索引切片可能重叠，连续读原文建议从 `--from-line 1` 开始。若第一行或第一块就超出预算，按返回的 `next_chunk_bytes` 提高上限。连游标也放不下时，命令会报错。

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

### 上游跟进与演进路线

跟进以下上游变化。采用前，先验证存量索引兼容性和各平台发行包。

1. **退役 musl 静态编译垫片（`scripts/musl-compat.h`）**：追踪 [`asg017/sqlite-vec#314`](https://github.com/asg017/sqlite-vec/issues/314)。待上游修复内嵌 SQLite 在 musl 下缺失 BSD `u_int*_t` 宏的问题后，直接删除垫片与构建期 force-include。
2. **切换上游高精度余弦距离与归一化**：追踪已提交的 [`asg017/sqlite-vec#376`](https://github.com/asg017/sqlite-vec/pull/376)。待上游合入并发布稳定版后直接升级依赖，原生获得 `f64` 累加精度。
3. **评估更快的向量检索。** 跟进 [`sqlite-vec` 稳定版](https://github.com/asg017/sqlite-vec/releases)。以现有精确扫描为基线，对比召回率、延迟、[过滤正确性](https://github.com/asg017/sqlite-vec/issues/308)和迁移成本，再决定是否采用 `rescore` 或 `DiskANN`。
4. **退役自研默认滑窗分块器（`chunk.rs`）**：追踪 [`benbrandt/text-splitter#1434`](https://github.com/benbrandt/text-splitter/issues/1434)。待上游补齐行号/偏移友好映射与更轻量的 CJK 特性裁剪后，评估收敛至公版分块并退役自研滑窗逻辑。
5. **保留轻量 CJK 分词器。** 在[静态 musl 实测](https://github.com/lindera/lindera-sqlite/issues/91)中，内嵌 Jieba 使二进制从 17.1 MB 增至 69.6 MB，切换分词器还要重建全文索引。等更轻的方案能用一份配置同时覆盖中、日、韩，再评估替换。

---

## 更新日志

完整版本演进记录（`v0.1.0` 至 `v0.6.0`）见 **[CHANGELOG.md](CHANGELOG.md)**。

### v0.6.0

- **原地升级。** 沿用默认 `window` 分块的 v0.5.1 索引无需重建或重嵌。下次 `keen index` 会在本地纯 CPU 上一次性回填双链并刷新受影响的分词索引行，不改向量。
- **先选文件，再读原文。** 用 `search --files` 选来源，再用 `get --max-bytes` 控制返回量。MCP 也支持这两个选项。
- **来源更准确。** 跨集合的相同切片各自计分，重叠窗口能取回正确的前后文。双链回填后，代码示例里的链接不再给文档加分。
- **减少模型请求。** 精确查询可直接走词法检索。同次请求中，相同正文只重排一次。只搜索 `embed = false` 的集合时，跳过查询嵌入。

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
