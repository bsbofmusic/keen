<div align="center">

<img src="docs/assets/keen-logo.svg" width="92" height="92" alt="keen logo" />

# keen

**给你的本地 Markdown 文件夹装上一把极快的搜索刀。人敲命令行搜，AI Agent 靠 MCP 搜。**

[![Release](https://img.shields.io/github/v/release/bsbofmusic/keen?style=flat-square&color=ea580c)](https://github.com/bsbofmusic/keen/releases/latest)
[![License: MIT](https://img.shields.io/badge/License-MIT-3fb950?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-1.90%2B-58a6ff?style=flat-square&logo=rust)](Cargo.toml)
[![MCP](https://img.shields.io/badge/MCP-stdio%20就绪-a371f7?style=flat-square)](#接入你的-ai-agentmcp)

[English](README.md) · **简体中文** · [架构与完整参考](docs/ARCHITECTURE.md)

</div>

传统的本地搜索（`grep`、`ripgrep`）只认死字眼，稍微忘了当初怎么写的，就什么也搜不出来。而市面上的重型 RAG 或记忆平台虽然懂语义，却动辄要求你装 Docker、养 PostgreSQL，或者挂着后台常驻进程吃掉几个 GB 内存。

**`keen` 站在最克制的中间点：** 把你手头现成的 Markdown 文件夹（Obsidian 笔记库、项目文档、导出的聊天与会话归档）直接变成秒开可搜的本地索引。

- **笔记永远属于你：** 对你的 `.md` 文件夹 100% 只读。索引只是放在本地 SQLite 里的派生缓存，删掉随时重建，绝不把数据锁进黑盒数据库。
- **单文件、零常驻、零内存负担：** 只有一个十几 MB 的原生可执行文件，覆盖 Linux、macOS 和 Windows。用完即退，平时 **0 MB 内存常驻**。
- **不花钱离线也能用，接模型立刻满血：** 零配置、不填 API Key 就能免费跑离线关键词与元数据检索；填上任意 OpenAI 兼容的 Embedding / Rerank 接口（云端或本地 Ollama/vLLM），立刻解锁语义理解与精准重排。
- **为 AI Agent 而生，绝不抢主模型的活：** 不在搜索引擎里硬塞几 GB 的本地小 LLM 替你瞎思考。思考和扩词交给上游强模型，自己专注把召回精度、速度和防幻觉护栏做到极致。

---

## 30 秒上手

### 1. 安装

macOS / Linux：

```bash
curl --proto '=https' --tlsv1.2 -fsSL https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.sh | sh
```

Windows（x86-64 PowerShell）：

```powershell
irm https://github.com/bsbofmusic/keen/releases/latest/download/keen-cli-installer.ps1 | iex
```

Linux（`x86_64` / `aarch64` 静态 musl）、macOS（Intel / Apple Silicon）与 Windows 五端原生包及 SHA-256 校验文件均可在 [最新 Release 页面](https://github.com/bsbofmusic/keen/releases/latest) 获取。也可以直接源码编译：`cargo install --locked --path crates/keen-cli`（需 Rust 1.90+）。

### 2. 指一个目录，立刻开搜

```bash
keen init --path "$HOME/notes"
keen search --query "现金流"
```

`keen init` 会自动生成配置并建好离线关键词索引，装完马上就能搜；对同一目录重复执行也是安全、增量的。

### 3. 接入你的 AI Agent（MCP）

`keen mcp` 基于官方 Rust MCP SDK（`rmcp`）提供 5 个纯只读工具（`keen_search`、`keen_get`、`keen_metadata`、`keen_status`、`keen_doctor`），标准输出零污染。复制到 Claude Code、Cursor、Codex 或任意 MCP 宿主即可：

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

*（如果 MCP 宿主没有继承终端 `PATH`，把 `command` 写成 `keen` 可执行文件的绝对路径即可。）*

---

## 两种开法，丰俭由人

随时可在配置文件里切换，也可以在单次搜索时用 `--mode` 指定：

| | 免费离线模式（`--mode lexical`） | 满血混合模式（`full_blood = true`） |
| :--- | :--- | :--- |
| **花费与门槛** | **0 元**，无需 API Key，纯断网可用 | 接任意 OpenAI 兼容的 Embedding / Rerank 接口（云端或本地 Ollama） |
| **实际体感** | 像带脑子的 `ripgrep`：支持 `"精确短语"`、`-排除词`、YAML 属性过滤、`[[双向链接]]` 加权 | 忘了原词也能按意思捞出核心笔记，自动精排，并在偏题时提醒 Agent 别瞎编 |
| **实盘速度（2.1 万篇 / 45 万切片）** | 单次查询 **17 ms** · 峰值内存 **16.1 MB** | 4 并发满血 **556 ms p50** |

---

## 日常高频命令

```bash
# 按 YAML 文件头元数据精准筛选（已下推至 sqlite-vec 原生前筛）
keen search --query "架构" --filter "status == 'stable' && has:tags"

# 原文精确短语与排除词（对照原文校验，搜 "C++" 绝不误中普通 C）
keen search --query '"C++" -草稿' --mode lexical

# 改完单篇笔记，精准重索引这一个文件
keen index --collection notes --path concepts/example.md --force

# 一键体检：查看索引覆盖率、生效开关与最近诊断
keen status && keen doctor
```

---

## 极简配置

默认配置与索引位置：Linux / macOS 位于 `~/.config/keen/config.toml` 与 `~/.local/state/keen`；Windows 位于 `%APPDATA%\keen` 与 `%LOCALAPPDATA%\keen`。均可通过 `KEEN_CONFIG` 和 `KEEN_INDEX_DIR` 覆盖。

```toml
[provider]
kind = "none"          # 默认零费用离线；改成 "openai-compatible" 即可开启语义与重排

[search]
full_blood = true      # true = 一键拉满所有已接线能力；false = 单独微调 18 项独立开关

[[collections]]
name = "notes"
path = "/path/to/your/markdown-vault"
include_by_default = true
```

想细调切块策略、向量量化（`int8` / `f32`）、时间衰减半衰期、同义词或全部 18 项独立开关，详见 **[docs/ARCHITECTURE.md](docs/ARCHITECTURE.md)**。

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
5. **退役自研 CJK 混合分词器（`tokenize.rs`）**：追踪 [`lindera/lindera-sqlite#91`](https://github.com/lindera/lindera-sqlite/issues/91)。待上游解决嵌入式轻量词典与静态跨平台编译体积问题后，评估替换自研分词层。
6. **解除 `cargo-dist` 版本锁定（`dist-workspace.toml`）**：待 `cargo-dist 0.34.1+` 修复生成非法 `$/.github` reusable workflow 路径的 bug 后，解除 `0.33.0` 临时锁定。

---

## 更新日志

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
- **v0.4.0**：详见 [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#v040)。

</details>

## 开源协议

[MIT](LICENSE)
