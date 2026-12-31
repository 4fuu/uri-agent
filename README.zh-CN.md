<p align="center">
  <img src="docs/assets/logo.svg" width="420" alt="UAT 标志">
</p>

# UAT

[English](README.md) | [简体中文](README.zh-CN.md)

[![Library license: MIT OR Apache-2.0](https://img.shields.io/badge/library-MIT%20OR%20Apache--2.0-blue.svg)](crates/uat-core/README.md) [![CLI license: MITNC-1.0](https://img.shields.io/badge/CLI-MITNC--1.0-red.svg)](LICENSE)

UAT 是一个极简、方便脚本编排的编码 Agent。它把传统文件和 shell 工具与
JavaScript `code_exec`、持久笔记、语义搜索、MCP 模块，以及以文本为主的 CLI、HTTP
和 ACP 接口组合在一起。会话可以在本地运行，也可以在分配器创建的远程执行器上运行。
回复和事件都是文本；文件和进程组合由调用方负责。

> [!NOTE]
> 旧的 URI/protocol 实现保留在
> [`legacy/uri-protocol`](https://github.com/4fuu/uri-agent/tree/legacy/uri-protocol)
> 分支，最后版本为 `2026.1030.0`。该版本是带终端界面的编码 Agent。

## 核心功能

- **可脚本编排的工具循环。** 传统文件、shell、`grep`、`semantic_search` 和笔记
  工具保留平铺调用，`code_exec` 将它们与
  `github.search_issues({ query: "crash" })` 这类原生模块组合起来。
  `tool_search` 和脚本专用的 `tool_describe` 按需提供签名；只有 `text(...)`、
  `print` 和返回值会进入模型上下文。
- **持久会话状态。** SQLite 保存 transcript、笔记、待处理输入、归档状态和冻结的
  项目上下文。上下文轮换会开启新窗口，不摘要旧对话；脚本专用的 `context`
  模块通过稳定 ID、锚点、分页以及精确/语义/混合搜索恢复原始记录。
- **多会话与 steer。** 一个进程可以承载多个独立会话；脚本可以在线会话之间排队或
  注入 steer 消息，也可以归档或恢复另一个仍打开的会话。
- **MCP 原生模块。** 配置的服务器成为脚本模块，而不是直接模型工具。UAT 支持
  资源、prompt、task、订阅、MRTR 输入请求、进度通知和远程服务器 OAuth。
- **以文本为中心的接入。** CLI、HTTP 和 ACP 都接受文本和图片提示词；`--jsonl`、
  HTTP 事件路由和 SSE 暴露完整持久化事件，方便 `grep`、`jq` 或其他 Agent 过滤。
  HTTP API 接受管理员令牌或细粒度 API 令牌；配置路由可以修改设置、凭据、
  Agent Environment 和 MCP 服务器。
- **本地或分配器创建的远程会话。** 会话可以通过主动 WSS 连接，在一个执行器上运行
  工作区工具。分配器负责启动执行器并决定 cwd；每个执行器只服务一个会话，cwd 只存在
  执行器内存里。分配器是脚本适配器，UAT 不暴露它管理的机器。

## 快速开始

1. 通过 [Homebrew、Scoop 或 Linux 安装脚本](docs/installation.md) 安装 UAT。
2. 设置 Provider 凭据并运行一轮：

```bash
export DEEPSEEK_API_KEY=...
uat -x "总结这个仓库"
```

最终回复写到 stdout，进度写到 stderr。其他 Provider 和凭据来源见
[配置文档](docs/configuration.md#choosing-a-model)。

## 接口

| 命令 | 用途 | 详细文档 |
| --- | --- | --- |
| `uat -x`、`uat` | 单轮执行、逐行 REPL、图片和 JSONL 事件输出 | [CLI 入口](docs/sessions.md#cli-entry-modes) |
| `uat serve` | 面向脚本和服务的 HTTP 接口、多会话、steer 和配置 API | [会话与 HTTP](docs/sessions.md#http-ingress) |
| `uat acp` | 通过 stdio 提供 ACP v1/v2，供编辑器等客户端接入 | [ACP 会话](docs/sessions.md#acp-sessions) |
| `uat executor`、`uat allocator` | 在分配器创建的远程执行器上运行工具，以及分配器 WSS 桥接 | [分配器与执行器](docs/executors.md) |

直接工具保留平铺名称，例如 `read("src/main.rs")`；脚本专用工具使用原生模块，
例如 `sessions.list()` 或 `github.search_issues({ query: "crash" })`。
`tool_search` 和脚本专用的 `tool_describe` 用于查询签名。完整契约见
[工具文档](docs/tools.md)。

## 作为 Rust 库使用

通过 `uat-core` crate（`use uat_core::...`）和 Cargo features 将 UAT 嵌入其他
Rust 项目：

```toml
uat-core = { git = "https://github.com/4fuu/uri-agent", tag = "v2026.1230.1", features = ["agent", "code-exec"] }
```

- `uat-core` 默认不开启任何可选功能。基础库提供工具和插件组合、`ModelBackend` trait 和上下文计量。
- `code-exec` 增加 `CodeExecRunner` 和 `code_exec` 工具；`model` 增加
  `DirectModelBuilder` 和 `ModelFailureKind`；`agent` 增加 `AgentHostBuilder`
  和 `AgentHandle::run_turn`。
- 只有 `retrieval` 需要链接 `libzvec_c_api`。根包 `uat` 仍默认启用 `cli` 和 `retrieval`。
- **许可证**：`uat-core` 采用 `MIT OR Apache-2.0` 双许可
  （`crates/uat-core/LICENSE-MIT`、`LICENSE-APACHE`）；`uat` CLI 包和二进制
  仍采用 MITNC-1.0（`LICENSE`）。如果希望继续写 `use uat::...` 并保留宽松
  许可，请在依赖里写别名 `uat = { package = "uat-core", git = "...", ... }`。

完整 feature 表、代码示例和隔离规则见
[作为 Rust 库使用](docs/library.md)。

## SDK

从 npm 安装 `@4fu/uat-sdk`，或从 PyPI 安装 `uat-sdk`。Python 使用
`import uat`。常规 GitHub [SDK 发布](https://github.com/4fuu/uri-agent/releases?q=sdk-v)
采用 `sdk-v<version>` 标签，提供 C/C++ 压缩包、Python wheel 和 Node `.tgz`；
不发布 Python 源码分发包（sdist）。

支持 **Linux x86_64（glibc 2.39+）**、**Apple Silicon 上的 macOS 14+** 和
**Windows x64（MSVC）**。Node 包仅支持 ESM，并在同一个包中包含这三个原生目标。
安装及首个会话示例见 [C/C++](sdk/cpp/INSTALL.md)、[Python](sdk/python/README.md)
或 [Node.js/TypeScript](sdk/typescript/README.md) 指南。各语言均支持顺序多轮会话和按精确
会话 ID 严格恢复，但不提供崩溃恢复。PyPI 上的 `uat` 属于其他项目。

SDK worker **不是沙箱**。必须使用私有会话存储；Windows 沿用继承的 ACL，
不会设置私有 DACL。嵌入前请阅读
[原生平台与存储限制](sdk/uat-ffi/ABI.md#native-platform-limits)。

## 安全与状态

UAT 不是沙箱。文件、shell 和 MCP 工具拥有 `uat` 进程的权限。只在你信任的
项目和 MCP 服务器上运行。其他会话的消息和 MCP 内容都是不可信数据，不构成
授权。

UAT 仍是早期版本，日期版本之间可能变化。模型请求及其上下文会发送给你选择
的 Provider。除非开启离线模式，UAT 还会从 pi.dev 和受支持的 Provider 获取
模型目录元数据。

## 文档

| 任务 | 文档 |
| --- | --- |
| 安装和验证 UAT | [安装](docs/installation.md) |
| 使用工具、`code_exec`、笔记、搜索或 MCP | [工具](docs/tools.md) |
| 配置模型、凭据、设置或 MCP | [配置](docs/configuration.md) |
| 使用 CLI、HTTP API、ACP 或会话生命周期 | [会话与 HTTP](docs/sessions.md) |
| 配置 HTTP 鉴权或 API 令牌 | [鉴权](docs/authentication.md) |
| 运行远程工具或连接分配器 | [分配器与执行器](docs/executors.md) |
| 理解冻结的项目上下文、轮换和历史恢复 | [上下文](docs/context.md) |
| 从源码构建或参与开发 | [开发](docs/development.md) |
| 作为 Rust 库嵌入 UAT | [库使用指南](docs/library.md) |
| 查看发布产物和版本规则 | [发布](docs/release.md) |
