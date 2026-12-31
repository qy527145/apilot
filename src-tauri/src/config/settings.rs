//! 应用设置：以单条 JSON 存在 `settings_kv` 表里。
//!
//! 配置读多写极少，运行期用 `ArcSwap<AppSettings>` 承载，网关侧每请求无锁读。

use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::error::AppResult;
use crate::protocol::dto::{ReasoningConfig, UnifiedRequest};

const SETTINGS_KEY: &str = "app_settings";

/// 默认监听端口。选 8787 避开常见的 8080/3000 冲突。
pub const DEFAULT_PORT: u16 = 8787;

/// 模型替换的模式。
///
/// 全局与客户端两级用的是同一套模式，区别只在客户端那边多一个「跟随全局」
/// （见 [`ClientMode`]）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelPolicyMode {
    /// 不改写，用客户端请求的那个。默认值 —— 不配就完全保持原有行为。
    #[default]
    // 老存档写的是 "off"。认不出来不是小事：`AppSettings` 是整份 JSON 反序列化，
    // 一个认不出的枚举串会让 `load()` 落到 `Self::default()`，把用户的端口、超时、
    // 缓存设置一起冲掉。
    #[serde(alias = "off")]
    Passthrough,
    /// 任何入站模型名都换成选定的模型。
    Always,
    /// 只当请求的模型在 Apilot 里没有任何可用渠道时才替换。
    ///
    /// 适合"平时用某个模型，顺手让别的也能跑"：客户端要的模型配了渠道就用它，
    /// 没配才落到选定的那个。
    Fallback,
    /// 自定义规则：映射表或 JS 脚本，二选一，见 [`CustomRules`]。
    Custom,
    /// 旧版的「按客户端分别指定」。
    ///
    /// 只为读得懂老存档而存在 —— `normalized()` 会立刻把它折算成上面四种之一，
    /// 判定逻辑永远见不到它。
    #[serde(rename = "per_client")]
    PerClientLegacy,
    /// 认不出的取值（手改 JSON、装了更新版本又降级）。`normalized()` 把它当
    /// 「不改写」处理，同样是 `#[serde(default)]` 救不了的那种错误。
    #[serde(other)]
    Unknown,
}

/// 客户端的模式：与全局那四种一样，多一个「跟随全局」。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientMode {
    /// 跟随全局。默认，也等同于这条客户端配置不存在。
    #[default]
    Inherit,
    Passthrough,
    Always,
    Fallback,
    Custom,
    /// 同 [`ModelPolicyMode::Unknown`]。
    #[serde(other)]
    Unknown,
}

impl ClientMode {
    /// 折算成生效模式；`None` = 跟随全局。
    pub fn to_policy_mode(self) -> Option<ModelPolicyMode> {
        match self {
            Self::Inherit | Self::Unknown => None,
            Self::Passthrough => Some(ModelPolicyMode::Passthrough),
            Self::Always => Some(ModelPolicyMode::Always),
            Self::Fallback => Some(ModelPolicyMode::Fallback),
            Self::Custom => Some(ModelPolicyMode::Custom),
        }
    }
}

/// 自定义规则的两种写法。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomForm {
    /// 映射表：自上而下，首个命中生效。默认。
    #[default]
    Table,
    /// 高级：JavaScript。
    Script,
    #[serde(other)]
    Unknown,
}

/// 映射表一行的匹配方式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchKind {
    /// 前缀。
    #[default]
    Prefix,
    /// 通配：`*` 任意长度、`?` 单个字符。
    Glob,
    /// 正则。
    Regex,
    /// 完全相同。
    Exact,
    /// 无条件命中 —— 就是兜底那一行，不需要表达式。
    Any,
    /// 认不出的取值。有它才不会让一个拼错的字符串把**整份**设置打回默认值；
    /// `normalized()` 会把这行丢掉。
    #[serde(other)]
    Unknown,
}

/// 映射表的一行。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MappingRow {
    /// 可选：只对这个客户端生效；空 = 任何客户端都适用。
    pub client: Option<String>,
    pub match_kind: MatchKind,
    /// 表达式；`Any` 时忽略。
    pub pattern: Option<String>,
    /// 命中后换成它。`None` = 「保持原样」：在此停下，不改写。
    pub target: Option<String>,
}

impl MappingRow {
    fn normalized(mut self) -> Self {
        self.client = trimmed(&self.client);
        self.pattern = trimmed(&self.pattern);
        self.target = trimmed(&self.target);
        self
    }
}

/// 自定义规则的两套写法。
///
/// 两套**同时保存**：在界面上切换「映射表 / JavaScript」不该丢掉另一套，
/// 用户来回试的时候尤其明显。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomRules {
    pub form: CustomForm,
    pub table: Vec<MappingRow>,
    /// JS 源码，须定义一个 `resolve(ctx)`。见 `routing/model_script.rs`。
    pub script: Option<String>,
}

impl CustomRules {
    /// 两套都空 —— 这条规则什么也不做。
    pub fn is_empty(&self) -> bool {
        self.table.is_empty() && self.script.is_none()
    }

    fn normalized(mut self) -> Self {
        self.script = trimmed(&self.script);
        if self.form == CustomForm::Unknown {
            self.form = CustomForm::Table;
        }

        self.table = self
            .table
            .into_iter()
            .map(MappingRow::normalized)
            .filter(|r| match r.match_kind {
                MatchKind::Unknown => false,
                // 兜底行不需要表达式；其余写法里空表达式等同于没写。
                MatchKind::Any => true,
                _ => r.pattern.is_some(),
            })
            // 编译不过的正则也在这里丢掉：判定逻辑因此不用再处理"编译失败"
            // 这条分支。前端会即时校验并拦在保存之前，这只是兜底。
            .filter(|r| {
                r.match_kind != MatchKind::Regex
                    || r.pattern.as_deref().is_some_and(is_valid_regex)
            })
            .collect();

        self
    }
}

/// 单个客户端的覆盖配置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ClientRule {
    pub mode: ClientMode,
    /// `Always` / `Fallback` 用的模型；留空则沿用全局的 `active_model`。
    pub model: Option<String>,
    /// `Custom` 用的规则。
    pub custom: CustomRules,
}

/// 客户端覆盖在存档里的两种形态。
///
/// `untagged` 是为了读得懂老存档：那时 `per_client` 的值直接就是模型名。
/// 少了它，老设置会因为类型不匹配而整份回落默认值。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ClientOverride {
    /// 旧格式 `{"codex": "gpt-5"}` —— 等价于「无条件换成 gpt-5」。
    Legacy(String),
    Rule(ClientRule),
}

impl ClientOverride {
    fn normalized(self) -> Self {
        match self {
            Self::Legacy(model) => Self::Rule(ClientRule {
                mode: ClientMode::Always,
                model: trimmed(&Some(model)),
                custom: CustomRules::default(),
            }),
            Self::Rule(mut rule) => {
                // 跟随全局时把其余字段一并清空：留着既不会生效，又会让下面
                // 那个「整条都是跟随全局」的判据失灵，条目就永远删不掉了。
                if rule.mode == ClientMode::Inherit || rule.mode == ClientMode::Unknown {
                    return Self::Rule(ClientRule::default());
                }
                rule.model = trimmed(&rule.model);
                rule.custom = rule.custom.normalized();
                Self::Rule(rule)
            }
        }
    }

    /// 整条都是「跟随全局」——留着没有任何作用，只是判定逻辑的噪音。
    fn is_inherit(&self) -> bool {
        match self {
            Self::Legacy(_) => false,
            Self::Rule(r) => {
                r.mode == ClientMode::Inherit && r.model.is_none() && r.custom.is_empty()
            }
        }
    }
}

/// 两级配置拼出来的、这一次请求真正生效的那条规则。
#[derive(Debug, Clone, Copy)]
pub struct ResolvedRule<'a> {
    pub mode: ModelPolicyMode,
    pub model: Option<&'a str>,
    pub custom: &'a CustomRules,
}

/// 模型替换策略。
///
/// 两级：全局一份，客户端一份。客户端那份只覆盖它写了的字段，其余沿用全局 ——
/// 所以「给 Codex 单独换个模型」不必把全局的模型也改一遍。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelPolicy {
    pub mode: ModelPolicyMode,
    /// `Always` / `Fallback` 的目标模型；客户端规则没写模型时也用它。
    pub active_model: Option<String>,
    /// 客户端级覆盖：客户端标识 → 覆盖配置。
    ///
    /// 字段名沿用旧版的 `per_client`（值类型换成了 [`ClientOverride`]），
    /// 这样新老存档都能读。
    pub per_client: indexmap::IndexMap<String, ClientOverride>,
    /// 全局 `Custom` 用的规则。
    pub custom: CustomRules,
}

impl ModelPolicy {
    /// 该客户端真正生效的那条规则。
    pub fn effective(&self, client: &str) -> ResolvedRule<'_> {
        let global = ResolvedRule {
            mode: self.mode,
            model: self.active_model.as_deref(),
            custom: &self.custom,
        };

        // 没配过的客户端就是跟随全局。
        let Some(entry) = self.per_client.get(client) else {
            return global;
        };

        match entry {
            ClientOverride::Legacy(model) => ResolvedRule {
                mode: ModelPolicyMode::Always,
                model: Some(model.as_str()),
                ..global
            },
            ClientOverride::Rule(rule) => {
                let Some(mode) = rule.mode.to_policy_mode() else {
                    return global; // 跟随全局
                };
                match mode {
                    // 自定义规则整套由客户端自己带，不跟全局混。
                    ModelPolicyMode::Custom => ResolvedRule {
                        mode,
                        model: global.model,
                        custom: &rule.custom,
                    },
                    // 客户端只改了模式、没写模型时沿用全局那个 —— 与旧版
                    // 「没配到的客户端用 active_model」是同一个意思。
                    _ => ResolvedRule {
                        mode,
                        model: rule.model.as_deref().or(global.model),
                        custom: &rule.custom,
                    },
                }
            }
        }
    }

    /// 修剪空白、丢掉空条目，并把旧存档折算成新格式。
    pub fn normalized(mut self) -> Self {
        // 旧版的「按客户端分别指定」折算成等价的「全局 + 客户端覆盖」：
        //   全局 = 有模型就无条件替换，没有就不改写；
        //   每个客户端条目 = 无条件替换成它自己那个模型。
        // 折算后与旧的 resolve 逐条等价：配过的客户端拿自己的，没配的拿全局的。
        if self.mode == ModelPolicyMode::PerClientLegacy {
            self.mode = if trimmed(&self.active_model).is_some() {
                ModelPolicyMode::Always
            } else {
                ModelPolicyMode::Passthrough
            };
        }
        if self.mode == ModelPolicyMode::Unknown {
            self.mode = ModelPolicyMode::Passthrough;
        }

        self.active_model = trimmed(&self.active_model);
        self.custom = self.custom.normalized();

        self.per_client = self
            .per_client
            .into_iter()
            .map(|(k, v)| (k.trim().to_string(), v.normalized()))
            .filter(|(k, v)| !k.is_empty() && !v.is_inherit())
            .collect();

        self
    }
}

/// 布尔字段的默认值：缺字段时取 `true`。
///
/// `AppSettings` 整体带 `#[serde(default)]`，缺字段本来会走 `Default::default()`；
/// 显式写这一层是为了让**字段自身的默认值**不受 `Default` 实现改动的影响 ——
/// 例如以后把 `default()` 改成更保守的组合，老存档里没写过的这个开关不该跟着变。
fn default_true_setting() -> bool {
    true
}

/// 明细保留天数缺省值。取 30 是为了让老存档的行为保持不变 ——
/// 引入这一项之前，明细本来就是这个固定期限。
fn default_log_retention_days() -> u32 {
    30
}

/// 修剪空白；空白串等同于没配。
///
/// 界面上「留空 = 跟随全局」「保持原样」都会存成空串，那种值必须在入口处清掉 ——
/// 否则空串会被当成一个真实的模型名发往上游。
fn trimmed(v: &Option<String>) -> Option<String> {
    v.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn is_valid_regex(pattern: &str) -> bool {
    regex::Regex::new(pattern).is_ok()
}

/// 回环或 `localhost`（含 `[::1]` 这种带方括号的写法）。
///
/// 只用来判断「这个地址是不是只对本机可见」。局域网 IP、`0.0.0.0` 都不算。
fn is_loopback_host(host: &str) -> bool {
    let h = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    h == "localhost"
        || h
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// 存档里有没有这个键。
///
/// 用来区分「用户明确关掉了某个开关」和「这个字段是本次新加的、老存档里没有」——
/// 两者反序列化出来都是 `false`，但该做的事情相反（前者尊重，后者要迁移）。
fn has_key(json: &str, key: &str) -> bool {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|v| v.get(key).map(|_| ()))
        .is_some()
}

/// 全局出站代理怎么选。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMode {
    /// 强制直连：机器上配着 `HTTPS_PROXY` 也不走。
    Direct,
    /// 跟随环境变量（`HTTPS_PROXY` / `ALL_PROXY` / `HTTP_PROXY`，大小写都看）。
    /// 默认值 —— 与引入本功能之前的行为逐字等价。
    #[default]
    System,
    /// 用 `url` 指定的那个地址。
    Manual,
    /// 认不出的取值。理由同 `ModelPolicyMode::Unknown`：不能让一个拼错的串
    /// 把整份设置打回默认值，那会连带丢掉用户配的监听端口、超时、模型策略。
    #[serde(other)]
    Unknown,
}

/// 全局代理设置。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxySettings {
    pub mode: ProxyMode,
    /// `mode == Manual` 时的地址，支持 `http:// https:// socks5:// socks5h://`。
    pub url: Option<String>,
    /// 忽略上游 TLS 证书校验（等价于 `curl -k`）。
    ///
    /// 存在的理由只有一个：抓包工具（mitmproxy / Fiddler / Charles）要解密 HTTPS 就得
    /// 用自签的 CA 重新签一遍，而那个 CA 默认不在系统信任库里。装了 CA 是正路，
    /// 但装 CA 有门槛、有时也改不动（无管理员权限、公司管控的机器），这个开关是兜底。
    ///
    /// 代价必须说清楚：证书链与主机名都不再校验，中间人无法再被发现。所以它是
    /// **opt-in 且默认关**，开启时 `build_with` 会打一条 warn，界面上也要挂警示。
    ///
    /// 作用范围是**所有出站连接**，与走不走代理无关 —— 开关说的是"不校验对端证书"，
    /// 内网自签名证书的模型服务同样适用。绑在代理模式上会造出一个隐性状态：
    /// 拨了开关却因为代理没启用而静默地仍然严格校验。
    pub insecure_tls: bool,
}

impl ProxySettings {
    pub fn normalized(mut self) -> Self {
        if self.mode == ProxyMode::Unknown {
            self.mode = ProxyMode::System;
        }
        self.url = trimmed(&self.url);
        // 选了「自定义」却没填地址，等价于直连 —— 在 resolve 里体现，
        // 这里只把模式收回去，免得界面上显示成"自定义代理"却什么都没配。
        if self.mode == ProxyMode::Manual && self.url.is_none() {
            self.mode = ProxyMode::Direct;
        }
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    /// 实际绑定的地址。**由 [`Self::allow_lan`] 决定**，不要直接当作用户意图读：
    /// 关了局域网访问时它恒为 `127.0.0.1`。
    pub listen_host: String,
    pub listen_port: u16,
    /// 应用启动时自动拉起网关。
    pub autostart_gateway: bool,
    /// 登录系统时自动启动 Apilot（写注册表 Run / LaunchAgent / XDG autostart）。
    /// 真正的状态以操作系统里的启动项为准，命令层读取时会用实际值覆盖它。
    #[serde(default)]
    pub autostart_app: bool,
    /// 关闭窗口时隐藏到系统托盘继续在后台运行，而不是退出进程。
    ///
    /// 网关是「客户端在背后一直用」的服务，用户点叉往往只是不想再看着窗口。
    /// 默认关：关着时行为与引入这个开关之前一致（关窗口即退出），
    /// 不会在用户没选过的情况下悄悄留一个后台进程。
    #[serde(default)]
    pub close_to_tray: bool,

    /// 局域网访问。默认关 —— 关着只绑回环，别的机器连不上。
    ///
    /// 单独一个开关而不是让用户自己把地址填成 `0.0.0.0`：这是在扩大暴露面，
    /// 应该是一次看得见、能收回的选择。打开后绑 `0.0.0.0`（`listen_host`
    /// 若是某个具体的非回环地址，就只绑那张网卡）。
    #[serde(default)]
    pub allow_lan: bool,

    /// 允许任意源站的网页调用网关（CORS）。**默认开**。
    ///
    /// 关着时 [`crate::gateway::guard`] 会把跨源网页请求挡回去：用户访问的
    /// 任意页面都能向回环发 POST，花掉他的渠道额度。但网关最现实的用法就是
    /// 「公网上的网页客户端 + 本机网关」（`https://lm.example.com` →
    /// `http://127.0.0.1:8787`），默认拦着会让这条路看起来完全是坏的。
    /// 打开后那道防线对这些页面就是敞开的 —— 不想要的人可以关掉。
    #[serde(default = "default_true_setting")]
    pub allow_browser_origins: bool,

    /// 上游首字节超时：**拿到响应头之后**，多久没收到第一个字节就判失败。
    pub first_byte_timeout_ms: u64,
    /// 流式空闲超时：两个 chunk 之间允许的最大间隔。
    pub idle_timeout_ms: u64,
    /// **等响应头**超时：请求发出去之后，多久还没拿到响应头就判失败。
    ///
    /// 必须单独有一项。上面那两个都从"拿到响应头"才起表，而中转站排队时
    /// 恰恰是连响应头都不给 —— 那段时间只剩渠道自己的 `timeout_ms` 兜底，
    /// 而它按分钟配、常常是几十分钟。表现就是实时视图里一个转圈转到天荒地老。
    ///
    /// 超时按 `UpstreamError::Timeout` 处理（可重试），因此会**自动换下一个候选
    /// 渠道**；没有别的候选时把 502 回给客户端，由它自己重试 —— 比干等十分钟
    /// 强得多。
    pub headers_timeout_ms: u64,
    /// 非流式请求整体超时：从发出到读完正文。
    pub request_timeout_ms: u64,

    /// 是否捕获并保留请求/响应原文。
    pub capture_enabled: bool,
    /// 捕获记录保留条数上限。
    pub capture_max_entries: u32,
    /// 请求明细与捕获原文的保留天数。`0` = 不按时间清理。
    ///
    /// 与 [`Self::capture_max_entries`] 是**两把锁，谁先到算谁**：条数上限管住
    /// 活跃用户的数据库体积，天数管住「很久没请求、但也不想一直留着」的历史。
    /// 捕获跟着明细一起清 —— 明细都过期了，只剩一份从列表里点不进去的原文没有意义。
    ///
    /// 默认 30 天，与引入这一项之前的固定值一致；想只留一天就填 1。
    #[serde(default = "default_log_retention_days")]
    pub log_retention_days: u32,

    pub cache_enabled: bool,
    pub cache_ttl_secs: u64,
    pub cache_max_entries: u32,

    /// 全局模型替换。默认关闭。
    pub model_policy: ModelPolicy,

    /// 接管客户端时怎么让客户端「正确地说话」。默认 `Both`（两个都写）。
    #[serde(
        default,
        // 旧键名。值那边由 `de_client_model_mode` 兼容（`true` = 只写模型名）。
        alias = "inject_client_model",
        deserialize_with = "de_client_model_mode"
    )]
    pub client_model_mode: ClientModelMode,

    /// 接管思考（是否思考 / 思考深度）。默认不接管。
    ///
    /// 与 [`Self::client_model_mode`] 相反，这一项**不写客户端配置**，而是在网关侧改写
    /// 请求参数 —— 三种客户端的思考本来就都是请求参数控制的，改写比配置客户端更直接。
    #[serde(default, deserialize_with = "de_thinking_mode")]
    pub thinking_mode: ThinkingMode,

    /// 全局出站代理。默认跟随环境变量 —— 与引入本功能之前逐字等价。
    pub proxy: ProxySettings,

    /// 跨协议转换到 Anthropic 时，自动在 system / tools / 最后一条消息上打
    /// `cache_control` 断点。
    ///
    /// 只在**转换**这条路上做：直通时客户端自己的断点原样保留，我们不去加戏。
    /// 默认开 —— Agent 会话的上下文几乎总在下一轮被复用，缓存写（1.25x）通常
    /// 一次就摊平；觉得不划算可以在设置里关掉。
    #[serde(default = "default_true_setting")]
    pub prompt_cache_injection: bool,

    /// 请求改写脚本（JS）。空 = 不改写。
    ///
    /// 脚本拿到的是**IR 的 JSON 形态**，返回 JSON 字符串即视为改写；任何异常 /
    /// 超时 / 非字符串返回都按「不改写」处理，**绝不让脚本拖垮请求**。
    /// 生效点在模型/思考确定之后、缓存键之前，所以缓存键看到的是改写后的请求。
    #[serde(default)]
    pub request_script: String,

    /// 响应改写脚本（JS，**只对非流式生效**）。空 = 不改写。
    ///
    /// 契约是「完整响应进、完整响应出」。真正的流式响应边收边发，等收完再改
    /// 客户端早就看到了 —— 所以流式走另一份 [`Self::response_delta_script`]。
    #[serde(default)]
    pub response_script: String,

    /// 流式增量改写脚本（JS，只对流式生效）。空 = 不改写。
    ///
    /// **与 `response_script` 是两份不同的契约**：这份每解出一个 `UnifiedDelta`
    /// 调一次，改完**立即**编码下发，首字延迟不变。代价是脚本看不到完整回答，
    /// 文本增量可能把一个词切成两半 —— 跨 chunk 的模式匹配要自己处理。
    #[serde(default)]
    pub response_delta_script: String,

    /// 启动后自动检查新版本。默认开。
    ///
    /// 发现新版只在界面顶部挂一条提示，**不会**自己下载或安装 —— 装不装由用户点。
    #[serde(default = "default_true_setting")]
    pub auto_check_update: bool,

    /// 查更新 / 下载安装包时允许走 GitHub 加速站（gh-proxy 等）。
    ///
    /// 默认开 —— 国内网络直连 `api.github.com` 经常整段不通，关着等于每次启动都
    /// 默默等一轮超时。关掉只试官方源，适合已配全局代理、或对镜像来源有顾虑的用户。
    #[serde(default = "default_true_setting")]
    pub use_github_mirror: bool,
}

/// 接管时对客户端模型配置做什么。
///
/// 两个手段解决同一件事的两个方面（详见 `crate::codex`）：
///
/// - **改模型名**：Codex 用不用 Responses Lite 只由模型元数据决定，而 GPT 系名字在它
///   内置目录里就是 Lite（工具塞进 `input[].additional_tools`），不少上游对这形状
///   **收下、200、静默忽略**。换一个它不认识的名字，元数据退回兜底那份 —— 经典顶层
///   `tools`，不联网、不依赖任何客户端开关。代价是兜底元数据没有 `apply_patch`。
/// - **下发目录**：把网关的模型目录地址写进客户端，让 Codex 拿完整元数据（**含
///   `apply_patch`**）。代价是要多写两个 Codex 的开关、且客户端启动时得够得着网关
///   （取不到会静默退回内置目录，也就是 Lite）。
///
/// 两个是**互补**的（`Both`），因为目录取不到时正好轮到名字那条路兜底。
///
/// 所以**默认就是 `Both`**：单用任何一条都留着一个已知的缺口 —— 只写名字要牺牲
/// `apply_patch`，只下发目录在网关没起（或目录被撤）时静默退回 Lite。两条一起写，
/// 缺口互相补上。想让 Apilot 一个字都不碰客户端配置的人，显式选 `Off`。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientModelMode {
    /// 不碰客户端自己选的模型。
    Off,
    /// 只写模型名。
    Rename,
    /// 只写模型目录地址（外加让它生效的两个开关）。
    Catalog,
    /// 两个都写。
    #[default]
    Both,
}

impl ClientModelMode {
    /// 认不出的值一律当成 [`Self::Off`]。
    ///
    /// 不能报错：`AppSettings` 是**整份** JSON 反序列化，任何一处出错都会让 `load()`
    /// 落到 `Self::default()`，把用户的端口、超时、缓存设置一起冲掉。以后加模式名时，
    /// 老版本读到新名字也只该是"这个我不认识，那就别动"，而不是把人家设置清空。
    pub fn parse(s: &str) -> Self {
        match s {
            "rename" => Self::Rename,
            "catalog" => Self::Catalog,
            "both" => Self::Both,
            _ => Self::Off,
        }
    }

    /// 要不要把模型名写进客户端配置。
    fn writes_model(self) -> bool {
        matches!(self, Self::Rename | Self::Both)
    }

    /// 要不要把目录地址（+ 两个开关）写进客户端配置。
    fn writes_catalog(self) -> bool {
        matches!(self, Self::Catalog | Self::Both)
    }
}

/// 读模式，顺便吃掉旧存档里那个布尔开关。
///
/// 那个字段（`inject_client_model`）只活了一天，但用户已经存过 `true` —— 直接换成枚举
/// 会让它变成未知字段、静默丢掉，用户会以为"我开的开关怎么自己关了"。`true` 就等于
/// 现在的「只写模型名」。
fn de_client_model_mode<'de, D>(deserializer: D) -> Result<ClientModelMode, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = serde_json::Value::deserialize(deserializer)?;
    Ok(match raw {
        serde_json::Value::Bool(true) => ClientModelMode::Rename,
        serde_json::Value::Bool(false) => ClientModelMode::Off,
        serde_json::Value::String(s) => ClientModelMode::parse(&s),
        _ => ClientModelMode::Off,
    })
}

/// 接管思考：一个全局档位，作用于**每一条**对话请求。
///
/// 放在网关侧而不是客户端配置里，是因为三种客户端（Claude Code / Codex / Gemini CLI）
/// 的思考本来就都是请求参数控制的 —— 改写参数比配置客户端更直接，也不必重启客户端的
/// 常驻进程、不必重新接管一次。
///
/// 界面上是一个下拉，因为**各家的参数名与取值并不通用**：
///
/// | 档位 | Anthropic 线 | OpenAI 系线 |
/// |---|---|---|
/// | 关 | 不发 `thinking` | 不发 `reasoning_effort` / `reasoning` |
/// | 低 / 中 / 高 / 极高 | `thinking.budget_tokens` = 4096 / 8192 / 16384 / 32768 | `effort` = low / medium / high / xhigh |
///
/// 「极高」这个档名取自仓库里 vendored 的 Codex 模型目录（GPT-6 系的
/// `supported_reasoning_levels` 就是 low/medium/high/xhigh/max/ultra）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingMode {
    /// 不接管：客户端发什么就是什么。
    #[default]
    Off,
    /// 不发送思考参数，由上游按默认处理。
    ///
    /// **注意这不是「一定不思考」**：IR 与三个 codec 都没有「关」这个概念，去掉参数
    /// 只是退回上游的默认档，而各家默认档不一样（推理模型照样推理）。真要"关"，
    /// 各家的表达方式还不同，且 Anthropic 官方的新模型根本不允许关。
    Disabled,
    Low,
    Medium,
    High,
    XHigh,
}

/// Anthropic 编码器在 `max_tokens` 缺失时补的那个数（见 `protocol::anthropic::request`）。
///
/// 这里跟着用同一个值：预算要按「上游实际会看到的 `max_tokens`」夹，而那个数在
/// 请求没带的时候正是由编码器决定的。
const ANTHROPIC_FALLBACK_MAX_TOKENS: u32 = 8192;

/// Anthropic 的 `thinking.budget_tokens` 下限。低于它上游直接 400。
const ANTHROPIC_MIN_BUDGET_TOKENS: u32 = 1024;

impl ThinkingMode {
    /// 认不出的值一律当成 [`Self::Off`]（理由同 [`ClientModelMode::parse`]）。
    pub fn parse(s: &str) -> Self {
        match s {
            "disabled" => Self::Disabled,
            "low" => Self::Low,
            "medium" => Self::Medium,
            "high" => Self::High,
            "xhigh" => Self::XHigh,
            _ => Self::Off,
        }
    }

    /// 档位 → 写进报文的参数：Anthropic 那侧要的是预算，OpenAI 系要的是档名。
    ///
    /// **两个一起给是有意的**：改写发生在渠道选定**之前**（路由与 selector 都在后面，
    /// 失败重试还会换渠道），所以此刻只知道入站协议、不知道上游用哪种线协议。只填一个
    /// 的话，首选渠道是 Anthropic、重试换到 OpenAI 渠道时这个配置就丢了。
    ///
    /// 返回 `None` 有两种情况，调用方都不该动请求：不接管的档位，以及**这个档位在这条
    /// 请求上表达不出来** —— Anthropic 要求 `1024 <= budget_tokens < max_tokens`，
    /// 请求的 `max_tokens` 太小时夹不出合法预算，与其发一个必然被拒的参数，不如不动。
    fn params(self, max_tokens: Option<u32>) -> Option<(u32, &'static str)> {
        let (budget, effort) = match self {
            Self::Off | Self::Disabled => return None,
            Self::Low => (4_096, "low"),
            Self::Medium => (8_192, "medium"),
            Self::High => (16_384, "high"),
            Self::XHigh => (32_768, "xhigh"),
        };

        let cap = max_tokens.unwrap_or(ANTHROPIC_FALLBACK_MAX_TOKENS);
        let budget = budget.min(cap.saturating_sub(1));
        (budget >= ANTHROPIC_MIN_BUDGET_TOKENS).then_some((budget, effort))
    }
}

/// 认不出的档位一律当「不接管」（理由同 `de_client_model_mode`）。
fn de_thinking_mode<'de, D>(deserializer: D) -> Result<ThinkingMode, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = serde_json::Value::deserialize(deserializer)?;
    Ok(match raw {
        serde_json::Value::String(s) => ThinkingMode::parse(&s),
        _ => ThinkingMode::Off,
    })
}

/// 把请求改成「不要求思考」，返回写进 IR 的那份配置（`enabled: false`）。
///
/// 全局档位「关闭」和起标题请求的强制关思考共用这一份，两条路不能各删各的。
///
/// 除了 IR 的 `reasoning`，还要去掉 `output_config.effort`：新版 Claude Code 根本不发
/// `thinking`，思考深度全靠它（实测起标题请求带的就是 `effort: "high"`）。它没建模、
/// 躺在 `extra` 里，不删的话跨协议重编码会原样带过去。同协议直通的原始 body 由
/// `patch_outbound_body` 按同样的口径删。
///
/// 只删、不写 `thinking: {type: "disabled"}`：Opus 5.5 / Sonnet 5.5 对它直接 400，
/// 把一条能过的请求变成失败不划算；何况实测经中转站的 DeepSeek 系对它照样思考。
pub fn disable_thinking(req: &mut UnifiedRequest) -> ReasoningConfig {
    if let Some(oc) = req
        .extra
        .get_mut("output_config")
        .and_then(|v| v.as_object_mut())
    {
        oc.remove("effort");
        if oc.is_empty() {
            req.extra.shift_remove("output_config");
        }
    }
    let cfg = ReasoningConfig {
        enabled: false,
        budget_tokens: None,
        effort: None,
    };
    req.reasoning = Some(cfg.clone());
    cfg
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            listen_host: "127.0.0.1".to_string(),
            listen_port: DEFAULT_PORT,
            autostart_gateway: true,
            autostart_app: false,
            close_to_tray: false,
            allow_lan: false,           // 默认只服务本机
            allow_browser_origins: true, // 公网网页客户端指向本机是最常见的用法

            first_byte_timeout_ms: 60_000,
            idle_timeout_ms: 300_000,
            headers_timeout_ms: 120_000,
            request_timeout_ms: 600_000,

            capture_enabled: true,
            capture_max_entries: 500,
            log_retention_days: default_log_retention_days(),

            cache_enabled: false, // 默认关：缓存会改变语义，需用户显式开启
            cache_ttl_secs: 3600,
            cache_max_entries: 1000,

            model_policy: ModelPolicy::default(), // 默认关闭
            client_model_mode: ClientModelMode::default(), // 默认两个都写：单走一条都会留缺口
            thinking_mode: ThinkingMode::default(), // 默认不接管：与引入本功能之前逐字等价
            proxy: ProxySettings::default(),      // 默认跟随环境变量
            prompt_cache_injection: true,         // Agent 会话的上下文通常会被复用
            request_script: String::new(),
            response_script: String::new(),
            response_delta_script: String::new(),
            auto_check_update: true, // 只提示不自动装，默认开着没有副作用
            use_github_mirror: true, // 国内直连 api.github.com 经常不通
        }
    }
}

impl AppSettings {
    /// 接管 `client` 时要写进它配置的模型名；不该写时是 `None`。
    ///
    /// 两个条件缺一不可：模式要求写名字、且这个客户端的生效规则**指定了**模型。
    /// `Custom` 和 `Passthrough` 都没有一个「Apilot 指定的模型名」可写 —— 前者的模型
    /// 要跑规则才知道，后者压根不改写，硬写一个名字反而会改变选路。
    pub fn client_model(&self, client: &str) -> Option<&str> {
        if !self.client_model_mode.writes_model() {
            return None;
        }
        let rule = self.model_policy.effective(client);
        match rule.mode {
            ModelPolicyMode::Always | ModelPolicyMode::Fallback => rule.model,
            _ => None,
        }
    }

    /// 接管时要不要把网关的模型目录地址也写进客户端配置。
    pub fn inject_catalog(&self) -> bool {
        self.client_model_mode.writes_catalog()
    }

    /// 把接管的思考配置写进 IR；不接管时返回 `None`，且**一个字段都不动**。
    ///
    /// 位置很讲究：必须在模型替换之后、缓存键之前（`gateway::pipeline::handle` 里）。
    /// 缓存键把思考配置算进去了，所以键与实际发出去的参数是同源的。
    ///
    /// 返回的那份克隆要一路带到出站组装处，作**同协议直通路径**改原始 body 的唯一依据。
    /// 那边不能自己从设置重算一遍 —— 两条路一旦在夹预算这类分支上分歧，就会变成
    /// 「缓存键按 A 算、字节按 B 发」，那是不会报错的错误缓存。
    pub fn apply_thinking(&self, req: &mut UnifiedRequest) -> Option<ReasoningConfig> {
        let cfg = match self.thinking_mode {
            // 不接管：连 `reasoning` 都不碰，客户端原样带过去。
            ThinkingMode::Off => return None,
            // 关闭用 `enabled: false` 表示，而不是 `None` —— 两者对编码器等价（都写不出
            // 任何字段），但同协议直通那条路要能分辨「显式关闭」与「不接管」：
            // 前者要去掉原始 body 里的键，后者一个字节都不能动。
            ThinkingMode::Disabled => return Some(disable_thinking(req)),
            // 档位在这条请求上表达不出来时不接管（理由见 `ThinkingMode::params`）。
            mode => {
                let (budget, effort) = mode.params(req.max_tokens)?;
                ReasoningConfig {
                    enabled: true,
                    budget_tokens: Some(budget),
                    effort: Some(effort.to_string()),
                }
            }
        };

        req.reasoning = Some(cfg.clone());
        Some(cfg)
    }

    pub fn listen_addr(&self) -> String {
        format!("{}:{}", self.bind_host(), self.listen_port)
    }

    /// 真正要绑的地址。
    ///
    /// 开关关着就只绑回环 —— 哪怕存档里 `listen_host` 还留着旧的非回环地址。
    /// 开关开着、而地址仍是回环（或没填）时绑 `0.0.0.0`：用户说的是"允许局域网
    /// 访问"，不是"只允许本机"。
    pub fn bind_host(&self) -> &str {
        let h = self.listen_host.trim();
        if !self.allow_lan {
            return "127.0.0.1";
        }
        if h.is_empty() || is_loopback_host(h) {
            "0.0.0.0"
        } else {
            h
        }
    }

    /// 把用户输入夹到合法区间。
    ///
    /// 端口 0 是合法的（绑定随机可用端口），但 1024 以下在部分平台需要特权，
    /// 网关只服务本机客户端，没有理由占用特权端口 —— 一律拒绝并回落默认值。
    pub fn normalized(mut self) -> Self {
        if self.listen_port < 1024 {
            self.listen_port = DEFAULT_PORT;
        }
        // 让存下来的地址与真正绑定的地址一致：界面上的输入框显示的是它，
        // 对不上的话用户会以为自己配的是 127.0.0.1。
        let host = self.listen_host.trim().to_string();
        self.listen_host = if self.allow_lan {
            if host.is_empty() || is_loopback_host(&host) {
                "0.0.0.0".to_string()
            } else {
                host
            }
        } else {
            "127.0.0.1".to_string()
        };
        self.first_byte_timeout_ms = self.first_byte_timeout_ms.clamp(1_000, 600_000);
        self.idle_timeout_ms = self.idle_timeout_ms.clamp(1_000, 3_600_000);
        self.headers_timeout_ms = self.headers_timeout_ms.clamp(1_000, 600_000);
        self.request_timeout_ms = self.request_timeout_ms.clamp(1_000, 3_600_000);
        self.cache_max_entries = self.cache_max_entries.clamp(1, 100_000);
        self.capture_max_entries = self.capture_max_entries.clamp(1, 100_000);
        // 0 是合法值（不按时间清理），所以下界是 0 而不是 1。
        self.log_retention_days = self.log_retention_days.min(3_650);
        self.model_policy = self.model_policy.normalized();
        self.proxy = self.proxy.normalized();
        self
    }

    /// 从数据库加载；缺失或损坏时回落默认值（不阻塞启动）。
    pub async fn load(pool: &SqlitePool) -> AppResult<Self> {
        let raw: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings_kv WHERE key = ?1")
                .bind(SETTINGS_KEY)
                .fetch_optional(pool)
                .await?;

        Ok(match raw {
            Some(json) => match serde_json::from_str::<Self>(&json) {
                Ok(mut s) => {
                    // 老存档里的旧模式要**在这里**就折算掉：判定逻辑不该为了兼容
                    // 永远带着一条分支，而且不折算的话，用户在下次「保存」之前的
                    // 行为跟之后不一致。
                    s.model_policy = s.model_policy.normalized();
                    // 新增 `allow_lan` 之前的存档：用户当年把地址填成了非回环，
                    // 就是明确要局域网访问。不折算的话升级后它会静默失效，而那
                    // 是一个已经能用的配置突然坏掉。
                    if !has_key(&json, "allow_lan") && !is_loopback_host(&s.listen_host) {
                        s.allow_lan = true;
                    }
                    s
                }
                Err(e) => {
                    // 设置损坏不该让应用起不来，记录后走默认值。
                    tracing::warn!("设置解析失败，使用默认值: {e}");
                    Self::default()
                }
            },
            None => Self::default(),
        })
    }

    pub async fn save(&self, pool: &SqlitePool) -> AppResult<()> {
        let json = serde_json::to_string(self)?;
        sqlx::query(
            "INSERT INTO settings_kv (key, value, updated_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = excluded.updated_at",
        )
        .bind(SETTINGS_KEY)
        .bind(json)
        .bind(crate::util::now_ms())
        .execute(pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn load_returns_defaults_when_absent() {
        let pool = crate::storage::db::open_memory().await.unwrap();
        let s = AppSettings::load(&pool).await.unwrap();
        assert_eq!(s.listen_port, DEFAULT_PORT);
        assert_eq!(s.listen_host, "127.0.0.1");
        assert!(s.autostart_gateway);
        // 老存档里没有这个字段，反序列化后必须是「关」而不是把应用留在后台。
        assert!(!s.close_to_tray);
    }

    #[tokio::test]
    async fn save_then_load_roundtrips() {
        let pool = crate::storage::db::open_memory().await.unwrap();
        let mut s = AppSettings::default();
        s.listen_port = 9999;
        s.cache_enabled = true;
        s.save(&pool).await.unwrap();

        let loaded = AppSettings::load(&pool).await.unwrap();
        assert_eq!(loaded.listen_port, 9999);
        assert!(loaded.cache_enabled);
    }

    #[tokio::test]
    async fn save_overwrites_existing_row() {
        let pool = crate::storage::db::open_memory().await.unwrap();
        let mut s = AppSettings::default();
        s.save(&pool).await.unwrap();
        s.listen_port = 1234;
        s.save(&pool).await.unwrap();

        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM settings_kv WHERE key = ?1")
            .bind(SETTINGS_KEY)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, 1, "重复保存不应产生多行");
        assert_eq!(AppSettings::load(&pool).await.unwrap().listen_port, 1234);
    }

    #[tokio::test]
    async fn corrupt_settings_fall_back_to_defaults() {
        let pool = crate::storage::db::open_memory().await.unwrap();
        sqlx::query("INSERT INTO settings_kv (key, value, updated_at) VALUES (?1, ?2, 0)")
            .bind(SETTINGS_KEY)
            .bind("{ this is not json")
            .execute(&pool)
            .await
            .unwrap();

        let s = AppSettings::load(&pool).await.unwrap();
        assert_eq!(s.listen_port, DEFAULT_PORT);
        assert_eq!(s.model_policy.mode, ModelPolicyMode::Passthrough);
    }

    #[test]
    fn legacy_off_mode_value_still_deserializes() {
        // 老存档写的是 "off"。读不出来不是小事：整份设置会回落默认值，
        // 用户的端口、超时、缓存设置一起没了。
        let p: ModelPolicy = serde_json::from_str(r#"{"mode":"off"}"#).unwrap();
        assert_eq!(p.mode, ModelPolicyMode::Passthrough);

        let json = serde_json::to_string(&p.normalized()).unwrap();
        assert!(json.contains("\"passthrough\""), "再存回去该写新名字: {json}");
    }

    #[tokio::test]
    async fn legacy_settings_do_not_reset_unrelated_fields() {
        // 这条是整份设置被冲掉的回归闸门：老存档里同时有旧模式与普通字段。
        let pool = crate::storage::db::open_memory().await.unwrap();
        sqlx::query("INSERT INTO settings_kv (key, value, updated_at) VALUES (?1, ?2, 0)")
            .bind(SETTINGS_KEY)
            .bind(
                r#"{"listen_port":9999,"listen_host":"0.0.0.0",
                    "model_policy":{"mode":"off","per_client":{"codex":"gpt-5"}}}"#,
            )
            .execute(&pool)
            .await
            .unwrap();

        let s = AppSettings::load(&pool).await.unwrap();
        assert_eq!(s.listen_port, 9999, "一个旧模式串不该把端口一起打回默认值");
        assert_eq!(s.listen_host, "0.0.0.0");
        assert_eq!(s.model_policy.mode, ModelPolicyMode::Passthrough);
        assert!(s.allow_lan, "老存档里的非回环地址应当折算成「局域网访问已打开」");
    }

    #[tokio::test]
    async fn an_explicitly_disabled_lan_switch_is_respected() {
        // 有 `allow_lan` 这个键就说明是用户自己选的「关」，不能按老存档去迁就
        // 那个残留的非回环地址 —— 否则开关永远关不上。
        let pool = crate::storage::db::open_memory().await.unwrap();
        sqlx::query("INSERT INTO settings_kv (key, value, updated_at) VALUES (?1, ?2, 0)")
            .bind(SETTINGS_KEY)
            .bind(r#"{"listen_host":"0.0.0.0","allow_lan":false}"#)
            .execute(&pool)
            .await
            .unwrap();

        let s = AppSettings::load(&pool).await.unwrap();
        assert!(!s.allow_lan);
        assert_eq!(s.bind_host(), "127.0.0.1");
    }

    #[test]
    fn browser_origins_default_to_open_even_for_old_archives() {
        // 默认开：老存档里没有这个键，读出来就该是放行 —— 否则用户升级后
        // 网页客户端还是被挡，看起来就像"修复没生效"。
        let s: AppSettings = serde_json::from_str(r#"{"listen_port":9999}"#).unwrap();
        assert!(s.allow_browser_origins);

        let off: AppSettings =
            serde_json::from_str(r#"{"allow_browser_origins":false}"#).unwrap();
        assert!(!off.allow_browser_origins, "显式关掉要尊重");
    }

    #[test]
    fn lan_off_only_binds_loopback() {
        // 哪怕存档里残留着旧的非回环地址，开关关着就只绑回环。
        let s = AppSettings {
            listen_host: "192.168.1.5".into(),
            ..Default::default()
        };
        assert_eq!(s.bind_host(), "127.0.0.1");
    }

    #[test]
    fn lan_on_binds_all_interfaces_when_the_host_is_loopback() {
        // 用户选的是"允许局域网"，不是"只允许本机"。
        let s = AppSettings {
            allow_lan: true,
            ..Default::default()
        };
        assert_eq!(s.bind_host(), "0.0.0.0");
    }

    #[test]
    fn lan_on_keeps_an_explicit_interface() {
        let s = AppSettings {
            allow_lan: true,
            listen_host: "192.168.1.5".into(),
            ..Default::default()
        };
        assert_eq!(s.bind_host(), "192.168.1.5");
    }

    #[test]
    fn normalized_makes_the_stored_host_match_the_real_binding() {
        // 界面上的地址栏显示的就是它，对不上的话用户会以为绑的是 127.0.0.1。
        let off = AppSettings {
            allow_lan: false,
            listen_host: "0.0.0.0".into(),
            ..Default::default()
        }
        .normalized();
        assert_eq!(off.listen_host, "127.0.0.1");

        let on = AppSettings {
            allow_lan: true,
            ..Default::default()
        }
        .normalized();
        assert_eq!(on.listen_host, "0.0.0.0");
    }

    #[test]
    fn legacy_per_client_mode_migrates_to_a_client_rule() {
        let old = r#"{"mode":"per_client","active_model":"deepseek-chat",
                      "per_client":{"codex":"gpt-5"}}"#;
        let p: ModelPolicy = serde_json::from_str(old).unwrap();
        let n = p.normalized();

        assert_eq!(n.mode, ModelPolicyMode::Always);
        assert_eq!(n.active_model.as_deref(), Some("deepseek-chat"));

        // 没配过的客户端拿全局那个 —— 与旧的「没配到的客户端用 active_model」一致。
        let other = n.effective("cursor");
        assert_eq!(other.mode, ModelPolicyMode::Always);
        assert_eq!(other.model, Some("deepseek-chat"));

        // 配过的客户端拿自己的。
        let codex = n.effective("codex");
        assert_eq!(codex.mode, ModelPolicyMode::Always);
        assert_eq!(codex.model, Some("gpt-5"));
    }

    #[test]
    fn legacy_per_client_without_a_global_model_becomes_passthrough() {
        let old = r#"{"mode":"per_client","per_client":{"codex":"gpt-5"}}"#;
        let n = serde_json::from_str::<ModelPolicy>(old).unwrap().normalized();

        assert_eq!(n.mode, ModelPolicyMode::Passthrough);
        assert_eq!(n.effective("cursor").mode, ModelPolicyMode::Passthrough);
        assert_eq!(n.effective("codex").model, Some("gpt-5"));
    }

    #[test]
    fn legacy_client_string_value_is_read_as_unconditional_override() {
        // 老格式里 per_client 的值直接就是模型名。untagged 少了它，
        // 这份设置会因为类型不匹配而整份回落默认值。
        let old = r#"{"mode":"passthrough","per_client":{"codex":"gpt-5"}}"#;
        let n = serde_json::from_str::<ModelPolicy>(old).unwrap().normalized();

        let codex = n.effective("codex");
        assert_eq!(codex.mode, ModelPolicyMode::Always);
        assert_eq!(codex.model, Some("gpt-5"));
    }

    #[test]
    fn unknown_match_kind_is_dropped_instead_of_resetting_settings() {
        // 手改 JSON 拼错一个匹配方式，只该让那一行失效。
        let old = r#"{"listen_port":9999,"model_policy":{"mode":"custom",
                      "custom":{"form":"table","table":[
                        {"match_kind":"nope","pattern":"a","target":"b"},
                        {"match_kind":"exact","pattern":"a","target":"b"}]}}}"#;
        let s: AppSettings = serde_json::from_str(old).unwrap();
        assert_eq!(s.listen_port, 9999);

        let n = s.model_policy.normalized();
        assert_eq!(n.custom.table.len(), 1);
        assert_eq!(n.custom.table[0].match_kind, MatchKind::Exact);
    }

    #[test]
    fn custom_rows_with_blank_patterns_are_dropped() {
        let p = ModelPolicy {
            mode: ModelPolicyMode::Custom,
            custom: CustomRules {
                table: vec![
                    row(MatchKind::Prefix, Some("   "), Some("x")),
                    row(MatchKind::Exact, Some(" gpt-5 "), Some("x")),
                    // 兜底行不需要表达式，留着。
                    row(MatchKind::Any, None, Some("x")),
                ],
                ..Default::default()
            },
            ..Default::default()
        };

        let table = p.normalized().custom.table;
        assert_eq!(table.len(), 2, "空表达式的行该被丢掉");
        assert_eq!(table[0].match_kind, MatchKind::Exact);
        assert_eq!(table[0].pattern.as_deref(), Some("gpt-5"));
        assert_eq!(table[1].match_kind, MatchKind::Any);
    }

    #[test]
    fn custom_rows_with_a_broken_regex_are_dropped() {
        let p = ModelPolicy {
            mode: ModelPolicyMode::Custom,
            custom: CustomRules {
                table: vec![
                    row(MatchKind::Regex, Some("("), Some("x")),
                    row(MatchKind::Regex, Some("^gpt-\\d$"), Some("x")),
                ],
                ..Default::default()
            },
            ..Default::default()
        };

        let table = p.normalized().custom.table;
        assert_eq!(table.len(), 1, "编译不过的正则该在入口处就丢掉");
        assert_eq!(table[0].pattern.as_deref(), Some("^gpt-\\d$"));
    }

    #[test]
    fn an_all_inherit_client_entry_is_dropped() {
        let mut p = ModelPolicy::default();
        p.per_client
            .insert("codex".into(), ClientOverride::Rule(ClientRule::default()));
        // 模式是跟随全局、却留着个模型：那也是跟随全局，模型一并清掉。
        p.per_client.insert(
            "cursor".into(),
            ClientOverride::Rule(ClientRule {
                mode: ClientMode::Inherit,
                model: Some("gpt-5".into()),
                ..Default::default()
            }),
        );

        assert!(p.normalized().per_client.is_empty());
    }

    #[test]
    fn a_client_custom_rule_with_an_empty_table_is_kept() {
        // 明确设成自定义规则、表却是空的：它是有意义的（这个客户端永不改写），
        // 不能当成"跟随全局"丢掉。
        let mut p = ModelPolicy::default();
        p.per_client.insert(
            "codex".into(),
            ClientOverride::Rule(ClientRule {
                mode: ClientMode::Custom,
                ..Default::default()
            }),
        );

        let n = p.normalized();
        assert_eq!(n.per_client.len(), 1);
        assert_eq!(n.effective("codex").mode, ModelPolicyMode::Custom);
    }

    #[test]
    fn switching_form_keeps_both_sub_forms() {
        // 界面上切「映射表 / JavaScript」不该丢掉另一套。
        let rules = CustomRules {
            form: CustomForm::Script,
            table: vec![row(MatchKind::Any, None, Some("m"))],
            script: Some("function resolve(){ return null }".into()),
        };

        let n = rules.normalized();
        assert_eq!(n.form, CustomForm::Script);
        assert_eq!(n.table.len(), 1, "切成脚本不该把映射表丢掉");
        assert!(n.script.is_some());
    }

    #[test]
    fn the_default_mode_writes_both_halves() {
        // 默认值本身是个决定：只写名字要牺牲 apply_patch，只下发目录在网关没起时
        // 会静默退回 Lite。所以默认两条一起写，让它们互相兜底。
        let settings = AppSettings {
            model_policy: ModelPolicy {
                mode: ModelPolicyMode::Fallback,
                active_model: Some("deepseek-chat".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(settings.client_model_mode, ClientModelMode::Both);
        assert_eq!(settings.client_model("codex"), Some("deepseek-chat"));
        assert!(settings.inject_catalog());
    }

    #[test]
    fn off_mode_writes_nothing() {
        // 显式选了「不碰」时，用户自己挑的模型名一个字都不该被我们改掉。
        let settings = AppSettings {
            client_model_mode: ClientModelMode::Off,
            model_policy: ModelPolicy {
                mode: ModelPolicyMode::Fallback,
                active_model: Some("deepseek-chat".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(settings.client_model("codex"), None);
        assert!(!settings.inject_catalog());
    }

    #[test]
    fn rename_mode_writes_the_named_model_only() {
        let settings = AppSettings {
            client_model_mode: ClientModelMode::Rename,
            model_policy: ModelPolicy {
                mode: ModelPolicyMode::Fallback,
                active_model: Some("deepseek-chat".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(settings.client_model("codex"), Some("deepseek-chat"));
        assert!(!settings.inject_catalog(), "只写名字时不该顺手塞目录地址");
    }

    #[test]
    fn catalog_mode_injects_the_catalog_and_leaves_the_name_alone() {
        // 「只下发目录」是给"客户端名字别动、但要 apply_patch"的人用的。
        let settings = AppSettings {
            client_model_mode: ClientModelMode::Catalog,
            model_policy: ModelPolicy {
                mode: ModelPolicyMode::Fallback,
                active_model: Some("deepseek-chat".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(settings.client_model("codex"), None);
        assert!(settings.inject_catalog());
    }

    #[test]
    fn both_mode_does_both() {
        let settings = AppSettings {
            client_model_mode: ClientModelMode::Both,
            model_policy: ModelPolicy {
                mode: ModelPolicyMode::Fallback,
                active_model: Some("deepseek-chat".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(settings.client_model("codex"), Some("deepseek-chat"));
        assert!(settings.inject_catalog());
    }

    #[test]
    fn passthrough_mode_has_no_model_to_inject() {
        // Passthrough 的意思就是"不改写客户端要的模型"，所以没有一个名字能写进
        // 客户端配置；硬写一个反而会改变选路。
        let settings = AppSettings {
            client_model_mode: ClientModelMode::Both,
            model_policy: ModelPolicy {
                mode: ModelPolicyMode::Passthrough,
                active_model: Some("deepseek-chat".into()),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(settings.client_model("codex"), None);
    }

    #[test]
    fn injected_model_follows_each_clients_own_rule() {
        // 模型策略允许给单个客户端单独指定模型；写进客户端配置的必须是**它自己**
        // 生效的那个，不然客户端报的模型名和网关实际用的会对不上。
        let mut policy = ModelPolicy {
            mode: ModelPolicyMode::Fallback,
            active_model: Some("deepseek-chat".into()),
            ..Default::default()
        };
        policy.per_client.insert(
            "codex".into(),
            ClientOverride::Legacy("deepseek-reasoner".into()),
        );
        let settings = AppSettings {
            client_model_mode: ClientModelMode::Rename,
            model_policy: policy,
            ..Default::default()
        };

        assert_eq!(settings.client_model("codex"), Some("deepseek-reasoner"));
        assert_eq!(settings.client_model("claude-code"), Some("deepseek-chat"));
    }

    #[test]
    fn the_old_bool_setting_still_means_rename() {
        // 那个布尔开关只活了一天，但用户已经存过 true。直接换成枚举会让它变成未知
        // 字段被静默丢掉，用户会以为"我开的开关怎么自己关了"。
        let old: AppSettings = serde_json::from_str(r#"{"inject_client_model":true}"#).unwrap();
        assert_eq!(old.client_model_mode, ClientModelMode::Rename);

        let off: AppSettings = serde_json::from_str(r#"{"inject_client_model":false}"#).unwrap();
        assert_eq!(off.client_model_mode, ClientModelMode::Off);
    }

    #[test]
    fn an_unknown_mode_name_never_resets_the_whole_settings() {
        // `AppSettings` 是整份反序列化，**任何一处出错**都会让 `load()` 落到默认值，
        // 把用户的端口、超时、缓存一起冲掉。所以认不出的模式名只能是"我不认识，那我
        // 别动"，绝不能报错 —— 以后加模式名时，老版本读到新名字才不至于清空设置。
        let s: AppSettings =
            serde_json::from_str(r#"{"listen_port":9999,"client_model_mode":"some_future_mode"}"#)
                .unwrap();
        assert_eq!(s.client_model_mode, ClientModelMode::Off);
        assert_eq!(s.listen_port, 9999, "认不出的模式名不该把端口打回默认值");
    }

    // --- 思考接管 ---

    fn settings_with(thinking_mode: ThinkingMode) -> AppSettings {
        AppSettings {
            thinking_mode,
            ..Default::default()
        }
    }

    /// 一条带 max_tokens 的请求，够放下所有档位的预算。
    fn request(max_tokens: Option<u32>) -> UnifiedRequest {
        let mut req = UnifiedRequest::new("m");
        req.max_tokens = max_tokens;
        req
    }

    #[test]
    fn an_unknown_thinking_mode_never_resets_the_whole_settings() {
        // 与模式名同一条铁律：整份反序列化，任何一处报错都会把用户的设置冲掉。
        let s: AppSettings =
            serde_json::from_str(r#"{"listen_port":9999,"thinking_mode":"some_future_tier"}"#)
                .unwrap();
        assert_eq!(s.thinking_mode, ThinkingMode::Off);
        assert_eq!(s.listen_port, 9999);
    }

    #[test]
    fn thinking_mode_defaults_to_off_when_the_field_is_missing() {
        // 老存档里没有这个键。默认必须是不接管，否则升级一次就悄悄改了所有人的请求。
        let s: AppSettings = serde_json::from_str(r#"{"listen_port":9000}"#).unwrap();
        assert_eq!(s.thinking_mode, ThinkingMode::Off);
    }

    #[test]
    fn every_tier_writes_both_a_budget_and_an_effort() {
        // 两个字段一起写是有意的：改写发生在渠道选定之前，重试还可能换到另一种线
        // 协议上。只填一个，换协议那一刻这个配置就丢了。
        for (mode, budget, effort) in [
            (ThinkingMode::Low, 4_096, "low"),
            (ThinkingMode::Medium, 8_192, "medium"),
            (ThinkingMode::High, 16_384, "high"),
            (ThinkingMode::XHigh, 32_768, "xhigh"),
        ] {
            let mut req = request(Some(100_000));
            let applied = settings_with(mode).apply_thinking(&mut req).unwrap();

            assert!(applied.enabled, "{mode:?}");
            assert_eq!(applied.budget_tokens, Some(budget), "{mode:?}");
            assert_eq!(applied.effort.as_deref(), Some(effort), "{mode:?}");
            assert_eq!(req.reasoning, Some(applied), "IR 里必须是同一份");
        }
    }

    #[test]
    fn a_budget_never_reaches_max_tokens() {
        // Anthropic 要求 budget_tokens 严格小于 max_tokens，违反即 400。
        let mut req = request(Some(5_000));
        let applied = settings_with(ThinkingMode::XHigh)
            .apply_thinking(&mut req)
            .unwrap();

        assert_eq!(applied.budget_tokens, Some(4_999));
        assert_eq!(applied.effort.as_deref(), Some("xhigh"), "档名不该被一起夹掉");
    }

    #[test]
    fn a_max_tokens_too_small_to_hold_a_budget_is_left_alone() {
        // 夹不出合法预算（Anthropic 的下限是 1024）时宁可不注入：发一个必然被拒的
        // 参数，只会把一条本来能过的请求变成 400。
        for max_tokens in [Some(1_024), Some(500), Some(0)] {
            let mut req = request(max_tokens);
            assert!(
                settings_with(ThinkingMode::High)
                    .apply_thinking(&mut req)
                    .is_none(),
                "max_tokens={max_tokens:?}"
            );
            assert_eq!(req.reasoning, None, "不注入时一个字段都不该动");
        }
    }

    #[test]
    fn a_missing_max_tokens_is_clamped_against_the_encoders_default() {
        // max_tokens 缺失时 Anthropic 编码器会补 8192，所以预算是按 8191 夹的 ——
        // 按"没有上限"估出来的预算会撞上那个默认值，一样 400。
        let mut req = request(None);
        let applied = settings_with(ThinkingMode::High)
            .apply_thinking(&mut req)
            .unwrap();

        assert_eq!(applied.budget_tokens, Some(8_191));
    }

    #[test]
    fn off_leaves_the_requests_own_thinking_config_alone() {
        // 不接管 == 与引入本功能之前逐字等价。客户端自己的配置不能被顺手改掉。
        let own = ReasoningConfig {
            enabled: true,
            budget_tokens: Some(2_048),
            effort: None,
        };
        let mut req = request(Some(100_000));
        req.reasoning = Some(own.clone());

        assert!(settings_with(ThinkingMode::Off)
            .apply_thinking(&mut req)
            .is_none());
        assert_eq!(req.reasoning, Some(own), "不接管时应当原封不动");
    }

    #[test]
    fn disabled_clears_the_requests_own_thinking_config() {
        // 「关闭」要盖掉客户端自己开的思考。写成 `enabled:false` 而不是 `None`，
        // 是因为同协议直通那条路要能分辨它与「不接管」。
        let mut req = request(Some(100_000));
        req.reasoning = Some(ReasoningConfig {
            enabled: true,
            budget_tokens: Some(2_048),
            effort: None,
        });

        let applied = settings_with(ThinkingMode::Disabled)
            .apply_thinking(&mut req)
            .unwrap();

        assert!(!applied.enabled);
        assert_eq!(applied.budget_tokens, None);
        assert_eq!(applied.effort, None);
        assert_eq!(req.reasoning, Some(applied));
    }

    #[test]
    fn disabling_thinking_also_drops_the_effort_claude_code_actually_sends() {
        // 实测新版 Claude Code 的起标题请求：没有 `thinking`，思考深度只在
        // `output_config.effort` 里。`format`（结构化输出）是客户端要的，不能跟着删。
        let mut req = request(Some(32_000));
        req.extra.insert(
            "output_config".into(),
            serde_json::json!({ "effort": "high", "format": { "type": "json_schema" } }),
        );
        let cfg = disable_thinking(&mut req);

        assert!(!cfg.enabled);
        assert_eq!(req.reasoning, Some(cfg));
        assert_eq!(req.extra["output_config"], serde_json::json!({ "format": { "type": "json_schema" } }));

        // 只剩 effort 的话整个对象去掉，别留个空 `{}` 给上游。
        let mut req = request(Some(32_000));
        req.extra.insert("output_config".into(), serde_json::json!({ "effort": "high" }));
        disable_thinking(&mut req);
        assert!(!req.extra.contains_key("output_config"));
    }

    #[test]
    fn the_disabled_tier_drops_the_effort_too() {
        // 全局档位「关闭」与起标题的强制关思考走同一份逻辑。
        let mut req = request(Some(100_000));
        req.extra.insert("output_config".into(), serde_json::json!({ "effort": "xhigh" }));
        settings_with(ThinkingMode::Disabled).apply_thinking(&mut req).unwrap();
        assert!(!req.extra.contains_key("output_config"));
    }

    #[test]
    fn client_rule_without_its_own_model_uses_the_global_one() {
        let mut p = ModelPolicy {
            mode: ModelPolicyMode::Passthrough,
            active_model: Some("deepseek-chat".into()),
            ..Default::default()
        };
        p.per_client.insert(
            "codex".into(),
            ClientOverride::Rule(ClientRule {
                mode: ClientMode::Always,
                model: None,
                ..Default::default()
            }),
        );

        let n = p.normalized();
        assert_eq!(n.effective("claude-code").mode, ModelPolicyMode::Passthrough);
        let codex = n.effective("codex");
        assert_eq!(codex.mode, ModelPolicyMode::Always);
        assert_eq!(codex.model, Some("deepseek-chat"), "只改了模式的客户端沿用全局模型");
    }

    #[test]
    fn blank_active_model_becomes_none() {
        let p = ModelPolicy {
            mode: ModelPolicyMode::Always,
            active_model: Some("   ".into()),
            ..Default::default()
        };
        assert_eq!(p.normalized().active_model, None);
    }

    fn row(kind: MatchKind, pattern: Option<&str>, target: Option<&str>) -> MappingRow {
        MappingRow {
            match_kind: kind,
            pattern: pattern.map(String::from),
            target: target.map(String::from),
            ..Default::default()
        }
    }

    // -----------------------------------------------------------------------
    // 代理设置
    // -----------------------------------------------------------------------

    #[test]
    fn an_old_settings_file_without_a_proxy_block_still_loads() {
        // 老存档里没有 proxy 字段，必须回落成"跟随环境变量"而不是整份设置打回默认 ——
        // 后者会连带丢掉用户配的监听端口、超时、模型策略。
        let old = r#"{"listen_port": 9999, "cache_enabled": true}"#;
        let s: AppSettings = serde_json::from_str(old).unwrap();
        assert_eq!(s.listen_port, 9999);
        assert_eq!(s.proxy.mode, ProxyMode::System);
        assert_eq!(s.proxy.url, None);
    }

    #[test]
    fn an_old_settings_file_without_scripts_or_prompt_cache_still_loads() {
        // 脚本与提示缓存开关都是后加的字段。老存档里没有它们时，只该让这两个
        // 新功能取默认值 —— 整份设置打回默认会连带冲掉端口、捕获上限等配置。
        let old = r#"{"listen_port": 9999, "capture_max_entries": 42}"#;
        let s: AppSettings = serde_json::from_str(old).unwrap();
        assert_eq!(s.listen_port, 9999);
        assert_eq!(s.capture_max_entries, 42);
        assert!(s.prompt_cache_injection, "缺字段时默认开启提示缓存注入");
        assert!(s.request_script.is_empty());
        assert!(s.response_script.is_empty());
        assert!(s.response_delta_script.is_empty());
    }

    #[test]
    fn an_old_settings_file_keeps_the_30_day_retention() {
        // `log_retention_days` 是后加的字段。老存档缺键时必须拿回当年的固定期限
        // （30 天），而不是被 u32 的零值变成「永不清理」—— 那会让数据库重新无限长。
        let old = r#"{"listen_port": 9999}"#;
        let s: AppSettings = serde_json::from_str(old).unwrap();
        assert_eq!(s.log_retention_days, 30);

        let one_day = AppSettings {
            log_retention_days: 1,
            ..Default::default()
        };
        assert_eq!(one_day.normalized().log_retention_days, 1);

        let unlimited = AppSettings {
            log_retention_days: 0,
            ..Default::default()
        };
        assert_eq!(
            unlimited.normalized().log_retention_days,
            0,
            "0 是合法的「不按时间清理」，不能被夹成 1"
        );
    }

    #[test]
    fn a_misspelled_proxy_mode_falls_back_to_system_not_to_a_reset() {
        // `#[serde(other)]` 的意义：认不出的枚举串只影响它自己那一项。
        let raw = r#"{"listen_port": 9999, "proxy": {"mode": "soocks5"}}"#;
        let s: AppSettings = serde_json::from_str(raw).unwrap();
        assert_eq!(s.listen_port, 9999);
        assert_eq!(s.proxy.mode, ProxyMode::Unknown);
        assert_eq!(s.normalized().proxy.mode, ProxyMode::System);
    }

    #[test]
    fn a_blank_proxy_url_is_cleared() {
        let s = AppSettings {
            proxy: ProxySettings {
                mode: ProxyMode::Manual,
                url: Some("   ".into()),
                insecure_tls: false,
            },
            ..Default::default()
        };
        assert_eq!(s.normalized().proxy.url, None);
    }

    #[test]
    fn manual_mode_without_a_url_becomes_direct() {
        // 界面上"选了自定义却没填地址"很常见；留着 Manual 会显示成配了代理，
        // 实际却不生效，不如直接折成直连。
        let s = ProxySettings {
            mode: ProxyMode::Manual,
            url: None,
            insecure_tls: false,
        };
        assert_eq!(s.normalized().mode, ProxyMode::Direct);
    }

    #[test]
    fn a_real_proxy_url_survives_normalization() {
        let s = ProxySettings {
            mode: ProxyMode::Manual,
            url: Some("  socks5://127.0.0.1:1080  ".into()),
            insecure_tls: false,
        };
        let n = s.normalized();
        assert_eq!(n.mode, ProxyMode::Manual);
        assert_eq!(n.url.as_deref(), Some("socks5://127.0.0.1:1080"));
    }

    #[test]
    fn an_old_proxy_block_without_the_tls_switch_still_loads() {
        // 这一行是升级前真实落库的样子。缺字段必须回落成"严格校验"，
        // 而且**不能**因为缺字段就把 mode/url 一起打回默认 —— 那等于用户
        // 升级一次，代理配置就没了。
        let raw = r#"{"mode":"manual","url":"http://127.0.0.1:8080"}"#;
        let parsed: ProxySettings = serde_json::from_str(raw).expect("老配置必须能读进来");
        assert_eq!(parsed.mode, ProxyMode::Manual);
        assert_eq!(parsed.url.as_deref(), Some("http://127.0.0.1:8080"));
        assert!(!parsed.insecure_tls, "缺字段时默认必须是严格校验");
    }

    #[test]
    fn the_tls_switch_survives_a_round_trip() {
        let s = ProxySettings {
            mode: ProxyMode::Manual,
            url: Some("http://127.0.0.1:8080".into()),
            insecure_tls: true,
        };
        let parsed: ProxySettings =
            serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert!(parsed.insecure_tls);
    }

    #[test]
    fn normalization_never_silently_flips_the_tls_switch_back_on() {
        // 规范化只该动 mode/url。悄悄把开关关掉会让用户以为"抓包又坏了"，
        // 而他明明没碰过这个开关。
        let s = ProxySettings {
            mode: ProxyMode::Manual,
            url: None, // 会被折成 Direct
            insecure_tls: true,
        };
        assert!(s.normalized().insecure_tls);
    }
}
