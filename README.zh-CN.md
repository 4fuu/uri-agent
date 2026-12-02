<p align="center">
  <img src="docs/assets/logo.svg" width="420" alt="UAT 标志">
</p>

# UAT

[English](README.md) | [简体中文](README.zh-CN.md)

[![License: MIT](https://img.shields.io/badge/license-MIT-6ed2c2.svg)](LICENSE)

UAT 是一个极简、方便脚本编排的编码 Agent。它把传统文件和 shell 工具与
JavaScript `code_exec`、持久笔记、语义搜索、MCP 模块，以及以文本为主的 CLI、HTTP
和 ACP 接口组合在一起。会话可以在本地运行，也可以把工作区工具绑定到远程执行器。
回复和事件都是文本；文件和进程组合由调用方负责。

> [!NOTE]
> 旧的 URI/protocol 实现保留在
> [`legacy/uri-protocol`](https://github.com/4fuu/uri-agent/tree/legacy/uri-protocol)
> 分支，最后版本为 `2026.1030.0`。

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
| `uat executor`、`uat allocator` | 远程工作区工具，以及通过主动 WSS 连接管理机器生命周期 | [分配器与执行器](docs/executors.md) |

直接工具保留平铺名称，例如 `read("src/main.rs")`；脚本专用工具使用原生模块，
例如 `sessions.list()` 或 `github.search_issues({ query: "crash" })`。
`tool_search` 和脚本专用的 `tool_describe` 用于查询签名。完整契约见
[工具文档](docs/tools.md)。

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
| 运行远程工具或通过分配器管理机器 | [分配器与执行器](docs/executors.md) |
| 理解冻结的项目上下文和压缩 | [上下文](docs/context.md) |
| 从源码构建或参与开发 | [开发](docs/development.md) |
| 查看发布产物和版本规则 | [发布](docs/release.md) |
