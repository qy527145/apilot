//! GitHub 加速站与「多源取第一份」。
//!
//! 更新检查要访问 `api.github.com`，安装包在 `github.com/.../releases/download/...`。
//! 这两个域名在国内经常整段不通，而更新检查恰恰是**启动时**最显眼的那次联网 ——
//! 只走官方源，用户看到的就是每次启动都默默等一轮超时。
//!
//! 所以这里做两件事：
//!
//! 1. 把 GitHub 地址展开成「官方 + 几个只做 URL 前缀转发的加速站」（[`candidates`]）；
//! 2. 所有候选**并发**抢响应头，第一个 2xx 的赢（[`get_first`]）。按顺序一个个试的
//!    话，一个整段不通的源要等满超时才轮到下一个，四路就是四倍等待。
//!
//! 代理走用户设置里的那一份（`upstream::client::resolve_global`）—— 与网关出站
//! 共用同一条规则。被加速站的地址在国内本来直连更快，但它仍然是「设置里选了什么
//! 就走什么」，不在这里替用户加一条看不见的例外。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// GitHub 加速站前缀，**按优先级**。空串 = 直连官方。
///
/// 只收「把完整 URL 接在后面的反向代理」这一种形态（`https://gh-proxy.com/https://…`），
/// 它们对 api / releases 通用。
pub const GITHUB_ACCELS: &[&str] = &[
    "",
    "https://gh-proxy.com/",
    "https://ghproxy.net/",
    "https://ghfast.top/",
];

/// 整轮「挨个源试」的上限。用户点的是「检查更新 / 下载」，不是「挂在这里等网络」。
const ROUND_TIMEOUT: Duration = Duration::from_secs(60);

/// 一轮下载的结果。
pub struct Fetched {
    /// 实际拿到内容的那个源（是加速站时，界面上可以说明「走的是镜像」）。
    pub source: String,
    pub bytes: Vec<u8>,
}

/// 一个候选源和它失败的原因，给人看。
struct SourceFailure {
    source: String,
    error: String,
}

const GITHUB_UPSTREAM: &str = "https://github.com/";
const RAW_UPSTREAM: &str = "https://raw.githubusercontent.com/";
const CODELOAD_UPSTREAM: &str = "https://codeload.github.com/";
/// Release 信息走的是 API 接口。它也经常整段不通（比 `github.com` 更彻底）。
const API_UPSTREAM: &str = "https://api.github.com/";

/// 这个地址能不能被加速站代理（GitHub 的几类地址）。
pub fn is_github(url: &str) -> bool {
    [
        GITHUB_UPSTREAM,
        RAW_UPSTREAM,
        CODELOAD_UPSTREAM,
        API_UPSTREAM,
    ]
    .iter()
    .any(|p| url.starts_with(p))
}

/// 把一个 GitHub 地址套到加速站前缀下。非 GitHub 地址原样返回。
fn accelerate(url: &str, accel: &str) -> String {
    if accel.is_empty() || !is_github(url) {
        url.to_string()
    } else {
        format!("{accel}{url}")
    }
}

/// 一组基础地址按偏好展开成候选 URL。
///
/// * 非 GitHub 地址原样保留 —— 加速站只认 GitHub，套上去只会 404；
/// * `use_mirror` 关着时只剩官方；
/// * `base` 里排在前面的地址，它的全部展开都排在后面的地址之前。
fn candidates(base: &[&str], use_mirror: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for url in base {
        if is_github(url) && use_mirror {
            for accel in GITHUB_ACCELS {
                push_once(&mut out, &accelerate(url, accel));
            }
        } else {
            push_once(&mut out, url);
        }
    }
    out
}

fn push_once(out: &mut Vec<String>, url: &str) {
    if !out.iter().any(|u| u == url) {
        out.push(url.to_string());
    }
}

/// 人看的源名字：`gh-proxy.com` / `github.com`。
fn source_label(url: &str) -> String {
    url.split("://")
        .nth(1)
        .and_then(|rest| rest.split('/').next())
        .unwrap_or(url)
        .to_string()
}

/// 上次成功的源，按「这组候选的第一个地址」分组存。
///
/// 同一个进程里「查更新 → 下安装包」是连着来的，那条路已经证明可达，就不该再让
/// 官方源先超时一次。按组而不是全局一个：两组的源互不相关，串着用会把一个源的
/// 成功套到另一组上。
fn last_good_cache() -> &'static Mutex<HashMap<String, String>> {
    static CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn last_good(key: &str) -> Option<String> {
    last_good_cache()
        .lock()
        .ok()
        .and_then(|m| m.get(key).cloned())
}

fn remember_good(key: &str, url: &str) {
    if let Ok(mut m) = last_good_cache().lock() {
        m.insert(key.to_string(), url.to_string());
    }
}

type Cancel<'a> = Option<&'a std::sync::atomic::AtomicBool>;
type Progress<'a> = Option<&'a (dyn Fn(u64, Option<u64>) + Sync)>;

fn cancelled(cancel: Cancel<'_>) -> bool {
    cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst))
}

/// 挨个源试，返回第一个成功的。
///
/// * `client`：已按全局代理设置构造好的客户端（调用方负责）；
/// * `base`：按优先级排的基础地址（GitHub 地址在开着镜像时自动展开加速站）；
/// * `cancel`：外部取消开关（更新下载要能被用户取消）。取消后**不再**试下一个源，
///   直接把「已取消」报上去 —— 用户说停就是停。
pub async fn get_first(
    client: &reqwest::Client,
    use_mirror: bool,
    base: &[&str],
    timeout: Duration,
    cancel: Cancel<'_>,
    progress: Progress<'_>,
) -> Result<Fetched, String> {
    let mut urls = candidates(base, use_mirror);
    if urls.is_empty() {
        return Err("没有可用的下载源".into());
    }
    // 「上次成功的源排到最前面」：见 `last_good_cache` 的说明。
    if let Some(last) = last_good(base.first().copied().unwrap_or("")) {
        if let Some(i) = urls.iter().position(|u| *u == last) {
            let hit = urls.remove(i);
            urls.insert(0, hit);
        }
    }

    let deadline = Instant::now() + ROUND_TIMEOUT.max(timeout);
    let mut failed: Vec<SourceFailure> = Vec::new();

    while !urls.is_empty() {
        if cancelled(cancel) {
            return Err("已取消".into());
        }
        if Instant::now() >= deadline {
            break;
        }

        let (winner, reasons) = race_headers(client, &urls, timeout, cancel).await;
        let (url, res) = match winner {
            Some(w) => w,
            None => {
                failed.extend(reasons);
                break;
            }
        };
        let i = urls.iter().position(|u| *u == url).unwrap_or(0);
        urls.remove(i);
        match drain(res, cancel, progress).await {
            Ok(bytes) => {
                remember_good(base.first().copied().unwrap_or(""), &url);
                return Ok(Fetched { source: url, bytes });
            }
            Err(e) if e == CANCELLED => return Err("已取消".into()),
            // 头都回来了、body 却断了：换下一个源（已经排掉了这一个）。
            Err(e) => failed.push(SourceFailure {
                source: source_label(&url),
                error: e,
            }),
        }
    }

    if failed.is_empty() {
        return Err("整体超时，没有可用的下载源".into());
    }
    let detail = failed
        .iter()
        .map(|f| format!("{}（{}）", f.source, f.error))
        .collect::<Vec<_>>()
        .join("；");
    Err(format!("所有下载源都失败：{detail}"))
}

/// 同时向所有候选要响应头，返回**第一个**回 2xx 的那一份，以及其它源的失败原因。
///
/// 抢占失败只是「这次别人更快」，赢了之后那些失败原因就不用报了（调用方只在
/// 全部失败时才拿它们拼错误提示）。成功的那一份立刻返回，其余请求随 `set`
/// 一起被丢掉 —— 连接上直接取消，不读 body。
async fn race_headers(
    client: &reqwest::Client,
    urls: &[String],
    timeout: Duration,
    cancel: Cancel<'_>,
) -> (Option<(String, reqwest::Response)>, Vec<SourceFailure>) {
    use futures::StreamExt;

    let mut set = futures::stream::FuturesUnordered::new();
    for url in urls {
        let client = client.clone();
        let url = url.clone();
        set.push(async move {
            let res = client
                .get(&url)
                .header("user-agent", "apilot-updater")
                .header("accept", "application/vnd.github+json")
                .timeout(timeout)
                .send()
                .await
                .map_err(|e| (url.clone(), network_error(&e)))?;
            let status = res.status();
            if status.is_success() {
                Ok((url, res))
            } else {
                Err((url, format!("HTTP {}", status.as_u16())))
            }
        });
    }
    let mut reasons = Vec::new();
    while let Some(done) = set.next().await {
        if cancelled(cancel) {
            return (None, reasons);
        }
        match done {
            Ok(win) => return (Some(win), reasons),
            // 完成顺序与 `urls` 的下标不对应（先失败的不一定是列表里第一个），
            // 所以失败原因由任务自己带着源地址回来。
            Err((url, e)) => reasons.push(SourceFailure {
                source: source_label(&url),
                error: e,
            }),
        }
    }
    (None, reasons)
}

/// 把 `reqwest` 的错误翻成一句人看得懂的话（界面上就是这么显示的）。
fn network_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "连接超时".to_string()
    } else if e.is_connect() {
        "连不上".to_string()
    } else {
        e.to_string()
    }
}

const CANCELLED: &str = "__cancelled__";

/// 读干一份响应体。进度按读到的字节回调。
async fn drain(
    res: reqwest::Response,
    cancel: Cancel<'_>,
    progress: Progress<'_>,
) -> Result<Vec<u8>, String> {
    use futures::StreamExt;

    let total = res.content_length();
    let mut out = Vec::with_capacity(total.unwrap_or(0) as usize);
    let mut stream = res.bytes_stream();
    while let Some(chunk) = stream.next().await {
        if cancelled(cancel) {
            return Err(CANCELLED.to_string());
        }
        let chunk = chunk.map_err(|e| network_error(&e))?;
        out.extend_from_slice(&chunk);
        if let Some(p) = progress {
            p(out.len() as u64, total);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_urls_expand_to_official_plus_mirrors() {
        let urls = candidates(&["https://api.github.com/repos/x/y"], true);
        assert_eq!(urls[0], "https://api.github.com/repos/x/y");
        assert!(urls.contains(&"https://gh-proxy.com/https://api.github.com/repos/x/y".to_string()));
        assert!(urls.len() > 2);
    }

    #[test]
    fn mirrors_are_not_stacked_twice_or_on_foreign_urls() {
        let urls = candidates(&["https://example.com/a.json"], true);
        assert_eq!(urls, vec!["https://example.com/a.json".to_string()]);

        let urls = candidates(
            &["https://github.com/o/r/releases/download/v1/a.dmg"],
            false,
        );
        assert_eq!(
            urls,
            vec!["https://github.com/o/r/releases/download/v1/a.dmg".to_string()]
        );
    }
}
