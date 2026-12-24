# Apilot

面向 Agent 客户端的**本地 LLM API 智能网关**。在本地起一个反向代理，把 Claude Code、Codex 等客户端的 `base_url` 接管过来，在中间做协议转换、动态路由、流量监控、成本统计与响应缓存。

## 它解决什么问题

Agent 客户端各自绑定单一 `base_url` 和 API Key。于是：

- 想换个模型或渠道，得手动改配置文件、重启客户端；
- 看不到请求到底花了多少钱、慢在哪一段；
- 客户端说 Anthropic 协议、上游只提供 OpenAI 协议时无法对接；
- 客户端之间不能统一观测，也没法复用重复的请求。

Apilot 把这一层收拢到本地网关里，并提供界面管理。

## 功能

| 功能 | 说明 |
|---|---|
| **客户端接管** | 一键改写入站客户端的 `base_url` 指向本地网关；一键还原到接管前的字节。 |
| **多协议适配** | OpenAI Chat Completions / Anthropic Messages / OpenAI Responses 三协议**双向转换**，含 SSE 流式。渠道可声明自己支持哪几种协议，入站协议命中就直通、不命中才转换 —— 兼容矩阵与损耗见 [docs/PROTOCOL_MATRIX.md](docs/PROTOCOL_MATRIX.md)。 |
| **流量监控** | 全量捕获**双向**请求与响应（客户端→Apilot / Apilot→上游，含上游 URL、映射后的模型名、上游原始状态码），解析流式最终文本，记录耗时与 TTFB。正文按 zstd 压缩落库，保留条数可配，日志可一键清空；数据库会自动回收已删除的空间。 |
| **动态路由** | sing-box 风格的规则链（顺序求值、终结/非终结动作），配合 selector 实现**无需重启的热切换**。 |
| **计费统计** | 参考 new-api 的多级倍率模型，按客户端 / 模型 / 服务商多维统计 token 与费用。渠道从预设添加时按绑定的元数据来源（models.dev / LiteLLM）自动补价格，手填价格不被覆盖。 |
| **请求回放 / A-B 对比** | 从监控里挑一条请求，重发到另一个渠道或模型，并排比较回答、耗时、token 与状态。回放**不写日志、不计费**。 |
| **提示缓存** | 跨协议转 Anthropic 时自动补 `cache_control` 断点（直通不碰），统计页显示上游提示缓存命中率与真实节省金额。 |
| **请求 / 响应改写** | 设置里可写 JS 脚本（QuickJS 沙箱、超时与内存上限）：改 temperature、注入 system、脱敏响应等。任何脚本错误都按「不改写」处理，绝不让请求失败。非流式吃完整响应；流式另有**逐增量脚本**：每解出一个 delta 调一次、改完立即下发，首字延迟不变（代价是脚本看不到完整回答，文本增量可能把一个词切成两半）。 |
| **响应缓存** | 可选的确定性请求缓存，统计命中率与节省费用。 |
| **应用更新** | 启动时查一次 GitHub Release（直连不通时并发走 gh-proxy 等加速站），顶部挂一条提示；点一下就下载安装包、按 Release 里的 `SHA256SUMS` 校验后安装并自动重启。不会自动下载或静默安装。 |

## 快速开始

```bash
bun install
bun run tauri dev
```

应用启动后网关自动监听 `127.0.0.1:8787`。

### 配置一个渠道

1. 打开「渠道」页，新建渠道，填入 `base_url` 与 API Key。
2. 点「测试连通」确认能连上上游。
3. 打开「客户端接管」页，对 Claude Code 点「接管」——它会写入 `~/.claude/settings.json`。
4. 重启 Claude Code，流量就会经过 Apilot。

> 接管前可以先点「预览变更」看清要改哪些文件、改成什么样。还原靠的是首次写入前的字节级备份，所以任何时候都能回到最初的状态。

### 热切换模型 / 渠道

在「路由」页的 selector 面板里选一个渠道点切换即可 —— **新请求立刻走新渠道，不需要重启任何东西**，在途请求也仍走原渠道跑完。

要实现「按客户端或模型自动分流」，在下方添加路由规则。规则链是顺序求值的，第一个命中**终结动作**的规则胜出；非终结动作（如改写模型名）会就地生效后继续往下匹配。

## 架构

```
客户端 (Claude Code / Codex / …)
   │  base_url 已被接管到 127.0.0.1:8787
   ▼
axum 路由 ── 按路径定协议 ──▶ 请求上下文
   │
   ├─ 解码为 IR（协议无关的中间表示）
   ├─ 识别客户端来源
   ├─ 路由规则链 ──▶ 选定 selector ──▶ 选定渠道
   ├─ 查缓存 ──命中──▶ 直接用编码器合成响应
   ├─ 编码为目标渠道协议（必要时剥离无法保真的思考块）
   ├─ 发送上游 ──失败且可重试──▶ 换下一个渠道
   ├─ 响应
   │    ├─ 流式：上游 SSE → 解码器 → IR 增量 → 编码器 → 下游 SSE
   │    │        （同协议时走直通，只是旁路统计用量）
   │    └─ 非流式：解码 → 编码回客户端协议
   ├─ 计费结算（倍率 × token 数）
   └─ 落库明细 + 小时聚合 + 推送前端事件
```

### 代码结构

```
src-tauri/src/
  protocol/     协议 IR 与三个 Codec（含流式编解码器）
  gateway/      反向代理服务器、请求管线、SSE 原语
  routing/      规则链引擎、条件求值、selector 热切换
  upstream/     渠道抽象、HTTP 出站、注册表
  billing/      倍率、结算公式、预扣/结算会话
  cache/        缓存键、策略、存储与淘汰
  takeover/     客户端配置接管（保序补丁 + 原子写入）
  storage/      SQLite 与各领域读写
  traffic/      实时统计与前端事件
  commands/     Tauri 命令层
src/            前端（React 19 + Tailwind v4 + shadcn/ui）
```

更细的模块索引、请求全链路追踪与「改什么去哪里」的任务路由表见
**[docs/CODE_MAP.md](docs/CODE_MAP.md)**；给 AI 协作者用的精简导航与项目铁律见
**[CLAUDE.md](CLAUDE.md)**。

### 关键设计取舍

**单一 IR，而不是两两转换器。** 三个协议各自实现一对编解码器，任意两种协议之间的转换都走 `decode(A) → encode(B)`。N 个协议只需 2N 个编解码器，而不是 N² 个。

**能直通就不转换。** 渠道声明自己支持哪几种协议；客户端说哪种协议，命中就原样转发原始字节，没命中才走 IR 转换。转换是有损的（思考签名、`cache_control` 断点、未建模字段都会在这一步丢），直通没有这些问题。判定规则、3×3 矩阵与完整损耗清单见 [docs/PROTOCOL_MATRIX.md](docs/PROTOCOL_MATRIX.md)。

**UnifiedUsage 统一到「不含缓存的 fresh 输入」口径。** Anthropic 的 `input_tokens` 本就不含缓存，而 OpenAI / Responses 的 `prompt_tokens` **含**缓存。各 codec 负责折算到这个口径，否则缓存部分会被重复计费 —— 这是本项目最容易踩的坑，有专门的测试守着。

**规则链区分终结与非终结动作。** 借自 sing-box：非终结动作改写上下文后继续匹配，终结动作命中即停。这样能表达「先按特征改写，再决定去哪」，而不必把所有条件塞进一条巨型规则。

**接管只动「我拥有」的键。** 用户配置文件里的其他内容一律不碰。补丁写入前先解析，解析失败立即中止 —— 宁可接管失败让用户看到报错，也不能把配置文件写没。

**缓存默认关闭，且只缓存 `temperature = 0` 的请求。** 响应缓存会改变语义（同一个问题第二次问会拿到第一次的答案）。`temperature` 缺失时用的是服务商默认值，输出是随机的，这时返回旧答案会让用户以为模型卡住了。要求显式设为 0，是把「我要确定性」变成一个可检验的条件。

## 开发

```bash
cd src-tauri
cargo test            # 1174 个测试
cargo build           # 构建二进制
```

Windows 上如果 `which link` 指向 Git Bash 的 `/usr/bin/link`（而不是 MSVC 的 `link.exe`），
再用 `source scripts/msvc-env.sh` 兜底；本机环境已在 shell 启动时配置好，不需要每次执行。

测试覆盖到了协议转换的字段等价性、SSE 跨 chunk 的 UTF-8 边界、规则链求值顺序、计费公式、接管补丁的解析失败拒绝写入，以及**真实 HTTP 的端到端链路**（起一个假上游，跑通出站 → 流式转码 → 下游）。

### 打包安装包

命令名指的是**目标平台**，不是「必须在哪个系统上跑」—— 同一个 `build:win`，在 Windows 上是本机编译，
在 macOS / Linux 上走交叉编译：

```bash
bun run build          # 按当前操作系统自动选择
bun run build:win      # Windows 安装包
bun run build:mac      # macOS 安装包
bun run build:linux    # Linux 安装包
bun run build:web      # 只构建前端（tsc && vite build）
```

| 目标 | 本机构建 | 交叉编译 |
|---|---|---|
| Windows | msi + nsis(`.exe`) | **macOS / Linux 可出 nsis**；msi 不行，WiX 是 Windows 独占的 |
| macOS | app + dmg | 不行 —— hdiutil / codesign / iconutil 只有 macOS 有 |
| Linux | deb + rpm + AppImage | 不行 —— 打包工具链是 Linux 独占的 |

产物在 `src-tauri/target/release/bundle/`，交叉编译的在 `src-tauri/target/<三元组>/release/bundle/`；
脚本跑完会把安装包路径与大小列出来。

从 macOS 交叉编 Windows 安装包需要这几样：

```bash
rustup target add x86_64-pc-windows-msvc
cargo install --locked cargo-xwin
brew install llvm makensis     # clang-cl / llvm-rc / lld-link 与 NSIS 的 makensis
```

`scripts/build.mjs` 会自动把 brew 的 LLVM 目录补进 PATH —— `clang-cl` 与 `llvm-rc` 不在默认 PATH 上，
而 cargo-xwin 是按名字找它们的。编译用的 MSVC 运行库与 Windows SDK 由 cargo-xwin 从 nuget 拉，
缓存在 `~/Library/Caches/cargo-xwin`（首次约 1 GB，之后复用）。

这条路由 Tauri 官方标注为**实验性**：链接走 lld-link，最后一步交给 makensis，产物只有一个 nsis 的 `.exe`。
从 Windows 本机构建时如果 `which link` 指向 MSYS 的 `/usr/bin/link`，用 `source scripts/msvc-env.sh` 兜底；
本机环境已在 shell 启动时配置好。

平台判定、交叉工具链预检与参数透传都在 [scripts/build.mjs](scripts/build.mjs)：
`bun run build -- --debug` 这类额外参数原样转给 `tauri build`。

### CI 打包

推一个 `v*` 标签（或在 Actions 页面手动触发）会让 GitHub 上的三个 runner 各自**本机**出一份安装包：

| 触发方式 | 结果 |
|---|---|
| 推 tag `v0.2.0` | macOS dmg / Linux deb / Windows nsis，发布一份**正式** Release（附 `SHA256SUMS`）。应用内「检查更新」只认正式 Release，这就是它的来源 |
| 手动 dispatch（默认 `dry-run`） | 只作为 workflow artifact，供下载自取；tag 填 `v0.2.0` 则按它发版 |

Release 正文由提交标题生成（只收 `feat` / `fix` / `perf`），应用里的「更新内容」读的就是它；
要写得更细就加一份 `docs/releases/vX.Y.Z.md`，脚本会优先用它。

版本号必须四处一致（tag、`tauri.conf.json`、`Cargo.toml`、`package.json`，另核 `Cargo.lock`），不一致会在编译前就失败 ——
安装包文件名取自 `tauri.conf.json`，对不上就会得到一个「标签与文件名互相矛盾」的 Release。

四处一起改用 [scripts/upgrade.mjs](scripts/upgrade.mjs)：

```bash
bun run upgrade                # 只诊断：列出四处当前版本号，不一致时点出来
bun run upgrade patch          # 0.1.1 → 0.1.2，顺带提交并打标签 v0.1.2
bun run upgrade minor          # 0.1.1 → 0.2.0（major 同理）
bun run upgrade 0.2.0          # 直接指定，也可以用来把四处重新对齐
bun run upgrade patch --push   # 连提交带标签推到远端，直接触发上面这套 CI
```

`Cargo.lock` 里根包的版本也由它一并改掉 —— 漏掉它不会当场报错，但下次 `cargo build` 会顺手改一遍
这个文件，于是「没动代码工作区却是脏的」，事后很难归因。

默认会提交（只提交这四处，不会卷进你预暂存的其他文件）并打标签，**不会推远端**；推之前可以先看看。

目前不签名：macOS 的 dmg 未公证、Windows 的 exe 无代码签名，用户首次打开会看到系统的「未知开发者」提示。

配置在 [.github/workflows/build-installers.yml](.github/workflows/build-installers.yml)。

挂载在一个独立的 `publish` job 里：等三个平台都构建成功，再按 tag 找到（或创建）那个 Release，
逐个上传安装包 —— 不在三个构建 job 里各挂一次，那样谁先构建完谁建 Release，失败也会散在三处。

想重跑同一个版本：把四处版本号改成新号码再推新标签（推荐），或删掉远程标签重推 ——
`publish` 会复用同名 Release 并把同名资产换成新的。

### 环境说明

本机有两处特殊配置，已在仓库里处理好：

- `.cargo/config.toml` 关闭了证书吊销检查（本机 schannel 访问不到吊销服务器，会让 cargo 的一切 HTTPS 请求失败）。
- 本机 shell 已在启动时配置好 MSVC（PATH / LIB / INCLUDE 指向 uv 的 msvclib）；`scripts/msvc-env.sh` 仅作为换机器/换 shell 后 `link` 解析到 MSYS 时的兜底。

## 数据与隐私

- 数据存放在 `~/.apilot/`（可用环境变量 `APILOT_HOME` 覆盖）。
- 捕获的请求/响应原文存在 `captures` 表，条数有上限，并且**鉴权头会被隐去后才落库**。
- 上游密钥保存在 `providers` 表，不会通过 API 回传给前端。
- 网关默认只监听 `127.0.0.1`，不对外暴露。
