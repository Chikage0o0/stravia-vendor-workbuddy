# WorkBuddy Windows 5.13 双区隔离验证（2026-12-26）

## 样本和范围

| 更新清单 | 清单时间（UTC） | Windows x64 用户版 | 内嵌 CLI | 主请求工具数 |
| --- | --- | --- | --- | --- |
| [CN](https://www.workbuddy.cn/v2/update?platform=workbuddy-win32-x64-user) | 2026-12-16 20:45:41 | 5.13.2.46730741 | 2.185.0 | 21 |
| [Intl](https://www.workbuddy.ai/v2/update?platform=workbuddy-win32-x64-user) | 2026-12-24 16:24:05 | 5.13.4.47406245 | 2.185.0 | 22 |

安装包 SHA-256 均与清单一致。用 7-Zip 26.04 解开 NSIS 内的 `app-64.7z`，取 `versions/<版本>/resources/app.asar.unpacked/cli/dist/codebuddy-lite-wb.mjs`。`tests/fixtures/workbuddy-windows-{,intl-}main{,.repeat}.json` 记录各自下载 URL、摘要、程序与入口摘要及脱敏线缆数据。清单时间不代表正式公告日期。

通过临时 Nix 环境运行 Wine 11.0，使用 `scripts/capture_official_wine.py --print-prompt --cold-capture`，每次创建独立 HOME、Wine 前缀、网络命名空间和临时 CA，只有 loopback，禁用服务端 TLS ticket。运行的是随包 Electron 的 Node 模式，不是系统 Node、桌面 GUI 或 ACP。另用脚本临时副本在同样隔离条件下读取 `process.versions`、启用配置请求、返回合成工具调用及复用测试前缀。未登录、未向线上服务发送业务请求，不能由此推断真实账号可用性。

## A：启动、发现和流式请求（实跑）

两区 `process.versions` 都是 Electron 37.10.3、Node 22.21.1。去掉 `CODEBUDDY_REMOTE_CONFIG_DISABLED` 后均观察到 `GET /v3/config`，模拟端返回合成目录。标准冷连接采集关闭远端配置，第一个推理请求无工具，第二个才是带工具的 `main` / `conversation` 主请求。`POST /v2/chat/completions` 使用 gzip，HTTP/1.1，模拟端返回 SSE 与 `[DONE]`。两区主请求均含 `model`、`messages`、`tools`、`temperature`、`max_tokens`、`stream`、`stream_options`、`extra_vars`、`cache_retention`。

CN 从 5.13.1 升级，CLI 仍为 2.185.0；Intl 从 5.12.5 / 2.181.0 升级。两区均用 SDK 7.39.0。Intl 现在也在 `X-Agent-Type` 后发送 `X-Agent-Core: agent-cli` 和空 `X-Feature-Module`，`X-Agent-Purpose` 移至 `baggage` 后，`Authorization`、`X-User-Id` 移至 `User-Agent` 后。插件共用排序，不伪造缺少运行时来源的 `X-Agent-Runtime`、`x-codebuddy-request` 或内部遥测。

各区两次主请求的同连接 ClientHello 解析字段与原对应夹具逐项相同，包含套件、扩展顺序、组、签名算法、key share 描述、ALPN 和 padding；JA3 `71dc8c533dd919ae9f4963224a4ba8fd`，JA4 `t13d181000_5d04281c6031_78e6aca7449b`。`assets/workbuddy.json` 只更新来源，revision 保持 1。未测恢复连接。

### 模型和图片（静态核对，不是生图实抓）

`cli/product.json` 国内 58 行，默认 `auto`，文本生图标签见 `hunyuan-image-alpha`、`hunyuan-image-v3.0`，图片编辑标签见 `hunyuan-image-alpha-edit`；国际 30 行，默认 `default-model`，`gpt-image-2.5-sunburst` 同时带两类标签。随包目录不是账号目录，插件仍从配置的默认 agent 和图片标签发现模型，不写死列表。

两区 `app.asar` 均有 `ModelhubImageClient` 的 `/v2/images/edits` 去背景路径；本轮 lite 入口未找到完整的 `/v2/images/generations` 或 `/v2/images/edits` 字面量。不能用去背景代码证明通用生图线规。插件维持[历史 CLI 调查](workbuddy-image-cli.md)中的 JSON 生成与编辑契约（`model`、`prompt`、`size`，编辑附 `image` 数组），没有以 SDK 的通用 multipart 接口替代；新版生成、编辑、计费及真实模型权限均未验证。

## B、C：工具回传和历史分支（两区实跑）

模拟 SSE 首次主请求返回 `Read` 函数调用，目标为临时工作区合成文本。下一请求尾部为 `assistant`、`tool`，调用 ID 匹配，工具结果包含合成文件内容。两次 `X-Conversation-ID` 相同，均符合 UUIDv7 版本位。首轮 `extra_vars` 含 `initiator=user`、`interactionType=prompt`；工具回传时只见 `harnessMetadata`，两轮 `cache_retention=long`。插件没有该内部数据，不补造或接受客户端覆盖。

继续使用同一隔离前缀执行 `--continue`、`--continue --resume-session-at <合成历史消息 ID>`、`--continue --fork-session`。续接保留工具历史，指定历史位置后请求历史缩短，二者都保留原会话；fork 更换会话。另一次跳过截断直接 fork，保留工具历史且同样更换会话。所有主请求的 `baggage` 中 `codebuddy.session_id` 均与 `X-Conversation-ID` 一致。静态代码 `applyResumeSessionAtIfNeeded` 按消息 ID 截断并调用 `rotateContextWindow`；以下补测区分文件回滚、对话回退和 fork。

## D：回退第二轮后换提示词（两区实跑）

[脱敏序列](../tests/fixtures/workbuddy-windows-rewind.json)按主请求记录相等关系，不含原 ID。两区均用临时抓包脚本副本，沿用前述隔离和默认模型。首轮 U1 → A1；第二轮 U2 → `Write` 新建一行合成文件 → 工具结果 → A2。SSE 以 `reasoning_content` 返回合成思考，下一次请求的 assistant（含工具调用）以 `reasoning` 携带原文，未见 `reasoning_content`。以下仅统计带工具列表的主请求，不含辅助调用。

| 路径 | 新提示 U3 的历史（省略 system） | 会话 | 文件 |
| --- | --- | --- | --- |
| 同进程 `rewind`，目标为 U2，`CodeAndConversation` | 只有 U3，连 U1、A1 也未出现 | 原 ID | 已移除 |
| `--resume <原会话> --resume-session-at <A1>` | U1、A1、U3 | 原 ID | 保留 |
| 同上再加 `--fork-session` | U1、A1、U3 | 新 ID | 保留 |
| 仅 `--resume <原会话> --fork-session` | 两轮完整历史（含工具对）和 U3 | 新 ID | 保留 |

第一行用 `--print --input-format stream-json --output-format stream-json --verbose --replay-user-messages --permission-mode acceptEdits`，临时设置 `fileCheckpointingEnabled=true`。由随包 Electron 的 Node 子进程管道传递输入输出，等第二轮 `result` 后，以会话历史中 U2 的实际 ID（对应回显 user UUID，非 stdin 自填 UUID）发送 `control_request`，请求 `subtype=rewind`、`user_message_id=<U2>`、`scope=CodeAndConversation`。返回 `canRewind=true`、`historyRewound=true`、删除一行，确认文件消失后才发 U3。另用 `rewind_files` 控制请求先移除文件，再执行 `rewind` 的 `Conversation` 范围，U3 历史相同。不能把此结果解释为所有入口都清空历史；要明确保留第一轮，用第二行的 A1 截断点。后三行用独立 `--print` 进程在同一前缀依次从原会话重放，`applyResumeSessionAtIfNeeded` 的 `slice(0,n+1)` 包含目标消息。

每次主请求 `X-Conversation-ID` 等于 `baggage` 的 `codebuddy.session_id`，`X-Request-ID` 等于 `X-Conversation-Message-ID` 且每次更新。新用户回合更换 `X-Trace-ID`（等于 B3 和 `traceparent` 的 trace 部分）和 `X-Conversation-Request-ID`（等于 `X-Root-Request-ID`）；工具回传沿用该回合的 trace 和请求组，B3 span 与 `traceparent` 则更新。同进程流的 `baggage` 中 `codebuddy.conversation_request_id` 在第二轮和重发时仍是上一轮值，独立进程则与当次头一致；这不是 session ID 切换。

**静态与未验证边界。** 两区 lite 入口都将 `/rewind` 标为终端命令；`checkpoint_revert` 按检查点父消息移动历史指针，ACP `_codebuddy.ai/session/rollback` 的 `resend_edit` 分支解析编辑目标、写入回退标记并旋转上下文窗口。未找到 `/undo`、`--undo`、`--revert` 或 `--fork-from-turn` 命令，`/revert` 命中的是文件变更控制器路由。独立 `--rewind-files <U2>` 禁止同时带提示词；在 fork 对照之后另试两区均退出 1，未恢复文件，该组另有 TLS 握手解析失败，不纳入夹具。表中对照来自不含此操作的独立成功重跑。CN ACP stdio 未获初始化响应，HTTP `session/new` 未返回 200，未实抓 ACP 编辑、TUI 或桌面 GUI，不能据此推断这些入口保留几轮。

## 宿主映射

固定 SDK `54ffea6ce` 的 `guest.rs` 已提供 `ProviderSnapshot.operation_metadata: BTreeMap<String, Value>`，没有单独的强类型轨迹字段。新宿主 `stravia-core/src/plugin/trajectory.rs` 通过此映射注入数字 `trajectory_epoch` 和可选字符串 `execution_session_id`、`session_affinity`，无需升级依赖。epoch 是宿主轨迹标记，不代表每次历史截断。缺省或 0 保持原亲和键映射；正整数只映射执行会话，沿用原摘要域及 UUIDv7 位布局，不裸发宿主 UUID。缺少对应键或 epoch 非法时省略关联头。聊天与图片共享 `RequestContext`，不改变 canonical 历史。

`src/inference.rs` 只编码宿主交来的消息，不从旧请求补回工具对，也不根据历史缩短决定换会话。`tests/component_contract.rs` 在亲和键不变时验证保留 U1、A1 后替换 U2：会话 ID 和 baggage 会话键不变，请求 ID 更新，旧工具对不回流。若宿主将回退分配到另一执行会话并切换轨迹，现有逻辑会按分支处理；本次未运行真实宿主，无法从现有字段区分这种切换与显式 fork。不在插件中猜测裁剪位置、模拟文件操作或缓存上一轮 baggage。上表是默认模型抓包，不改变共享编码器的推理字段或 DeepSeek 专用回填规则。

会话保持和裁剪对齐，不代表逐头相等。`src/request_context.rs` 从宿主 `traceparent`、`root_request_id` 派生 trace 和根请求 ID，`X-Conversation-Request-ID` 则按推理调用生成，当前 baggage 使用当次值；不保证与根 ID 相等，也不跨两次独立推理复用请求组。是否换 trace 取决于宿主是否传入新 trace。不能为了复现 CLI 的工具回传或上一轮 baggage 而合并宿主同一根请求下的不同模型调用。
