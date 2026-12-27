<div align="center">

<img src="docs/assets/keen-logo.png" width="92" height="92" alt="keen logo" />

# keen

**一个可执行文件，无需守护进程。给 Markdown 知识库与 AI Agent 用的混合检索引擎。**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20就绪-a371f7?style=flat-square)](#3-接入-ai-agentmcp)

[English](README.md) · **简体中文** · [更新日志](CHANGELOG.md) · [自研路线](#自研路线) · [公版路线](#公版路线) · [架构与完整参考](docs/ARCHITECTURE.md)

</div>

**你得翻多少篇笔记，才能找到想核对的那几行原文？**

比如，你只记得“回不来的钱”，笔记里写的却是“沉没成本”。搜原话可能一条都找不到。按意思搜，又可能翻出一堆催款记录。

`keen` 可以把两种找法合起来。先找用词相同或意思相近的段落，再挑出最切题的几条，带上文件路径和行号。你和 AI Agent 都能直接回到原文核对。

只要是存放 `.md` 文件的目录就能搜，比如 Obsidian 笔记库、项目文档或导出的聊天记录。**默认离线**，不用密钥就能搜关键词、短语和 YAML 属性。按意思搜需要接入兼容 OpenAI 的嵌入服务，还可以选配兼容 Cohere 的重排服务。

**从 v0.6.2 或 v0.6.3 升级到 v0.6.4**，保留原来的嵌入配置和分块方式即可继续搜索，无需重算向量。重启常驻的 `keen mcp` 进程以加载新版。如果旧索引曾把带逗号的来源路径拆开，可[单独更新写有 `sources` 的笔记](docs/ARCHITECTURE.md#repair-a-missing-backlink)。[更新日志](CHANGELOG.md#v064-2026-12-24)

如果 Linux 文件名里有字面反斜杠 `\`，升级后请对受影响的集合跑一次 `keen index --collection <集合名>`。这会扫描整个集合并增量更新，清掉误记为 `/` 的旧记录。只用 `--path` 定向更新会留下这些记录。

### 这次审计发现了什么

v0.6.2 的 758 项仓库测试全部通过。我们又在 Linux 上试了 216 种开关组合、251 次 MCP 工具调用，并用 10 个合成集合里的 155 篇笔记核对了 142 项检索结果。下面是影响数据、费用和结果判断的 8 个场景。

| 你可能遇到的情况 | v0.6.4 的处理 |
| :--- | :--- |
| 普通 SQLite 备份混在索引目录里 | `keen prune` 只列出能确认归属的孤儿索引和停用的查询缓存。无法确认的文件留在原处。 |
| 笔记有待补向量，下一次刷新又读不出来 | 仍能搜到上次成功读取的内容。旧正文不送去嵌入，也不占本轮发送限额。设置 `latest_release_only = true` 后，如果新版文件读取失败，已索引且仍在磁盘上的旧版文件仍可搜，直到新版文件修好或移除。 |
| 换模型后关键词还能搜，语义检索已经失效 | `doctor` 和 `keen_doctor` 报告降级。没有可用向量的集合时，搜索省去查询嵌入。 |
| 原生 8 维却要求截到 16 维 | 建库和付费前，检查选定的存储维度是否超过已知原生维度或 8,192 维的存储上限。 |
| 临时换分块方式，只更新一篇，或在整库更新途中退出 | 下一次完整索引会重新核对分块，避免把未完成的切换当成已完成。 |
| 一次更新多个集合，最后一个名称写错或目录不存在 | 前台先核对所有选中的集合，再开始写入。后台仍可独立刷新正常的集合。 |
| 同一个配置有混合库和纯关键词库 | 单独更新 `embed = false` 的集合无需嵌入密钥，待补向量为零。 |
| `sources.path` 或 `sources.resource` 指向 `a,b.md` | 只连向这一个文件。旧式 `sources` 字符串仍可用逗号分隔多项。 |

<details>
<summary>检索实测、7 项已知边界和上游分工</summary>

**首条相关，原文也可能回答不了问题。** 在 v0.6.2 上，用 8 篇笔记做离线测试，12 道有答案题的首条都正确，4 道无答案题却有 3 道返回了笔记。给这 3 道题的查询词加上双引号，误报就消失了。

我们又用原有[双语题集](docs/SEMANTIC-CHECK.md)在 v0.6.2 上做了一轮对照。128 道题分别搭配两种嵌入模型（多语种 E5 small 和 BGE small zh v1.5）、两种存储（int8 和 f32）和三种策略（默认复核、放开复核、BGE reranker base 重排），共 1,536 次查询。用 int8 和重排时，两种嵌入模型各有 20/32 道首条正确，96 道无答案题各误报 7 道。问背包尺寸时，限重七公斤的笔记得了 0.9907 分。涉及数字、单位或条件时请回读原文。这些小样本无法推算个人资料库的准确率。

| 使用边界 | 实用做法 |
| :--- | :--- |
| YAML 的 `title`、`path`、`tag` 与内置过滤字段重名 | 按实际标题、文件路径和 `tags` 列表过滤。仅含 YAML 的笔记没有正文块，元数据统计可能少于文档数。 |
| 自定义数值按文本比较 | `seats > 9` 可能漏掉 `12`。用等值过滤，或在取回后比较数值。 |
| 直接搜 `path`、`heading`、`src` 等词也会匹配索引标签 | 需要字面证据时加双引号，按行回读。 |
| 按 ID 回读，缺失 ID 排在最后且预算刚好够 | 中间游标可能挤占预算。按 `next_chunk_bytes` 提示重试。 |
| 搬走正文后原地留跳转 | 先索引新位置，再改旧文，可提高向量复用率。 |
| 普通 `releases/` 子目录被筛掉，或等长改写保留了原时间戳 | 前者可关闭 `latest_release_only`，后者可对已知路径用 `--force`，可能重新嵌入。 |
| 首次 `init` 被强制中止，无法确认残留库归属 | 核对旧文件后换集合名或索引目录重新初始化。 |

**上游复查。** 单篇更新已改用 [`ignore` 的增量匹配](https://docs.rs/ignore/0.4.35/ignore/struct.WalkBuilder.html#method.build_matchers)，SQLite 扩展注册和列检查交给 `rusqlite`。另有两处重叠需要[先对照旧索引](#哪些本地代码可以退役)。SQLite 本身会拆开 `_` 和 `-`，直接删掉重复词项可能改变全文排序。向量写入时少做一次归一化，也可能改变舍入边界上的量化结果。这版保留了原来的索引行为。

</details>

## 设计信条

| 实际问题 | keen 的做法 |
| :--- | :--- |
| 哪份内容说了算？ | 以原始 Markdown 为准。keen 只读笔记，每个集合的 SQLite 索引都能重建。 |
| 第一轮漏掉的答案，重排能找回来吗？ | 不能。先用关键词找原话，用向量找近义表达。只搜指定范围时，先过滤，再选最相关的段落。 |
| 前十条都在重复同一段话怎么办？ | 去掉重复段落，让不同内容排上来。命令行和 MCP 先返回片段，需要时再按行号和字节上限读原文。 |
| 笔记没变，为什么要再付一次嵌入费？ | 嵌入配置兼容、正文相同时复用向量。由你决定何时换模型或分块方式。 |
| 搜一个文件夹，需要维护多少东西？ | 一个可执行文件就够。存储、解析、向量运算和协议交给公版库。上游补齐能力，就删掉对应的本地补丁。 |

Linux、macOS、Windows 都无需 Docker 或常驻服务。[v0.6.1 的 Linux x86-64 静态程序](https://github.com/bsbofmusic/keen/releases/tag/v0.6.1)解压后为 16.28 MiB。[查看耗时和内存实测](docs/ARCHITECTURE.md#measured-numbers)

## 快速上手（3 步跑通）

### 1. 安装

**macOS / Linux**

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.sh | sh
```

**Windows（x86-64 PowerShell）**

```powershell
irm https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.ps1 | iex
```

Linux（`x86_64` / `aarch64` 静态 musl）、macOS（Intel / Apple Silicon）与 Windows（`x86_64`）的安装包及 SHA-256 校验文件均在[最新发布页](https://github.com/bsbofmusic/keen/releases/latest)。从源码安装可运行 `cargo install --locked --path crates/keen-cli`（需 Rust 1.90+ 与 C 工具链）。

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

**DeepSeek Harness（DSH）：**直接安装零运行时 MCP 桥接插件 [`dsh-keen`](https://github.com/bsbofmusic/dsh-keen)：

```bash
dsh plugin --profile web add github:bsbofmusic/dsh-keen#main
```

| MCP 工具 | 用途 |
| :--- | :--- |
| `keen_search` | 跨集合检索，返回片段、路径与行号。结果就绪后按需触发后台刷新。传 `view="files"` 每个文件只返回一条。 |
| `keen_get` | 用 `ids`（最多 50 个不同 ID）或 `path` 取索引里的切片。给路径加上 `from_line` 或 `max_lines` 就能按行读磁盘原文，文件有变更会标出 `stale: true`。`max_bytes` 限制紧凑 JSON 的字节数，不含 MCP 外层。 |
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

**怎么控制模型费用？** 远程嵌入服务会收到要转成向量的文本，远程重排服务会收到查询和候选段落。想离线搜一次，用 `--mode lexical`，这次搜索触发的后台刷新也不会调用嵌入服务。`keen index --no-embed` 只跳过本次嵌入，后续混合检索触发的刷新仍可能补齐向量。[嵌入上限按集合分别计算](docs/ARCHITECTURE.md#indexing-and-background-refresh)。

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

## 命令速查

退出码 `0` 表示成功，`1` 表示运行错误，`2` 表示参数解析错误。JSON 错误信息看 `stderr`，`doctor` 和部分失败的索引报告看 `stdout`。

| 命令 | 用途 |
| :--- | :--- |
| `keen init --path <目录>` | 生成配置并建好首次离线关键词索引（幂等）。 |
| `keen search --query <词>` | 检索集合（`--mode`、`--filter`、`--lex`、`--collections`、`--context-chunks`、`--explain`、`--files`）。 |
| `keen get` | 按 ID/路径取切片或按行直读原文（`--from-line`、`--max-lines`、`--max-bytes`）。 |
| `keen index` | 建立或刷新索引（`--collection all`，单文件重建用 `--collection notes --path <文件> --force`）。 |
| `keen miss` | 按当前配置搜一次，跟踪某篇笔记。沿用原查询的 `--query`、`--collection` 和 `--filter`，加上预期命中的 `--path`。 |
| `keen status` | 查看各集合文档数、切片数、向量数与配置指纹。 |
| `keen doctor` | 检查配置、凭证、索引和日志。加 `--smoke-query <词>` 实测查询。 |
| `keen prune` | 列出（加 `--apply` 清理）已删除集合遗留的孤儿 SQLite 文件。 |
| `keen mcp` | 启动纯只读 `stdio` MCP 服务。 |

```bash
# YAML 文件头过滤（直接下推至 sqlite-vec KNN 原生前筛）
keen search --query "架构" --filter "status == 'stable' && has:tags"

# 轻量按文件视图（每文件只返一条，跳过片段与邻接块）
keen search --query "架构" --files

# 引号短语与排除（搜 "C++" 能匹配 c++，不会匹配普通 C）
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

`keen miss` 先检查索引和过滤条件，需要搜索时可能产生正常的模型费用。排查排除词时，可能复用同一个查询向量在本地多查一次。看 `dropped_at` 就能分清原因。`rerank_window` 表示这篇笔记没送进重排模型，`vector_verification` 表示送进去了，但它的分数没过线。`notes` 里出现 `rerank_skipped:soft_budget_exhausted`，说明剩余时间不够，跳过了这次可选的重排。[怎样读懂漏检报告](docs/ARCHITECTURE.md#diagnosing-a-missing-note)

## 一次查询怎样得到结果

用 `keen status` 查看 **34 项机制、18 个开关**，以及本机启用了哪些功能。

| 你想做什么 | keen 怎么处理 |
| :--- | :--- |
| 搜 `C++` 时保留加号 | 搜 `"C++"`，关键词和语义结果都要带上加号。引号内的短语不区分大小写，连续空白按一个空格处理，中日韩文字之间的空白可省略。省略模式时，`E0425`、`/mcp/keen` 和引号短语可以跳过模型调用，`--mode hybrid` 会关闭这条捷径。 |
| 排除某个词 | `-path` 会检查路径、标题、章节、正文和标签。系统自己加的 `path` 字样不算。`-status`、`-source` 同理。 |
| 中英文连着搜 | `Keen语义搜索` 没找到时，会拆成 `Keen 语义搜索` 再试。中日韩长句会从两头取最多 32 组不同的相邻字，先试少见的组合。 |
| 只搜符合条件的笔记 | 按文档属性筛选时，每篇只查一次。按章节、正文筛选或提前排除词语时，仍逐段查。[v0.6.1 的一次实测](docs/ARCHITECTURE.md#measured-numbers)中，带过滤的向量检索耗时中位数从 1,618 ms 降到 201 ms，前 80 条的顺序和距离都没变。 |
| 换个说法搜 | 搜“回不来的钱”，也可能找到“沉没成本”。默认情况下，关键词没命中且语义足够接近时，keen 可以多调用一次已配置的重排模型，复核最多 16 条。没通过的结果不会显示。 |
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

## 现用组件与未来路线

v0.6.4 用到的主要组件见下表。Dependabot 每周检查 Cargo 依赖和 GitHub Actions。[直接依赖版本表](docs/ARCHITECTURE.md#upstream-dependencies)

| 底层模块 | 公版 Crate | 职责 |
| :--- | :--- | :--- |
| 命令行与扫盘 | `clap` · `ignore` | 参数校验与兼容 `.gitignore` 的并发扫盘 |
| YAML 与 Markdown | `serde-saphyr 3.1` · `pulldown-cmark` · `text-splitter` | 文件头解析、识别代码围栏、可选结构分块 |
| 存储、全文与向量 | `rusqlite 0.44` · SQLite FTS5 · `sqlite-vec 0.1.9` | 每个集合一份索引、加权 BM25 与 KNN 前筛 |
| MCP 与网络 | `rmcp 3.17` · `tokio 1.55` · `ureq` | 官方 MCP `stdio` 服务与同步 HTTP，`ureq` 通过 `rustls` 提供 TLS。 |

### 自研路线

**找到原文之前，你得翻几条结果？** 如果原来排第八的正确答案现在排第一，这次改动就省了七次查看。库里没有答案时，还要看会不会把无关笔记推上来。下面是候选方案，已上线的功能见[更新日志](CHANGELOG.md#v064-2026-12-24)。

| 想改什么 | 现在怎么选 | 为什么 |
| :--- | :--- | :--- |
| 用同一批问题比较新旧版本 | 优先把[双语测试](docs/SEMANTIC-CHECK.md)扩展到完整检索流程 | 测专名、换个说法的问题，也测库里答不了的问题。看第一条正确答案排第几、前十条有几条有用、误报多少、调了几次模型。 |
| 沿 `[[wikilink]]` 多找一层 | 先做小实验 | 有时搜到的是会议纪要，答案却在它引用的决策记录里。先只跟一层链接，看能多找回多少答案、会慢多少。 |
| 自动补同义词 | 先用 `--lex` 和同义词组 | 搜俗称可能漏掉正式名称。等这类漏检多了，再测自动补词能找回多少笔记、带来多少无关结果。 |
| 把几篇笔记放在一起重排 | 等接口稳定，按需开启 | 有些问题得合看两篇才有答案。先测能否找齐证据，再算多花的时间和模型调用费。 |
| 把路径和标题写进向量 | 等下次主动换模型 | 只看“适用范围”很难知道它讲的是哪份合同。加标题可能有用，但得重算向量，等本来就要重算时再试。 |
| 用 [NumKong（原 SimSIMD）](https://github.com/ashvardanian/NumKong) 自建扫描器 | 暂缓 | 算距离可能更快，但读数据、做过滤、选前 K 名都要自己维护。先看公版能快多少。 |
| 用二进制向量粗筛 | 暂缓 | 1,024 维按每维 1 位只占 128 字节，但第一轮漏掉的答案，精排也找不回来。还得多维护一份索引。 |

### 公版路线

**算得更快，得先保证找对范围。** 假设只搜已发布的笔记，全库前十恰好都是草稿。先取十条再删草稿，结果就是空的。先排除草稿，原来排第十一的正式稿就能排第一。这也是 `keen` 目前保留 [sqlite-vec 0.1.9](https://github.com/asg017/sqlite-vec/releases/tag/v0.1.9) 精确检索的原因。

| 公版方案 | 现在怎么选 | 能省什么，还差什么 |
| :--- | :--- | :--- |
| `sqlite-vec` 新版 | 继续用 `0.1.9` | `0.1.10-alpha.4` 的源码包缺文件 [#387](https://github.com/asg017/sqlite-vec/issues/387)。等稳定版能在五个平台构建、搜旧库再升。 |
| int8 并行计算 | 跟踪 AVX2 [#379](https://github.com/asg017/sqlite-vec/pull/379) 和 NEON [#377](https://github.com/asg017/sqlite-vec/pull/377) | 让 x86 和 ARM 一次算多维距离。还要能识别旧 CPU，自动换回通用算法 [#307](https://github.com/asg017/sqlite-vec/pull/307)。 |
| 跳过整块无关数据 | 跟踪 [#330](https://github.com/asg017/sqlite-vec/pull/330) | 一整块数据都不符合条件，就连这块的向量也不用读。只搜一小部分笔记时最值得测。 |
| 更快选出前 K 名 | 跟踪 [#378](https://github.com/asg017/sqlite-vec/pull/378) | 用堆保留目前最好的 K 条，省去反复扫描。分数相同时要保持原来的顺序。 |
| 提高 float32 计算精度 | 跟踪 [#376](https://github.com/asg017/sqlite-vec/pull/376) | 用 f64 累加，减少数值极大或极小时算错距离、排错顺序的风险。 |
| DiskANN [#348](https://github.com/asg017/sqlite-vec/pull/348) 和 IVF [#350](https://github.com/asg017/sqlite-vec/pull/350) | 等过滤修好 | 大库可以少扫很多向量，但部分版本会忽略 `rowid IN`。等行过滤和距离限制 [#308](https://github.com/asg017/sqlite-vec/issues/308)、[#316](https://github.com/asg017/sqlite-vec/pull/316) 都修好，再测快多少、漏多少。 |
| [sqlite-vector](https://github.com/sqliteai/sqlite-vector/tree/1.2.0) | 备选，尚未接入 | 它能把向量存得更小，但读写方式和 `vec0` 不同。先拿旧库副本试迁移，再比速度和漏检率。 |
| [Lindera 词典分词](https://github.com/lindera/lindera-sqlite) | 继续逐字检索 | 分词可能改善中日韩复合词检索，但要额外下载词典、重建全文索引。先用短词、专名和混写查询比较准确率。 |

### 哪些本地代码可以退役

| 可以删什么 | 等谁补上 | 什么时候删 |
| :--- | :--- | :--- |
| `scripts/musl-compat.h` 和强制引入参数 | sqlite-vec [#314](https://github.com/asg017/sqlite-vec/issues/314) | 去掉补丁后，Linux x86-64 和 ARM64 的 musl 静态包都能编译、运行。 |
| 结构分块前折叠内联图片的代码 | [text-splitter #1434](https://github.com/benbrandt/text-splitter/issues/1434) | 上游能跳过 `data:image`，原文行号、分块边界和 `text_hash` 都不变。默认 `window` 仍保留这项处理。 |
| 指定 `actions/checkout` 版本的配置 | [cargo-dist #2508](https://github.com/axodotdev/cargo-dist/pull/2508) 已合并 | 项目用的生成器默认输出 v7，五端打包和安装都跑通。 |
| 截断日志用的 `diaglog::floor_char_slice` | Rust 1.91 的 [`str::floor_char_boundary`](https://doc.rust-lang.org/std/primitive.str.html#method.floor_char_boundary) | 最低 Rust 版本升到 1.91，按字节截断时中文和表情仍然完整。 |

[怎样比较新旧方案的准确率、耗时和索引成本](docs/ARCHITECTURE.md#upgrade-and-retirement-criteria)

## 更新日志与许可

完整记录见[更新日志](CHANGELOG.md)。本项目采用 [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE)（`SPDX-License-Identifier: LicenseRef-MITNC-1.0`）。第 2 条列明排除对象与独立用户的使用条件。
