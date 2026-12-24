//! 应用自更新：查 Release、挑安装包、下载、校验、交给系统装。
//!
//! ## 为什么不走 tauri-plugin-updater
//!
//! Release 里放的是三份**安装包**（Windows 的 NSIS `.exe`、macOS 的 `.dmg`、
//! Linux 的 `.deb`），不是 Tauri 更新器要的那种「解开即用」的归档：
//!
//! * 更新器要一份签过名的 `latest.json` + 每个平台一个 `.tar.gz` / `.zip`，
//!   而我们要的正是「用户看到的同一份文件」，不想在 Release 里再养一套影子产物；
//! * 更新器只管下载与替换，macOS 上它认的是 `.app.tar.gz`，对 `.dmg` 无能为力。
//!
//! 所以这里自己下载安装包，再按平台交给系统的方式装上。优先级从高到低：
//!
//! 1. 只认本仓库 Releases 里的资产，地址是按仓库名拼出来的，不读任何远程给的
//!    「下哪个文件」的清单；
//! 2. HTTPS 走加速站时前缀也是写死的那几个（见 [`mirrors::GITHUB_ACCELS`]）；
//! 3. **下载完先按 Release 里的 `SHA256SUMS` 校验一遍**，对不上就不落盘、不安装
//!    （见 [`verify`]）；老版本发布的 Release 里没有这份清单时跳过并记一条警告；
//! 4. 装之前把文件名、大小都报给用户看过（界面上的确认），不静默安装。
//!
//! 第 3 条不替代签名：清单和安装包都在同一份 Release 里，能改 Release 的人也能
//! 同时改两者。它挡住的是「传输途中被替换 / 被加速站缓存了错误内容」这一类，
//! 而不是「仓库本身被攻破」—— 后者要靠 Release 的签名与分支保护。
//!
//! ## 各平台怎么装
//!
//! | 平台 | 安装包 | 装的方式 |
//! | ---- | ------ | -------- |
//! | Windows | NSIS `*-setup.exe` | 直接起安装程序（`/S` 静默），装完拉起新版 |
//! | macOS | `.dmg` | `hdiutil attach` → 用 `ditto` 覆盖当前 `.app` → 卸载镜像 |
//! | Linux | `.deb` | `pkexec dpkg -i`（桌面上的 polkit 认证），退到终端里 `sudo dpkg -i` |
//!
//! macOS 的替换与 Windows 的安装都**排到本进程退出之后**：要换的正是正在运行的
//! 程序文件，不退出就换不干净（macOS 上已映射的分散页被换掉还会当场崩）。

pub mod mirrors;

use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::AppSettings;

/// 仓库坐标。查 Release 与下载安装包都按它拼地址 —— 不读远程给的任何清单。
pub const REPO: &str = "qy527145/apilot";

/// 查 Release 的超时，比普通下载短：启动时顺手查的，不该让用户等。
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);
/// 下载安装包的超时。几十 MB 在慢网下要好几分钟。
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);

/// 安装包校验清单的文件名。发布流水线把它和三个安装包一起放进 Release，
/// 内容就是 `sha256sum` 的标准输出（`<hex>  <文件名>`）。
const CHECKSUMS_NAME: &str = "SHA256SUMS";

/// Release 正文里「更新说明」与「安装包文件表」的分界，发布流水线写进去的。
/// 与 `scripts/release-notes.mjs` 的 `INSTALLERS_MARK` 必须一致。
pub const INSTALLERS_MARK: &str = "<!-- installers -->";

/// 一次查到的版本信息（给界面看）。
// 字段按仓库约定用 snake_case 直出（前端 `invoke` 不做大小写转换）——
// 与 `ProviderModel` 等返回结构体一致。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReleaseInfo {
    /// 形如 `v0.2.3`。
    pub tag: String,
    /// 去掉 `v` 的版本号，`0.2.3`。
    pub version: String,
    /// Release 页面地址，界面上「看更新说明」用它。
    pub html_url: String,
    /// 这一版的更新说明（Markdown）。没有就是空串，界面退回到只给 Release 链接。
    pub notes: String,
    /// 这次要下的安装包文件名（如 `Apilot_0.2.3_aarch64.dmg`）。
    pub asset_name: String,
    pub asset_url: String,
    pub asset_size: u64,
    /// `SHA256SUMS` 的下载地址。早期发布的 Release 里没有这份资产，此时为空串，
    /// 下载时跳过校验（并记一条警告）。
    pub checksums_url: String,
}

/// 从 Release 正文里取出给用户看的更新说明。
///
/// 正文是发布流水线拼的：前半段是由提交记录生成的更新说明，[`INSTALLERS_MARK`]
/// 之后是安装包文件表 —— 后者对已经装着应用的人没有用，不展示。
///
/// **没有分界标记就当作没有说明**：那是这套约定之前发的版本，把文件表当
/// 「更新内容」摆出来比不摆更糟。
fn notes_from_body(body: &str) -> String {
    match body.split_once(INSTALLERS_MARK) {
        Some((notes, _)) => notes.trim().to_string(),
        None => String::new(),
    }
}

/// 当前版本能不能用 `v<tag>` 里的这一版。
pub fn is_newer(current: &str, tag: &str) -> bool {
    match (parse_version(current), parse_version(tag)) {
        (Some(cur), Some(next)) => next > cur,
        // 解析不出来就不要自作主张说「有新版」。
        _ => false,
    }
}

/// 版本号的比较形态：数字段 + 是否预发布。
///
/// 元组本身不能直接比 —— `0.2` 与 `0.2.0` 得当成同一个，短的要补 0，
/// 所以包一层自己实现 [`Ord`]。
#[derive(Debug, PartialEq, Eq)]
struct VersionKey {
    parts: Vec<u64>,
    pre: bool,
}

impl PartialOrd for VersionKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for VersionKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let n = self.parts.len().max(other.parts.len());
        let at = |v: &Self, i: usize| v.parts.get(i).copied().unwrap_or(0);
        for i in 0..n {
            match at(self, i).cmp(&at(other, i)) {
                std::cmp::Ordering::Equal => {}
                ord => return ord,
            }
        }
        // 同号时：正式版（`pre = false`）比预发布版大。
        match (self.pre, other.pre) {
            (false, true) => std::cmp::Ordering::Greater,
            (true, false) => std::cmp::Ordering::Less,
            _ => std::cmp::Ordering::Equal,
        }
    }
}

/// `v0.2.3` / `0.2.3` / `0.3.0-beta.1` → 比较形态。
///
/// 预发布的 `-` 后缀按「比同号的正式版小」处理（`0.3.0-beta < 0.3.0`），
/// 这与 semver 一致，也意味着装了正式版的人不会被 beta 提示。
fn parse_version(raw: &str) -> Option<VersionKey> {
    let raw = raw.trim().trim_start_matches(['v', 'V']);
    let (core, pre) = match raw.split_once('-') {
        Some((core, _)) => (core, true),
        None => (raw, false),
    };
    let parts = core
        .split('.')
        .map(|p| p.parse::<u64>().ok())
        .collect::<Option<Vec<u64>>>()?;
    if parts.is_empty() {
        return None;
    }
    Some(VersionKey { parts, pre })
}

/// 这台机器该下哪个安装包。认不出来就是「没有」—— 宁可说「请手动去 Release 下载」，
/// 也别把 `.deb` 下到 mac 上。
pub fn pick_asset<'a>(names: impl Iterator<Item = &'a str>, os: Os, arch: &str) -> Option<&'a str> {
    names
        .filter_map(|name| asset_rank(name, os, arch).map(|rank| (rank, name)))
        // 同一档里取 Release 列表里的先后顺序（`min_by_key` 稳定）。
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, name)| name)
}

/// 当前架构名，给界面说明用。
pub fn arch_label() -> &'static str {
    match std::env::consts::ARCH {
        "aarch64" => "Apple Silicon / arm64",
        "x86_64" => "x86_64",
        other => other,
    }
}

/// 本机操作系统。故意不依赖 `cfg!`：测试里三种平台都要能验，见 [`asset_rank`]。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Windows,
    Macos,
    Linux,
}

pub fn current_os() -> Os {
    match std::env::consts::OS {
        "windows" => Os::Windows,
        "macos" => Os::Macos,
        _ => Os::Linux,
    }
}

/// 安装包在本平台上的优先级；`None` = 不是这台机器能用的包。
///
/// 架构判断的写法是「**不包含另一种架构的名字**」而不是「包含本架构的名字」：
/// 各平台打包器给 arch 的写法不统一（mac 写 `aarch64`，deb 写 `amd64` / `arm64`，
/// NSIS 是 `_x64` 或者干脆不写）。x86_64 那侧的标记恰好都长得差不多，反过来漏判
/// 等于把错架构的包推给用户。
fn asset_rank(name: &str, os: Os, arch: &str) -> Option<u8> {
    let lower = name.to_ascii_lowercase();
    let foreign_arch = match os {
        // Windows 只有 x86_64 的包，`.exe` 没有架构后缀可言 —— 不做架构判断。
        Os::Windows => return lower.ends_with(".exe").then_some(0),
        _ if arch == "aarch64" => &["x86_64", "x86-64", "x64", "amd64", "intel"][..],
        _ => &["aarch64", "arm64"][..],
    };
    if foreign_arch.iter().any(|m| lower.contains(m)) {
        return None;
    }
    match os {
        Os::Macos => lower.ends_with(".dmg").then_some(0),
        // deb 能直接交给 dpkg；AppImage 是兜底（同一个 Release 里两种都有时优先 deb）。
        Os::Linux if lower.ends_with(".deb") => Some(0),
        Os::Linux if lower.ends_with(".appimage") => Some(1),
        _ => None,
    }
}

/// 查最新 Release。
///
/// 走 `/releases/latest`（GitHub 只返回正式版，草稿与预发布都不会出现在这里）。
pub async fn check(current: &str, settings: &AppSettings) -> Result<ReleaseInfo, String> {
    let url = format!("https://api.github.com/repos/{REPO}/releases/latest");
    let client = client_for(settings);
    let fetched = mirrors::get_first(
        &client,
        settings.use_github_mirror,
        &[&url],
        QUERY_TIMEOUT,
        None,
        None,
    )
    .await
    .map_err(|e| format!("查更新失败：{e}"))?;

    let release: GhRelease =
        serde_json::from_slice(&fetched.bytes).map_err(|e| format!("Release 信息看不懂：{e}"))?;
    if release.draft || release.prerelease {
        return Err("最新 Release 还是草稿或预发布，暂不提示".into());
    }
    let notes = notes_from_body(release.body.as_deref().unwrap_or_default());
    let version = release.tag_name.trim_start_matches('v').to_string();

    // 没有新版：安装包字段留空，界面据此显示「已是最新」。
    if !is_newer(current, &release.tag_name) {
        return Ok(ReleaseInfo {
            tag: release.tag_name,
            version,
            html_url: release.html_url,
            notes,
            asset_name: String::new(),
            asset_url: String::new(),
            asset_size: 0,
            checksums_url: String::new(),
        });
    }

    let checksums_url = release
        .assets
        .iter()
        .find(|a| a.name == CHECKSUMS_NAME)
        .map(|a| a.browser_download_url.clone())
        .unwrap_or_default();
    let picked = pick_asset(
        release.assets.iter().map(|a| a.name.as_str()),
        current_os(),
        std::env::consts::ARCH,
    )
    .and_then(|name| release.assets.iter().find(|a| a.name == name))
    .ok_or_else(|| {
        format!(
            "{} 没有适合这台机器（{}）的安装包，去 Release 页面手动下载",
            release.tag_name,
            arch_label()
        )
    })?;

    Ok(ReleaseInfo {
        tag: release.tag_name,
        version,
        html_url: release.html_url,
        notes,
        asset_name: picked.name.clone(),
        asset_url: picked.browser_download_url.clone(),
        asset_size: picked.size,
        checksums_url,
    })
}

/// GitHub API 里用到的字段。只声明用到的，其余忽略。
#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    html_url: String,
    /// Release 正文。没写正文时 GitHub 给的是 `null`。
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    size: u64,
    browser_download_url: String,
}

/// 按全局代理设置构造客户端 —— 与网关出站走同一条规则（`upstream::client`）。
fn client_for(settings: &AppSettings) -> reqwest::Client {
    crate::upstream::client::build_with(&crate::upstream::client::resolve_global(&settings.proxy))
}

/// 下载安装包到 `~/.apilot/updates/`，返回落盘路径。
///
/// 进度通过 `progress(已下载, 总大小)` 回调给界面。取消用 `cancel`（同一个
/// 原子开关，见 tauri 层）。
pub async fn download(
    info: &ReleaseInfo,
    settings: &AppSettings,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    progress: Option<&(dyn Fn(u64, Option<u64>) + Sync)>,
) -> Result<PathBuf, String> {
    let dir = crate::config::apilot_home().join("updates");
    std::fs::create_dir_all(&dir).map_err(|e| format!("建更新目录失败：{e}"))?;
    let dest = dir.join(&info.asset_name);

    let client = client_for(settings);
    let fetched = mirrors::get_first(
        &client,
        settings.use_github_mirror,
        &[&info.asset_url],
        DOWNLOAD_TIMEOUT,
        cancel,
        progress,
    )
    .await?;
    verify(info, &fetched.bytes, settings).await?;
    tracing::info!(asset = %info.asset_name, source = %fetched.source, bytes = fetched.bytes.len(), "安装包已下载");
    // 先写临时文件再改名：下到一半取消 / 断网时，磁盘上不会留下一个「看起来
    // 下好了」的半截安装包，下次点更新也不会以为已经下完。
    let tmp = dest.with_extension("part");
    std::fs::write(&tmp, &fetched.bytes).map_err(|e| format!("写安装包失败：{e}"))?;
    std::fs::rename(&tmp, &dest).map_err(|e| format!("落盘安装包失败：{e}"))?;
    Ok(dest)
}

/// 下载完之后、落盘之前的那道校验。
///
/// 清单地址为空说明这个 Release 还没有 `SHA256SUMS`（早期发布的），这时不能
/// 因此把更新卡死 —— 记一条警告放行。清单取不到、里面没有这个文件名、或哈希
/// 对不上，都是**硬失败**：宁可不装，也不装一个来路不明的安装包。
async fn verify(info: &ReleaseInfo, bytes: &[u8], settings: &AppSettings) -> Result<(), String> {
    if info.checksums_url.is_empty() {
        tracing::warn!(
            asset = %info.asset_name,
            "这个 Release 没有 SHA256SUMS，跳过安装包校验"
        );
        return Ok(());
    }
    let client = client_for(settings);
    let fetched = mirrors::get_first(
        &client,
        settings.use_github_mirror,
        &[&info.checksums_url],
        QUERY_TIMEOUT,
        None,
        None,
    )
    .await
    .map_err(|e| format!("取安装包校验清单失败：{e}"))?;
    let text = String::from_utf8_lossy(&fetched.bytes);
    let want = parse_checksums(&text, &info.asset_name)
        .ok_or_else(|| format!("校验清单里没有 {}，已停止安装", info.asset_name))?;
    let got = sha256_hex(bytes);
    if !got.eq_ignore_ascii_case(&want) {
        return Err(format!(
            "安装包校验失败（{}）：期望 {want}，实际 {got}。已停止安装，请重试或去 Release 页面手动下载",
            info.asset_name
        ));
    }
    tracing::info!(asset = %info.asset_name, "安装包 SHA256 校验通过");
    Ok(())
}

/// 从 `sha256sum` 的标准输出里取某个文件的哈希。
///
/// 两种常见写法都认：`<hex>  <name>`（sha256sum）与 `<hex> *<name>`（二进制模式）。
/// 文件名可能带路径前缀，只比较最后一段。
fn parse_checksums(text: &str, asset: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(hash), Some(name)) = (parts.next(), parts.next()) else {
            continue;
        };
        if !hash.chars().all(|c| c.is_ascii_hexdigit()) || hash.len() != 64 {
            continue;
        }
        let name = name.trim_start_matches('*');
        let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
        if base == asset {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// 一个字节串的 SHA256，小写十六进制。
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// 装完之后的状态。
///
/// 两个分支的差别只在「谁负责重启」：macOS / Windows 上要替换的是**正在运行的
/// 程序本身**，必须等本进程退出之后才能动手，所以替换与拉起都交给一段脱离的
/// 脚本（[`Installed::WillRestart`]）；Linux 的 deb 可以直接装，装完由外壳自己
/// 退出再拉起（[`Installed::Ready`]）。
pub enum Installed {
    /// 已经装好了，重启就能用上新版。附一句给界面看的话。
    ///
    /// 只有 Linux 的 deb 走这一支；macOS / Windows 上它没有构造点，所以按平台
    /// 关掉死代码检查 —— 删掉它会让 Linux 构建少一条分支。
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Ready(String),
    /// 安装脚本已经排好队：本进程退出后它会替换文件并拉起新版。
    WillRestart(String),
}

impl Installed {
    pub fn message(&self) -> &str {
        match self {
            Self::Ready(m) | Self::WillRestart(m) => m,
        }
    }
}

/// 把下载好的安装包交给系统装。
///
/// macOS / Windows 上这一步**不会立刻**替换文件：它先安排好一段脚本，等本进程
/// 退出之后再动手（见 [`spawn_after_exit`]）。调用方拿到 `WillRestart` 就该退出。
pub fn install(path: &std::path::Path) -> Result<Installed, String> {
    if !path.is_file() {
        return Err(format!("安装包不见了：{}", path.display()));
    }
    match current_os() {
        Os::Windows => install_windows(path),
        Os::Macos => install_macos(path),
        Os::Linux => install_linux(path),
    }
}

/// 本进程退出后把可执行文件重新拉起来。
pub fn relaunch_after_exit() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("找不到自己的路径：{e}"))?;
    let pid = std::process::id();
    spawn_after_exit(&format!(
        "while kill -0 {pid} 2>/dev/null; do sleep 0.2; done\n{}",
        quote_start(&exe)
    ))
}

/// 脱开的一段脚本：父进程退出后它接着跑。
///
/// Unix 上写一个 `.sh` 用 `sh` 起；Windows 上写一个 `.cmd` 用 `cmd /C` 起。
/// 两边都**不继承标准输入输出**，父进程退出时不会被拖死。
fn spawn_after_exit(script: &str) -> Result<(), String> {
    let dir = crate::config::apilot_home().join("updates");
    std::fs::create_dir_all(&dir).map_err(|e| format!("建更新目录失败：{e}"))?;
    let (ext, program, args) = if cfg!(windows) {
        (".cmd", "cmd", vec!["/C"])
    } else {
        (".sh", "sh", Vec::new())
    };
    let file = dir.join(format!("apply-{}{ext}", std::process::id()));
    std::fs::write(&file, script).map_err(|e| format!("写安装脚本失败：{e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700));
    }

    let mut cmd = command(program);
    cmd.args(args).arg(&file);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd.spawn().map_err(|e| format!("起安装脚本失败：{e}"))?;
    Ok(())
}

/// 起子进程。Windows 上带 `CREATE_NO_WINDOW`，否则每次更新都会闪一个黑框。
fn command(program: &str) -> std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new(program);
        cmd.creation_flags(0x0800_0000);
        cmd
    }
    #[cfg(not(windows))]
    {
        std::process::Command::new(program)
    }
}

/// 在脚本里安全地引一段路径：单引号包起来，里面的单引号按 shell 的写法转义。
#[cfg(unix)]
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// `nohup 可执行文件` 那一行。macOS 用 `open -n` 打开 `.app`，unix 直接 exec。
#[cfg(unix)]
fn quote_start(exe: &std::path::Path) -> String {
    format!(
        "nohup {} >/dev/null 2>&1 &\n",
        sh_quote(&exe.to_string_lossy())
    )
}

#[cfg(windows)]
fn quote_start(exe: &std::path::Path) -> String {
    format!("start \"\" \"{}\"\n", exe.display())
}

#[cfg(windows)]
fn install_windows(path: &std::path::Path) -> Result<Installed, String> {
    let exe = std::env::current_exe().map_err(|e| format!("找不到自己的路径：{e}"))?;
    let pid = std::process::id();
    // NSIS 的 `/S` 是静默安装：不弹向导、不点「下一步」，装完自己退。它要求
    // 目标文件没有被占用，所以先等本进程退出。
    let script = format!(
        "@echo off\r\n\
         setlocal\r\n\
         :apilot_wait\r\n\
         tasklist /FI \"PID eq {pid}\" /NH | find \"{pid}\" >nul\r\n\
         if not errorlevel 1 (\r\n\
           timeout /t 1 /nobreak >nul\r\n\
           goto apilot_wait\r\n\
         )\r\n\
         \"{installer}\" /S\r\n\
         timeout /t 2 /nobreak >nul\r\n\
         start \"\" \"{exe}\"\r\n",
        installer = path.display(),
        exe = exe.display(),
    );
    spawn_after_exit(&script)?;
    Ok(Installed::WillRestart(
        "正在静默安装，装完会自动重启 Apilot".into(),
    ))
}

#[cfg(not(windows))]
fn install_windows(_path: &std::path::Path) -> Result<Installed, String> {
    Err("Windows 安装包只能在 Windows 上安装".into())
}

/// macOS：挂载 → 把 `.app` 拷到暂存目录 → 卸载 → 退出后替换并重新打开。
///
/// 替换目标是**当前可执行文件所在的那个 `.app`**，不是写死的 `/Applications` ——
/// 用户可能从别处拖进去的（外置盘、另一个用户目录）。从 `target/` 里直接跑的
/// dev 构建没有 `.app`，走下面的报错分支让用户手动装。
///
/// 替换刻意放到本进程退出**之后**：`ditto` 覆盖正在运行的那个 bundle 时，
/// 已映射的分散页一旦被换掉，进程随时可能崩在半路上（签名也当场失效）。
#[cfg(target_os = "macos")]
fn install_macos(path: &std::path::Path) -> Result<Installed, String> {
    let dest = current_app_bundle()
        .ok_or("这个 Apilot 不是从 .app 里启动的，没法自动安装 —— 请打开安装包，把 Apilot 拖进 Applications")?;

    let mount = std::env::temp_dir().join(format!("apilot-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&mount);
    std::fs::create_dir_all(&mount).map_err(|e| format!("建挂载点失败：{e}"))?;
    let mount_str = mount.to_string_lossy().to_string();

    let attach = command("hdiutil")
        .args(["attach", "-nobrowse", "-quiet", "-mountpoint", &mount_str])
        .arg(path)
        .output()
        .map_err(|e| format!("挂载安装包失败：{e}"))?;
    if !attach.status.success() {
        let _ = std::fs::remove_dir_all(&mount);
        return Err(format!(
            "挂载安装包失败：{}",
            String::from_utf8_lossy(&attach.stderr).trim()
        ));
    }

    // 不管后面成没成，都要先卸载镜像 —— 留着它，用户下次双击同一个 `.dmg`
    // 会看到「已挂载」而拿不到新窗口。
    let staged = (|| {
        let src = find_app(&mount).ok_or("安装包里没找到 .app（可能没下完整，删掉重下一次）")?;
        let name = src
            .file_name()
            .ok_or("安装包里的 .app 没有名字")?
            .to_string_lossy()
            .to_string();
        let staging =
            std::env::temp_dir().join(format!("apilot-update-staged-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging).map_err(|e| format!("建暂存目录失败：{e}"))?;
        let target = staging.join(&name);
        ditto(&src, &target)?;
        Ok::<PathBuf, String>(target)
    })();
    let _ = command("hdiutil")
        .args(["detach", "-quiet", &mount_str])
        .output();
    let _ = std::fs::remove_dir_all(&mount);
    let staged = staged?;

    // 先把旧 app 挪走再换新的（同一分区上是原子操作），失败了就把旧的挪回去 ——
    // 覆盖失败时不能把用户原来的 app 弄没。
    let script = format!(
        "#!/bin/sh\n\
         while kill -0 {pid} 2>/dev/null; do sleep 0.2; done\n\
         dest={dest}\n\
         new={new}\n\
         old=\"$dest.old-{pid}\"\n\
         rm -rf \"$old\"\n\
         mv \"$dest\" \"$old\" || exit 1\n\
         if mv \"$new\" \"$dest\"; then\n\
           rm -rf \"$old\"\n\
         else\n\
           mv \"$old\" \"$dest\"\n\
           exit 1\n\
         fi\n\
         open \"$dest\"\n\
         rm -rf {staging}\n",
        pid = std::process::id(),
        dest = sh_quote(&dest.to_string_lossy()),
        new = sh_quote(&staged.to_string_lossy()),
        staging = sh_quote(&staged.parent().unwrap_or(&staged).to_string_lossy()),
    );
    spawn_after_exit(&script)?;
    Ok(Installed::WillRestart(
        "新版已下载，退出后会自动替换并重新打开 Apilot".into(),
    ))
}

/// 挂载点根目录里那个 `.app`。优先取与当前运行的同名的，否则取第一个。
#[cfg(target_os = "macos")]
fn find_app(mount: &std::path::Path) -> Option<PathBuf> {
    let mut apps: Vec<PathBuf> = std::fs::read_dir(mount)
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "app") && p.is_dir())
        .collect();
    if apps.len() > 1 {
        if let Some(want) = current_app_bundle().and_then(|p| p.file_name().map(|n| n.to_owned())) {
            if let Some(hit) = apps
                .iter()
                .position(|p| p.file_name() == Some(want.as_os_str()))
            {
                return Some(apps.swap_remove(hit));
            }
        }
    }
    apps.into_iter().next()
}

/// 当前可执行文件往上找第一个 `*.app` 目录。
#[cfg(target_os = "macos")]
fn current_app_bundle() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .find(|p| p.extension().is_some_and(|e| e == "app"))
        .map(|p| p.to_path_buf())
}

/// `ditto`：保留资源分支与签名，比 `cp -r` 可靠。
#[cfg(target_os = "macos")]
fn ditto(src: &std::path::Path, dest: &std::path::Path) -> Result<(), String> {
    let out = command("ditto")
        .arg(src)
        .arg(dest)
        .output()
        .map_err(|e| format!("复制新版失败：{e}"))?;
    if !out.status.success() {
        return Err(format!(
            "复制新版失败：{}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn install_macos(_path: &std::path::Path) -> Result<Installed, String> {
    Err("macOS 安装包只能在 macOS 上安装".into())
}

/// Linux：优先 `pkexec dpkg -i`（桌面上的 polkit 认证弹窗），没有或失败再退到
/// 终端里跑 `sudo dpkg -i`。
///
/// deb 替换的是磁盘上的文件，正在跑的这个进程不受影响，所以装完由外壳退出重开
/// 即可（[`Installed::Ready`]）。
#[cfg(target_os = "linux")]
fn install_linux(path: &std::path::Path) -> Result<Installed, String> {
    if has_program("pkexec") {
        let status = command("pkexec").arg("dpkg").arg("-i").arg(path).status();
        if matches!(status, Ok(s) if s.success()) {
            return Ok(Installed::Ready("新版已安装，重启 Apilot 就会用上".into()));
        }
    }

    // 路径要过一遍 shell，单引号包起来；里面本身有单引号的情况极罕见但还是要处理。
    let quoted = format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"));
    let command_line = format!("sudo dpkg -i {quoted}; echo; echo '装完了可以关掉这个窗口。'");
    let candidates: [(&str, Vec<&str>); 4] = [
        ("x-terminal-emulator", vec!["-e", "sh", "-c"]),
        ("gnome-terminal", vec!["--", "sh", "-c"]),
        ("konsole", vec!["-e", "sh", "-c"]),
        ("xterm", vec!["-e", "sh", "-c"]),
    ];
    for (term, args) in candidates {
        let mut cmd = command(term);
        cmd.args(args).arg(&command_line);
        if cmd.spawn().is_ok() {
            return Ok(Installed::Ready(
                "已在终端里打开安装命令，输入密码后就会装上".into(),
            ));
        }
    }
    Err(format!(
        "没找到可用的终端模拟器。请手动安装：sudo dpkg -i {}",
        path.display()
    ))
}

/// 在 `PATH` 里找一个可执行程序（Linux 分支用来判断有没有 pkexec）。
#[cfg(target_os = "linux")]
fn has_program(program: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| {
                let p = dir.join(program);
                p.is_file()
            })
        })
        .unwrap_or(false)
}

#[cfg(not(target_os = "linux"))]
fn install_linux(_path: &std::path::Path) -> Result<Installed, String> {
    Err("Linux 安装包只能在 Linux 上安装".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_comparison_handles_padding_and_prerelease() {
        assert!(is_newer("0.2.0", "v0.2.1"));
        assert!(is_newer("0.2.0", "v0.3.0"));
        assert!(is_newer("0.9.9", "v1.0.0"));
        assert!(is_newer("1.0", "v1.0.1"));
        assert!(!is_newer("0.2.1", "v0.2.1"));
        assert!(!is_newer("0.3.0", "v0.2.9"));
        // 预发布比同号正式版小：装了正式版的人不会被 β 版提示。
        assert!(!is_newer("0.3.0", "v0.3.0-beta.1"));
        assert!(is_newer("0.2.0", "v0.3.0-beta.1"));
        // 认不出来的版本号不比，免得乱提示。
        assert!(!is_newer("0.2.0", "nightly"));
    }

    #[test]
    fn notes_are_the_part_of_the_body_before_the_installer_table() {
        let body = "### 新增\n\n- 设置页新增「应用更新」\n\n<!-- installers -->\n## 安装包\n";
        assert_eq!(
            notes_from_body(body),
            "### 新增\n\n- 设置页新增「应用更新」"
        );

        // 这套约定之前的 Release：正文只有文件表，不能当成更新说明摆出来。
        assert_eq!(notes_from_body("Apilot 0.2.0\n\n| 平台 | 文件 |\n"), "");
        assert_eq!(notes_from_body(""), "");
    }

    #[test]
    fn release_json_without_a_body_still_parses() {
        // 没写正文时 GitHub 给 `"body": null`，不能因此查不了更新。
        let r: GhRelease =
            serde_json::from_str(r#"{"tag_name":"v1.0.0","html_url":"u","body":null}"#).unwrap();
        assert_eq!(r.body, None);
        let r: GhRelease = serde_json::from_str(r#"{"tag_name":"v1.0.0","html_url":"u"}"#).unwrap();
        assert_eq!(r.body, None);
    }

    /// 测试里按名字列表挑一个：`pick_asset` 的迭代器形态在断言里太长。
    fn names<'a>(list: &'a [&'a str]) -> impl Iterator<Item = &'a str> {
        list.iter().copied()
    }

    #[test]
    fn picks_an_installer_for_this_platform_and_arch() {
        // Apple Silicon：只要 arm 的 dmg。
        assert_eq!(
            pick_asset(
                names(&["Apilot_0.2.0_aarch64.dmg", "Apilot_0.2.0_x64.dmg"]),
                Os::Macos,
                "aarch64"
            ),
            Some("Apilot_0.2.0_aarch64.dmg")
        );
        // 架构判断要认各平台打包器的写法。
        assert_eq!(
            pick_asset(
                names(&["Apilot_0.2.0_amd64.deb", "Apilot_0.2.0_arm64.deb"]),
                Os::Linux,
                "aarch64"
            ),
            Some("Apilot_0.2.0_arm64.deb")
        );
        assert_eq!(
            pick_asset(
                names(&["Apilot_0.2.0_arm64.deb", "Apilot_0.2.0_amd64.deb"]),
                Os::Linux,
                "x86_64"
            ),
            Some("Apilot_0.2.0_amd64.deb")
        );
        // deb 优先于 AppImage；Windows 只认 exe（msi 不参与）。
        assert_eq!(
            pick_asset(
                names(&["Apilot_0.2.0_amd64.AppImage", "Apilot_0.2.0_amd64.deb"]),
                Os::Linux,
                "x86_64"
            ),
            Some("Apilot_0.2.0_amd64.deb")
        );
        assert_eq!(
            pick_asset(
                names(&["Apilot_0.2.0_x64_en-US.msi", "Apilot_0.2.0_x64-setup.exe"]),
                Os::Windows,
                "x86_64"
            ),
            Some("Apilot_0.2.0_x64-setup.exe")
        );

        // 不该把别的平台的安装包下过来；没有合适的包就是 None。
        assert_eq!(
            pick_asset(names(&["Apilot_0.2.0_amd64.deb"]), Os::Macos, "x86_64"),
            None
        );
        assert_eq!(
            pick_asset(names(&["Apilot_0.2.0_x64.dmg"]), Os::Linux, "x86_64"),
            None
        );
        assert_eq!(
            pick_asset(names(&["SHA256SUMS"]), Os::Windows, "x86_64"),
            None
        );
    }

    #[test]
    fn universal_mac_build_matches_both_arches() {
        assert_eq!(
            pick_asset(names(&["Apilot_0.2.0_universal.dmg"]), Os::Macos, "aarch64"),
            Some("Apilot_0.2.0_universal.dmg")
        );
    }

    #[test]
    fn sha256_matches_the_known_vector() {
        // `sha256("abc")` 的标准答案，任何实现都得对上。
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn checksums_are_looked_up_by_file_name() {
        let text = "\
# 由发布流水线生成
ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad  Apilot_0.2.3_aarch64.dmg
0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef *Apilot_0.2.3_amd64.deb
";
        assert_eq!(
            parse_checksums(text, "Apilot_0.2.3_aarch64.dmg").as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        // 二进制模式的 `*` 前缀也要认。
        assert_eq!(
            parse_checksums(text, "Apilot_0.2.3_amd64.deb").as_deref(),
            Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef")
        );
        // 清单里没有这个文件就是 None，调用方据此拒绝安装。
        assert!(parse_checksums(text, "Apilot_0.2.4_aarch64.dmg").is_none());
        // 注释行、空行、短哈希都不该被当成有效条目。
        assert!(parse_checksums("deadbeef  x.dmg\n\n", "x.dmg").is_none());
    }
}
