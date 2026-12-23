<div align="center">

<img src="docs/assets/keen-logo.png" width="92" height="92" alt="keen logo" />

# keen

**一个可执行文件，无需守护进程。给 Markdown 知识库与 AI Agent 用的混合检索引擎。**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20就绪-a371f7?style=flat-square)](#3-接入-ai-agentmcp)

[English](README.md) · **简体中文** · [更新日志](CHANGELOG.md) · [架构与完整参考](docs/ARCHITECTURE.md)

</div>

把 `keen` 指向任意 `.md` 文件夹（Obsidian 笔记库、项目文档、导出聊天记录），命令行直接搜，AI Agent 通过 MCP 直接搜。

- **只读笔记。** 每个集合一份 SQLite 索引，随时可重建。[v0.6.0 的 Linux x86-64 静态程序](https://github.com/bsbofmusic/keen/releases/tag/v0.6.0)解压后实测约 17 MB。
- **默认离线。** 不用密钥就能搜关键词、短语和 YAML 元数据。接入兼容 OpenAI 的嵌入接口即可混合检索，还可选配兼容 Cohere 的重排接口。延迟和内存占用见[实测记录](docs/ARCHITECTURE.md#measured-numbers)。
- **方便 Agent 调用。** 命令行输出 JSON，MCP 通过官方 Rust SDK（`rmcp`）走 `stdio`。

**从 v0.6.0 升到 v0.6.1**，保持原嵌入配置和默认 `window` 分块即可。下次 `keen index` 会跳过未改动的文档，原有向量全部复用。详见[更新日志](CHANGELOG.md#v061-2026-12-23)。

## 设计信条

`keen` 这门小钢炮，靠五条规矩保持轻巧。

1. **极简极薄。** Linux、macOS 和 Windows 各用一个可执行文件，无需 Docker、守护进程或内置大模型。
2. **公版造底盘。** 存储、解析、向量计算、HTTP/TLS 和 MCP 协议交给上游库。
3. **用好 SQLite。** 把 FTS5 加权 BM25、KNN 前筛和轻量排序串起来，再按 Agent 的字节预算返回原文。
4. **先做减法。** 上游补齐能力，就删掉本地补丁和重复实现。
5. **保护存量向量。** 升级沿用兼容索引。换嵌入配置、换分块方式，由用户决定。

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

Linux（`x86_64` / `aarch64` 静态 musl）、macOS（Intel / Apple Silicon）与 Windows 五端原生包及 SHA-256 校验文件均在 [最新 Release 页面](https://github.com/bsbofmusic/keen/releases/latest)。源码编译：`cargo install --locked --path crates/keen-cli`（需 Rust 1.90+ 与 C 工具链）。

### 2. 建索引并开搜

```bash
keen init --path "$HOME/notes"
keen search --query "现金流" --limit 3
```

`keen init` 创建 `config.toml` 和离线关键词索引，对同一集合重复执行时只做增量更新。下面节选一篇示例笔记的检索结果。

```json
{
  "hits": [
    {
      "collection": "notes",
      "chunk_id": "ck_3212ddb12a080863e39f89ca",
      "path": "cashflow.md",
      "heading": "Cashflow",
      "line_start": 1,
      "line_end": 3,
      "snippet": "Cashflow Operating cashflow. 现金流。"
    }
  ]
}
```

### 3. 接入 AI Agent（MCP）

把 `keen mcp` 加入 Cursor、Codex 等支持 `stdio` 的 MCP 宿主。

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

*（若 MCP 宿主未继承终端 `PATH`，将 `command` 写成 `keen` 的绝对路径。）*

| MCP 工具 | 用途 |
| :--- | :--- |
| `keen_search` | 跨集合检索，返回片段、路径与行号。结果就绪后按需触发后台刷新。传 `view="files"` 每个文件只返回一条。 |
| `keen_get` | 按 ID/路径取切片或直读磁盘行范围（`from_line` / `max_lines`，文件变更标 `stale: true`）。`max_bytes` 限制紧凑 JSON 负载字节数（不含 MCP 外层）。 |
| `keen_metadata` | 探查集合中实际的 YAML 文件头字段与取值分布，避免 Agent 盲猜过滤条件。 |
| `keen_status` | 查看生效开关、各集合的文档数、切片数、向量数与嵌入配置指纹。 |
| `keen_doctor` | 检查密钥文件、模型配置、索引健康和近期诊断。实际发起查询用命令行 `keen doctor --smoke-query <词>`。 |

## 配置

Linux 和 macOS 默认使用 `~/.config/keen/config.toml` 与 `~/.local/state/keen`，Windows 使用 `%APPDATA%\keen\config.toml` 与 `%LOCALAPPDATA%\keen`。可用 `KEEN_CONFIG` 和 `KEEN_INDEX_DIR` 覆盖。

离线使用时，保持 `[provider]` 下的 `kind = "none"`，省略 `[reranker]`。混合检索可参考下面的配置。只需要嵌入时，省略 `[reranker]` 即可。Unix 上请将密钥文件权限设为 `0600`。

```toml
[provider]
kind = "openai-compatible"
base_url = "https://api.openai.com/v1"     # 本地 Ollama：http://127.0.0.1:11434/v1
model = "text-embedding-3-large"           # 或 bge-m3 / Qwen3-Embedding
native_dims = 3072                         # 须与所选模型维度一致
api_key_file = "~/.config/keen/openai.key" # 本地无鉴权服务可省略

[reranker]
enabled = true
base_url = "https://api.siliconflow.cn/v1"
model = "Qwen/Qwen3-Reranker-4B"
endpoint_path = "/rerank"                  # 阿里云百炼 DashScope 填 "/reranks"
api_key_file = "~/.config/keen/siliconflow.key"
# instruct = ""                            # 关闭 Qwen3 自动附带的检索指令

[search]
full_blood = true   # 启用可用机制，例外见下表
limit = 10
context_chunks = 1  # 前后各带 0 至 3 个相邻切片
auto_sync = true    # 检索后按需触发无窗口后台增量刷新，不阻塞本次查询

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
embed = true
quantization = "int8"                      # 默认每维 1 字节，"f32" 每维 4 字节
description = "个人知识库"                  # 可选：集合一句话说明（纯展示，不参与索引）
dir_descriptions = { policy = "当前有效决策" }  # 可选：按目录一句话说明（纯展示）
```

离线初始化会写入 `embed = false`。切到混合检索时，配置嵌入服务，把目标集合改为 `embed = true`。旧索引的嵌入配置指纹不同，请将 `KEEN_INDEX_DIR` 指向新目录，建库和检索都用这个目录。这个设置影响所有集合。`keen index` 只建默认集合，建全部集合用 `keen index --collection all`。

指纹兼容时，增量索引自动复用未变动的向量。集合与目录说明只在 `contexts` 中展示，具体子目录优先。

**重排指令。** 省略 `[reranker]` 下的 `instruct` 时，只有模型名含 `qwen3`（忽略大小写）才自动带检索指令。任意模型都可填自定义指令。设 `instruct = ""` 就不发送该字段，适用于不接受此参数的接口。

<details>
<summary>展开查看 <code>full_blood</code> 如何决定 <code>keen status</code> 的 18 个开关状态</summary>

`[search].full_blood` 默认 `true`。只要配了重排地址和模型，即使 `enabled = false`，也可能启用重排。单次关闭用 `--rerank off`，长期按各项配置执行用 `full_blood = false`。`--mode lexical` 跳过嵌入和重排。

| 状态名 | `full_blood = true` 时的行为 |
| :--- | :--- |
| `vectors`、`rerank`、`margin_bypass`、`off_topic_signal`、`synonyms` | 分别需要已配置的嵌入服务、重排服务或同义词组。 |
| `identifier_split`、`cjk_long_query_fallback`、`query_operators`、`proximity_boost`、`backlink_boost` | 启用词法处理与排序加权。 |
| `autocut`、`per_document_quota`、`mmr`、`adjacent_dedup`、`neighbour_readback` | 启用结果筛选和相邻上下文。`max_per_path = 0` 取消单篇配额。 |
| `auto_sync`、`query_cache`、`off_topic_lexical_grounding` | 保留 `[search]` 中 `auto_sync`、`query_cache_enabled`、`off_topic_lexical_grounding` 显式设置的 `false`。 |

`[search].parallel` 默认 `true`，独立于这 18 个状态。对应的配置键见[开关参考](docs/ARCHITECTURE.md#two-layers-of-switches)。

</details>

## 命令速查

退出码 `0` 表示成功，`1` 表示运行错误，`2` 表示参数解析错误。JSON 错误信息看 `stderr`，`doctor` 和部分失败的索引报告看 `stdout`。

| 命令 | 用途 |
| :--- | :--- |
| `keen init --path <目录>` | 生成配置并建好首次离线关键词索引（幂等）。 |
| `keen search --query <词>` | 检索集合（`--mode`、`--filter`、`--lex`、`--collections`、`--context-chunks`、`--explain`、`--files`）。 |
| `keen get` | 按 ID/路径取切片或按行直读原文（`--from-line`、`--max-lines`、`--max-bytes`）。 |
| `keen index` | 建立或刷新索引（`--collection all`，单文件重建用 `--collection notes --path <文件> --force`）。 |
| `keen miss` | 解释某篇笔记为何未命中（被过滤、被排除、未入索引或分数低于截断线）。 |
| `keen status` | 查看各集合文档数、切片数、向量数与配置指纹。 |
| `keen doctor` | 检查配置、凭证、索引和日志。加 `--smoke-query <词>` 实测查询。 |
| `keen prune` | 列出（加 `--apply` 清理）已删除集合遗留的孤儿 SQLite 文件。 |
| `keen mcp` | 启动纯只读 `stdio` MCP 服务。 |

```bash
# YAML 文件头过滤（直接下推至 sqlite-vec KNN 原生前筛）
keen search --query "架构" --filter "status == 'stable' && has:tags"

# 轻量按文件视图（每文件只返一条，跳过片段与邻接块）
keen search --query "架构" --files

# 原文精确短语与排除（对照原文校验，搜 "C++" 绝不误中普通 C）
keen search --query '"C++" -草稿' --mode lexical

# 附带额外词法提示（同义词或跨语种词）
keen search --query "cashflow" --lex "现金流" --lex "营运资金"

# 严格 UTF-8 字节封顶读取，超限时带续读游标
keen get --collection notes --path cashflow.md --from-line 1 --max-bytes 8192

# 排查漏召原因，或做一次端到端实测体检
keen miss --collection notes --path cashflow.md --query "毛利率"
keen doctor --smoke-query "现金流"
```

返回内容被截断时，用 `--from-line <next_line>` 或从 `next_id` 开始的剩余 ID 续读。单行已超预算时，把 `--max-bytes` 调到 `next_chunk_bytes`，或改用 `keen get --ids <chunk_id>`。`keen doctor` 最多读取最近 1 MiB 日志。若 `counts_24h_truncated` 为真，24 小时统计只是下限。

## 一次查询怎样得到结果

| 环节 | 检索规则 |
| :--- | :--- |
| 精确查找 | 省略模式时，`E0425`、`/mcp/keen` 和引号短语可跳过嵌入与重排。显式传 `--mode hybrid` 可绕过快路径。词法检索会对照原文核验裸写的 `a/b/c` 和 `C++`。裸写 `C++` 仍可召回向量结果，两路都要字面匹配时请加引号。 |
| 词法与排除 | SQLite FTS5 加权 BM25 排序。引号查询每轮只排一次，按顺序逐条核验。词法、向量和邻近检索统一检查路径、标题、章节、正文和标签五个原始字段，`-path`、`-status`、`-source` 不会因系统生成的字段名误删结果。 |
| 中日韩文本 | `Keen语义搜索` 未命中时可按 `Keen 语义搜索` 重试。无空格长句从首尾共取最多 32 个不同的二元组，先试少见的组合。 |
| 元数据过滤 | 纯文档条件下，向量检索每篇只检查一次元数据，按命中路径展开切片再做 KNN。涉及 `heading`、`text` 或下推排除条件时仍逐块检查。 |
| 相关性验证 | 默认开启词面校验。词法零命中时，余弦相似度太低就停止，否则最多取 16 条向量候选交给重排验证。跨语种、换说法也有机会命中，未验证通过的结果会被拦下。`keen miss` 可区分原因。 |
| 重排 | 预算允许时优先保留每个集合的第一名。从 SQLite 取标题、章节和正文，拼好后相同的输入只打一次分。只有第一名有直接词法证据，`margin_bypass` 才能按分差跳过重排。`--rerank on` 可绕过这项规则。 |
| 排序 | RRF 合并候选，按初始位置和词法证据调整重排权重。重排分极低时取消加分，业务日期加分放在重排后。重排成功后只返回已评分候选。 |
| 多样性 | 启用 MMR 时先按 `text_hash` 去掉完全相同的正文。按 `seq` 判断相邻切片，应用单篇配额后，MMR 用字符三元组的 Jaccard 相似度比较正文。AutoCut 在分数陡降处截尾。`--files` 保留正文相同的不同文件。 |

## 公版底盘与未来科技树

所有基础层由上游稳定 crate 承载，每周通过 Dependabot 自动跟踪：

| 底层模块 | 公版 Crate | 职责 |
| :--- | :--- | :--- |
| 命令行与扫盘 | `clap` · `ignore` | 参数校验与兼容 `.gitignore` 的并发扫盘 |
| YAML 与 Markdown | `serde-saphyr 3.1` · `pulldown-cmark` · `text-splitter` | 文件头解析、识别代码围栏、可选结构分块 |
| 存储、全文与向量 | `rusqlite 0.44` · SQLite FTS5 · `sqlite-vec 0.1.9` | 每个集合一份索引、加权 BM25 与 KNN 前筛 |
| MCP 与网络 | `rmcp 3.17` · `tokio 1.55` · `ureq` · `rustls` | 官方 MCP `stdio` 服务与同步 HTTP/TLS |

### 1. 跟踪上游与本地代码退役条件

`sqlite-vec` 锁定 `=0.1.9`。`0.1.10-alpha.4` 的合并源码包缺少编译时引用的 C 源文件（[#387](https://github.com/asg017/sqlite-vec/issues/387)）。升级前先用稳定版验证存量索引和五个发行目标。

| 跟踪项 | 何时采用或退役本地代码 |
| :--- | :--- |
| 精确向量扫描 | 实测 x86 AVX2 int8 [#379](https://github.com/asg017/sqlite-vec/pull/379)、ARM NEON int8 [#377](https://github.com/asg017/sqlite-vec/pull/377)、跳过筛空的块 [#330](https://github.com/asg017/sqlite-vec/pull/330)、堆选优 [#378](https://github.com/asg017/sqlite-vec/pull/378) 和运行时 CPU 分派 [#307](https://github.com/asg017/sqlite-vec/pull/307)。核验 float32 余弦与归一化的 f64 累加精度 [#376](https://github.com/asg017/sqlite-vec/pull/376)。 |
| 近似检索 | 沿用精确 KNN。等 DiskANN [#348](https://github.com/asg017/sqlite-vec/pull/348) 和 IVF [#350](https://github.com/asg017/sqlite-vec/pull/350) 修复忽略 `rowid IN` 的问题，且距离约束通过验证 [#308](https://github.com/asg017/sqlite-vec/issues/308) / [#316](https://github.com/asg017/sqlite-vec/pull/316)，再比较召回、延迟与迁移成本。 |
| Linux musl | 两个 musl 目标都能脱离 BSD 类型别名编译后，删掉 `scripts/musl-compat.h` 和强制引入参数（[#314](https://github.com/asg017/sqlite-vec/issues/314)）。 |
| Markdown 与中日韩分词 | [text-splitter#1434](https://github.com/benbrandt/text-splitter/issues/1434) 跟踪内联 `data:image` 的 base64 折叠与偏移保持。默认继续用 `window`。词典分词的收益能抵消体积和 FTS 重建成本时再评估。 |
| 构建与诊断 | 等项目采用的 `cargo-dist` 默认生成 `actions/checkout@v7` 后，删除 `actions/checkout = "v7"` 覆盖（[#2508](https://github.com/axodotdev/cargo-dist/pull/2508)）。最低 Rust 版本升至 1.91 后，用 [`str::floor_char_boundary`](https://doc.rust-lang.org/std/primitive.str.html#method.floor_char_boundary) 替换 `diaglog::floor_char_slice`。 |

### 2. 演进路线

下面是候选方向。

- 用真实查询和预期笔记路径建立评测集，以 nDCG、MRR 检验排序变化。
- 用 SQLite 试验沿 `[[wikilink]]` 多走一步，验证能否改善召回。
- 等下次更换模型、确实需要重嵌时，再评估给**嵌入文本**加路径和标题。
- 等接口稳定且误拦率可接受后，再评估为跨笔记问题选配推理型重排。
- 扩词继续交给调用方的 `--lex`。如果命令行直搜经常置信度过低，再评估本地扩词。

### 3. 小钢炮自己做什么

把 Markdown 排序、原文核验、字节预算和诊断留在一起。只改行号时复用向量，`links` 为空时跳过逐条入度查询，检索结束后按集合加锁刷新索引。

## 更新日志与许可

完整记录见[截至 v0.6.1 的更新日志](CHANGELOG.md)。本项目采用 [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)（`SPDX-License-Identifier: LicenseRef-MITNC-1.0`）。第 2 条列明排除对象与独立用户的使用条件。
