# CLAUDE.md

本文件每次会话都会自动加载，请保持精简。详细的模块地图在 [docs/CODE_MAP.md](docs/CODE_MAP.md)，
协议兼容矩阵（何时直通 / 何时转换 / 转换损耗）在 [docs/PROTOCOL_MATRIX.md](docs/PROTOCOL_MATRIX.md)。

## 这是什么

Apilot —— 面向 Agent 客户端（Claude Code / Codex / Gemini CLI）的**本地 LLM API 网关**。
在本地起反向代理接管客户端的 `base_url`，在中间做协议转换、动态路由、流量监控、计费统计与响应缓存。
Tauri 2 + React 19，后端约 21k 行 Rust。

## 构建与测试

本机 shell 已经全局配置好 MSVC（PATH / LIB / INCLUDE 指向 uv 的 msvclib，`link` 直接解析到
MSVC 的 `link.exe`），直接运行：

```bash
cd src-tauri
cargo test                     # 1230 个测试
cargo check --all-targets      # 期望零警告
cargo build
```

只有换机器/换 shell 后发现 `which link` 指向 Git Bash 的 `/usr/bin/link` 时，才用
`source scripts/msvc-env.sh` 兜底（脚本保留，不再需要每次执行）。

前端在仓库根目录：`bun run build:web`（即 `tsc && vite build`）。打包安装包用 `bun run build`（按当前系统自选）、
`build:win` / `build:mac` / `build:linux`。**命令名指目标平台**，入口 [scripts/build.mjs](scripts/build.mjs)
按当前系统决定本机编还是交叉编：只有「→ Windows」能交叉（macOS/Linux 出 nsis，msi 要 Windows），
macOS 与 Linux 的包只能在各自系统上构建。**`tauri.conf.json` 的 `beforeBuildCommand` 必须指向
`build:web`——指向 `build` 会自我递归。**

CI 在 [.github/workflows/build-installers.yml](.github/workflows/build-installers.yml)：推 `v*` 标签或手动触发，
三平台各自在目标系统的 runner 上**本机**打包（不涉及交叉编译）。**版本号必须四处一致**
（tag / `tauri.conf.json` / `Cargo.toml` / `package.json`，另核 `Cargo.lock`），不一致会在编译前失败 ——
用 `bun run upgrade <patch|minor|major|版本号>` 一次改齐（默认提交并打标签，加 `--push` 才推远端）。

推标签发布的是一份**正式** Release（不是草稿）：应用里的「检查更新」只认 `/releases/latest`，
草稿对更新通道完全不可见。每个平台只放一种安装包（nsis `.exe` / `.dmg` / `.deb`），
外加一份 `SHA256SUMS` 供应用下载后校验。正文由 `scripts/release-notes.mjs` 从提交标题生成
（只收 `feat` / `fix` / `perf`），`<!-- installers -->` 之后是安装包文件表，应用只展示它之前的部分。
手动触发默认 `dry-run`（只出 artifact 不发版），填 `vX.Y.Z` 才发。

其他环境坑见 [README.md](README.md) 的「环境说明」。

## 架构一览

```
客户端 ──base_url 指向 127.0.0.1:8787──▶ axum 路由
   └─ 解码为 IR → 路由规则链 → selector 选渠道 → 查缓存
      → 编码为渠道协议 → 发上游 → 流式/非流式转码 → 结算 → 落库
```

| 层 | 目录 | 职责 |
|---|---|---|
| 协议 | `src-tauri/src/protocol/` | 协议无关的 IR + 三个协议的编解码器（含流式） |
| 网关 | `src-tauri/src/gateway/` | HTTP 服务器、请求管线、SSE 原语、流式转发 |
| 路由 | `src-tauri/src/routing/` | 规则链引擎、条件求值、selector 热切换 |
| 上游 | `src-tauri/src/upstream/` | 渠道抽象、HTTP 出站、注册表 |
| 计费 | `src-tauri/src/billing/` | 倍率、结算公式、预扣/结算会话 |
| 缓存 | `src-tauri/src/cache/` | 缓存键、策略、存储与 LRU 淘汰 |
| 指纹 | `src-tauri/src/fingerprint/` | lm-detector 移植、两级参考库与本地 kNN 证据层 |
| 接管 | `src-tauri/src/takeover/` | 客户端配置的保序补丁与原子写入 |
| 存储 | `src-tauri/src/storage/` | SQLite 连接、迁移、各领域读写 |
| 命令 | `src-tauri/src/commands/` | Tauri 命令层（89 个） |
| 前端 | `src/` | 9 个页面 + shadcn/ui 组件 |

## 改什么去哪里

| 我要… | 主要改动点 |
|---|---|
| **加一个新协议**（如 Gemini） | `protocol/dto.rs` 加 `Protocol` 变体 → 新建 `protocol/<name>/`（request/response/stream/mod）→ `protocol/codec.rs::CodecRegistry::new` 注册 → 按需加 `gateway/router.rs` 路由 |
| **加一个新客户端接管** | `takeover/clients.rs` 加 `ClientId` 变体 + `config_paths()` + `plan_apply()`（顺带补 `stored_base_url()`）；`config/paths.rs` 加路径函数 |
| **改「客户端配置里的网关地址」** | 写地址的只有一条路：`gateway/server.rs::base_url()`（通配监听地址会折算成回环）。网关换地址后跟着改的逻辑是 `takeover/clients.rs::repoint_taken_over`，**触发点在 `gateway/server.rs::serve_on` 而不是设置命令里**（只有那里知道网关真正跑在哪）。**Codex 还要顺手重启它的常驻 app-server**（`takeover/codex_daemon.rs`）—— 接管/还原/换地址三条路都接上了，漏掉任一条，用户看到的就是「明明改了却不生效」|
| **改接管策略 / 模型策略什么时候生效** | **保存即重写**：`update_settings` / `set_model_policy` 之后跑 `commands/app.rs::reapply_after_policy_change` → `takeover/clients.rs::reapply_taken_over`（只碰**会消费 `ClientPlan`** 的客户端，目前只有 Codex；产出与现状一致就不写，网关没起时用配置里现存的地址）。判据是 `takeover/clients.rs::plan_inputs_differ`（只看真会写进客户端的那两样）—— 与「换地址」那条（`repoint_taken_over`，只看地址）**不是同一个判据**，别合并 |
| **改「Codex 走不走 Responses Lite」** | **`use_responses_lite` 是唯一开关**（决定工具走 `input[].additional_tools` 还是顶层 `tools`），而它来自 Codex 的**内置模型目录** —— GPT 系名字内置就是 Lite，而上游对这形状常常「收下、200、静默忽略」。两条对策由 `AppSettings::client_model_mode` 四选一（默认 `both`，见 `takeover/clients.rs::codex_config`）：写模型名（`rename`，不依赖网关但没有 `apply_patch`）/ 下发目录（`catalog`，有 `apply_patch` 但要多两个开关 + 网关得可达）/ 都写（`both`）/ 不碰。目录内容在 `codex/mod.rs`（**分两半**：vendored 那半管 GPT 系名字，`entry` 那半管 Apilot 自己的模型名，**三个字段必须一起改**），出口是 `gateway/router.rs` 的 `/codex/models` |
| **加一种渠道鉴权方式** | `storage/models.rs::AuthStyle` → 同文件 `Provider::auth_header()`（**鉴权头的唯一构造点**，出站转发、连通探测、拉模型列表都走它） |
| **改「直通还是转换」的判定** | `storage/models.rs::Provider::wire_for`（渠道声明的协议集合命中就直通）+ `gateway/pipeline/candidates.rs::prefer_native_protocol`（多渠道路由时同协议优先）→ 同步更新 [docs/PROTOCOL_MATRIX.md](docs/PROTOCOL_MATRIX.md) |
| **改出站 URL 拼接** | `storage/models.rs::Provider::endpoint`（协议默认路径，会补 `/v1`）/ `endpoint_verbatim`（用户手写路径，**不补** `/v1`） |
| **改渠道启停 / 协议自动检测** | 启停走 `storage/providers.rs::set_enabled`（只改启用位，**别借道 `upsert`** —— 密钥不回显，改个开关就会把它抹掉）+ `commands/providers.rs::set_provider_enabled`（写完必须 `reload_providers`）。检测的判定全在 `commands/providers.rs::judge_protocol`，探测体 `PROBE_BODY` 是**故意的空对象**（不消耗 token）→ 前端 `ProviderDialog` 的「自动检测」 |
| **改「用哪个模型」（模型名）** | 判定在 `routing/model_policy.rs::effective_model`（在 `gateway/pipeline/mod.rs` 解码后、路由前应用）；两级配置（全局 + 客户端覆盖）在 `config/settings.rs::ModelPolicy::effective` 里拼成一条规则；模式 4 的 JS 沙箱在 `routing/model_script.rs`。**之后**是对话级固定（`routing/session_pin.rs`，经 `Recorder::apply_session_pin`，对话入口与 `handle_raw` 都要过），规则链的 `ModelOverride` 在最上面。优先级：**规则链 > 对话固定 > 客户端覆盖 > 全局**。固定存在 `session_model_pins` 表、常驻内存（`AppShell::session_pins`），改库后必须 `reload_session_pins` |
| **改「接管思考」（是否思考 / 思考深度）** | 唯一真源是 `config/settings.rs::ThinkingMode`（一个全局档位，客户端页那个下拉）→ `AppSettings::apply_thinking` 在 `gateway/pipeline/mod.rs::handle` 里写进 IR（**必须在缓存键之前**）→ 同协议直通再拿**同一份**去改原始 body（`patch_outbound_body`）。它改的是请求参数，**不写客户端配置**，所以每请求生效、不用重新接管。同协议那三个键分别是 `thinking` / `reasoning_effort` / `reasoning.effort`（Anthropic 线关闭时连 `output_config.effort` 一起删，口径在 `config/settings.rs::disable_thinking`）。**起标题请求（`Recorder::title_request`）无视档位、强制关闭** |
| **改「用哪个渠道」（服务商）** | `routing/model_select.rs::order`（**只有两条规则**：按每模型 `priority` 降序、点名的渠道提到最前）+ `gateway/pipeline/candidates.rs::build_candidates`（未配时回落 selector）。**优先级是「模型渠道配置 > selector」，别反过来**。配置存在 `model_policies` 表（只有 `active_provider` 有意义），界面上在**模型路由页**的「模型的渠道选择」里改：拖顺序 = 改 `provider_models.priority`，点一行 = 钉住那个渠道 |
| **改计费公式** | `billing/engine.rs::settle`（唯一真源）→ 对应更新其测试；倍率字段在 `billing/pricing.rs` |
| **改「渠道的元数据来源 / 自动价格」** | 来源枚举在 `storage/models.rs::MetadataSource`（`auto` = models.dev、`litellm`、`off`）→ 保存渠道/模型声明后由 `commands/providers.rs::upsert_provider` 触发同步 → 实际写价在 `commands/catalog.rs::apply_catalog_prices_for`（**手填价格 `source = NULL` 一律不覆盖**）。手动补同步走 `sync_provider_metadata` |
| **改「请求 / 响应改写脚本」** | 执行器在 `routing/rewrite_script.rs`，复用 `routing/model_script.rs` 的 QuickJS 引擎（无第二个 runtime）。请求脚本生效点在 `pipeline/mod.rs::handle` 路由之后、**缓存键之前**；改过请求会 `force_encode` 放弃同协议直通。响应脚本有**两份契约**：`response_script` 吃完整响应、只作用于非流式（`finish_buffered`）；`response_delta_script` 每解出一条 `UnifiedDelta` 调一次、改完**立即**下发（`stream.rs::translate_stream_with_rewrite` + `StreamDeltaRewrite`），首字延迟不变，代价是不再走同协议直通。配置是 `request_script` / `response_script` / `response_delta_script` |
| **改「Anthropic prompt cache 断点注入」** | `protocol/shared/prompt_cache.rs`（纯 JSON 处理，客户端已有断点就整体不碰）→ 只在 `pipeline/outbound.rs::try_outbound` 的**跨协议转 Anthropic** 分支调用，开关是 `AppSettings::prompt_cache_injection` |
| **改「中断 / 中断并重试一条进行中的请求」** | 控制通道在 `traffic/control.rs`（信号 + 已试过的渠道），挂在 `InflightStore` 的底账条目上随请求生灭；命令是 `commands/logs.rs::interrupt_inflight_request`。打断点只有两处，**别再加第三处**：等响应头的那一段在 `pipeline/outbound.rs::try_outbound` 围着 `dial` 的 `select!` 里，已经出字节之后换成 `gateway/stream.rs::StreamRestart`（把新一次请求的字节接到同一条下游流上，判据是「没解出过增量、且已发字节停在 SSE 块边界」）。重试是**整条请求重来**（新 `request_id`、新日志行），旧的那条记 499；`RequestStarted.retry_of` 让前端把弹窗跟过去 |
| **改「超时」** | 四段各有各的，别合并：`headers_timeout_ms`（发出 → **响应头**，超时归 `UpstreamError::Deadline`，可重试 → 自动换候选渠道，实现在 `pipeline/outbound.rs::with_deadline`）/ `first_byte_timeout_ms`（响应头 → 首字节，`gateway/stream.rs::StreamTimeouts`）/ `idle_timeout_ms`（chunk 之间）/ `request_timeout_ms`（非流式整体；`dial` 在非流式下会把正文一起读完，所以它套在同一个地方）。后两个**从响应头才起表**是曾经的坑：中转站排队时连响应头都不给，那段时间只剩渠道 `timeout_ms` 兜底，而它按分钟配 |
| **改「应用更新」** | 查 / 下 / 校验 / 装在 `update/mod.rs`，GitHub 加速站与多源抢响应头在 `update/mirrors.rs`，命令在 `commands/update.rs`（`check_update` / `apply_update` / `cancel_update_download`），前端 `src/lib/updater.ts` + `src/components/layout/UpdateNotice.tsx` + 设置页「应用更新」卡片。**镜像前缀表只在 `update/mirrors.rs::GITHUB_ACCELS` 一处**；两个开关是 `auto_check_update` / `use_github_mirror`。下载完按 Release 里的 `SHA256SUMS` 校验（发布流水线生成），对不上不装。启动后自动检查只发 `apilot://update-available` 事件挂提示，**不自动安装** |
| **改「请求回放 / A-B 对比」** | `replay.rs`（解码捕获 → 换渠道/模型 → 非流式重发）+ `commands/replay.rs`。走 `upstream/oneshot.rs::send_on`，**不写日志、不计费、不查缓存**；目标渠道选「自动」时由 `resolve_provider` 按**模型策略 > 原渠道（若声明了该模型）> 候选渠道**选，别退回"无脑沿用原渠道"——只改目标模型时那会打到一个不服务它的地址上。对比 UI 在 `src/components/traffic/ReplayDialog.tsx` |
| **改「指纹检测 / 两级样本库」** | 算法在 `fingerprint/`（移植 lm-detector：`codec` → `parse/features` → `positional` → `ranker` → `analyze`）；本地样本是**独立 kNN 证据层**（`fingerprint/local.rs`），**不修改**官方冻结检测器。参考库加载/远端更新在 `fingerprint/mod.rs::FingerprintEngine`；命令在 `commands/fingerprint.rs`；样本与检测记录在 `storage/fingerprint.rs`；前端 `src/pages/SamplesPage.tsx` + `src/components/providers/FingerprintDialog.tsx`（单模型）、`FingerprintBatchDialog.tsx`（多模型批量，模型并发可配置）、`FingerprintResultView.tsx`（结果/入库）。数据更新用 `bun run fingerprint:vendor`，golden fixtures 用 `bun run fingerprint:fixtures`，许可见 `THIRD_PARTY_NOTICES.md` |
| **改「捕获存储 / 保留条数 / 空间回收」** | 压缩格式与读写都在 `storage/pack.rs`（`APZ1` 魔数 + zstd，旧行无魔数原样读）；`storage/logs.rs` 的 `save_capture` / `get_detail` / `fetch_payloads` 负责压/解；`payload_bytes` 记解压后大小供表达式预算用。保留有**两把锁**：条数（`capture_max_entries`）在**流式与非流式两条收尾**都要调 `prune_captures`；天数（`log_retention_days`，0 = 不限）由 `shell.rs::prune_history` 每 10 分钟清明细 + 捕获，改设置时立刻跑一次。数据库用 `auto_vacuum=incremental`，删除后 `db::reclaim_space` 才真正缩文件 |
| **加一种路由匹配条件** | `routing/rule_item.rs` 加 `RuleItem` 变体（`matches` + `describe` + 测试）→ 前端 `src/components/routing/RuleEditor.tsx` |
| **加一种路由动作** | `routing/rule.rs::RouteAction`（注意 `is_final` 的归类）→ `routing/engine.rs::route` 的 match → 前端 `ruleSummary.ts` |
| **加一个 Tauri 命令** | 在 `commands/<域>.rs` 写 → `lib.rs` 的 `generate_handler!` 用**完整路径**（不能 re-export）→ 前端 `src/lib/api.ts` |
| **改缓存策略** | `cache/policy.rs::is_cacheable` + `cache/key.rs`（键必须覆盖所有影响输出的因素） |
| **改「请求属于哪个客户端」** | `gateway/pipeline/mod.rs::detect_client`：**令牌 > `x-apilot-client` > UA > 路径**。接管时按客户端写 `apilot-<名字>`（`takeover/floor.rs::client_token`；Claude Code 走 `apiKeyHelper: "echo …"`，**同时清掉** `env.ANTHROPIC_AUTH_TOKEN` —— 它优先级更高，留着 helper 就不生效），其他令牌原样回显（截断），`sk-` / `AIza` 开头的真密钥**绝不回显**。旧版统一占位 `apilot-local` 由 `repoint_taken_over` 在网关启动时换掉 |
| **改「规则测试」（空跑选路）** | `gateway/pipeline/simulate.rs`（命令 `commands/routing.rs::simulate_route`，前端 `src/components/routing/RouteSimulator.tsx`）。**只串联、不重写判据**：客户端识别、`policy_model`、会话固定、`Router::route_traced`、`build_candidates_explained` 都是线上同一份。改了线上选路的任何一步，确认它仍经过这些共用函数，否则测试结果会和线上悄悄分叉 |
| **改「请求属于哪个对话」** | 识别在 `traffic/session.rs`（会话 ID 只取客户端给的，**不按对话历史猜** —— 压缩会改写历史；线的指纹**不含工具集合**）→ `gateway/pipeline/recorder.rs::Recorder::tag_session`（三条入口都要调，流式那条经 `StreamContext.session` 带到收尾）→ 聚合与压缩判定在 `storage/sessions.rs`（查询时现算）→ 前端 `SessionsView` |
| **改监控详情的可视化** | `protocol/inspect.rs`（把捕获报文解成 IR，只解码不搬运）+ `src/components/traffic/InspectViews.tsx`（渲染 IR）。**不要新建视图模型** —— IR 已经协议无关且字段齐备 |
| **改 SSE 处理** | `gateway/sse.rs`（原语）→ `gateway/stream.rs`（转发管线） |
| **加数据库表/字段** | `storage/migrations.rs` **追加**一条迁移（不要改已发布的），同步 `docs/CODE_MAP.md` |
| **改前端页面** | `src/pages/<Name>Page.tsx` + `src/lib/api.ts` 的类型与封装 |
| **改日志落盘** | `lib.rs::init_tracing`（stdout + `~/.apilot/logs` 按天滚动、保留 7 天、panic hook 带 backtrace）+ `config/paths.rs::log_dir`。**打包后的窗口程序没有控制台**，文件日志是唯一现场 |

## 铁律

这些都是踩过坑总结出来的，改动相关代码时务必守住：

1. **`UnifiedUsage.input_tokens` 是不含缓存的 fresh 输入。**
   Anthropic 本就不含，OpenAI / Responses / Gemini 的 `prompt_tokens` **含**缓存。
   各 codec 负责折算到这个口径。破坏它会导致缓存 token 被重复计费。
   → 有专门测试守着：`protocol/oai_chat/response.rs::cached_tokens_are_subtracted_from_prompt_tokens`

2. **同协议直通，跨协议才重编码。**
   `gateway/pipeline/outbound.rs` 里 `needs_conversion` 为 false 时转发**原始字节**，只旁路统计用量。
   「同协议」指**入站协议 == 渠道实际使用的协议**，由 `Provider::wire_for` 按渠道声明的协议集合决定，
   不是"入站协议 == 渠道的 kind"。渠道声明了入站协议就直通，没声明才回落到 kind 做转换。
   但有个例外：响应若是从 SSE 还原出来的，必须重新编码 —— 见 `decoded_from_sse`。

   **另有一条与原样转发不同的路，别混**：路径不是三种对话入口之一时走
   `pipeline::handle_raw`，**连 IR 都不解**（`/v1/messages/count_tokens` 这类非对话
   接口），请求与响应原样收发、上游报错不包装。铁律说的"直通"是上面那条。

3. **规则链区分终结与非终结动作。** `RouteAction::is_final()` 决定命中后是否停止求值。
   新增动作时想清楚它属于哪类；非终结动作只改写 `RouteMetadata` 然后继续。

4. **接管只动「我拥有」的键**，用户配置的其余部分一律不碰。
   补丁前先解析，解析失败**立即中止**，绝不从空文档重建。

5. **缓存只对 `temperature` 显式为 `0` 的请求生效。** `None` 表示用服务商默认值（通常是 1.0），
   输出是随机的，缓存会返回错误结果。这条不能放宽。

6. **鉴权头落库前必须隐去。** 见 `gateway/pipeline/reply.rs::headers_to_json`。

7. **Tauri 命令不能用 `pub use` 转发**，`generate_handler!` 里必须写完整路径。
   原因：`#[tauri::command]` 生成的 `__cmd__*` 宏项不参与 re-export。

8. **不要在 async 里跨 `await` 持锁。** 从 `DashMap` / `RwLock` 取出对象后先 `.clone()` 成 `Arc`
   再释放守卫；`ArcSwap` 没有守卫，`load_full()` 返回 `Arc` 即结束。

9. **发往回环与私有网段的请求要绕过*环境变量里那个*代理。** 清单在
   `upstream/client.rs::NO_PROXY_LIST`，只对「跟随环境变量」生效 —— 少了它，配了
   `HTTP_PROXY` 的机器连不上本地的 ollama / LM Studio。但**用户显式填的代理
   （全局或渠道的 manual）一个地址都不豁免**：那是明确指令，再替他摘掉一批地址
   就成了看不见的例外（`ProxySpec::Proxied.bypass_local`）。要豁免就在那条渠道上选「直连」。

10. **解不出不等于要失败。** 客户端与上游总在先用上新结构（Claude Code 带附件时发的
    `document` 内容块）。IR 不认识就**整块原样留着**（`ContentBlock::Unmodeled`）放请求过去，
    只在跨协议转换时才降级 —— 直通那条路本就不需要理解它们，报 400 挡掉的反而是完全正常的路。
    响应侧同理：非流式解不出就透传原文（`gateway/pipeline/outbound.rs::try_outbound`），
    流式的坏帧原样转发给客户端（`gateway/stream.rs`）。

11. **上游报错要看得见，且状态码原样透传。** 上游真的回了 HTTP 响应时，客户端收到的
    就是它那个码（400 不是 502，由 `gateway/pipeline/reply.rs::client_status_for` 判定），
    只有连不上/超时才 502。**失败路径也必须把回给客户端的报文落进捕获**
    （`record_client_response`）—— 少了它，「上游 → Apilot」有原文、「Apilot → 客户端」
    空白，用户就只能猜那句报错是谁说的。折成 502 还会让客户端把 400 当网关抽风反复重试。

## 代码约定

- **注释用中文，写「为什么」不写「是什么」。** 项目里大量注释在解释取舍原因（为什么不这么做、
  什么情况下会出错）。新增代码请沿用这个风格 —— 一个 `// 递增计数` 是噪音，
  一个 `// 用 RAII 而非手工递减：提前返回的分支太多，手工会漏` 才是有效信息。
- **测试与实现同文件**，放在底部 `#[cfg(test)] mod tests`。测试名描述行为而非方法名
  （`cached_tokens_are_subtracted` 而不是 `test_decode_usage_2`）。
- **优先补测试而不是补注释**来固定行为；负面用例（拒绝非法输入、坏数据不 panic）尤其重要。
- 错误统一用 `error.rs::AppError`，`thiserror` 派生；Tauri 侧序列化成 `{ code, message }`。
- 提交前跑 `cargo check --all-targets`，**期望零警告**。不要用 `#[allow(dead_code)]` 掩盖；
  真没用的代码就删掉。
