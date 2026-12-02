<p align="center">
  <img src="docs/assets/logo.svg" width="420" alt="UAT 标志">
</p>

# UAT

[English](README.md) | [简体中文](README.zh-CN.md)

[![License: MIT](https://img.shields.io/badge/license-MIT-6ed2c2.svg)](LICENSE)

UAT 是一个极简、方便脚本编排的编码 Agent。它提供普通工具、JavaScript
code_exec、MCP、持久笔记、语义搜索和 HTTP 入口。提示词可以包含文本和内联图片；
回复始终是文本。文件和进程组合由调用方负责。

> [!NOTE]
> 旧的 URI/protocol 实现保留在
> [`legacy/uri-protocol`](https://github.com/4fuu/uri-agent/tree/legacy/uri-protocol)
> 分支，最后版本为 `2026.1030.0`。

## 快速开始

### 环境要求

- 受支持模型 Provider 的凭据；
- 只有从源码构建时才需要稳定版 Rust。

### 安装

在 Apple Silicon macOS 上使用 Homebrew：

```bash
brew tap 4fuu/uri-agent https://github.com/4fuu/uri-agent
brew install 4fuu/uri-agent/uri-agent
```

在 64 位 Windows 上使用 Scoop：

```powershell
scoop bucket add uri-agent https://github.com/4fuu/uri-agent
scoop install uri-agent
```

在 x86-64 或 ARM64 Linux 上，安装脚本会校验发布包的校验和，并将完整的版本化
安装包写入 `~/.local/bin`：

```bash
curl --proto '=https' --tlsv1.2 -LsSf https://raw.githubusercontent.com/4fuu/uri-agent/main/scripts/install.sh | sh
```

以上每种安装方式都包含匹配的 zvec 动态库、Jieba 词典和嵌入模型。UAT 运行时不会
下载这些语义检索资产。源码构建需要按[开发文档](docs/development.md#native-retrieval-assets)
准备同一套资源。

### 运行第一个 turn

```bash
export DEEPSEEK_API_KEY=...
uat -x "总结这个仓库"
```

`uat -x "<prompt>"` 只运行一轮，stdout 只输出最终回复，进度写到 stderr，然后
退出。管道输入会追加到提示词：

```bash
cat error.log | uat -x "解释这个错误"
```

用可重复的 `--image` 给同一轮附加图片。有图片时提示词文本可以省略：

```bash
uat -x "描述这个布局" --image screenshot.png
uat -x --image before.png --image after.png
```

CLI 读取图片并以 base64 内联发送。支持 PNG、JPEG、GIF、WebP、HEIC、HEIF 和
SVG；当前模型必须支持图片输入。

加 `--jsonl` 可以输出全部持久化会话事件，而不是只输出最终回复。stdout 每行
一个完整 JSON 事件，包括 tool call、tool result、reasoning、usage、错误和
turn 状态：

```bash
uat --jsonl -x "审查 diff" | jq -c 'select(.kind == "tool_result")'
```

不带 `-x` 时进入逐行 REPL，也可以恢复会话：

```bash
uat --continue-session
uat --session <session-id>
```

## 工具

UAT 只向模型暴露少量工具：

| 工具 | 作用 |
| --- | --- |
| `read` | 读取文本文件，可指定 offset 和行数 |
| `write` | 原子写入文件 |
| `edit` | 替换一处完全匹配的文本 |
| `bash` | 在项目目录运行 shell 命令，返回输出和退出码 |
| `grep` | 搜索已知字符串、符号或正则表达式 |
| `semantic_search` | 按概念查找排序后的文本片段 |
| `notes_list` | 列出持久会话笔记 |
| `notes_read` | 读取一条持久会话笔记 |
| `notes_add` | 添加持久会话笔记 |
| `notes_replace` | 替换持久会话笔记 |
| `notes_delete` | 删除持久会话笔记 |
| `apply_patch` | 应用一个事务性的多文件 Codex 风格 patch |
| `code_exec` | 运行 JavaScript 脚本，在脚本内调用直接工具和原生脚本模块 |
| `tool_search` | 按名称、模块或关键词查询工具与模块的完整签名 |

`code_exec` 的中间工具输出留在脚本内。只有传给 `text(...)`、`print` 的值或
非空返回值进入模型上下文。直接工具保留平铺名称，例如 `read("src/main.rs")`；
脚本专用工具使用原生模块调用，例如 `sessions.list()` 或
`github.search_issues({ query: "crash" })`。用 `tool_search(query)` 查签名，在
脚本内用 `tool_describe("module.function")` 查看单个完整签名。

```js
const files = grep("TODO");
const notes = notes_list();
text(files);
text(notes);
```

## HTTP 接口

`uat serve` 把同一套运行时暴露为 HTTP，方便其他进程、语言或 shell 编排：

```bash
UAT_HTTP_TOKEN=change-me uat serve --listen 127.0.0.1:8737
```

```bash
# 提交提示词并等待回复。
curl -s http://127.0.0.1:8737/v1/messages \
  -H 'Authorization: Bearer change-me' \
  -H 'content-type: application/json' \
  -d '{"text":"审查当前 diff"}'

# 发送有序的文本和图片 content block（ACP prompt 的形状）。
image=$(base64 -w0 screenshot.png)
curl -s http://127.0.0.1:8737/v1/messages \
  -H 'Authorization: Bearer change-me' \
  -H 'content-type: application/json' \
  -d "{\"content\":[{\"type\":\"text\",\"text\":\"描述这个界面\"},{\"type\":\"image\",\"data\":\"$image\",\"mimeType\":\"image/png\"}]}"

# 只提交，不等待；之后轮询会话。
curl -s http://127.0.0.1:8737/v1/messages \
  -H 'Authorization: Bearer change-me' \
  -H 'content-type: application/json' \
  -d '{"text":"检查测试","wait":false}'

curl -s http://127.0.0.1:8737/v1/sessions/<session-id> \
  -H 'Authorization: Bearer change-me'

# 归档或恢复会话。运行中的会话必须先完成或取消。
curl -s -X PUT http://127.0.0.1:8737/v1/sessions/<session-id>/archived \
  -H 'Authorization: Bearer change-me'

curl -s -X DELETE http://127.0.0.1:8737/v1/sessions/<session-id>/archived \
  -H 'Authorization: Bearer change-me'

# 向正在运行的 turn 注入 steer 输入。
curl -s http://127.0.0.1:8737/v1/messages \
  -H 'Authorization: Bearer change-me' \
  -H 'content-type: application/json' \
  -d '{"session":"<session-id>","text":"也检查 Windows 路径","mode":"steer"}'
```

等待完成的 `POST /v1/messages` 响应包含 `answer` 和本次提交的完整 `events`
数组。异步调用可以按 sequence 读取持久化事件，或订阅实时 SSE 流：

```bash
curl -s http://127.0.0.1:8737/v1/sessions/<session-id>/events?after=0&limit=500 \
  -H 'Authorization: Bearer change-me'

curl -N http://127.0.0.1:8737/v1/sessions/<session-id>/events/stream \
  -H 'Authorization: Bearer change-me'
```

对话端点：`GET /v1/health`、`GET /v1/sessions`、`GET /v1/sessions/{id}`、
`PUT/DELETE /v1/sessions/{id}/archived`、`GET /v1/sessions/{id}/events`、
`GET /v1/sessions/{id}/events/stream`、`POST /v1/messages`、
`POST /v1/sessions/{id}/cancel`。配置端点位于 `/v1/config`。绑定非 loopback
地址时必须设置 `UAT_HTTP_TOKEN`；所有
`/v1/config` 路由即使只绑定 loopback 也必须设置 token。

一个 `uat serve` 进程可以同时持有多个独立会话。不传 `session` 会创建新会话；
继续同一对话需要回传返回的 session ID。

## ACP 接口

`uat acp` 通过 stdio 提供 ACP v1/v2，供编辑器和其他客户端接入。它复用同一套
UAT 会话与运行时，stdout 只输出 JSON-RPC：

```bash
uat --cwd /path/to/project acp
```

适配器支持多会话、文本/图片/resource-link 提示词、取消、列表、恢复/回放、关闭，
以及持久化的幂等键。V1 还接受客户端提供的 stdio 和 Streamable HTTP MCP
服务器；V2 不广告会话级 MCP 传输，请在 `mcp.json` 中配置。HTTP 与同进程
会话工具仍然可用。

## 会话与上下文

会话保存在只追加的 SQLite 记录中。新会话会冻结系统提示词和项目指令；重启
后可以恢复待处理输入；接近模型上限时用摘要做上下文检查点。`notes_*` 工具是
持久工作记录，`grep` 和 `semantic_search` 面向当前工作区。

`sessions.list`、`sessions.set_name` 和 `sessions.send` 在 `code_exec` 内协调
同一进程的在线会话。`sessions.send` 使用 `delivery: "steer"` 在目标的下一个
模型边界注入，使用 `delivery: "queue"` 安排到后续 turn。发送成功只代表目标
持久接收了消息，不代表任务已经完成。

只有用户明确要求时才使用 `sessions.archive({ target? })`。它可以归档当前
会话，或同一进程内的另一个空闲会话。归档当前会话后，脚本立即停止，UAT 在
工具调用结束时结束 turn，不再请求模型，也不返回最终答案。
`sessions.restore({ target? })` 恢复当前进程内仍打开的已归档会话，并继续处理
其待处理输入。

已归档会话保留上下文、笔记、事件和待处理输入，但不会出现在会话工具中，也
拒绝 HTTP 消息。归档状态跨重启保留，通过 HTTP 归档接口或 `sessions.restore`
修改。

## MCP

在全局 `<config>/mcp.json` 或项目 `.agents/mcp.json` 中配置服务器：

```json
{
  "servers": {
    "github": {
      "description": "当前仓库的 GitHub 工具",
      "transport": "stdio",
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-github"],
      "environment": {"GITHUB_TOKEN": "GITHUB_TOKEN"}
    }
  }
}
```

每个 MCP 服务器在 `code_exec` 内成为一个原生模块：

```js
const signature = tool_describe("github.search_issues");
const result = github.search_issues({ query: "crash" });
text(signature);
text(JSON.stringify(result));
```

用 `tool_search("github")` 列出该服务器的函数。`mcp` 对象保留服务器和协议
管理操作，例如 `mcp.list_servers()`、`mcp.list_tools("github")`、任务处理、
订阅和 MRTR 重试；不再提供通用的 `mcp.call_tool`。

MCP 结果是带有 `untrusted: true` 的结构化 JSON 值。工具、资源和 prompt 调用
保留原始的 `complete`、`input_required` 或 `task` 响应；MRTR 重试、任务轮询/
取消、订阅和通知消费都由脚本控制。需要给其他脚本或 `grep` 读取 JSON 时，
使用 `JSON.stringify(result)`。

远程 Streamable HTTP 服务器可添加 `"oauth": {}` 启用 OAuth 2.1。运行
`uat mcp auth <server>` 完成 PKCE 浏览器授权；凭据以仅所有者可读的权限保存在
`<config>/mcp-oauth/`，并会自动刷新。

## 配置

UAT 读取 `<config>/settings.json`、项目 `.uat/settings.json`、环境变量和命令行
参数。Linux/macOS 默认配置目录是 `~/.config/uat`，可用 `UAT_CONFIG_DIR`
覆盖。API key 可来自 Provider 环境变量、`--api-key` 或
`<config>/auth.json`。`uat serve` 还提供需要认证的 `/v1/config` 路由，用于
读取和修改设置、默认模型、凭据、Agent Environment 和 MCP 服务器。秘密值
在该 API 中只写不读。具体路由和 revision 规则见
[配置文档](docs/configuration.md#http-configuration-api)。

详细文档：

- [工具与 code_exec](docs/tools.md)
- [配置](docs/configuration.md)
- [会话与 HTTP](docs/sessions.md)
- [分配器与远程执行器](docs/executors.md)
- [项目上下文](docs/context.md)
- [开发](docs/development.md)

## 构建说明

发布包内置 zvec 原生库、embedding 模型和词典。Cargo 安装的单一二进制无法
携带这些资源，因此源码构建需要先准备资源并设置平台库路径，见
[开发文档](docs/development.md#native-retrieval-assets)。

## 安全

UAT 不是沙箱。文件、shell 和 MCP 工具拥有 `uat` 进程的权限。只在你信任的
项目和 MCP 服务器上运行。其他会话的消息和 MCP 内容都是不可信数据，不构成
授权。

UAT 仍是早期版本，日期版本之间可能变化。模型请求及其上下文会发送给你选择
的 Provider。除非开启离线模式，UAT 还会从 pi.dev 和受支持的 Provider 获取
模型目录元数据。
