//! Unmodified, isolated TranslucentTB runtime. Never stop a user's other copy.
use crate::{
    font_engine,
    models::ActionResult,
    registry::{self, Entry, Scope, StoredValue, WindowsRegistry},
    shell_engine,
    transaction::{self, ValueStore},
};
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{Cursor, Read},
    os::windows::process::CommandExt,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{CloseHandle, HWND, LPARAM, WAIT_OBJECT_0, WPARAM},
        System::{
            Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
                TH32CS_SNAPPROCESS,
            },
            Threading::{
                OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, QueryFullProcessImageNameW,
                TerminateProcess, WaitForSingleObject,
            },
        },
        UI::WindowsAndMessaging::{
            EnumWindows, FindWindowExW, GetWindowThreadProcessId, HWND_MESSAGE, PostMessageW,
            WM_CLOSE,
        },
    },
    core::{BOOL, PCWSTR, PWSTR},
};
const VERSION: &str = "2026.4";
const ARCHIVE: &[u8] =
    include_bytes!("../../../third-party/TranslucentTB/TranslucentTB-2026.4-x64.zip");
const HASH: &str = "7c0007cc1a1a1f6a3124fee3551fc3653a301d3162aeba78ed9ecf4cdd16aea3";
const FILES: &[&str] = &[
    "Assets\\SplashScreen.jpeg",
    "Assets\\SplashScreen.scale-400.jpeg",
    "ExplorerHooks.dll",
    "ExplorerTAP.dll",
    "ProgramLog.dll",
    "resources.pri",
    "TranslucentTB.exe",
    "Xaml.dll",
];
fn managed_root() -> Result<PathBuf> {
    Ok(font_engine::data_root()?.join("TranslucentTB"))
}
fn active_version_dir() -> Result<PathBuf> {
    let base = managed_root()?;
    let marker = base.join("active-override.json");
    if let Ok(bytes) = fs::read(&marker)
        && bytes.len() <= 1024
        && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(tag) = v["version"].as_str()
        && is_safe_version_tag(tag)
        && is_newer_ttb_tag(tag, VERSION)
    {
        let dir = base.join(tag);
        if FILES.iter().all(|f| dir.join(f).is_file()) {
            return Ok(dir);
        }
    }
    Ok(base.join(VERSION))
}
fn is_safe_version_tag(tag: &str) -> bool {
    !tag.is_empty()
        && tag.len() <= 32
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}
fn parse_ttb_tag(tag: &str) -> Option<Vec<u64>> {
    let nums: Option<Vec<u64>> = tag
        .trim_start_matches('v')
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect();
    nums.filter(|v| !v.is_empty())
}
fn is_newer_ttb_tag(candidate: &str, current: &str) -> bool {
    match (parse_ttb_tag(candidate), parse_ttb_tag(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}
fn root() -> Result<PathBuf> {
    active_version_dir()
}
fn exe() -> Result<PathBuf> {
    Ok(root()?.join("TranslucentTB.exe"))
}
fn is_managed_exe_path(path: &std::path::Path) -> bool {
    let Ok(base) = managed_root() else {
        return false;
    };
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !file_name.eq_ignore_ascii_case("TranslucentTB.exe") {
        return false;
    }
    let norm = |p: &std::path::Path| {
        p.to_string_lossy()
            .replace('/', "\\")
            .trim_start_matches("\\\\?\\")
            .to_ascii_lowercase()
    };
    let base_prefix = format!("{}\\", norm(&base).trim_end_matches('\\'));
    norm(path).starts_with(&base_prefix)
}
fn startup_exe_from_command(cmd: &str) -> Option<PathBuf> {
    let trimmed = cmd.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next().map(PathBuf::from)
    } else {
        trimmed.split_whitespace().next().map(PathBuf::from)
    }
}
pub fn supported() -> bool {
    winreg::RegKey::predef(winreg::enums::HKEY_LOCAL_MACHINE)
        .open_subkey("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion")
        .ok()
        .and_then(|k| k.get_value::<String, _>("CurrentBuildNumber").ok())
        .and_then(|s| s.parse::<u32>().ok())
        .is_some_and(|b| b >= 22000)
}
pub fn startup_slot() -> registry::Slot {
    registry::slot(Scope::Startup, "WinGlow-TranslucentTB")
}
pub fn enabled() -> Result<bool> {
    let own = exe().unwrap_or_default();
    Ok(WindowsRegistry
        .read(&startup_slot())?
        .and_then(|v| registry::as_string(&v))
        .is_some_and(|s| {
            s == format!("\"{}\"", own.display())
                || startup_exe_from_command(&s).is_some_and(|p| is_managed_exe_path(&p))
        }))
}
pub fn read_config() -> Result<Option<StoredValue>> {
    match fs::read(root()?.join("settings.json")) {
        Ok(bytes) => Ok(Some(StoredValue { kind: 3, bytes })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
pub fn write_config(value: Option<&StoredValue>) -> Result<()> {
    validate_config(value)?;
    let path = root()?.join("settings.json");
    if let Some(value) = value {
        if value.kind != 3 || value.bytes.len() > 65536 {
            bail!("任务栏配置快照无效。");
        }
        fs::create_dir_all(root()?)?;
        let tmp = root()?.join(format!("settings-{}.tmp", uuid::Uuid::new_v4()));
        transaction::persist_new(&tmp, &value.bytes)?;
        crate::worker::replace_file(&tmp, &path)?;
    } else {
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
pub fn validate_config(value: Option<&StoredValue>) -> Result<()> {
    if value.is_some_and(|v| v.kind != 3 || v.bytes.len() > 65536) {
        bail!("任务栏配置快照无效。");
    }
    Ok(())
}
pub(crate) fn config() -> Vec<u8> {
    let look = serde_json::json!({
        "enabled": true,
        "accent": "blur",
        "color": "#00000000",
        "show_line": true,
        "blur_radius": 9.0
    });
    let mut desktop = look.clone();
    desktop.as_object_mut().unwrap().remove("enabled");
    serde_json::to_vec_pretty(&serde_json::json!({
        "desktop_appearance": desktop,
        "visible_window_appearance": look,
        "maximized_window_appearance": look,
        "start_opened_appearance": look,
        "search_opened_appearance": look,
        "task_view_opened_appearance": look,
        "battery_saver_appearance": {"enabled": false},
        "disable_saving": true,
        "hide_tray": false
    }))
    .unwrap()
}
pub fn plan() -> Result<Vec<Entry>> {
    Ok(vec![
        Entry {
            slot: registry::slot(Scope::TaskbarConfig, "settings.json"),
            value: Some(StoredValue {
                kind: 3,
                bytes: config(),
            }),
        },
        Entry {
            slot: startup_slot(),
            value: Some(registry::string(&format!("\"{}\"", exe()?.display()))),
        },
    ])
}
pub fn prepare() -> Result<()> {
    if crate::desktop_settings::legacy_taskbar_active()? {
        bail!("第三方任务栏替代组件正在启用，请先恢复系统任务栏。");
    }
    if !supported() {
        bail!("透明任务栏目前支持 Windows 11。");
    }
    preflight()?;
    if format!("{:x}", Sha256::digest(ARCHIVE)) != HASH {
        bail!("透明任务栏组件校验失败。");
    }
    let bundled_root = managed_root()?.join(VERSION);
    let mut archive = zip::ZipArchive::new(Cursor::new(ARCHIVE))?;
    let mut need_extract = Vec::new();
    for name in FILES {
        let mut entry = archive.by_name(name)?;
        if entry.size() > 2_000_000 {
            bail!("任务栏组件大小异常。");
        }
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes)?;
        let path = bundled_root.join(name);
        if !path.exists() || fs::read(&path).ok().as_deref() != Some(bytes.as_slice()) {
            need_extract.push((path, bytes));
        }
    }
    if !need_extract.is_empty() {
        // Stop any WinGlow-owned copy before repairing or upgrading on-disk files.
        let _ = stop();
        for (path, bytes) in need_extract {
            fs::create_dir_all(path.parent().unwrap())?;
            if path.exists() {
                let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
                transaction::persist_new(&tmp, &bytes)?;
                crate::worker::replace_file(&tmp, &path)?;
            } else {
                transaction::persist_new(&path, &bytes)?;
            }
        }
    }
    let target_root = root()?;
    migrate_legacy_config(&target_root)?;
    repair_corrupt_config(&target_root)?;
    fs::write(
        target_root.join("LICENSE.md"),
        include_str!("../../../licenses/TranslucentTB-GPL-3.0.md"),
    )?;
    fs::write(
        target_root.join("SOURCE.md"),
        include_str!("../../../third-party/TranslucentTB/SOURCE.md"),
    )?;
    Ok(())
}
fn migrate_legacy_config(target_root: &std::path::Path) -> Result<()> {
    let target_cfg = target_root.join("settings.json");
    if target_cfg.is_file() {
        return Ok(());
    }
    let base = managed_root()?;
    let Ok(entries) = fs::read_dir(&base) else {
        return Ok(());
    };
    let mut legacy_dirs: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|item| item.path()))
        .filter(|p| p.is_dir() && p != target_root && p.join("settings.json").is_file())
        .collect();
    legacy_dirs.sort();
    if let Some(prev) = legacy_dirs.pop()
        && let Ok(bytes) = fs::read(prev.join("settings.json"))
        && serde_json::from_slice::<serde_json::Value>(&bytes).is_ok_and(|v| v.is_object())
    {
        fs::create_dir_all(target_root)?;
        transaction::persist_new(&target_cfg, &bytes)?;
    }
    Ok(())
}
fn repair_corrupt_config(target_root: &std::path::Path) -> Result<()> {
    let target_cfg = target_root.join("settings.json");
    let valid = target_cfg.is_file()
        && fs::read(&target_cfg)
            .ok()
            .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
            .is_some_and(|v| v.is_object());
    if target_cfg.is_file() && !valid {
        let tmp = target_root.join(format!("settings-{}.tmp", uuid::Uuid::new_v4()));
        let default_bytes = config();
        transaction::persist_new(&tmp, &default_bytes)?;
        crate::worker::replace_file(&tmp, &target_cfg)?;
    }
    Ok(())
}
fn processes() -> Result<Vec<(u32, PathBuf)>> {
    let handle = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }?;
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut found = Vec::new();
    if unsafe { Process32FirstW(handle, &mut entry) }.is_ok() {
        loop {
            let name = String::from_utf16_lossy(
                &entry.szExeFile[..entry.szExeFile.iter().position(|c| *c == 0).unwrap_or(260)],
            );
            if name.eq_ignore_ascii_case("TranslucentTB.exe") {
                let p = unsafe {
                    OpenProcess(
                        PROCESS_QUERY_LIMITED_INFORMATION,
                        false,
                        entry.th32ProcessID,
                    )
                };
                if let Ok(p) = p {
                    let mut buf = vec![0u16; 32768];
                    let mut len = buf.len() as u32;
                    let result = unsafe {
                        QueryFullProcessImageNameW(
                            p,
                            PROCESS_NAME_WIN32,
                            PWSTR(buf.as_mut_ptr()),
                            &mut len,
                        )
                    };
                    unsafe {
                        let _ = CloseHandle(p);
                    }
                    if result.is_ok() {
                        found.push((
                            entry.th32ProcessID,
                            PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])),
                        ));
                    } else {
                        unsafe {
                            let _ = CloseHandle(handle);
                        }
                        bail!("无法确认正在运行的任务栏工具来源。");
                    }
                } else {
                    unsafe {
                        let _ = CloseHandle(handle);
                    }
                    bail!("无法读取已有任务栏工具，请先关闭它。");
                }
            }
            if unsafe { Process32NextW(handle, &mut entry) }.is_err() {
                break;
            }
        }
    }
    unsafe {
        let _ = CloseHandle(handle);
    }
    Ok(found)
}
pub fn preflight() -> Result<()> {
    if processes()?
        .iter()
        .any(|(_, path)| !is_managed_exe_path(path))
    {
        bail!("已有其他 TranslucentTB 正在运行。请先退出它，再启用透明任务栏。");
    }
    Ok(())
}
unsafe extern "system" fn close_window(window: HWND, param: LPARAM) -> BOOL {
    let mut pid = 0;
    unsafe {
        GetWindowThreadProcessId(window, Some(&mut pid));
    }
    if pid == param.0 as u32 {
        unsafe {
            let _ = PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
    BOOL(1)
}
pub fn stop() -> Result<()> {
    for (pid, path) in processes()? {
        if !is_managed_exe_path(&path) {
            continue;
        }
        unsafe {
            EnumWindows(Some(close_window), LPARAM(pid as isize))?;
        }
        let mut after = HWND::default();
        loop {
            let next = unsafe {
                FindWindowExW(
                    Some(HWND_MESSAGE),
                    Some(after),
                    PCWSTR::null(),
                    PCWSTR::null(),
                )
            };
            let Ok(next) = next else { break };
            if next.is_invalid() {
                break;
            }
            unsafe {
                let _ = close_window(next, LPARAM(pid as isize));
            }
            after = next;
        }
        let deadline = Instant::now() + Duration::from_secs(4);
        while processes()?.iter().any(|(id, _)| *id == pid) {
            if Instant::now() >= deadline {
                // A restart-protection dialog can block the upstream main thread.
                // Revalidate the exact process HANDLE before ending only our copy.
                stop_unresponsive_owned(pid, &path)?;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}
fn stop_unresponsive_owned(pid: u32, expected: &std::path::Path) -> Result<()> {
    let handle = unsafe {
        OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
            false,
            pid,
        )
    };
    let handle = match handle {
        Ok(handle) => handle,
        Err(error) => {
            if !processes()?.iter().any(|(id, _)| *id == pid) {
                return Ok(());
            }
            return Err(error.into());
        }
    };
    let result = (|| {
        // PID reuse must never allow us to end a different program.
        let mut buffer = vec![0u16; 32768];
        let mut size = buffer.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut size,
            )?;
        }
        let actual = String::from_utf16_lossy(&buffer[..size as usize]);
        if !actual.eq_ignore_ascii_case(&expected.to_string_lossy()) {
            bail!("任务栏进程来源已变化，未结束该进程");
        }
        unsafe { TerminateProcess(handle, 0) }.context("无法结束无响应的自有任务栏组件")?;
        if unsafe { WaitForSingleObject(handle, 4000) } != WAIT_OBJECT_0 {
            bail!("等待自有任务栏组件退出超时");
        }
        Ok(())
    })();
    unsafe {
        let _ = CloseHandle(handle);
    }
    result
}
fn file_sha256(path: &std::path::Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(format!("{:x}", Sha256::digest(bytes)))
}
fn tap_healthy(expected_tap_hash: &str) -> bool {
    let Ok(Some(loaded)) =
        crate::component_runtime::loaded_module_path("explorer.exe", "ExplorerTAP.dll")
    else {
        return false;
    };
    file_sha256(&loaded).as_deref() == Some(expected_tap_hash)
}
pub(crate) fn clear_temp_tap_cache() {
    let _ = fs::remove_dir_all(std::env::temp_dir().join("TranslucentTB"));
}
fn migrate_startup_if_needed() -> Result<()> {
    let expected = format!("\"{}\"", exe()?.display());
    if let Some(val) = WindowsRegistry.read(&startup_slot())?
        && let Some(cmd) = registry::as_string(&val)
        && cmd != expected
        && startup_exe_from_command(&cmd).is_some_and(|p| is_managed_exe_path(&p))
    {
        let mut entries = plan()?;
        if let Some(existing) = read_config()? {
            entries[0].value = Some(existing);
        }
        shell_engine::commit("details:taskbar-upgrade", entries, || Ok(()))?;
    }
    Ok(())
}
fn try_fetch_newer_upstream() -> Result<bool> {
    let current_ver = root()?
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(VERSION)
        .to_owned();
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(12))
        .user_agent("WinGlow-Taskbar-Heal")
        .build()?;
    let mut rel_bytes = Vec::new();
    client
        .get("https://api.github.com/repos/TranslucentTB/TranslucentTB/releases/latest")
        .send()?
        .error_for_status()?
        .take(512_000)
        .read_to_end(&mut rel_bytes)?;
    let rel: serde_json::Value = serde_json::from_slice(&rel_bytes)?;
    let Some(tag) = rel["tag_name"].as_str() else {
        return Ok(false);
    };
    if !is_safe_version_tag(tag) || !is_newer_ttb_tag(tag, &current_ver) {
        return Ok(false);
    }
    let Some(asset) = rel["assets"].as_array().and_then(|arr| {
        arr.iter()
            .find(|a| a["name"] == "TranslucentTB-portable-x64.zip")
    }) else {
        return Ok(false);
    };
    let Some(url) = asset["browser_download_url"].as_str() else {
        return Ok(false);
    };
    let Some(expected_hash) = asset["digest"]
        .as_str()
        .and_then(|d| d.strip_prefix("sha256:"))
    else {
        return Ok(false);
    };
    let mut bytes = Vec::new();
    client
        .get(url)
        .send()?
        .error_for_status()?
        .take(6_000_001)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 6_000_000 || format!("{:x}", Sha256::digest(&bytes)) != expected_hash {
        return Ok(false);
    }
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    let dest = managed_root()?.join(tag);
    let mut extracted = Vec::new();
    for name in FILES {
        let mut entry = archive.by_name(name)?;
        if entry.size() > 3_000_000 {
            return Ok(false);
        }
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        extracted.push((dest.join(name), data));
    }
    let _ = stop();
    for (path, data) in extracted {
        fs::create_dir_all(path.parent().unwrap())?;
        let tmp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        transaction::persist_new(&tmp, &data)?;
        crate::worker::replace_file(&tmp, &path)?;
    }
    migrate_legacy_config(&dest)?;
    let marker = managed_root()?.join("active-override.json");
    let marker_tmp = marker.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    transaction::persist_new(
        &marker_tmp,
        serde_json::to_string(&serde_json::json!({"version": tag}))?.as_bytes(),
    )?;
    crate::worker::replace_file(&marker_tmp, &marker)?;
    migrate_startup_if_needed()?;
    Ok(true)
}
pub fn sync() -> Result<()> {
    sync_inner(true)
}
pub(crate) fn sync_after_shell_restart() -> Result<()> {
    sync_inner(false)
}
fn sync_inner(allow_repair: bool) -> Result<()> {
    if !enabled()? {
        return stop();
    }
    resume_runtime_with_repair(allow_repair)
}
fn resume_runtime_with_repair(allow_repair: bool) -> Result<()> {
    crate::desktop_access::ensure_compatible()?;
    prepare()?;
    if allow_repair {
        migrate_startup_if_needed()?;
    }
    let current_exe = exe()?;
    let expected_tap_hash = file_sha256(&root()?.join("ExplorerTAP.dll")).unwrap_or_default();
    let stale_running = processes()?.into_iter().any(|(_, p)| {
        is_managed_exe_path(&p)
            && !p
                .to_string_lossy()
                .eq_ignore_ascii_case(&current_exe.to_string_lossy())
    });
    if stale_running {
        stop()?;
    }
    // Check if an older ExplorerTAP.dll (e.g. 2026.2) is still pinned in explorer.exe.
    if allow_repair
        && let Ok(Some(loaded_tap)) =
            crate::component_runtime::loaded_module_path("explorer.exe", "ExplorerTAP.dll")
        && file_sha256(&loaded_tap).as_deref() != Some(expected_tap_hash.as_str())
    {
        stop()?;
        crate::explorer::restart_for_taskbar_repair()?;
        return Ok(());
    }
    if !processes()?.iter().any(|(_, p)| {
        p.to_string_lossy()
            .eq_ignore_ascii_case(&current_exe.to_string_lossy())
    }) {
        let mut child = Command::new(&current_exe)
            .current_dir(root()?)
            .creation_flags(0x08000000)
            .spawn()
            .context("无法启动透明任务栏。")?;
        let deadline = Instant::now() + Duration::from_millis(2200);
        let mut healthy = false;
        while Instant::now() < deadline {
            if let Some(status) = child.try_wait()? {
                if allow_repair {
                    break;
                }
                bail!("透明任务栏启动失败（{status}）。");
            }
            if tap_healthy(&expected_tap_hash) {
                healthy = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        if !healthy && allow_repair {
            // Attempt automatic silent self-healing: clean TAP cache + Explorer refresh,
            // and if still unhealthy, fall back to verifying an upstream update.
            stop()?;
            if let Ok(true) = try_fetch_newer_upstream() {
                return resume_runtime_with_repair(true);
            }
            crate::explorer::restart_for_taskbar_repair()?;
            return Ok(());
        }
    } else if allow_repair && !tap_healthy(&expected_tap_hash) {
        // Process stayed open but TAP failed to attach or mismatched; self-heal transparently.
        stop()?;
        let _ = try_fetch_newer_upstream();
        crate::explorer::restart_for_taskbar_repair()?;
    }
    Ok(())
}
pub fn pause_owned() -> Result<()> {
    // A closing runtime may save its cached config. Retain the intended exact bytes.
    let config = read_config()?;
    stop()?;
    if read_config()? != config {
        write_config(config.as_ref())?;
    }
    Ok(())
}
pub fn reload_owned() -> Result<()> {
    pause_owned()?;
    sync()
}
pub fn set(enable: bool) -> Result<ActionResult> {
    shell_engine::ensure_ready()?;
    if enable {
        prepare()?;
    }
    let mut entries = if enable {
        plan()?
    } else {
        shell_engine::baseline(&[
            startup_slot(),
            registry::slot(Scope::TaskbarConfig, "settings.json"),
        ])?
    };
    if !enable {
        for entry in entries.iter_mut().filter(|e| e.slot == startup_slot()) {
            if entry
                .value
                .as_ref()
                .and_then(registry::as_string)
                .and_then(|s| startup_exe_from_command(&s))
                .is_some_and(|p| is_managed_exe_path(&p))
            {
                entry.value = None;
            }
        }
    }
    let outcome = shell_engine::commit("details:taskbar", entries, reload_owned);
    if outcome.is_err() {
        let _ = sync_after_shell_restart();
    }
    outcome
}
#[cfg(test)]
fn remove_own_startup(entries: &mut [Entry], expected: &str) {
    for entry in entries.iter_mut().filter(|e| e.slot == startup_slot()) {
        if entry
            .value
            .as_ref()
            .and_then(registry::as_string)
            .is_some_and(|s| s == expected)
        {
            entry.value = None;
        }
    }
}
pub fn running() -> Result<bool> {
    let own = exe()?;
    Ok(processes()?.iter().any(|(_, p)| {
        p.to_string_lossy()
            .eq_ignore_ascii_case(&own.to_string_lossy())
    }))
}

#[cfg(test)]
pub fn warning_dialog_visible() -> Result<bool> {
    use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, IsWindowVisible};
    unsafe extern "system" fn inspect(window: HWND, param: LPARAM) -> BOOL {
        let state = unsafe { &mut *(param.0 as *mut (Vec<u32>, bool)) };
        let mut pid = 0;
        let mut class = [0u16; 128];
        unsafe {
            GetWindowThreadProcessId(window, Some(&mut pid));
            if state.0.contains(&pid) && IsWindowVisible(window).as_bool() {
                let size = GetClassNameW(window, &mut class) as usize;
                state.1 |= String::from_utf16_lossy(&class[..size]) == "#32770";
            }
        }
        BOOL(1)
    }
    let own = exe()?;
    let ids = processes()?
        .into_iter()
        .filter(|(_, path)| {
            path.to_string_lossy()
                .eq_ignore_ascii_case(&own.to_string_lossy())
        })
        .map(|(pid, _)| pid)
        .collect();
    let mut state = (ids, false);
    unsafe {
        EnumWindows(
            Some(inspect),
            LPARAM(&mut state as *mut (Vec<u32>, bool) as isize),
        )?;
    }
    Ok(state.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn configuration_validation_is_read_only_and_does_not_skip_later_entries() {
        let before = read_config().unwrap();
        let entry = Entry {
            slot: registry::slot(Scope::TaskbarConfig, "settings.json"),
            value: Some(StoredValue {
                kind: 3,
                bytes: b"original exact bytes".to_vec(),
            }),
        };
        registry::validate_entries(std::slice::from_ref(&entry)).unwrap();
        assert_eq!(read_config().unwrap(), before);
        assert!(registry::validate_entries(&[entry.clone(), entry.clone()]).is_err());
        let wrong = Entry {
            slot: registry::slot(Scope::Startup, "unmanaged startup"),
            value: None,
        };
        assert!(registry::validate_entries(&[entry, wrong]).is_err());
        assert_eq!(read_config().unwrap(), before);
    }
    #[test]
    fn turning_off_does_not_reenable_an_owned_startup_baseline() {
        let mut entries = vec![Entry {
            slot: startup_slot(),
            value: Some(registry::string("owned command")),
        }];
        remove_own_startup(&mut entries, "owned command");
        assert_eq!(entries[0].value, None);
        entries[0].value = Some(registry::string("previous unrelated command"));
        remove_own_startup(&mut entries, "owned command");
        assert_eq!(
            registry::as_string(entries[0].value.as_ref().unwrap()).as_deref(),
            Some("previous unrelated command")
        );
    }
    #[test]
    fn upstream_version_comparison_handles_numeric_parts() {
        assert!(is_newer_ttb_tag("2026.4", "2026.2"));
        assert!(is_newer_ttb_tag("v2026.10", "2026.4"));
        assert!(!is_newer_ttb_tag("2026.4", "2026.4"));
        assert!(!is_newer_ttb_tag("../bad", "2026.4"));
        assert_eq!(
            startup_exe_from_command(r#""C:\Data\TranslucentTB\2026.2\TranslucentTB.exe""#),
            Some(PathBuf::from(
                r"C:\Data\TranslucentTB\2026.2\TranslucentTB.exe"
            ))
        );
    }
    #[test]
    fn pinned_archive_and_configuration_are_complete() {
        assert_eq!(format!("{:x}", Sha256::digest(ARCHIVE)), HASH);
        let mut zip = zip::ZipArchive::new(Cursor::new(ARCHIVE)).unwrap();
        assert_eq!(zip.len(), FILES.len());
        for name in FILES {
            assert!(zip.by_name(name).is_ok());
        }
        let parsed: serde_json::Value = serde_json::from_slice(&config()).unwrap();
        assert_eq!(parsed["desktop_appearance"]["accent"], "blur");
        assert_eq!(parsed["desktop_appearance"]["show_line"], true);
        for state in [
            "visible_window_appearance",
            "maximized_window_appearance",
            "start_opened_appearance",
            "search_opened_appearance",
            "task_view_opened_appearance",
        ] {
            assert_eq!(parsed[state]["enabled"], true, "{state}");
            let mut look = parsed[state].clone();
            look.as_object_mut().unwrap().remove("enabled");
            assert_eq!(look, parsed["desktop_appearance"], "{state}");
        }
        assert_eq!(parsed["disable_saving"], true);
    }
}
