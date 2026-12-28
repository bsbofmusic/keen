<div align="center">

<img src="docs/assets/keen-logo.png" width="92" height="92" alt="keen logo" />

# keen

**超轻量级 Markdown 搜索刀。**

一个静态链接的 Rust 可执行文件。34 个检索机制。18 个独立开关。默认一键满血。

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.91%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20就绪-a371f7?style=flat-square)](#3-接入-ai-agentmcp)

[English](README.md) · **简体中文** · [更新日志](CHANGELOG.md) · [后续计划](#后续计划) · [架构与使用参考](docs/ARCHITECTURE.md)

</div>

指向一个 Markdown 目录就能搜：Obsidian 笔记库、项目文档、导出的聊天记录。终端里敲命令，AI Agent 走 MCP 调用。每条结果都带**文件路径和行号**。

`grep` 和 `ripgrep` 只认原字。忘了当初怎么写的，就搜不到。重型 RAG 平台懂语义，但要养 Docker、数据库服务或常驻进程。keen 不走这两条路。存储交给 SQLite FTS5 和内嵌 Turso。检索层把经典机制优化后，封装进一个可执行文件。不用 Docker。不用数据库服务。不用守护进程。

## 卖点

- **一键满血，也能逐项拆开。** `full_blood = true` 默认开启，拉起所有已具备条件的机制。设为 `false`，18 个开关各自独立控制。`keen status` 报出每个开关的配置值、可用性和实际生效状态。
- **纯机械，或混合。** `--mode lexical` 只跑 BM25F。不调用任何模型。零费用，可断网。`--mode hybrid` 叠加向量检索和重排。不指定模式时，引号短语、`E0425` 这类错误码和路径会自动走精确捷径，跳过模型调用。
- **模型本地、云端都能接。** 嵌入走 OpenAI 兼容接口，重排走 Cohere 兼容接口。云端可用 OpenAI、SiliconFlow、DashScope 等，本地可用 Ollama、llama-server、vLLM、TEI。keen 自身不内置推理引擎。
- **默认离线。** `keen init` 直接建好关键词索引，不用 API key 就能搜关键词、短语和 YAML 属性。
- **机制怪，封装成一把刀。** 多字段加权 BM25F、RRF 融合、按查询意图分配权重的凸组合打分、MMR 多样性、AutoCut 断崖截断、FTS5 NEAR 邻近加分，加上借鉴 [QMD](https://github.com/tobi/qmd) 的按名次重排权重。`keen status` 一共列出 34 项机制。
- **中文友好。** 中文按字切分、按短语匹配。`Keen语义搜索` 没命中时，自动在中英文边界拆开重试。无空格的中文长句退回到二字组合，优先试罕见组合。
- **先过滤，再精确检索。** YAML 文件头过滤同时作用于关键词和向量两条路径，并且在取最近向量之前生效。向量检索是精确余弦。
- **结果干净。** 每篇文件限额、相邻切片去重、跨文件相同内容去重、MMR 打散相似段落，AutoCut 在分数断崖处截尾。默认隐藏未经重排验证的纯向量命中，帮 Agent 识别“库里根本没有这回事”。
- **查不到，告诉你为什么。** `keen miss` 追踪一篇笔记在哪一步被淘汰。
- **按 Agent 的预算给原文。** 先返回片段，再用 `keen get --max-bytes` 按字节上限读原文，截断时给出续读位置。按路径加行号可直读磁盘上的当前原文，文件改过会标 `stale: true`。
- **省嵌入费。** 内容没变就不重新嵌入。同一集合内相同正文复用向量，只改文件头不碰向量。
- **只读，索引可重建。** 以原始 Markdown 为准，keen 不改笔记。向量页、FTS5 索引和 ID 映射在同一个本地 SQLite 事务里提交或回滚，不上传 Turso 云。你配置的外部嵌入和重排服务仍会照常收到输入。
- **搜完自动追平。** 返回答案后，后台以低优先级增量刷新索引，不阻塞本次查询。
- **为 Agent 而生。** `keen mcp` 通过 stdio 提供 5 个只读 MCP 工具。DeepSeek Harness 用户可装 [dsh-keen](https://github.com/bsbofmusic/dsh-keen)。

## 快速上手（3 步跑通）

### 1. 安装

Keen 运行在 **Linux x86-64 和 ARM64** 上。[最新发布页](https://github.com/bsbofmusic/keen/releases/latest)提供两个架构的静态 musl 包、Shell 安装脚本和 SHA-256 校验文件。

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.sh | sh
```

从源码安装需要 Rust（1.91 起）和 C 工具链。在仓库根目录运行 `cargo install --locked --path crates/keen-cli`。

### 2. 建索引并开搜

```bash
keen init --path "$HOME/notes"
keen search --query "现金流" --limit 3
```

`keen init` 创建 `config.toml` 和离线关键词索引，对同一集合重复执行时只做增量更新。用 `init --force` 换 `--index-dir` 时，请同时换 `--config`，或在后续命令中沿用 `next` 给出的路径参数。

下面节选一篇示例笔记的检索结果。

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
      "snippet": "# Cashflow Operating cashflow. 现金流。"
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

使用 **DeepSeek Harness（DSH）** 时，可在 Web 或 Desktop 安装 [dsh-keen](https://github.com/bsbofmusic/dsh-keen)。在聊天框输入 `/keen local` 复用默认配置和索引，或输入 `/keen /home/me/notes` 给 DSH 主机上的目录单独建一份离线关键词索引。

DSH 通过 MCP 直连 Keen。若用的是单独建的索引，升级前先在连接器里核对配置和索引路径。升级后用新版程序和选定的索引目录重新连接。

| MCP 工具 | 用途 |
| :--- | :--- |
| `keen_search` | 跨集合检索，返回片段、路径与行号。结果就绪后按需触发后台刷新。传 `view="files"` 每个文件只返回一条。 |
| `keen_get` | 用 `ids`（最多 50 个不同 ID）或 `path` 取索引里的切片。给路径加上 `from_line` 或 `max_lines` 就能按行读磁盘原文，文件有变更会标出 `stale: true`。`max_bytes` 限制紧凑 JSON 的字节数，不含 MCP 外层。 |
| `keen_metadata` | 探查集合中实际的 YAML 文件头字段与取值分布，避免 Agent 盲猜过滤条件。 |
| `keen_status` | 查看生效开关、各集合的文档数、切片数、向量数与嵌入配置指纹。 |
| `keen_doctor` | 检查密钥文件、模型配置、索引健康和近期诊断。实际发起查询用命令行 `keen doctor --smoke-query <词>`。 |

## 命令速查

退出码 `0` 表示成功，`1` 表示运行错误，`2` 表示参数解析错误。JSON 错误信息看 `stderr`，`doctor` 和部分失败的索引报告看 `stdout`。

| 命令 | 用途 |
| :--- | :--- |
| `keen init --path <目录>` | 生成配置并建好首次离线关键词索引（幂等）。 |
| `keen search --query <词>` | 检索集合（`--mode`、`--filter`、`--lex`、`--collections`、`--context-chunks`、`--explain`、`--files`、`--rerank`、`--full-blood`）。 |
| `keen get` | 按 ID/路径取切片或按行直读原文（`--from-line`、`--max-lines`、`--max-bytes`）。 |
| `keen index` | 建立或刷新索引（`--collection all`，单文件重建用 `--collection notes --path <文件> --force`，`--no-embed` 跳过本次嵌入）。 |
| `keen miss` | 按当前配置搜一次，跟踪某篇笔记。沿用原查询的 `--query`、`--collection` 和 `--filter`，加上预期命中的 `--path`。 |
| `keen status` | 查看各集合文档数、切片数、向量数、配置指纹，以及 34 项机制和 18 个开关。 |
| `keen doctor` | 检查配置、凭证、索引和日志。加 `--smoke-query <词>` 实测查询。 |
| `keen prune` | 列出（加 `--apply` 清理）已删除集合遗留的孤儿 SQLite 文件。 |
| `keen mcp` | 通过 `stdio` 提供只读工具。检索时可能刷新本地索引。 |

```bash
# 纯机械检索：不调用任何模型
keen search --query "现金流" --mode lexical

# 先按 YAML 文件头筛选，再选最近的向量
keen search --query "架构" --filter "status == 'stable' && has:tags"

# 每个文件只返回一条结果，省略片段和相邻内容
keen search --query "架构" --files

# 引号短语与排除（搜 "C++" 能匹配 c++，不会匹配普通 C）
keen search --query '"C++" -草稿' --mode lexical

# 补充同义词或其他语言的说法
keen search --query "cashflow" --lex "现金流" --lex "营运资金"

# 按 UTF-8 字节数限制返回内容，超限时给出续读位置
keen get --collection notes --path cashflow.md --from-line 1 --max-bytes 8192

# 排查某篇笔记为什么没搜到，或实际跑一次查询检查配置
keen miss --collection notes --path cashflow.md --query "毛利率"
keen doctor --smoke-query "现金流"
```

返回内容被截断时，用 `--from-line <next_line>` 或从 `next_id` 开始的剩余 ID 续读。单行已超预算时，把 `--max-bytes` 调到 `next_chunk_bytes`，或改用 `keen get --ids <chunk_id>`。`keen doctor` 最多读取最近 1 MiB 日志。若 `counts_24h_truncated` 为真，24 小时统计只是下限。

`keen miss` 先检查索引和过滤条件，需要搜索时可能产生正常的模型费用。排查排除词时，可能复用同一个查询向量在本地多查一次。看 `dropped_at` 就能分清原因：`rerank_window` 表示这篇笔记没送进重排模型，`vector_verification` 表示送进去了，但它的分数没过线。`notes` 里出现 `rerank_skipped:soft_budget_exhausted`，说明剩余时间不够，跳过了这次可选的重排。[怎样读懂漏检报告](docs/ARCHITECTURE.md#diagnosing-a-missing-note)

## 一次查询怎样得到结果

| 你想做什么 | keen 怎么处理 |
| :--- | :--- |
| 搜 `C++` 时保留加号 | 搜 `"C++"`，关键词和语义结果都要带上加号。引号内的短语不区分大小写，连续空白按一个空格处理，中日韩文字之间的空白可省略。省略模式时，`E0425`、`/mcp/keen` 和引号短语可以跳过模型调用，`--mode hybrid` 会关闭这条捷径。 |
| 排除某个词 | `-path` 会检查路径、标题、章节、正文和标签。系统自己加的 `path` 字样不算。`-status`、`-source` 同理。 |
| 中英文连着搜 | `Keen语义搜索` 没找到时，会拆成 `Keen 语义搜索` 再试。中日韩长句会从两头取最多 32 组不同的相邻字，先试少见的组合。 |
| 只搜符合条件的笔记 | 先过滤，再按余弦距离选最近的向量。距离相同时，向量 ID 小的排在前面。哪怕最近的十篇都是草稿，只搜已发布的笔记时也能找到第十一篇正式稿。 |
| 换个说法搜 | 你只记得“回不来的钱”，笔记里写的是“沉没成本”，向量检索也能找到。默认情况下，关键词没命中且语义足够接近时，keen 可以多调用一次已配置的重排模型，复核最多 16 条。没通过的结果不会显示。 |
| 同时搜几个库 | 名额够时，每个库的第一名都能参加重排。模型一起看标题、章节和正文，相同输入只打一次分。重排成功后只返回打过分的结果。 |
| 指定重排 | 只有第一名直接命中关键词，`margin_bypass` 才能因分差大而跳过重排。加 `--rerank on`，分差再大也会请求重排。 |
| 少看重复内容 | 返回多个片段且启用 MMR（`mmr_lambda < 1`）时，对符合条件的正文去重，再降低相似段落的排名。只有留下的片段才占用单篇名额、排除相邻切片。AutoCut 在分数陡降处截尾。想保留内容相同的不同文件，用 `--files`。 |

<details>
<summary>重排模型在总分里占多少？</summary>

keen 借鉴 [QMD](https://github.com/tobi/qmd) 的做法，按初始名次和关键词命中情况调整权重。原始检索分综合了关键词和向量的相关性。重排成功后，从上往下取第一条符合的规则。

| 情况 | 原始检索分 | 模型分 | 结果 |
| :--- | ---: | ---: | :--- |
| 关键词零命中，只靠语义复核 | 0% | 100% | 最高分不到 0.55，整批不返回。否则只保留至少 0.35 分的结果，不加分。 |
| 缺少直接关键词命中，或模型分低于 0.20 | 25% | 75% | 模型分低于 0.20 时，时间、词距和反向链接都不再加分。 |
| 直接命中，初排第 1 至 3 名 | 75% | 25% | 精确命中的笔记更容易保住靠前位置。 |
| 直接命中，初排第 4 至 10 名 | 60% | 40% | 兼顾原始排序和段落内容。 |
| 直接命中，初排第 11 名及以后 | 40% | 60% | 给排名靠后的相关段落更多上升机会。 |

运行 `keen search --query "现金流" --explain`。在 `routing.switches` 看这次查询的重排开关，在每条结果的 `score_breakdown` 里看 `rerank_applied`。只有值为 `true` 时才会显示 `rerank_weight`。[完整打分规则](docs/ARCHITECTURE.md#fusion-reranking-and-verification)

</details>

## 配置

Keen 默认读取 `~/.config/keen/config.toml`，索引放在 `~/.local/state/keen`。可用 `KEEN_CONFIG` 和 `KEEN_INDEX_DIR` 覆盖。

离线使用时，保持 `[provider]` 下的 `kind = "none"`，省略 `[reranker]`。混合检索可参考下面的配置。只需要嵌入时，省略 `[reranker]` 即可。请将密钥文件权限设为 `0600`。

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
full_blood = true   # 一键满血：启用所有已具备条件的机制；false = 按 18 个开关各自的配置执行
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

**控制模型费用。** 远程嵌入服务会收到要转成向量的文本，远程重排服务会收到查询和候选段落。想离线搜一次，用 `--mode lexical`，这次搜索触发的后台刷新也不会调用嵌入服务。`keen index --no-embed` 只跳过本次嵌入，后续混合检索触发的刷新仍可能补齐向量。[嵌入上限按集合分别计算](docs/ARCHITECTURE.md#indexing-and-background-refresh)。

**重排指令。** 省略 `[reranker]` 下的 `instruct` 时，只有模型名含 `qwen3`（忽略大小写）才自动带检索指令。任意模型都可填自定义指令。设 `instruct = ""` 就不发送该字段，适用于不接受此参数的接口。

**关键词一条都没命中怎么办？** 你问登机箱的尺寸，排第一的可能是限重。[用 32 篇模拟笔记和 128 个问题实测](docs/SEMANTIC-CHECK.md)，假设余弦相似度达到 0.62 就放行，BGE 只留下 1 个正确答案。换成 E5，连库里答不了的 96 个问题也全都返回了结果。

默认情况下，只有向量命中时，结果要通过重排模型复核才会显示。可以用 `--lex` 补一个笔记里的原词，或者配置重排服务。如果想看未经复核的结果，也能接受误报风险，就在 `[search]` 下设 `off_topic_lexical_grounding = false`。只要 `off_topic_signal` 生效，纯向量结果的最高余弦相似度低于 `[provider.off_topic].low`（默认 0.35）时，仍然不返回结果。放宽复核要求不会关掉已启用的自动重排。

<details>
<summary>展开查看 <code>full_blood</code> 如何决定 <code>keen status</code> 的 18 个开关状态</summary>

`[search].full_blood` 默认 `true`，设为 `false` 就按各项配置执行。配好重排地址和模型后，省略 `[reranker].enabled` 时跟随 `full_blood`，明确填了 `true` 或 `false` 就以填写的值为准。单次混合检索可以用 `--rerank on` 或 `--rerank off` 覆盖（MCP 传 `rerank: true` 或 `false`）。`--mode lexical` 跳过嵌入和重排，不能和 `--rerank on` 同用。

| 状态名 | `full_blood = true` 时的行为 |
| :--- | :--- |
| `vectors`、`rerank`、`margin_bypass`、`off_topic_signal`、`synonyms` | 分别需要已配置的嵌入服务、重排服务或同义词组。 |
| `identifier_split`、`cjk_long_query_fallback`、`query_operators`、`proximity_boost`、`backlink_boost` | 启用词法处理与排序加权。 |
| `autocut`、`per_document_quota`、`mmr`、`adjacent_dedup`、`neighbour_readback` | 启用结果筛选和相邻上下文。`max_per_path = 0` 取消单篇配额。 |
| `auto_sync`、`query_cache`、`off_topic_lexical_grounding` | 保留 `[search]` 中 `auto_sync`、`query_cache_enabled`、`off_topic_lexical_grounding` 显式设置的 `false`。 |

`[search].parallel` 默认 `true`，独立于这 18 个状态。对应的配置键见[开关参考](docs/ARCHITECTURE.md#two-layers-of-switches)。

</details>

## 现用组件

| 模块 | 组件 | 用途 |
| :--- | :--- | :--- |
| 命令行与文件扫描 | `clap` · `ignore` | 校验参数，按 `.gitignore` 规则并行扫描文件 |
| YAML 与 Markdown | `serde-saphyr` · `pulldown-cmark` · `text-splitter` | 解析文件头，识别代码围栏外的标题，可按文档结构分块 |
| 存储与检索 | `rusqlite` · SQLite FTS5 · `turso_core` · `turso_sqlite` | 每个集合一份索引，按加权 BM25 搜关键词，按余弦距离精确检索已存向量 |
| MCP 与网络 | `rmcp` · `tokio` · `ureq` | 通过 `stdio` 提供 MCP 服务，同步 HTTP 请求用 `rustls` 支持 TLS |

[依赖与锁定版本](docs/ARCHITECTURE.md#upstream-dependencies) · [怎样比较准确率、耗时和索引成本](docs/ARCHITECTURE.md#upgrade-and-retirement-criteria)

## 升级到 Keen 0.8

Keen 0.8 只支持 Turso 索引（schema 2）。如果在用 0.7.x，升级前先运行 `keen status`，查看每个集合的 `vector_backend`。更新程序后运行 `keen doctor` 检查索引。

- **0.7.x 中标为 `turso` 的完整索引**和向量可以直接沿用。保留原配置和索引目录，重启正在运行的 `keen mcp` 即可。默认的 `int8` 量化规则没变。
- **如果索引是旧格式，或没通过格式检查**，请保留旧目录。Keen 0.8 不会检索或覆盖这些索引，也没有迁移命令。即使只搜关键词，也要把 `KEEN_INDEX_DIR` 指向新目录，[从 Markdown 原文重建](docs/ARCHITECTURE.md#rebuild-from-markdown)。后续检索和 MCP 都用这个目录。重新生成向量可能产生费用。

<details>
<summary>检索和索引常见问题</summary>

| 使用边界 | 实用做法 |
| :--- | :--- |
| YAML 的 `title`、`path`、`tag` 与内置过滤字段重名 | 按实际标题、文件路径和 `tags` 列表过滤。仅含 YAML 的笔记没有正文块，元数据统计可能少于文档数。 |
| 自定义数值按文本比较 | `seats > 9` 可能漏掉 `12`。用等值过滤，或在取回后比较数值。 |
| 直接搜 `path`、`heading`、`src` 等词也会匹配索引标签 | 需要字面证据时加双引号，按行回读。 |
| 按 ID 回读，缺失 ID 排在最后且预算刚好够 | 中间游标可能挤占预算。按 `next_chunk_bytes` 提示重试。 |
| 搬走正文后原地留跳转 | 先索引新位置，再改旧文，可提高向量复用率。 |
| 普通 `releases/` 子目录被筛掉，或等长改写保留了原时间戳 | 前者可关闭 `latest_release_only`，后者可对已知路径用 `--force`，可能重新嵌入。 |
| 首次 `init` 被强制中止，无法确认残留库归属 | 核对旧文件后换集合名或索引目录重新初始化。 |

如果 `sources` 里的链接没生效，可以[单独更新写有链接的笔记](docs/ARCHITECTURE.md#repair-a-missing-backlink)。

</details>

## 后续计划

下表列的是候选方案，已上线的功能见[更新日志](CHANGELOG.md)。

| 想改什么 | 现在怎么选 | 为什么 |
| :--- | :--- | :--- |
| 用同一批问题比较新旧版本 | 优先把[双语测试](docs/SEMANTIC-CHECK.md)扩展到完整检索流程 | 测专名、换个说法的问题，也测库里答不了的问题。看第一条正确答案排第几、前十条有几条有用、误报多少、调了几次模型。 |
| 沿 `[[wikilink]]` 多找一层 | 先做小实验 | 有时搜到的是会议纪要，答案却在它引用的决策记录里。先只跟一层链接，看能多找回多少答案、会慢多少。 |
| 自动补同义词 | 先用 `--lex` 和同义词组 | 搜俗称可能漏掉正式名称。等这类漏检多了，再测自动补词能找回多少笔记、带来多少无关结果。 |
| 把几篇笔记放在一起重排 | 按需开启 | 有些问题得合看两篇才有答案。先测能否找齐证据，再算多花的时间和模型调用费。 |
| 把路径和标题写进向量 | 等下次主动换模型 | 只看“适用范围”很难知道它讲的是哪份合同。加标题可能有用，但得重算向量，等本来就要重算时再试。 |
| 用二进制向量粗筛 | 暂缓 | 1,024 维按每维 1 位只占 128 字节，但第一轮漏掉的答案，精排也找不回来。还得多维护一份索引。 |

## 更新日志与许可

完整记录见[更新日志](CHANGELOG.md)。本项目采用 [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)（`SPDX-License-Identifier: LicenseRef-MITNC-1.0`）。第 2 条列明排除对象与独立用户的使用条件。
