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

继续使用同一隔离前缀执行 `--continue`、`--continue --resume-session-at <合成历史消息 ID>`、`--continue --fork-session`。续接保留工具历史，指定历史位置后请求历史缩短，二者都保留原会话；fork 更换会话。另一次跳过截断直接 fork，保留工具历史且同样更换会话。所有主请求的 `baggage` 中 `codebuddy.session_id` 均与 `X-Conversation-ID` 一致。静态代码 `applyResumeSessionAtIfNeeded` 按消息 ID 截断并调用 `rotateContextWindow`；未执行文件系统回滚 `--rewind-files`，不把它当成会话 fork。

## 宿主映射

固定 SDK `54ffea6ce` 的 `guest.rs` 已提供 `ProviderSnapshot.operation_metadata: BTreeMap<String, Value>`，没有单独的强类型轨迹字段。新宿主 `stravia-core/src/plugin/trajectory.rs` 通过此映射注入数字 `trajectory_epoch` 和可选字符串 `execution_session_id`、`session_affinity`，无需升级依赖。epoch 是宿主轨迹标记，不代表每次历史截断。缺省或 0 保持原亲和键映射；正整数只映射执行会话，沿用原摘要域及 UUIDv7 位布局，不裸发宿主 UUID。缺少对应键或 epoch 非法时省略关联头。聊天与图片共享 `RequestContext`，不改变 canonical 历史。
