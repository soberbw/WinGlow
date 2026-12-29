//! Managed optional integration for Glint (闪截截图工具, separate repository + silent auto-updates).
use crate::{
    component_runtime as runtime, font_engine,
    models::ActionResult,
    optional_tools::ToolState,
    registry::{self, Entry, Scope, WindowsRegistry},
    shell_engine,
    transaction::{self, ValueStore},
    worker,
};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    process::Command,
    sync::{LazyLock, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const TOOL_ID: &str = "glint";
const STARTUP_NAME: &str = "WinGlow-Glint";
const REPO_API: &str = "https://api.github.com/repos/soberbw/glint/releases/latest";
const REPO_LATEST_PAGE: &str = "https://github.com/soberbw/glint/releases/latest";
const RELEASE_DOWNLOAD_PREFIX: &str = "https://github.com/soberbw/glint/releases/download/";
const ASSET_ZIP: &str = "Glint-Portable-x64.zip";
const MAX_ZIP_BYTES: usize = 64 * 1024 * 1024;
const CHECK_INTERVAL_SECS: u64 = 6 * 3600;

static UPDATE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PluginRecord {
    version: Option<String>,
    installed_by_winglow: bool,
    pending_version: Option<String>,
    last_checked_unix: u64,
    last_update_note: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
struct ReleaseAsset {
    version: String,
    url: String,
    sha256: String,
    size: u64,
}

fn root() -> Result<PathBuf> {
    Ok(font_engine::data_root()?.join("Optional").join(TOOL_ID))
}

fn current_dir() -> Result<PathBuf> {
    Ok(root()?.join("current"))
}

fn current_exe() -> Result<PathBuf> {
    Ok(current_dir()?.join("glint.exe"))
}

fn staging_dir(version: &str) -> Result<PathBuf> {
    if !is_safe_version(version) {
        bail!("闪截版本号格式无效。");
    }
    Ok(root()?.join("staging").join(version))
}

fn record_path() -> Result<PathBuf> {
    Ok(root()?.join("installation.json"))
}

fn read_record() -> PluginRecord {
    record_path()
        .ok()
        .and_then(|p| fs::read(p).ok())
        .filter(|b| b.len() <= 16_384)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_record(record: &PluginRecord) -> Result<()> {
    let path = record_path()?;
    fs::create_dir_all(path.parent().unwrap())?;
    let bytes = serde_json::to_vec_pretty(record)?;
    let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    transaction::persist_new(&tmp, &bytes)?;
    worker::replace_file(&tmp, &path)
}

fn is_safe_version(version: &str) -> bool {
    let trimmed = version.trim_start_matches('v');
    semver::Version::parse(trimmed).is_ok() && !trimmed.contains(['/', '\\']) && trimmed.len() <= 32
}

fn normalize_version(tag: &str) -> Option<String> {
    let clean = tag.trim().trim_start_matches('v');
    semver::Version::parse(clean).ok().map(|v| v.to_string())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn parse_command_exe(command: &str) -> Option<PathBuf> {
    let trimmed = command.trim();
    let raw = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next()?
    } else {
        trimmed.split_whitespace().next()?
    };
    let path = PathBuf::from(raw);
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("glint.exe"))
        .then_some(path)
}

fn startup_slot() -> registry::Slot {
    registry::slot(Scope::Startup, STARTUP_NAME)
}

fn registered_startup_exe() -> Option<PathBuf> {
    WindowsRegistry
        .read(&startup_slot())
        .ok()
        .flatten()
        .and_then(|v| registry::as_string(&v))
        .and_then(|cmd| parse_command_exe(&cmd))
        .filter(|p| p.is_file())
}

fn detect_external_exe() -> Option<PathBuf> {
    if let Some(local) = dirs::data_local_dir() {
        for rel in [
            r"闪截\glint.exe",
            r"Programs\闪截\glint.exe",
            r"Glint\glint.exe",
            r"Programs\Glint\glint.exe",
        ] {
            let candidate = local.join(rel);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    registered_startup_exe()
}

pub fn resolve_executable() -> Option<PathBuf> {
    if let Ok(managed) = current_exe()
        && managed.is_file()
    {
        return Some(managed);
    }
    detect_external_exe()
}

fn autostart_command(exe: &Path) -> String {
    format!("\"{}\" --autostart", exe.display())
}

pub fn enabled() -> Result<bool> {
    let val = WindowsRegistry.read(&startup_slot())?;
    let exe = val
        .as_ref()
        .and_then(registry::as_string)
        .and_then(|s| parse_command_exe(&s));
    Ok(exe.is_some_and(|p| p.is_file()))
}

fn parse_sha256sums(text: &str, target: &str) -> Option<String> {
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        let Some(file) = parts.next() else {
            continue;
        };
        let clean = file.trim_start_matches('*');
        if (clean.eq_ignore_ascii_case(target)
            || Path::new(clean)
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.eq_ignore_ascii_case(target)))
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn parse_release_asset(
    rel: &serde_json::Value,
    sums_fetcher: impl FnOnce(&str) -> Result<String>,
) -> Result<ReleaseAsset> {
    let tag = rel["tag_name"]
        .as_str()
        .ok_or_else(|| anyhow!("发行版缺少版本号。"))?;
    let version =
        normalize_version(tag).ok_or_else(|| anyhow!("发行版版本号格式不受支持：{tag}"))?;
    let assets = rel["assets"]
        .as_array()
        .ok_or_else(|| anyhow!("发行版未包含安装包。"))?;
    let asset = assets
        .iter()
        .find(|a| a["name"] == ASSET_ZIP)
        .ok_or_else(|| anyhow!("发行版中未找到 {ASSET_ZIP}。"))?;
    let url = asset["browser_download_url"]
        .as_str()
        .filter(|u| u.starts_with(RELEASE_DOWNLOAD_PREFIX))
        .ok_or_else(|| anyhow!("闪截安装包来源不受信任。"))?
        .to_owned();
    let size = asset["size"]
        .as_u64()
        .filter(|&s| s > 0 && s <= MAX_ZIP_BYTES as u64)
        .ok_or_else(|| anyhow!("闪截安装包大小异常。"))?;
    let sha256 = if let Some(hex) = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        hex.to_ascii_lowercase()
    } else if let Some(sums_url) = assets
        .iter()
        .find(|a| a["name"] == "SHA256SUMS.txt")
        .and_then(|a| a["browser_download_url"].as_str())
        .filter(|u| u.starts_with(RELEASE_DOWNLOAD_PREFIX))
    {
        let sums = sums_fetcher(sums_url)?;
        parse_sha256sums(&sums, ASSET_ZIP)
            .ok_or_else(|| anyhow!("SHA256SUMS.txt 中缺少 {ASSET_ZIP} 校验值。"))?
    } else {
        bail!("发行版缺少 SHA-256 校验信息，已跳过下载。");
    };
    Ok(ReleaseAsset {
        version,
        url,
        sha256,
        size,
    })
}

fn http_client(timeout_secs: u64) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(timeout_secs))
        .user_agent("WinGlow-Glint-Updater")
        .build()
        .map_err(Into::into)
}

fn extract_tag_from_redirect_url(url: &str) -> Option<String> {
    let marker = "/releases/tag/";
    let idx = url.rfind(marker)?;
    let tail = &url[idx + marker.len()..];
    let tag = tail.split(['?', '#', '/']).next()?.trim();
    normalize_version(tag).map(|_| tag.to_owned())
}

#[derive(Debug)]
enum ReleaseFetch {
    Found(ReleaseAsset),
    NoReleaseYet,
}

fn fetch_latest_via_redirect(client: &reqwest::blocking::Client) -> Result<ReleaseFetch> {
    let head_resp = client.head(REPO_LATEST_PAGE).send()?.error_for_status()?;
    let final_url = head_resp.url().as_str().to_owned();
    let Some(tag) = extract_tag_from_redirect_url(&final_url) else {
        return Ok(ReleaseFetch::NoReleaseYet);
    };
    let version = normalize_version(&tag).ok_or_else(|| anyhow!("版本号格式无效：{tag}"))?;
    let base = format!("{RELEASE_DOWNLOAD_PREFIX}{tag}/");
    let sums_url = format!("{base}SHA256SUMS.txt");
    let zip_url = format!("{base}{ASSET_ZIP}");
    let mut sums_text = String::new();
    client
        .get(&sums_url)
        .send()?
        .error_for_status()?
        .take(65_536)
        .read_to_string(&mut sums_text)?;
    let sha256 = parse_sha256sums(&sums_text, ASSET_ZIP)
        .ok_or_else(|| anyhow!("SHA256SUMS.txt 中缺少 {ASSET_ZIP} 校验值。"))?;
    let size = client
        .head(&zip_url)
        .send()?
        .error_for_status()?
        .content_length()
        .filter(|&s| s > 0 && s <= MAX_ZIP_BYTES as u64)
        .unwrap_or(MAX_ZIP_BYTES as u64);
    Ok(ReleaseFetch::Found(ReleaseAsset {
        version,
        url: zip_url,
        sha256,
        size,
    }))
}

fn fetch_latest_release() -> Result<ReleaseFetch> {
    let client = http_client(15)?;
    let api_res = client.get(REPO_API).send();
    if let Ok(resp) = api_res {
        let code = resp.status().as_u16();
        if code == 404 {
            return Ok(ReleaseFetch::NoReleaseYet);
        }
        if resp.status().is_success() {
            let mut resp_bytes = Vec::new();
            resp.take(512_000).read_to_end(&mut resp_bytes)?;
            let rel: serde_json::Value = serde_json::from_slice(&resp_bytes)?;
            let asset = parse_release_asset(&rel, |sums_url| {
                let mut text = String::new();
                client
                    .get(sums_url)
                    .send()?
                    .error_for_status()?
                    .take(65_536)
                    .read_to_string(&mut text)?;
                Ok(text)
            })?;
            return Ok(ReleaseFetch::Found(asset));
        }
    }
    fetch_latest_via_redirect(&client)
}

fn extract_verified_zip(bytes: &[u8], dest: &Path) -> Result<()> {
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes))?;
    let mut exe_bytes = None;
    let mut license_bytes = None;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let enclosed = entry
            .enclosed_name()
            .ok_or_else(|| anyhow!("安装包内存在非法路径。"))?
            .to_owned();
        let Some(file_name) = enclosed.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if file_name.eq_ignore_ascii_case("glint.exe") {
            if entry.size() > MAX_ZIP_BYTES as u64 {
                bail!("glint.exe 体积异常。");
            }
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            exe_bytes = Some(buf);
        } else if file_name.eq_ignore_ascii_case("LICENSE.txt") && entry.size() <= 131_072 {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf)?;
            license_bytes = Some(buf);
        }
    }
    let exe = exe_bytes.ok_or_else(|| anyhow!("安装包中缺少 glint.exe。"))?;
    fs::create_dir_all(dest)?;
    let exe_target = dest.join("glint.exe");
    let tmp = exe_target.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    transaction::persist_new(&tmp, &exe)?;
    worker::replace_file(&tmp, &exe_target)?;
    if let Some(license) = license_bytes {
        let lic_target = dest.join("LICENSE.txt");
        let tmp = lic_target.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        transaction::persist_new(&tmp, &license)?;
        worker::replace_file(&tmp, &lic_target)?;
    }
    Ok(())
}

fn download_and_stage(asset: &ReleaseAsset) -> Result<PathBuf> {
    let stage = staging_dir(&asset.version)?;
    let stage_exe = stage.join("glint.exe");
    if stage_exe.is_file() {
        return Ok(stage);
    }
    let client = http_client(180)?;
    let mut bytes = Vec::new();
    client
        .get(&asset.url)
        .send()?
        .error_for_status()?
        .take(MAX_ZIP_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_ZIP_BYTES
        || (asset.size != MAX_ZIP_BYTES as u64 && bytes.len() as u64 != asset.size)
    {
        bail!("闪截安装包下载大小不匹配。");
    }
    if format!("{:x}", Sha256::digest(&bytes)) != asset.sha256 {
        bail!("闪截安装包 SHA-256 校验失败，已拒绝安装。");
    }
    extract_verified_zip(&bytes, &stage)?;
    Ok(stage)
}

fn managed_instance_running() -> bool {
    let Ok(managed) = current_exe() else {
        return false;
    };
    runtime::own_running(&managed).unwrap_or(false)
}

fn promote_stage(version: &str, stage: &Path) -> Result<()> {
    let cur = current_dir()?;
    fs::create_dir_all(&cur)?;
    let stage_exe = stage.join("glint.exe");
    if !stage_exe.is_file() {
        bail!("待应用更新中缺少 glint.exe。");
    }
    let target_exe = current_exe()?;
    let bytes = fs::read(&stage_exe)?;
    let tmp = target_exe.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    transaction::persist_new(&tmp, &bytes)?;
    worker::replace_file(&tmp, &target_exe)?;
    let stage_lic = stage.join("LICENSE.txt");
    if stage_lic.is_file()
        && let Ok(lic) = fs::read(stage_lic)
    {
        let target_lic = cur.join("LICENSE.txt");
        let tmp_lic = target_lic.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        let _ = transaction::persist_new(&tmp_lic, &lic)
            .and_then(|()| worker::replace_file(&tmp_lic, &target_lic));
    }
    let _ = fs::remove_dir_all(stage);
    if enabled().unwrap_or(false) {
        let current_registered = registered_startup_exe();
        if current_registered.is_none_or(|p| !runtime::same_path(&p, &target_exe)) {
            let _ = register_autostart(&target_exe);
        }
    }
    let mut rec = read_record();
    rec.version = Some(version.to_owned());
    rec.installed_by_winglow = true;
    rec.pending_version = None;
    rec.last_update_note = Some(format!("已同步至 v{version}"));
    write_record(&rec)?;
    Ok(())
}

pub fn apply_pending_swap_if_idle() -> Result<bool> {
    let _guard = UPDATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let rec = read_record();
    let Some(pending) = rec.pending_version.clone() else {
        return Ok(false);
    };
    if managed_instance_running() {
        return Ok(false);
    }
    let stage = staging_dir(&pending)?;
    if !stage.join("glint.exe").is_file() {
        let mut updated = rec;
        updated.pending_version = None;
        let _ = write_record(&updated);
        return Ok(false);
    }
    promote_stage(&pending, &stage)?;
    Ok(true)
}

fn is_remote_newer(remote: &str, local: Option<&str>) -> bool {
    let Ok(r) = semver::Version::parse(remote.trim_start_matches('v')) else {
        return false;
    };
    let Some(l_str) = local else {
        return true;
    };
    let Ok(l) = semver::Version::parse(l_str.trim_start_matches('v')) else {
        return true;
    };
    r > l
}

pub fn check_for_updates_silently() -> Result<()> {
    let _ = apply_pending_swap_if_idle();
    if resolve_executable().is_none() && !read_record().installed_by_winglow {
        return Ok(());
    }
    let _guard = UPDATE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut rec = read_record();
    let now = now_unix();
    if rec.last_checked_unix > 0 && now.saturating_sub(rec.last_checked_unix) < CHECK_INTERVAL_SECS
    {
        return Ok(());
    }
    rec.last_checked_unix = now;
    let _ = write_record(&rec);

    let asset = match fetch_latest_release()? {
        ReleaseFetch::Found(asset) => asset,
        ReleaseFetch::NoReleaseYet => return Ok(()),
    };
    let local_ver = rec
        .version
        .as_deref()
        .or_else(|| detect_external_exe().map(|_| "0.1.0"));
    if !is_remote_newer(&asset.version, local_ver) {
        if rec.version.is_none() {
            rec.version = Some(asset.version);
            let _ = write_record(&rec);
        }
        return Ok(());
    }
    let stage = download_and_stage(&asset)?;
    if managed_instance_running() {
        rec.pending_version = Some(asset.version.clone());
        rec.last_update_note = Some(format!(
            "新版 v{} 已就绪，退出闪截后自动更新",
            asset.version
        ));
        write_record(&rec)?;
        return Ok(());
    }
    promote_stage(&asset.version, &stage)
}

fn install_latest() -> Result<PathBuf> {
    let asset = match fetch_latest_release()? {
        ReleaseFetch::Found(asset) => asset,
        ReleaseFetch::NoReleaseYet => {
            bail!(
                "闪截 GitHub 仓库暂未发布 Release 安装包，请先在 GitHub 发布版本或使用本地已安装的程序。"
            );
        }
    };
    let stage = download_and_stage(&asset)?;
    if managed_instance_running() {
        let mut rec = read_record();
        rec.pending_version = Some(asset.version.clone());
        rec.last_update_note = Some(format!(
            "新版 v{} 已就绪，退出闪截后自动更新",
            asset.version
        ));
        write_record(&rec)?;
        return current_exe();
    }
    promote_stage(&asset.version, &stage)?;
    current_exe()
}

fn register_autostart(exe: &Path) -> Result<()> {
    let entry = Entry {
        slot: startup_slot(),
        value: Some(registry::string(&autostart_command(exe))),
    };
    shell_engine::commit("details:glint", vec![entry], || Ok(()))?;
    Ok(())
}

fn unregister_autostart() -> Result<()> {
    let slot = startup_slot();
    let mut entries = shell_engine::baseline(&[slot])?;
    for entry in &mut entries {
        if let Some(val) = &entry.value
            && let Some(s) = registry::as_string(val)
            && parse_command_exe(&s).is_some()
        {
            entry.value = None;
        }
    }
    shell_engine::commit("details:glint", entries, || Ok(()))?;
    Ok(())
}

pub fn state() -> Result<ToolState> {
    let _ = apply_pending_swap_if_idle();
    let exe = resolve_executable();
    let rec = read_record();
    let installed = exe.is_some();
    let version = rec
        .version
        .or_else(|| installed.then(|| "0.1.0".to_owned()));
    Ok(ToolState {
        id: TOOL_ID.into(),
        label: "闪截 截图工具".into(),
        installed,
        enabled: enabled()?,
        managed: rec.installed_by_winglow,
        supported: true,
        note: "极速截图、桌面贴图、长截图、本地 OCR 识别与图片暂存台；支持一键打开与后台检查更新，开启右侧开关可设开机静默托盘自启。".into(),
        version,
        update_note: rec.last_update_note,
    })
}

pub fn perform(action: &str) -> Result<ActionResult> {
    let _guard = worker::optimization_lock()?;
    shell_engine::ensure_ready()?;
    match action {
        "enable" => {
            let exe = match resolve_executable() {
                Some(path) => path,
                None => install_latest()?,
            };
            register_autostart(&exe)?;
            if runtime::processes("glint.exe")
                .map(|list| list.is_empty())
                .unwrap_or(true)
            {
                let _ = Command::new(&exe).arg("--autostart").spawn();
            }
            Ok(ActionResult {
                message: "已开启闪截开机静默自启（托盘常驻），随时按 F1 / Alt+A 截图。".into(),
            })
        }
        "disable" => {
            unregister_autostart()?;
            Ok(ActionResult {
                message: "已关闭由 WinGlow 管理的闪截开机自启。".into(),
            })
        }
        "install" => {
            let _ = install_latest()?;
            let ver = read_record().version.unwrap_or_else(|| "最新".into());
            Ok(ActionResult {
                message: format!("闪截截图工具 v{ver} 已安装就绪。"),
            })
        }
        "open" => {
            let exe = match resolve_executable() {
                Some(path) => path,
                None => install_latest()?,
            };
            Command::new(&exe)
                .spawn()
                .with_context(|| format!("无法启动闪截（{}）。", exe.display()))?;
            Ok(ActionResult {
                message: "已打开闪截截图工具。".into(),
            })
        }
        "check-update" => {
            let _ = apply_pending_swap_if_idle();
            let mut rec = read_record();
            rec.last_checked_unix = now_unix();
            let asset = match fetch_latest_release()? {
                ReleaseFetch::Found(asset) => asset,
                ReleaseFetch::NoReleaseYet => {
                    if let Some(ver) = rec
                        .version
                        .clone()
                        .or_else(|| resolve_executable().map(|_| "0.1.0".into()))
                    {
                        rec.last_update_note =
                            Some("GitHub 暂未发布新 Release（当前为本地版）".into());
                        let _ = write_record(&rec);
                        return Ok(ActionResult {
                            message: format!(
                                "闪截当前为本地 v{ver}（GitHub 仓库暂未发布 Release 安装包）。"
                            ),
                        });
                    }
                    bail!("闪截仓库暂未发布 Release 安装包。");
                }
            };
            if !is_remote_newer(&asset.version, rec.version.as_deref()) {
                rec.version = Some(asset.version.clone());
                let _ = write_record(&rec);
                return Ok(ActionResult {
                    message: format!("闪截截图工具已是最新版本 v{}。", asset.version),
                });
            }
            let _ = write_record(&rec);
            let _ = install_latest()?;
            let updated = read_record();
            Ok(ActionResult {
                message: updated
                    .last_update_note
                    .unwrap_or_else(|| format!("已更新至 v{}。", asset.version)),
            })
        }
        "remove" => {
            if enabled()? {
                unregister_autostart()?;
            }
            if managed_instance_running() {
                bail!("闪截正在运行，请先从系统托盘退出后再移除。");
            }
            let cur = current_dir()?;
            if cur.exists() {
                fs::remove_dir_all(cur)?;
            }
            if let Ok(rec_path) = record_path()
                && rec_path.exists()
            {
                let _ = fs::remove_file(rec_path);
            }
            Ok(ActionResult {
                message: "已移除 WinGlow 托管的闪截组件。".into(),
            })
        }
        _ => bail!("未知闪截操作。"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_release_metadata_with_digest_or_sha256sums() {
        let with_digest = serde_json::json!({
            "tag_name": "v0.1.2",
            "assets": [{
                "name": "Glint-Portable-x64.zip",
                "browser_download_url": "https://github.com/soberbw/glint/releases/download/v0.1.2/Glint-Portable-x64.zip",
                "size": 7_100_000,
                "digest": "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
            }]
        });
        let parsed = parse_release_asset(&with_digest, |_| panic!("must not fetch sums")).unwrap();
        assert_eq!(parsed.version, "0.1.2");
        assert_eq!(parsed.sha256.len(), 64);

        let with_sums = serde_json::json!({
            "tag_name": "v0.1.3",
            "assets": [
                {
                    "name": "Glint-Portable-x64.zip",
                    "browser_download_url": "https://github.com/soberbw/glint/releases/download/v0.1.3/Glint-Portable-x64.zip",
                    "size": 7_200_000
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/soberbw/glint/releases/download/v0.1.3/SHA256SUMS.txt"
                }
            ]
        });
        let sums = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb  Glint-Portable-x64.zip\n";
        let parsed = parse_release_asset(&with_sums, |_| Ok(sums.to_owned())).unwrap();
        assert_eq!(parsed.version, "0.1.3");
        assert_eq!(parsed.sha256, "b".repeat(64));

        let untrusted = serde_json::json!({
            "tag_name": "v0.1.3",
            "assets": [{
                "name": "Glint-Portable-x64.zip",
                "browser_download_url": "https://evil.example/Glint-Portable-x64.zip",
                "size": 1000,
                "digest": "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            }]
        });
        assert!(parse_release_asset(&untrusted, |_| Ok(String::new())).is_err());
    }

    #[test]
    fn rejects_zip_slip_and_formats_autostart_command() {
        assert_eq!(
            parse_command_exe(r#""C:\Apps\glint.exe" --autostart"#),
            Some(PathBuf::from(r"C:\Apps\glint.exe"))
        );
        assert_eq!(parse_command_exe(r#""C:\Apps\other.exe""#), None);
        assert_eq!(
            autostart_command(Path::new(r"C:\Apps\glint.exe")),
            r#""C:\Apps\glint.exe" --autostart"#
        );
        assert!(is_remote_newer("0.2.0", Some("0.1.0")));
        assert!(!is_remote_newer("0.1.0", Some("0.1.0")));

        let mut buf = Cursor::new(Vec::new());
        {
            let mut zw = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("../evil.exe", opts).unwrap();
            std::io::Write::write_all(&mut zw, b"bad").unwrap();
            zw.finish().unwrap();
        }
        let temp = std::env::temp_dir().join(format!("glint-plugin-test-{}", uuid::Uuid::new_v4()));
        assert!(extract_verified_zip(buf.get_ref(), &temp).is_err());
        let _ = fs::remove_dir_all(temp);
    }
}
