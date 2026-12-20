<div align="center">

<img src="docs/assets/keen-logo.png" width="92" height="92" alt="keen logo" />

# keen

**一个 17 MB 静态二进制，零常驻进程。给 Markdown 知识库与 AI Agent 用的混合检索引擎。**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20就绪-a371f7?style=flat-square)](#3-接入-ai-agentmcp)

[English](README.md) · **简体中文** · [更新日志](CHANGELOG.md) · [架构与完整参考](docs/ARCHITECTURE.md)

</div>

把 `keen` 指向任意 `.md` 文件夹（Obsidian 笔记库、项目文档、导出聊天记录），命令行直接搜，AI Agent 通过 MCP 直接搜。

- **只读与可丢弃：** 绝不修改 `.md` 源文件。索引全部存在本地单文件 SQLite 里，随时可删可重建。
- **离线免费，接入即满血：** 断网免费跑词法、短语与 YAML 元数据检索（2.1 万篇 / 45.8 万切片实测：单次 **17 ms**，峰值内存 **16.1 MB**）。填上任意 OpenAI 兼容的 Embedding / Rerank 接口（云端或本地 Ollama/vLLM），立刻开启满血混合检索（4 并发 **556 ms p50**，闲置 **0 MB** 内存）。
- **原生面向 Agent：** 所有 CLI 命令输出干净 JSON；内置基于官方 Rust SDK（`rmcp`）的纯只读 `stdio` MCP 服务。

## 工程信条

`keen` 是按小钢炮标准造的，不是重型平台。所有特性与代码演进死守五条铁律：

1. **极简极薄：** 只有一个约 17 MB 的静态可执行文件，覆盖 Linux、macOS 和 Windows。无 Docker、无守护进程、绝不内嵌本地小 LLM 跟上游主 Agent 抢思考。
2. **公版造底盘：** 存储、解析、向量计算、HTTP/TLS 和 MCP 协议栈全部交给顶级稳定公版 crate；自研代码严格收束在最薄的一层检索大脑里。
3. **高杠杆机制怪，不堆重基建：** 用纯 CPU 与 SQLite 的精巧机制（精确词法快路径、KNN 原生元数据前筛、BM25F + RRF + MMR + AutoCut、双链加权、业务日期衰减、严格字节预算续读）越级打出重型 RAG 集群的召回精度，而不是靠堆服务和内存。
4. **先做减法，拒绝防御性膨胀：** 优先删除兼容垫片、死代码和冗余传递依赖，绝不为假想场景堆抽象层和配置地狱；上游公版一旦补齐能力，立刻退役本地实现。
5. **存量零重嵌红线：** 跨版本原地升级不得破坏存量向量兼容性；除非用户显式更换 Embedding 模型，否则任何优化都不应强迫全量重算几十万条向量。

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

`keen init` 自动写好 `config.toml` 并建完离线关键词索引（重复执行安全且增量）。所有命令直接向 `stdout` 输出结构化 JSON：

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

将 `keen mcp`（纯 `stdio`，零 stderr 杂音）加入 Claude Code、Cursor、Codex 或任意 MCP 宿主：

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
| `keen_search` | 跨集合混合或词法检索，返回排序片段、路径与行号，并在返回后按需触发后台静默刷新。传 `view="files"` 返回按文件去重的轻量列表。 |
| `keen_get` | 按 ID/路径取切片或直读磁盘行范围（`from_line` / `max_lines`，文件变更标 `stale: true`）。`max_bytes` 限制紧凑 JSON 负载字节数（不含 MCP 外层）。 |
| `keen_metadata` | 探查集合中实际的 YAML 文件头字段与取值分布，避免 Agent 盲猜过滤条件。 |
| `keen_status` | 查看各集合的文档数、切片数、向量数与配置指纹。 |
| `keen_doctor` | 校验凭证可读性、模型接口连通性与索引完整性。 |

## 配置

默认路径：Linux / macOS 位于 `~/.config/keen/config.toml` 与 `~/.local/state/keen`；Windows 位于 `%APPDATA%\keen` 与 `%LOCALAPPDATA%\keen`。可用 `KEEN_CONFIG` 和 `KEEN_INDEX_DIR` 覆盖。

离线使用保持 `kind = "none"`；开启语义检索和重排只需填写 `[provider]` 与 `[reranker]`：

```toml
[provider]
# 纯离线填 "none"；开语义检索填 "openai-compatible"
kind = "openai-compatible"
base_url = "https://api.openai.com/v1"     # 本地 Ollama：http://127.0.0.1:11434/v1
model = "text-embedding-3-large"           # 或 bge-m3 / Qwen3-Embedding
native_dims = 3072                         # 须与所选模型维度一致
api_key_file = "~/.config/keen/api.key"    # 本地无鉴权服务可省略

[reranker]
enabled = false                            # 设为 true 接入任意兼容 /rerank 接口
base_url = "https://api.siliconflow.cn/v1"
model = "Qwen/Qwen3-Reranker-4B"
endpoint_path = "/rerank"                  # 阿里云百炼 DashScope 填 "/reranks"
api_key_file = "~/.config/keen/api.key"

[search]
full_blood = true   # true = 开启全部已接线机制；false = 独立微调 18 项开关
limit = 10
context_chunks = 0  # 设为 1 或 2 带出命中块的相邻上下文
auto_sync = true    # 检索后按需触发无窗口后台增量刷新，不阻塞本次查询

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
quantization = "int8"                      # "int8"（省 4 倍体积，默认）或 "f32"
description = "个人知识库"                  # 可选：集合一句话说明（纯展示，不参与索引）
dir_descriptions = { policy = "当前有效决策" }  # 可选：按目录一句话说明（纯展示）
```

启用 Embedding 后跑一次 `keen index` 即可补齐向量，未改动段落自动复用兼容向量。集合与目录说明在结果的 `contexts` 中返回（更具体的子目录优先），修改说明不影响索引或排序。

<details>
<summary>展开查看 <code>full_blood = true</code> 开启的 18 项检索机制</summary>

自动激活所有已接线能力（不伪造缺失凭证）：BM25F 字段加权、CJK 与代码标识符分词、原文短语与排除校验、`sqlite-vec` 原生元数据前筛、`[[双向链接]]` 加权、业务日期衰减、RRF 融合、MMR 多样性去重、单文档配额、邻接切片去重、AutoCut 截断、偏题预警信号、查询缓存、有界多核并发搜索与后台静默刷新。

将 `full_blood` 设为 `false` 可独立开关每一项。各厂商端点示例（OpenAI、DashScope、SiliconFlow、Ollama）与内部不变量见 **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)**。

</details>

## 命令速查

退出码：`0` 正常、`1` 运行错误、`2` 参数错误。错误信息以 `{"ok":false,"error":"..."}` 输出到 `stderr`。

| 命令 | 用途 |
| :--- | :--- |
| `keen init --path <目录>` | 生成配置并建好首次离线关键词索引（幂等）。 |
| `keen search --query <词>` | 检索集合（`--mode`、`--filter`、`--lex`、`--collections`、`--context-chunks`、`--explain`、`--files`）。 |
| `keen get` | 按 ID/路径取切片或按行直读原文（`--from-line`、`--max-lines`、`--max-bytes`）。 |
| `keen index` | 全量或增量刷新索引（`--collection all`，或单文件 `--path <文件> --force`）。 |
| `keen miss` | 解释某篇笔记为何未命中（被过滤、被排除、未入索引或分数低于截断线）。 |
| `keen status` | 查看各集合文档数、切片数、向量数与配置指纹。 |
| `keen doctor` | 体检配置、凭证、接口连通性与索引完整性（支持 `--smoke-query`）。 |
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
keen get --collection notes --path concepts/现金流.md --from-line 1 --max-bytes 8192

# 排查漏召原因，或做一次端到端实测体检
keen miss --collection notes --path concepts/现金流.md --query "毛利率"
keen doctor --smoke-query "现金流"
```

- **精确快路径：** 查 `E0425` 或引号短语时自动走纯词法，跳过向量化与重排（需混合检索时显式传 `--mode hybrid`）。
- **断点续读：** `get --max-bytes` 返回 `truncated: true` 时，用 `--from-line <next_line>` 或从 `next_id` 续读。若单行或单块超出预算，按 `next_chunk_bytes` 调高上限。

## 公版底盘与未来科技树

所有基础层由上游稳定 crate 承载，每周通过 Dependabot 自动跟踪：

| 底层模块 | 公版 Crate | 职责 |
| :--- | :--- | :--- |
| 命令行与扫盘 | `clap` · `ignore` | 参数校验与兼容 `.gitignore` 的并发扫盘 |
| YAML 与 Markdown | `serde-saphyr` · `pulldown-cmark` · `text-splitter` | 安全文件头解析、代码围栏防误判、可选结构切块 |
| 存储、全文与向量 | `rusqlite` · SQLite FTS5 · `sqlite-vec` | 单文件 ACID 索引、原生前筛 KNN、闲置 0 MB 内存 |
| MCP 与网络 | `rmcp` · `ureq` · `rustls` | 官方 MCP `stdio` 服务与极简同步 HTTP/TLS |

### 1. 等待公版进化（上游到位即切换、顺手删本地代码）

跟进以下上游变化，采用前均需验证存量索引兼容性与三端发行包：

1. **退役 `scripts/musl-compat.h` 垫片**（[`asg017/sqlite-vec#314`](https://github.com/asg017/sqlite-vec/issues/314)）：待上游修复内嵌 SQLite 在 musl 下缺失 BSD `u_int*_t` 的问题后，直接删除垫片与构建期 force-include。
2. **切换上游 `f64` 余弦/归一化精度**（[`asg017/sqlite-vec#376`](https://github.com/asg017/sqlite-vec/pull/376)）：待我们提交的 `float32` 标量余弦距离与 `vec_normalize` 精度修复合入稳定版后直接升级。
3. **评估高速近似向量检索：** 对比 [`sqlite-vec` 稳定版](https://github.com/asg017/sqlite-vec/releases) 与当前精确扫描的召回率、延迟、[过滤正确性](https://github.com/asg017/sqlite-vec/issues/308)与迁移成本，再决定是否采用 `rescore` 或 `DiskANN`（触发门槛：库容逼近百万级向量）。
4. **退役默认自研滑窗分块器（`chunk.rs`）**（[`benbrandt/text-splitter#1434`](https://github.com/benbrandt/text-splitter/issues/1434)）：待上游提供行/偏移友好切分与更轻量的 CJK 打包后，将默认分块收敛到 `text-splitter`。
5. **维持轻量 CJK 分词：** 静态 musl 实测内嵌 Jieba（[`lindera-sqlite#91`](https://github.com/lindera/lindera-sqlite/issues/91)）会使体积从 17.1 MB 暴涨至 69.6 MB 且需重建 FTS；仅当出现极小体积、单配置覆盖中日韩的方案时再重评。

### 2. 候选机制怪（高杠杆、零常驻，按触发条件纳入）

符合单二进制预算，但等到真实触发条件成熟再动手：

- **黄金查询回归基准（下一阶段首选低风险步）：** 沉淀真实高频查询与期望命中笔记的离线评测集（nDCG/MRR），让后续调权、升级 `sqlite-vec` 与新机制全部用数据验收，告别靠体感调参。
- **1-hop `[[wikilink]]` 局部图谱扩展（`--expand-links`）：** 纯 SQLite 查表拉出 Top-K 命中笔记的一跳相邻节点；零新依赖、零向量重建，拿到局部知识图谱绝大部分召回红利。
- **上下文前缀注入（触发条件：下次更换 Embedding 模型）：** 仅在换代模型本就必须全量重嵌时，顺手把文件路径与标题面包屑注入待嵌入文本。
- **可选推理型二线 Reranker（触发条件：正式版稳定且低误杀）：** 专用 Reranker 继续做默认主力；仅在推理决策模型解决安全过滤误杀与正式版稳定性后，考虑增加可选档位处理跨笔记因果推理查询。
- **可选端内查询扩展：** 默认通过 `--lex` 把同义词与跨语言扩词留在调用侧；仅当人工 CLI 直搜频繁落入低分/偏题兜底时再考虑按需接入。

### 3. 保持小钢炮自研（核心护城河，绝不外包）

通用检索引擎给不了的极薄 Markdown 原生层：

- **Agent 预算与可解释诊断：** `search --files`、带续读游标的严格 UTF-8 `get --max-bytes`、`--explain` 与 `keen miss`。
- **混合排序与退火管线：** 严格精确词法快路径（保护 `CI/CD` 等符号）、BM25F + RRF 融合、MMR 多样性、单文档配额、邻接块去重、AutoCut 截断、业务日期衰减、`[[wikilink]]` 加权与单请求 Rerank 文本去重。
- **零重嵌增量同步与自诊断：** 行号平移跳过 FTS 重写、`embed = false` 跳过向量化、检索后低优先级后台刷新（`nice +10`）、跨平台文件锁、原文短语/排除核验以及 2 MiB 硬顶轮转日志（`diaglog.rs`）。

## 更新日志与开源协议

完整版本记录（`v0.1.0` 至 `v0.6.0`）见 **[CHANGELOG.md](CHANGELOG.md)**。本项目采用 **[MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)**（`SPDX-License-Identifier: LicenseRef-MITNC-1.0`）发布。
