//! deno / ffmpeg 的一键更新（yt-dlp 的在 updater.rs，不要混）。
//!
//! 流程和 yt-dlp 一样：查官方最新版 → 下官方校验值核对 → 下到 `<数据目录>/engines/<名字>/<版本>/`
//! → 自检（跑 `--version` 对得上）→ 切换；任何一步失败都继续用原来的，不损坏现有引擎。
//! 只手动点「检查更新」时查（不每天自动查）：deno、ffmpeg 不像 yt-dlp 那样网站一改版就读不了。
//!
//! aria2 不做：官方 2023-11 的 1.37.0 之后没出过新版，也没有官方校验值，没什么可更新的。
//! ffmpeg 只做 Windows / Linux（BtbN 官方构建没有 macOS 版，macOS 继续用安装包自带的）。

use crate::tools::{run_full, Toolbox};
use crate::tr;
use crate::updater::{extract_zip, newer, valid_version, Report};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Which {
    Deno,
    Ffmpeg,
}

impl Which {
    pub fn key(self) -> &'static str {
        match self {
            Which::Deno => "deno",
            Which::Ffmpeg => "ffmpeg",
        }
    }
    fn label(self) -> &'static str {
        match self {
            Which::Deno => "deno",
            Which::Ffmpeg => "ffmpeg",
        }
    }
    fn exe(self) -> &'static str {
        match self {
            Which::Deno => "deno",
            Which::Ffmpeg => "ffmpeg",
        }
    }
}

fn exe_file(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

// ------------------------------------------------------------------ 状态

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct State {
    /// 正在用的更新版（`engines/<名字>/<active>/`）；None 表示用安装包自带的
    active: Option<String>,
    /// 上一个更新版（留着，万一新版有问题还能退回）
    previous: Option<String>,
    last_check: Option<i64>,
    latest: Option<String>,
    last_result: Option<String>,
    last_error: Option<String>,
}

fn engine_dir(data: &Path, which: Which) -> PathBuf {
    data.join("engines").join(which.key())
}

fn load(data: &Path, which: Which) -> State {
    std::fs::read(engine_dir(data, which).join("state.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn save(data: &Path, which: Which, s: &State) -> Result<()> {
    let f = engine_dir(data, which).join("state.json");
    std::fs::create_dir_all(f.parent().unwrap())?;
    let tmp = f.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(s)?)?;
    std::fs::rename(tmp, f)?;
    Ok(())
}

fn update_state<R>(data: &Path, which: Which, f: impl FnOnce(&mut State) -> R) -> R {
    let mut s = load(data, which);
    let before = s.clone();
    let r = f(&mut s);
    if s != before {
        if let Err(e) = save(data, which, &s) {
            tracing::warn!("写引擎更新状态失败：{e}");
        }
    }
    r
}

/// 更新装好、正在用的那份在哪（版本、目录）。没有就 None。tools.rs 找程序时用
pub fn managed_dir(data: Option<&Path>, which: Which) -> Option<(String, PathBuf)> {
    let data = data?;
    let v = load(data, which).active?;
    if !valid_version(&v) {
        return None;
    }
    let dir = engine_dir(data, which).join(&v);
    dir.join(exe_file(which.exe())).is_file().then_some((v, dir))
}

// ------------------------------------------------------------------ 版本

/// 跑一次 `--version` / `-version`，读出版本号。deno 输出 `deno 2.9.8 (stable, …)`，
/// ffmpeg 输出 `ffmpeg version n9.0.2-…`（BtbN 的带 git 描述，只取前面的数字部分）
pub fn parse_exe_version(which: Which, out: &str) -> Option<String> {
    let first = out.lines().next()?;
    let tok = match which {
        Which::Deno => first.split_whitespace().nth(1)?,
        Which::Ffmpeg => first.split_whitespace().nth(2)?,
    };
    let v: String = tok.trim_start_matches('n').chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    valid_version(&v).then_some(v)
}

async fn version_of(exe: &Path, which: Which) -> Option<String> {
    let mut c = tokio::process::Command::new(exe);
    c.arg(match which {
        Which::Deno => "--version",
        Which::Ffmpeg => "-version",
    });
    // 不经过 Toolbox::command 起的程序也要带 CREATE_NO_WINDOW，不然 Windows 上每查一次版本就闪一个控制台窗
    crate::tools::no_window(&mut c);
    let r = run_full(c, Duration::from_secs(15)).await.ok()?;
    r.ok.then(|| parse_exe_version(which, &String::from_utf8_lossy(&r.stdout))).flatten()
}

fn custom_path(tools: &Toolbox, which: Which) -> bool {
    let key = match which {
        Which::Deno => "js-runtime",
        Which::Ffmpeg => "ffmpeg",
    };
    tools.overrides.iter().any(|(k, _)| k == key)
}

fn source_of(tools: &Toolbox, data: &Path, which: Which) -> &'static str {
    if custom_path(tools, which) {
        "custom"
    } else if managed_dir(Some(data), which).is_some() {
        "managed"
    } else if tools.sidecar_dir.as_ref().is_some_and(|d| d.join(exe_file(which.exe())).is_file()) {
        "bundled"
    } else {
        "system"
    }
}

// ------------------------------------------------------------------ 官方最新版

const DENO_API: &str = "https://api.github.com/repos/denoland/deno/releases/latest";
const DENO_DL: &str = "https://github.com/denoland/deno/releases/download";
const FFMPEG_API: &str = "https://api.github.com/repos/BtbN/FFmpeg-Builds/releases/tags/latest";

fn deno_asset() -> Option<&'static str> {
    Some(match (cfg!(windows), cfg!(target_os = "macos"), cfg!(target_arch = "aarch64")) {
        (true, _, true) => "deno-aarch64-pc-windows-msvc.zip",
        (true, _, false) => "deno-x86_64-pc-windows-msvc.zip",
        (_, true, true) => "deno-aarch64-apple-darwin.zip",
        (_, true, false) => "deno-x86_64-apple-darwin.zip",
        (_, _, true) => "deno-aarch64-unknown-linux-gnu.zip",
        (_, _, false) => "deno-x86_64-unknown-linux-gnu.zip",
    })
}

/// BtbN 的包名长这样：`ffmpeg-n9.1-latest-win64-gpl-9.1.zip`（版本在名字里，分支会变，所以从清单里挑版本号最大的）
pub fn ffmpeg_asset(assets: &[String]) -> Option<(String, String)> {
    let plat = if cfg!(windows) {
        "win64"
    } else if cfg!(target_os = "linux") && cfg!(target_arch = "x86_64") {
        "linux64"
    } else {
        return None;
    };
    let mut best: Option<(String, String)> = None;
    for a in assets {
        // ffmpeg-n<版本>-latest-<平台>-gpl-<版本>.zip；只要静态 gpl 版，不要 shared / master
        let Some(rest) = a.strip_prefix("ffmpeg-n") else { continue };
        let Some((ver, _tail)) = rest.split_once("-latest-") else { continue };
        // 名字必须正好是静态 gpl 版（shared 版带一堆 dll，不要）
        if !valid_version(ver) || *a != format!("ffmpeg-n{ver}-latest-{plat}-gpl-{ver}.zip") {
            continue;
        }
        if best.as_ref().is_none_or(|(bv, _)| newer(ver, bv)) {
            best = Some((ver.to_string(), a.clone()));
        }
    }
    best
}

async fn fetch_bytes(http: &reqwest::Client, url: &str) -> Result<Vec<u8>> {
    let r = http.get(url).timeout(Duration::from_secs(60)).send().await.map_err(|e| anyhow::Error::new(crate::errors::from_reqwest(&e, url)))?;
    if !r.status().is_success() {
        return Err(crate::errors::http_status(r.status().as_u16(), url).into());
    }
    Ok(r.bytes().await?.to_vec())
}

async fn github_json(http: &reqwest::Client, url: &str) -> Result<Value> {
    let r = http.get(url).header("Accept", "application/vnd.github+json").timeout(Duration::from_secs(20)).send().await?;
    if !r.status().is_success() {
        bail!(tr!("GitHub API 返回 {status}", status = r.status().as_u16()));
    }
    Ok(r.json().await?)
}

/// 边下边算 sha256，返回十六进制。两次收到数据之间超过 60 秒算失败（和 updater.rs 一样）
async fn download_to(http: &reqwest::Client, url: &str, dst: &Path) -> Result<String> {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let r = http.get(url).send().await.map_err(|e| anyhow::Error::new(crate::errors::from_reqwest(&e, url)))?;
    if !r.status().is_success() {
        return Err(crate::errors::http_status(r.status().as_u16(), url).into());
    }
    let mut f = tokio::fs::File::create(dst).await?;
    let mut h = Sha256::new();
    let mut s = r.bytes_stream();
    while let Some(c) = tokio::time::timeout(Duration::from_secs(60), s.next()).await.map_err(|_| anyhow!(tr!("下载新版引擎时 60 秒没有收到数据")))? {
        let c = c?;
        h.update(&c);
        f.write_all(&c).await?;
    }
    f.flush().await?;
    Ok(hex::encode(h.finalize()))
}

// ------------------------------------------------------------------ 检查更新

static CHECKING: AtomicBool = AtomicBool::new(false);

pub fn checking() -> bool {
    CHECKING.load(Ordering::SeqCst)
}

pub async fn status(tools: &Toolbox, data: &Path) -> Value {
    let one = |which: Which| async move {
        let s = load(data, which);
        let exe = match which {
            Which::Deno => tools.path(crate::tools::Tool::Deno).ok(),
            Which::Ffmpeg => tools.path(crate::tools::Tool::Ffmpeg).ok(),
        };
        let version = match &exe {
            Some(p) => version_of(p, which).await,
            None => None,
        };
        json!({
            "version": version,
            "source": source_of(tools, data, which),
            "path": exe,
            "active": s.active,
            "previous": s.previous,
            "latest": s.latest,
            "lastCheck": s.last_check,
            "lastResult": s.last_result,
            "lastError": s.last_error,
            "supported": supported(which),
            "checking": checking(),
        })
    };
    json!({ "deno": one(Which::Deno).await, "ffmpeg": one(Which::Ffmpeg).await })
}

fn supported(which: Which) -> bool {
    match which {
        Which::Deno => deno_asset().is_some(),
        Which::Ffmpeg => cfg!(windows) || (cfg!(target_os = "linux") && cfg!(target_arch = "x86_64")),
    }
}

pub async fn check(tools: &Toolbox, http: &reqwest::Client, data: &Path, which: Which) -> Report {
    if CHECKING.swap(true, Ordering::SeqCst) {
        return Report { result: "skipped", message: tr!("正在检查更新，稍等"), current: None, latest: None, active: load(data, which).active, steps: vec![] };
    }
    let r = check_inner(tools, http, data, which).await;
    CHECKING.store(false, Ordering::SeqCst);
    update_state(data, which, |s| {
        s.last_check = Some(crate::util::now_ms());
        s.last_result = Some(r.message.clone());
        if r.latest.is_some() {
            s.latest = r.latest.clone();
        }
        s.last_error = (r.result == "failed").then(|| r.message.clone());
    });
    r
}

async fn check_inner(tools: &Toolbox, http: &reqwest::Client, data: &Path, which: Which) -> Report {
    let mut steps = vec![];
    let rep = |result: &'static str, message: String, current: Option<String>, latest: Option<String>, steps: Vec<String>| Report { result, message, current, latest, active: load(data, which).active, steps };
    if tools.runner.kind() != "desktop" || !supported(which) {
        return rep("skipped", tr!("这个系统还不支持自动更新下载引擎"), None, None, steps);
    }
    if custom_path(tools, which) {
        return rep("skipped", tr!("设置里指定了 {name} 的路径，不自动更新", name = which.label()), None, None, steps);
    }
    // 现在用的版本（更新装的那份优先，和实际下载时用的一致）
    let current_exe = match which {
        Which::Deno => tools.path(crate::tools::Tool::Deno).ok(),
        Which::Ffmpeg => tools.path(crate::tools::Tool::Ffmpeg).ok(),
    };
    let current = match &current_exe {
        Some(p) => version_of(p, which).await,
        None => None,
    };
    steps.push(tr!("现在用的版本：{version}", version = current.clone().unwrap_or_else(|| tr!("没有找到§检查更新时，找不到现在用的下载引擎"))));
    // 安装包自带的比更新装的还新（Captae 更新带来了新版）：退回自带的，不让旧的更新版挡着
    if let (Some((mv, _)), Some(dir)) = (managed_dir(Some(data), which), &tools.sidecar_dir) {
        let bundled = dir.join(exe_file(which.exe()));
        if let Some(bv) = version_of(&bundled, which).await {
            if newer(&bv, &mv) {
                update_state(data, which, |s| {
                    s.previous = s.active.take();
                });
                steps.push(tr!("安装包自带的 {version} 更新，改用自带的", version = bv));
                return rep("latest", tr!("已经是最新版（{version}）", version = bv), Some(bv.clone()), Some(bv), steps);
            }
        }
    }
    let (latest, asset, sums_url) = match latest_of(http, which).await {
        Ok(v) => v,
        Err(e) => return rep("failed", tr!("检查更新失败：{error}", error = format!("{e:#}")), current, None, steps),
    };
    steps.push(tr!("GitHub 上的最新版：{latest}", latest = latest));
    if current.as_deref().is_some_and(|c| !newer(&latest, c)) {
        return rep("latest", tr!("已经是最新版（{version}）", version = current.as_deref().unwrap_or(&latest)), current, Some(latest), steps);
    }
    match install(http, data, which, &latest, &asset, &sums_url, &mut steps).await {
        Ok(()) => {
            update_state(data, which, |s| {
                if s.active.as_deref() != Some(latest.as_str()) {
                    s.previous = s.active.take();
                }
                s.active = Some(latest.clone());
            });
            prune(data, which);
            let msg = match &current {
                Some(c) if c != &latest => tr!("{name} 已从 {from} 更新到 {to}", name = which.label(), from = c, to = latest),
                _ => tr!("{name} 已更新到 {version}", name = which.label(), version = latest),
            };
            rep("updated", msg, current, Some(latest), steps)
        }
        Err(e) => rep("failed", tr!("更新 {name} 到 {latest} 失败，继续用原来的版本：{error}", name = which.label(), latest = latest, error = format!("{e:#}")), current, Some(latest), steps),
    }
}

/// 官方最新版：(版本号, 包文件名, 校验文件地址)
async fn latest_of(http: &reqwest::Client, which: Which) -> Result<(String, String, String)> {
    match which {
        Which::Deno => {
            let v = github_json(http, DENO_API).await?;
            let tag = v["tag_name"].as_str().ok_or_else(|| anyhow!(tr!("GitHub API 的结果里没有版本号")))?;
            let ver = tag.trim_start_matches('v').to_string();
            if !valid_version(&ver) {
                bail!(tr!("版本号格式不对：{tag}", tag = tag));
            }
            let asset = deno_asset().ok_or_else(|| anyhow!(tr!("这个系统还不支持自动更新下载引擎")))?.to_string();
            let sums = format!("{DENO_DL}/v{ver}/{asset}.sha256sum");
            Ok((ver, asset, sums))
        }
        Which::Ffmpeg => {
            let v = github_json(http, FFMPEG_API).await?;
            let names: Vec<String> = v["assets"].as_array().map(|a| a.iter().filter_map(|x| x["name"].as_str().map(str::to_string)).collect()).unwrap_or_default();
            let (ver, asset) = ffmpeg_asset(&names).ok_or_else(|| anyhow!(tr!("GitHub API 的结果里没有版本号")))?;
            let sums = v["assets"].as_array().and_then(|a| a.iter().find(|x| x["name"].as_str() == Some("checksums.sha256"))).and_then(|x| x["browser_download_url"].as_str()).map(str::to_string).ok_or_else(|| anyhow!(tr!("GitHub API 的结果里没有版本号")))?;
            Ok((ver, asset, sums))
        }
    }
}

fn asset_url(which: Which, ver: &str, asset: &str) -> String {
    match which {
        Which::Deno => format!("{DENO_DL}/v{ver}/{asset}"),
        Which::Ffmpeg => format!("https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/{asset}"),
    }
}

/// 下载、核校验、解压、自检。自检通过才把新版放进 `engines/<名字>/<版本>/`（切换在调用方改 state）
async fn install(http: &reqwest::Client, data: &Path, which: Which, ver: &str, asset: &str, sums_url: &str, steps: &mut Vec<String>) -> Result<()> {
    let root = engine_dir(data, which);
    let dl = root.join(".download");
    tokio::fs::create_dir_all(&dl).await?;
    let sums = fetch_bytes(http, sums_url).await.context(tr!("下载 {file} 失败", file = "sha256"))?;
    let want = crate::updater::sum_of(&String::from_utf8_lossy(&sums), asset).or_else(|| {
        // deno 的 .sha256sum 只有一行、没有文件名时取第一个 64 位十六进制
        String::from_utf8_lossy(&sums).split_whitespace().find(|t| t.len() == 64 && t.chars().all(|c| c.is_ascii_hexdigit())).map(|t| t.to_ascii_lowercase())
    }).ok_or_else(|| anyhow!(tr!("SHA2-256SUMS 里没有 {name}", name = asset)))?;
    let zip = dl.join(format!("{ver}-{asset}"));
    let got = download_to(http, &asset_url(which, ver, asset), &zip).await.context(tr!("下载新版引擎失败"))?;
    if got != want {
        let _ = tokio::fs::remove_file(&zip).await;
        bail!(tr!("{name} 的 SHA256 对不上（清单 {expected}，实际 {actual}）", name = asset, expected = want, actual = got));
    }
    steps.push(tr!("{name} 的 SHA256 和官方校验一致（{hash}…）", name = asset, hash = &want[..12]));
    let partial = root.join(format!(".{ver}.partial"));
    let _ = tokio::fs::remove_dir_all(&partial).await;
    tokio::fs::create_dir_all(&partial).await?;
    {
        let (z, d) = (zip.clone(), partial.clone());
        tokio::task::spawn_blocking(move || extract_zip(&z, &d)).await.map_err(|e| anyhow!("{e}"))??;
    }
    let _ = tokio::fs::remove_file(&zip).await;
    steps.push(tr!("已解压"));
    // 找到主程序：deno 在包根目录；ffmpeg 在 <包名>/bin/ 里（连 ffprobe 一起拿出来放版本目录根下）
    let exe = find_exe(&partial, which).ok_or_else(|| anyhow!(tr!("压缩包里没有找到 {name}", name = exe_file(which.exe()))))?;
    let staged = root.join(format!(".{ver}.staged"));
    let _ = tokio::fs::remove_dir_all(&staged).await;
    tokio::fs::create_dir_all(&staged).await?;
    tokio::fs::rename(&exe, staged.join(exe_file(which.exe()))).await?;
    if which == Which::Ffmpeg {
        if let Some(probe) = exe.parent().map(|d| d.join(exe_file("ffprobe"))).filter(|p| p.is_file()) {
            tokio::fs::rename(&probe, staged.join(exe_file("ffprobe"))).await?;
        }
    }
    let _ = tokio::fs::remove_dir_all(&partial).await;
    // 自检：跑得起来、版本号对得上才算数
    let new_exe = staged.join(exe_file(which.exe()));
    let got_ver = version_of(&new_exe, which).await;
    if got_ver.as_deref() != Some(ver) {
        let _ = tokio::fs::remove_dir_all(&staged).await;
        let why = tr!("版本号对不上：期望 {expect}，实际 {actual}", expect = ver, actual = got_ver.as_deref().unwrap_or(""));
        bail!(tr!("新版自检没通过（{why}）", why = why));
    }
    steps.push(tr!("自检通过：{why}", why = tr!("版本号对得上")));
    let target = root.join(ver);
    if target.exists() {
        let old = root.join(format!(".{ver}.old"));
        let _ = tokio::fs::remove_dir_all(&old).await;
        tokio::fs::rename(&target, &old).await?;
        let _ = tokio::fs::remove_dir_all(&old).await;
    }
    tokio::fs::rename(&staged, &target).await?;
    Ok(())
}

fn find_exe(dir: &Path, which: Which) -> Option<PathBuf> {
    let name = exe_file(which.exe());
    let direct = dir.join(&name);
    if direct.is_file() {
        return Some(direct);
    }
    // 往下找两层（ffmpeg 包是 <包名>/bin/ffmpeg）
    fn walk(dir: &Path, name: &str, depth: u32) -> Option<PathBuf> {
        if depth == 0 {
            return None;
        }
        for e in std::fs::read_dir(dir).ok()?.flatten() {
            let p = e.path();
            if p.is_dir() {
                if let Some(f) = walk(&p, name, depth - 1) {
                    return Some(f);
                }
            } else if p.file_name().is_some_and(|n| n == name) {
                return Some(p);
            }
        }
        None
    }
    walk(dir, &name, 3)
}

/// 只留正在用的和上一个版本，其他的删掉
fn prune(data: &Path, which: Which) {
    let s = load(data, which);
    let keep: Vec<&str> = [s.active.as_deref(), s.previous.as_deref()].into_iter().flatten().collect();
    let Ok(rd) = std::fs::read_dir(engine_dir(data, which)) else { return };
    for e in rd.flatten() {
        let n = e.file_name().to_string_lossy().to_string();
        if e.path().is_dir() && (valid_version(&n) && !keep.contains(&n.as_str()) || n.ends_with(".partial") || n.ends_with(".old") || n.ends_with(".staged")) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions() {
        assert_eq!(parse_exe_version(Which::Deno, "deno 2.9.8 (stable, release, x86_64-pc-windows-msvc)\nv8 14.0").as_deref(), Some("2.9.8"));
        assert_eq!(parse_exe_version(Which::Ffmpeg, "ffmpeg version n9.0.2-3-gabc123 Copyright").as_deref(), Some("9.0.2"));
        assert_eq!(parse_exe_version(Which::Ffmpeg, "ffmpeg version 9.1 Copyright").as_deref(), Some("9.1"));
        assert_eq!(parse_exe_version(Which::Deno, "garbage"), None);
    }

    #[test]
    fn picks_ffmpeg_asset() {
        let assets: Vec<String> = ["ffmpeg-master-latest-win64-gpl.zip", "ffmpeg-n8.1-latest-win64-gpl-8.1.zip", "ffmpeg-n9.1-latest-win64-gpl-9.1.zip", "ffmpeg-n9.1-latest-win64-gpl-shared-9.1.zip", "checksums.sha256"].iter().map(|s| s.to_string()).collect();
        if cfg!(windows) {
            assert_eq!(ffmpeg_asset(&assets), Some(("9.1".into(), "ffmpeg-n9.1-latest-win64-gpl-9.1.zip".into())));
        } else if cfg!(target_os = "linux") && cfg!(target_arch = "x86_64") {
            // 清单里只有 win64 的包：Linux 上挑不到
            assert_eq!(ffmpeg_asset(&assets), None);
            let linux: Vec<String> = ["ffmpeg-n9.1-latest-linux64-gpl-9.1.zip"].iter().map(|s| s.to_string()).collect();
            assert_eq!(ffmpeg_asset(&linux), Some(("9.1".into(), "ffmpeg-n9.1-latest-linux64-gpl-9.1.zip".into())));
        } else {
            assert_eq!(ffmpeg_asset(&assets), None);
        }
    }
}
