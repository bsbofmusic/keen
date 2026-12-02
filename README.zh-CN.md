<div align="center">

# keen

**纯 Rust、单文件、严格只读的 Markdown / MCP 混合检索小钢炮。**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=f0883e)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-3fb950?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-Official%20rmcp%20SDK-a371f7?style=flat-square)](#mcp-接入)

[English](README.md) · **简体中文** · [完整架构与参数手册](docs/ARCHITECTURE.md)

</div>

`keen` 把任意本地 Markdown 目录（Obsidian 笔记库、第二大脑、技术文档、聊天与会话归档）变成一套极轻、极稳的 **关键词（BM25F）+ 语义向量（`sqlite-vec`）+ 可选重排** 混合搜索引擎，同时提供 CLI 与官方 MCP 接口：**无后台守护进程、闲置 0 MB 内存、绝不修改你的原笔记**。

```mermaid
flowchart LR
    V["Markdown 笔记库 (严格只读)"] --> S["ignore + serde-saphyr + pulldown-cmark"]
    S --> DB[("分库单文件 SQLite<br/>FTS5 BM25F + sqlite-vec + 双链边表")]
    DB --> F["34 项检索机制<br/>一键满血 / 18 项独立开关 / 重排"]
    F --> C["CLI 与官方 rmcp MCP"]
```

## 核心亮点

- **零常驻进程，极低资源占用**：14 MB 纯静态 `static-pie` 单文件二进制（无动态库依赖，通吃 Ubuntu / Debian / Rocky / Alpine）。**闲置 0 MB 内存**，在 2 核 4 GB VPS 上跑 56 次并发压测峰值 RSS 仅 **16.1 MB**。
- **对原笔记 100% 只读**：所有派生索引按集合物理隔离为独立 SQLite 文件，享 ACID 事务保护，单库损坏不连坐其他库。
- **开箱一键满血（`full_blood = true`）**：总开关一开即拉满全部 18 项已接线机制（共 34 项引擎行为）；关掉后可按 `0/1` 或 `true/false` 独立开关每一项机制。
- **无守护进程的全自动追平（`auto_sync`）**：查询前在进程内按冷却期与时间预算自动增量同步新笔记与 `[[双链]]`，无需外挂定时器，零 `inotify` 句柄坑，且保证 MCP `stdio` 零污染。
- **专为中文与无空格长句深度优化**：逐字切分 + 短语邻接 + 稀有度优先二元回退，彻底根治 SQLite FTS5 搜不到两字中文词和无空格长句的老大难问题。
- **兼容任意模型，支持完全离线**：原生对接任意 OpenAI 兼容 Embedding / Rerank 接口（百炼、OpenAI、硅基流动、本地 Ollama / vLLM），也可 `--mode lexical` 一键切纯机械检索（0 API 消耗）。

## 真实生产压测数据

实测环境：**2 vCPU / 3.8 GiB VPS**，真实双语知识库 **21,073 篇文档 / 458,872 个块**：

| 实测场景 | 成绩 | 说明 |
| :--- | :--- | :--- |
| **单次纯词法检索**（`--mode lexical`） | **17 ms** | 纯 BM25F，零外部 API 调用、零费用 |
| **8 并发纯词法压测**（40 次跨库查询） | **355 ms 中位**（17.7 QPS） | 40/40 零报错、零 SQLite 锁表 |
| **4 并发 18/18 满血压测**（16 次混合查询） | **556 ms 中位**（4.8 QPS） | BM25F + 向量 + 重排 + 双链 + 同义词全开 |
| **改头不改正文增量刷新**（20.9 万块分库） | **~57,000 块/分钟** | `chunk_id` 差分 + 关联点查，零向量重算 |
| **内存与产物体积** | **0 MB 闲置 / 16.1 MB 峰值** | 14 MB 静态 musl 单文件，无外部运行时依赖 |

## 三步快速上手

### 1. 安装

直接从 [Releases](https://github.com/bsbofmusic/keen/releases/latest) 下载静态 Linux x86_64 二进制：

```bash
curl -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-linux-x86_64 -o ~/.local/bin/keen
chmod +x ~/.local/bin/keen
keen --version
```

或源码编译（Rust 1.90+）：

```bash
cargo install --path crates/keen-cli
```

### 2. 配置（`~/.config/keen/config.toml`）

```toml
[provider]
kind = "none" # 接入语义向量改为 "openai-compatible"，配好 base_url / model / api_key_file

[search]
full_blood = true # 1/true 一键满血；0/false 交还给 18 项独立小开关

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
```

### 3. 建库与检索

```bash
# 构建派生索引（对原笔记 100% 只读）
keen index

# 满血混合检索（开启 auto_sync 后新增/修改笔记自动追平）
keen search --query "记忆库架构" --filter "status == 'stable'"

# 极速纯机械检索 + 精确短语与排除语法
keen search --query '"记忆生命周期" -草稿' --mode lexical

# 单文件外科手术式定向重算（不连坐同库其他文档）
keen index --collection notes --path concepts/example.md --force

# 全状态自报与健康自检（展示 34 项机制 + 18 项开关 + 版本号）
keen status
keen doctor
```

## MCP 接入

`keen mcp` 基于官方 Rust MCP SDK（`rmcp`）暴露 5 个只读工具（`keen_search`、`keen_get`、`keen_metadata`、`keen_status`、`keen_doctor`），自动生成 JSON Schema，可直接接入 Claude Code、Cursor、Windsurf 或 AgentGateway：

```json
{
  "mcpServers": {
    "keen": {
      "command": "/home/user/.local/bin/keen",
      "args": ["mcp"]
    }
  }
}
```

## 内置机制速览（34 项机制 / 18 项独立开关）

- **混合召回与融合**：多字段加权 BM25F、`sqlite-vec` 向量检索（MRL + `int8`/`f32`）、RRF 合并与凸组合打分、可选重排器 + `margin_bypass` 聪明跳过。
- **防幻觉与精准过滤**：`"精确短语"` 与 `-排除词` 双臂对称生效、离题低置信度信号（`off_topic_signal`）、`autocut` 悬崖截断、MMR 多样性、单文档配额、`keen miss` 零命中链路诊断。
- **知识图谱与个性化**：零重嵌 `backlink_boost`（解析 `[[双链]]` 与 frontmatter `sources`，对数阻尼封顶 `+0.05`）、业务日期时效衰减（不被批量重洗 `mtime` 误导）、可配 `[synonyms]` 个人同义词表、SQL 下推元数据过滤。
- **工程韧性**：内容寻址 `vhash` 去重、同轮幂等 + 连续报错熔断防 Bug 空转、`keen prune` 孤儿索引清理、每周 Dependabot 自动跟踪上游公版更新。

完整配置项、中文分词原理、公版依赖台账与架构不变量详见 **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)**。

## 开源协议

[MIT](LICENSE)
