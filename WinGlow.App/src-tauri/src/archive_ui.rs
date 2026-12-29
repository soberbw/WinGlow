use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::{
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::{
                DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
                DwmSetWindowAttribute,
            },
            Gdi::{
                BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateCompatibleBitmap,
                CreateCompatibleDC, CreateFontIndirectW, CreatePen, CreateSolidBrush,
                DEFAULT_CHARSET, DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX,
                DT_PATH_ELLIPSIS, DT_SINGLELINE, DT_VCENTER, DeleteDC, DeleteObject, DrawTextW,
                EndPaint, FF_SWISS, FillRect, GetMonitorInfoW, GetStockObject, HBRUSH, HPEN,
                InvalidateRect, LOGFONTW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
                OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, RoundRect, SelectObject, SetBkMode,
                SetTextColor, TRANSPARENT,
            },
        },
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow,
                SetProcessDpiAwarenessContext,
            },
            Input::KeyboardAndMouse::VK_ESCAPE,
            Shell::{SHCNE_CREATE, SHCNE_MKDIR, SHCNE_UPDATEDIR, SHCNF_PATHW, SHChangeNotify},
            WindowsAndMessaging::{
                CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow,
                DispatchMessageW, GetClientRect, GetCursorPos, GetMessageW, HICON, IDC_ARROW,
                IDC_HAND, KillTimer, LoadCursorW, MB_ICONERROR, MB_OK, MSG, MessageBoxW,
                PostQuitMessage, RegisterClassW, SW_SHOW, SetCursor, SetTimer, ShowWindow,
                TranslateMessage, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN,
                WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT, WM_SETCURSOR, WM_TIMER, WNDCLASSW,
                WS_CAPTION, WS_CLIPCHILDREN, WS_EX_APPWINDOW, WS_EX_DLGMODALFRAME, WS_MINIMIZEBOX,
                WS_POPUPWINDOW,
            },
        },
    },
    core::{PCWSTR, w},
};
use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const TIMER_POLL_ID: usize = 1;

#[derive(Debug, Deserialize)]
struct ArchiveTask {
    mode: String,
    #[serde(default)]
    format: String,
    targets: Vec<PathBuf>,
}

#[derive(Clone, Default)]
struct ProgressSnapshot {
    title: String,
    subtitle: String,
    status_line: String,
    done_files: u64,
    total_files: u64,
    done_bytes: u64,
    total_bytes: u64,
    indeterminate: bool,
    cancelling: bool,
    finished: bool,
    cancelled: bool,
    error: Option<String>,
}

struct SharedState {
    progress: Mutex<ProgressSnapshot>,
    cancel_flag: AtomicBool,
    active_child: Mutex<Option<Child>>,
}

struct WindowData {
    shared: Arc<SharedState>,
    dark: bool,
    hover_cancel: bool,
    pressed_cancel: bool,
    cancel_rect: RECT,
    anim_tick: u32,
}

/// Runs the native archive progress dialog when invoked with `--archive-task <json>`.
/// Returns `Some(exit_code)` if CLI mode handled the process, or `None` for normal GUI startup.
pub fn try_run_cli_from_env() -> Option<i32> {
    let mut args = std::env::args_os();
    let _exe = args.next();
    while let Some(arg) = args.next() {
        if arg == "--archive-task" {
            let Some(task_path) = args.next() else {
                return Some(2);
            };
            let code = match execute_task_file(Path::new(&task_path)) {
                Ok(()) => 0,
                Err(err) => {
                    show_error_box("WinGlow 归档处理失败", &format!("{err:#}"));
                    1
                }
            };
            return Some(code);
        }
    }
    None
}

fn execute_task_file(task_path: &Path) -> Result<()> {
    let raw = fs::read_to_string(task_path).with_context(|| "无法读取归档任务配置")?;
    let _ = fs::remove_file(task_path);
    let task: ArchiveTask = serde_json::from_str(&raw).with_context(|| "归档任务格式无效")?;
    let targets: Vec<PathBuf> = task.targets.into_iter().filter(|p| p.exists()).collect();
    if targets.is_empty() {
        bail!("找不到待处理的文件或文件夹。");
    }

    let is_extract = task.mode.eq_ignore_ascii_case("extract");
    let fmt = normalize_format(&task.format);

    let title = if is_extract {
        "正在解压文件".to_owned()
    } else {
        format!("正在压缩为 {}", fmt.to_ascii_uppercase())
    };
    let subtitle = if is_extract {
        let name = targets[0]
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("源文件：{name}")
    } else {
        let out_preview = plan_compress_output(&targets, &fmt)?;
        let out_name = out_preview
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        format!("目标文件：{out_name}")
    };

    let shared = Arc::new(SharedState {
        progress: Mutex::new(ProgressSnapshot {
            title,
            subtitle,
            status_line: "正在准备文件清单…".to_owned(),
            indeterminate: true,
            ..Default::default()
        }),
        cancel_flag: AtomicBool::new(false),
        active_child: Mutex::new(None),
    });

    let worker_shared = Arc::clone(&shared);
    std::thread::spawn(move || {
        let res = if is_extract {
            run_extract(&targets[0], &worker_shared)
        } else {
            run_compress(&targets, &fmt, &worker_shared)
        };
        let mut p = worker_shared.progress.lock().unwrap();
        match res {
            Ok(()) => {
                p.indeterminate = false;
                if p.total_bytes > 0 {
                    p.done_bytes = p.total_bytes;
                }
                if p.total_files > 0 {
                    p.done_files = p.total_files;
                }
                p.finished = true;
            }
            Err(err) => {
                if worker_shared.cancel_flag.load(Ordering::Acquire) {
                    p.cancelled = true;
                } else {
                    p.error = Some(format!("{err:#}"));
                }
                p.finished = true;
            }
        }
    });

    run_progress_window(&shared)?;

    let final_state = shared.progress.lock().unwrap().clone();
    if let Some(err) = final_state.error
        && !final_state.cancelled
    {
        show_error_box(
            if is_extract {
                "WinGlow 解压失败"
            } else {
                "WinGlow 压缩失败"
            },
            &err,
        );
    }
    Ok(())
}

fn normalize_format(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "7z" => "7z".to_owned(),
        "tar" => "tar".to_owned(),
        _ => "zip".to_owned(),
    }
}

fn unique_candidate(parent: &Path, stem: &str, ext: Option<&str>) -> PathBuf {
    let format_name = |idx: Option<u32>| -> String {
        match (idx, ext) {
            (None, Some(e)) => format!("{stem}.{e}"),
            (Some(n), Some(e)) => format!("{stem} ({n}).{e}"),
            (None, None) => stem.to_owned(),
            (Some(n), None) => format!("{stem} ({n})"),
        }
    };
    let mut candidate = parent.join(format_name(None));
    let mut n = 2u32;
    while candidate.exists() {
        candidate = parent.join(format_name(Some(n)));
        n += 1;
    }
    candidate
}

fn plan_compress_output(targets: &[PathBuf], ext: &str) -> Result<PathBuf> {
    let first = targets.first().context("无有效目标")?;
    let parent = first.parent().unwrap_or_else(|| Path::new("."));
    let stem = if targets.len() == 1 {
        if first.is_dir() {
            first
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "archive".into())
        } else {
            first
                .file_stem()
                .or_else(|| first.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "archive".into())
        }
    } else {
        parent
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "archive".into())
    };
    Ok(unique_candidate(parent, &stem, Some(ext)))
}

fn plan_extract_output(src: &Path) -> PathBuf {
    let parent = src.parent().unwrap_or_else(|| Path::new("."));
    let name = src
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "extracted".into());
    let lower = name.to_ascii_lowercase();
    let stem = [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst"]
        .iter()
        .find_map(|sfx| {
            if lower.ends_with(sfx) {
                Some(name[..name.len() - sfx.len()].to_owned())
            } else {
                None
            }
        })
        .unwrap_or_else(|| {
            src.file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "extracted".into())
        });
    let stem = if stem.is_empty() {
        "extracted".into()
    } else {
        stem
    };
    unique_candidate(parent, &stem, None)
}

struct WalkItem {
    disk_path: Option<PathBuf>,
    archive_rel: String,
    size: u64,
    is_dir: bool,
}

fn collect_walk_items(
    targets: &[PathBuf],
    shared: &SharedState,
) -> Result<(Vec<WalkItem>, u64, u64)> {
    let mut items = Vec::new();
    let mut total_files = 0u64;
    let mut total_bytes = 0u64;

    fn visit(
        path: &Path,
        rel: String,
        items: &mut Vec<WalkItem>,
        total_files: &mut u64,
        total_bytes: &mut u64,
        shared: &SharedState,
    ) -> Result<()> {
        if shared.cancel_flag.load(Ordering::Acquire) {
            bail!("操作已取消");
        }
        let meta =
            fs::symlink_metadata(path).with_context(|| format!("无法访问 {}", path.display()))?;
        if meta.is_dir() {
            items.push(WalkItem {
                disk_path: None,
                archive_rel: if rel.ends_with('/') {
                    rel.clone()
                } else {
                    format!("{rel}/")
                },
                size: 0,
                is_dir: true,
            });
            for entry in
                fs::read_dir(path).with_context(|| format!("无法读取目录 {}", path.display()))?
            {
                let entry = entry?;
                let child_name = entry.file_name().to_string_lossy().into_owned();
                let child_rel = format!("{rel}/{child_name}");
                visit(
                    &entry.path(),
                    child_rel,
                    items,
                    total_files,
                    total_bytes,
                    shared,
                )?;
            }
        } else if meta.is_file() {
            let sz = meta.len();
            *total_files += 1;
            *total_bytes += sz;
            items.push(WalkItem {
                disk_path: Some(path.to_path_buf()),
                archive_rel: rel,
                size: sz,
                is_dir: false,
            });
        }
        Ok(())
    }

    for target in targets {
        let leaf = target
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "item".into());
        visit(
            target,
            leaf,
            &mut items,
            &mut total_files,
            &mut total_bytes,
            shared,
        )?;
    }

    Ok((items, total_files, total_bytes))
}

fn should_store_uncompressed(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "jpg"
            | "jpeg"
            | "png"
            | "webp"
            | "heic"
            | "avif"
            | "mp4"
            | "mov"
            | "mkv"
            | "webm"
            | "mp3"
            | "aac"
            | "m4a"
            | "flac"
            | "ogg"
            | "opus"
            | "zip"
            | "7z"
            | "rar"
            | "gz"
            | "xz"
            | "zst"
            | "pdf"
            | "docx"
            | "xlsx"
            | "pptx"
    )
}

fn run_compress(targets: &[PathBuf], fmt: &str, shared: &SharedState) -> Result<()> {
    let final_out = plan_compress_output(targets, fmt)?;
    let parent = final_out
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    let tmp_name = format!(".winglow-tmp-{}.{}.tmp", uuid::Uuid::new_v4(), fmt);
    let tmp_out = parent.join(tmp_name);

    let result = if fmt == "zip" {
        compress_zip_native(targets, &tmp_out, shared)
    } else {
        compress_tar_process(targets, &parent, &tmp_out, shared)
    };

    match result {
        Ok(()) => {
            if shared.cancel_flag.load(Ordering::Acquire) {
                let _ = fs::remove_file(&tmp_out);
                bail!("已取消");
            }
            let target_out = if final_out.exists() {
                plan_compress_output(targets, fmt)?
            } else {
                final_out
            };
            fs::rename(&tmp_out, &target_out)
                .with_context(|| format!("无法保存到 {}", target_out.display()))?;
            notify_shell_created(&target_out, &parent, false);
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_file(&tmp_out);
            Err(err)
        }
    }
}

fn compress_zip_native(targets: &[PathBuf], tmp_out: &Path, shared: &SharedState) -> Result<()> {
    let (items, total_files, total_bytes) = collect_walk_items(targets, shared)?;
    {
        let mut p = shared.progress.lock().unwrap();
        p.total_files = total_files;
        p.total_bytes = total_bytes;
        p.indeterminate = total_bytes == 0 && total_files == 0;
        p.status_line = format!("共 {total_files} 个文件，准备写入…");
    }

    let file = File::create(tmp_out).with_context(|| format!("无法创建 {}", tmp_out.display()))?;
    let mut writer = ZipWriter::new(file);
    let mut done_files = 0u64;
    let mut done_bytes = 0u64;
    let mut buf = vec![0u8; 256 * 1024];

    for item in items {
        if shared.cancel_flag.load(Ordering::Acquire) {
            bail!("已取消");
        }
        if item.is_dir {
            writer.add_directory(item.archive_rel, SimpleFileOptions::default())?;
            continue;
        }
        let Some(disk_path) = item.disk_path else {
            continue;
        };
        let leaf = disk_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        done_files += 1;
        {
            let mut p = shared.progress.lock().unwrap();
            p.done_files = done_files;
            p.status_line = format!("{leaf} ({done_files} / {total_files})");
        }

        let method = if should_store_uncompressed(&disk_path) {
            CompressionMethod::Stored
        } else {
            CompressionMethod::Deflated
        };
        let opts = SimpleFileOptions::default()
            .compression_method(method)
            .large_file(item.size >= 0xFFFF_FF00);
        writer.start_file(item.archive_rel, opts)?;

        let mut src =
            File::open(&disk_path).with_context(|| format!("无法读取 {}", disk_path.display()))?;
        let mut last_ui = Instant::now();
        loop {
            if shared.cancel_flag.load(Ordering::Acquire) {
                bail!("已取消");
            }
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            writer.write_all(&buf[..n])?;
            done_bytes += n as u64;
            if last_ui.elapsed() >= Duration::from_millis(45) {
                shared.progress.lock().unwrap().done_bytes = done_bytes;
                last_ui = Instant::now();
            }
        }
        shared.progress.lock().unwrap().done_bytes = done_bytes;
    }

    writer.finish()?.sync_all()?;
    Ok(())
}

fn tar_exe_path() -> PathBuf {
    let sys = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    sys.join("System32").join("tar.exe")
}

fn compress_tar_process(
    targets: &[PathBuf],
    parent: &Path,
    tmp_out: &Path,
    shared: &SharedState,
) -> Result<()> {
    let (_items, total_files, total_bytes) = collect_walk_items(targets, shared)?;
    {
        let mut p = shared.progress.lock().unwrap();
        p.total_files = total_files;
        p.total_bytes = total_bytes;
        p.indeterminate = total_files == 0;
        p.status_line = format!("共 {total_files} 个文件，正在归档…");
    }

    let mut cmd = Command::new(tar_exe_path());
    cmd.creation_flags(CREATE_NO_WINDOW)
        .arg("-v")
        .arg("-a")
        .arg("-cf")
        .arg(tmp_out);

    let all_same_parent = targets.iter().all(|t| t.parent() == Some(parent));
    if all_same_parent {
        cmd.arg("-C").arg(parent).arg("--");
        for t in targets {
            if let Some(leaf) = t.file_name() {
                cmd.arg(leaf);
            }
        }
    } else {
        for t in targets {
            if let (Some(p), Some(leaf)) = (t.parent(), t.file_name()) {
                cmd.arg("-C").arg(p).arg(leaf);
            }
        }
    }
    cmd.stdout(Stdio::null()).stderr(Stdio::piped());

    run_tar_streaming(cmd, total_files, shared, false)
}

fn run_extract(src: &Path, shared: &SharedState) -> Result<()> {
    let final_dest = plan_extract_output(src);
    let parent = final_dest
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();

    // Quick pre-list for accurate determinate progress bar.
    let total_files = count_archive_entries(src).unwrap_or(0);
    {
        let mut p = shared.progress.lock().unwrap();
        p.total_files = total_files;
        p.indeterminate = total_files == 0;
        p.status_line = if total_files > 0 {
            format!("共 {total_files} 项，正在解压…")
        } else {
            "正在解压文件…".to_owned()
        };
    }

    let staging = parent.join(format!(".winglow-extract-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&staging)
        .with_context(|| format!("无法创建目标目录 {}", staging.display()))?;

    let mut cmd = Command::new(tar_exe_path());
    cmd.creation_flags(CREATE_NO_WINDOW)
        .arg("-v")
        .arg("-xf")
        .arg(src)
        .arg("-C")
        .arg(&staging)
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    match run_tar_streaming(cmd, total_files, shared, true) {
        Ok(()) => {
            if shared.cancel_flag.load(Ordering::Acquire) {
                let _ = fs::remove_dir_all(&staging);
                bail!("已取消");
            }
            let dest = if final_dest.exists() {
                plan_extract_output(src)
            } else {
                final_dest
            };
            fs::rename(&staging, &dest)
                .with_context(|| format!("无法移动到 {}", dest.display()))?;
            notify_shell_created(&dest, &parent, true);
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_dir_all(&staging);
            Err(err)
        }
    }
}

fn count_archive_entries(src: &Path) -> Option<u64> {
    let out = Command::new(tar_exe_path())
        .creation_flags(CREATE_NO_WINDOW)
        .arg("-tf")
        .arg(src)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let count = out
        .stdout
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty() && !line.ends_with(b"/") && !line.ends_with(b"/\r"))
        .count() as u64;
    Some(count)
}

fn run_tar_streaming(
    mut cmd: Command,
    total_files: u64,
    shared: &SharedState,
    extracting: bool,
) -> Result<()> {
    let mut child = cmd.spawn().with_context(|| "无法启动系统 tar.exe")?;
    let stderr = child.stderr.take();
    {
        *shared.active_child.lock().unwrap() = Some(child);
    }

    let mut done_files = 0u64;
    if let Some(stream) = stderr {
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            if shared.cancel_flag.load(Ordering::Acquire) {
                break;
            }
            let Ok(line) = line else { break };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            // bsdtar prints `a <path>` or `x <path>` per entry on stderr.
            let name = trimmed
                .strip_prefix("a ")
                .or_else(|| trimmed.strip_prefix("x "))
                .unwrap_or(trimmed);
            if !name.ends_with('/') && !name.ends_with('\\') {
                done_files += 1;
            }
            let leaf = Path::new(name)
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| name.to_owned());
            let mut p = shared.progress.lock().unwrap();
            p.done_files = done_files.min(total_files.max(done_files));
            p.status_line = if total_files > 0 {
                format!("{leaf} ({} / {total_files})", p.done_files)
            } else if extracting {
                format!("正在解压：{leaf}")
            } else {
                format!("正在添加：{leaf}")
            };
        }
    }

    let status = {
        let mut guard = shared.active_child.lock().unwrap();
        match guard.take() {
            Some(mut c) => c.wait()?,
            None => bail!("操作已取消"),
        }
    };
    if shared.cancel_flag.load(Ordering::Acquire) {
        bail!("操作已取消");
    }
    if !status.success() {
        bail!("系统归档命令返回错误（退出码 {:?}）。", status.code());
    }
    Ok(())
}

fn notify_shell_created(target: &Path, parent: &Path, is_dir: bool) {
    let w_target: Vec<u16> = target
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain([0])
        .collect();
    let w_parent: Vec<u16> = parent
        .as_os_str()
        .to_string_lossy()
        .encode_utf16()
        .chain([0])
        .collect();
    unsafe {
        SHChangeNotify(
            if is_dir { SHCNE_MKDIR } else { SHCNE_CREATE },
            SHCNF_PATHW,
            Some(w_target.as_ptr().cast()),
            None,
        );
        SHChangeNotify(
            SHCNE_UPDATEDIR,
            SHCNF_PATHW,
            Some(w_parent.as_ptr().cast()),
            None,
        );
    }
}

fn show_error_box(title: &str, msg: &str) {
    let wt: Vec<u16> = title.encode_utf16().chain([0]).collect();
    let wm: Vec<u16> = msg.encode_utf16().chain([0]).collect();
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(wm.as_ptr()),
            PCWSTR(wt.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn system_dark_mode() -> bool {
    winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize")
        .ok()
        .and_then(|k| k.get_value::<u32, _>("AppsUseLightTheme").ok())
        .is_some_and(|v| v == 0)
}

fn format_bytes_zh(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn run_progress_window(shared: &Arc<SharedState>) -> Result<()> {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let class_name = w!("WinGlowArchiveProgressWnd");
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            lpszClassName: class_name,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            hIcon: HICON::default(),
            ..Default::default()
        };
        RegisterClassW(&wc);

        let dark = system_dark_mode();
        let data = Box::new(WindowData {
            shared: Arc::clone(shared),
            dark,
            hover_cancel: false,
            pressed_cancel: false,
            cancel_rect: RECT::default(),
            anim_tick: 0,
        });
        let data_ptr = Box::into_raw(data);

        let style = WS_POPUPWINDOW | WS_CAPTION | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW | WS_EX_DLGMODALFRAME,
            class_name,
            w!("WinGlow"),
            style,
            100,
            100,
            460,
            210,
            None,
            None,
            None,
            Some(data_ptr.cast()),
        )?;

        let dark_val: u32 = u32::from(dark);
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            (&dark_val as *const u32).cast(),
            size_of::<u32>() as u32,
        );
        let corner_round: u32 = 2; // DWMWCP_ROUND
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corner_round as *const u32).cast(),
            size_of::<u32>() as u32,
        );

        let dpi = GetDpiForWindow(hwnd).max(96) as i32;
        let scale = |v: i32| -> i32 { (v * dpi + 48) / 96 };
        let win_w = scale(456);
        let win_h = scale(206);

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let mon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let (x, y) = if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let work = mi.rcWork;
            (
                work.left + ((work.right - work.left) - win_w) / 2,
                work.top + ((work.bottom - work.top) - win_h) / 2,
            )
        } else {
            (320, 240)
        };

        let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
            hwnd,
            None,
            x,
            y,
            win_w,
            win_h,
            windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
        );
        let _ = ShowWindow(hwnd, SW_SHOW);
        SetTimer(Some(hwnd), TIMER_POLL_ID, 45, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).into() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

unsafe fn window_data<'a>(hwnd: HWND) -> Option<&'a mut WindowData> {
    let ptr = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetWindowLongPtrW(
            hwnd,
            windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
        )
    } as *mut WindowData;
    if ptr.is_null() {
        None
    } else {
        Some(unsafe { &mut *ptr })
    }
}

fn trigger_cancel(wd: &WindowData) {
    wd.shared.cancel_flag.store(true, Ordering::Release);
    wd.shared.progress.lock().unwrap().cancelling = true;
    if let Ok(mut guard) = wd.shared.active_child.lock()
        && let Some(ref mut child) = *guard
    {
        let _ = child.kill();
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        windows::Win32::UI::WindowsAndMessaging::WM_CREATE => {
            let cs = unsafe {
                &*(lparam.0 as *const windows::Win32::UI::WindowsAndMessaging::CREATESTRUCTW)
            };
            unsafe {
                windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                    hwnd,
                    windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                    cs.lpCreateParams as isize,
                );
            }
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_TIMER => {
            if let Some(wd) = unsafe { window_data(hwnd) } {
                wd.anim_tick = wd.anim_tick.wrapping_add(1);
                let finished = wd.shared.progress.lock().unwrap().finished;
                if finished {
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_POLL_ID);
                        let _ = DestroyWindow(hwnd);
                    }
                    return LRESULT(0);
                }
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            if let Some(wd) = unsafe { window_data(hwnd) } {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let inside = pt_in_rect(wd.cancel_rect, x, y);
                if inside != wd.hover_cancel {
                    wd.hover_cancel = inside;
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_SETCURSOR => {
            if let Some(wd) = unsafe { window_data(hwnd) }
                && wd.hover_cancel
            {
                unsafe {
                    if let Ok(cur) = LoadCursorW(None, IDC_HAND) {
                        SetCursor(Some(cur));
                        return LRESULT(1);
                    }
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_LBUTTONDOWN => {
            if let Some(wd) = unsafe { window_data(hwnd) } {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                if pt_in_rect(wd.cancel_rect, x, y) {
                    wd.pressed_cancel = true;
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(wd) = unsafe { window_data(hwnd) } {
                let x = (lparam.0 & 0xFFFF) as i16 as i32;
                let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let was_pressed = wd.pressed_cancel;
                wd.pressed_cancel = false;
                if was_pressed && pt_in_rect(wd.cancel_rect, x, y) {
                    trigger_cancel(wd);
                }
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
            LRESULT(0)
        }
        WM_KEYDOWN => {
            if wparam.0 as u16 == VK_ESCAPE.0 {
                if let Some(wd) = unsafe { window_data(hwnd) } {
                    trigger_cancel(wd);
                }
                return LRESULT(0);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            if let Some(wd) = unsafe { window_data(hwnd) } {
                trigger_cancel(wd);
            }
            LRESULT(0)
        }
        WM_PAINT => {
            unsafe { paint_window(hwnd) };
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe {
                let raw = windows::Win32::UI::WindowsAndMessaging::SetWindowLongPtrW(
                    hwnd,
                    windows::Win32::UI::WindowsAndMessaging::GWLP_USERDATA,
                    0,
                ) as *mut WindowData;
                if !raw.is_null() {
                    drop(Box::from_raw(raw));
                }
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn pt_in_rect(r: RECT, x: i32, y: i32) -> bool {
    x >= r.left && x <= r.right && y >= r.top && y <= r.bottom
}

fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF((r as u32) | ((g as u32) << 8) | ((b as u32) << 16))
}

unsafe fn make_font(px: i32, weight: i32) -> windows::Win32::Graphics::Gdi::HFONT {
    let mut lf = LOGFONTW {
        lfHeight: -px,
        lfWeight: weight,
        lfCharSet: DEFAULT_CHARSET,
        lfOutPrecision: OUT_DEFAULT_PRECIS,
        lfClipPrecision: CLIP_DEFAULT_PRECIS,
        lfQuality: CLEARTYPE_QUALITY,
        lfPitchAndFamily: FF_SWISS.0,
        ..Default::default()
    };
    let name: Vec<u16> = "Microsoft YaHei UI".encode_utf16().collect();
    let len = name.len().min(lf.lfFaceName.len() - 1);
    lf.lfFaceName[..len].copy_from_slice(&name[..len]);
    unsafe { CreateFontIndirectW(&lf) }
}

unsafe fn draw_str(
    hdc: windows::Win32::Graphics::Gdi::HDC,
    text: &str,
    mut rect: RECT,
    color: COLORREF,
    flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
) {
    let mut wide: Vec<u16> = text.encode_utf16().collect();
    unsafe {
        SetTextColor(hdc, color);
        DrawTextW(hdc, &mut wide, &mut rect, flags | DT_NOPREFIX);
    }
}

unsafe fn paint_window(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    let hdc = unsafe { BeginPaint(hwnd, &mut ps) };
    let mut rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut rc);
    }
    let w = (rc.right - rc.left).max(1);
    let h = (rc.bottom - rc.top).max(1);

    let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96) as i32;
    let s = |v: i32| -> i32 { (v * dpi + 48) / 96 };

    let mem_dc = unsafe { CreateCompatibleDC(Some(hdc)) };
    let bmp = unsafe { CreateCompatibleBitmap(hdc, w, h) };
    let old_bmp = unsafe { SelectObject(mem_dc, bmp.into()) };
    unsafe {
        SetBkMode(mem_dc, TRANSPARENT);
    }

    let Some(wd) = (unsafe { window_data(hwnd) }) else {
        unsafe {
            let _ = SelectObject(mem_dc, old_bmp);
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(mem_dc);
            let _ = EndPaint(hwnd, &ps);
        }
        return;
    };

    let dark = wd.dark;
    let bg_col = if dark {
        rgb(32, 32, 32)
    } else {
        rgb(252, 252, 253)
    };
    let track_col = if dark {
        rgb(58, 58, 60)
    } else {
        rgb(229, 231, 235)
    };
    let accent_col = if dark {
        rgb(59, 130, 246)
    } else {
        rgb(37, 99, 235)
    };
    let text_col = if dark {
        rgb(245, 245, 247)
    } else {
        rgb(17, 24, 39)
    };
    let muted_col = if dark {
        rgb(156, 163, 175)
    } else {
        rgb(107, 114, 128)
    };
    let btn_border = if dark {
        rgb(75, 85, 99)
    } else {
        rgb(209, 213, 219)
    };
    let btn_bg = if wd.pressed_cancel {
        if dark {
            rgb(63, 63, 70)
        } else {
            rgb(229, 231, 235)
        }
    } else if wd.hover_cancel {
        if dark {
            rgb(52, 52, 56)
        } else {
            rgb(243, 244, 246)
        }
    } else if dark {
        rgb(43, 43, 46)
    } else {
        rgb(255, 255, 255)
    };

    let bg_brush = unsafe { CreateSolidBrush(bg_col) };
    unsafe {
        FillRect(mem_dc, &rc, bg_brush);
        let _ = DeleteObject(bg_brush.into());
    }

    let snap = wd.shared.progress.lock().unwrap().clone();
    let pad = s(20);

    let f_title = unsafe { make_font(s(15), 600) };
    let f_sub = unsafe { make_font(s(12), 400) };
    let f_btn = unsafe { make_font(s(12), 500) };

    let old_font = unsafe { SelectObject(mem_dc, f_title.into()) };
    unsafe {
        draw_str(
            mem_dc,
            if snap.cancelling {
                "正在取消…"
            } else {
                &snap.title
            },
            RECT {
                left: pad,
                top: s(16),
                right: w - pad,
                bottom: s(40),
            },
            text_col,
            DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
        );

        SelectObject(mem_dc, f_sub.into());
        draw_str(
            mem_dc,
            &snap.subtitle,
            RECT {
                left: pad,
                top: s(42),
                right: w - pad,
                bottom: s(60),
            },
            muted_col,
            DT_LEFT | DT_SINGLELINE | DT_PATH_ELLIPSIS,
        );
        draw_str(
            mem_dc,
            &snap.status_line,
            RECT {
                left: pad,
                top: s(68),
                right: w - pad,
                bottom: s(88),
            },
            text_col,
            DT_LEFT | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
    }

    // Progress track & fill
    let bar_left = pad;
    let bar_right = w - pad;
    let bar_top = s(96);
    let bar_bottom = s(105);
    let bar_w = (bar_right - bar_left).max(10);

    unsafe {
        let null_pen = GetStockObject(windows::Win32::Graphics::Gdi::NULL_PEN);
        let old_pen = SelectObject(mem_dc, null_pen);
        let tr_brush = CreateSolidBrush(track_col);
        let old_br = SelectObject(mem_dc, tr_brush.into());
        let _ = RoundRect(mem_dc, bar_left, bar_top, bar_right, bar_bottom, s(8), s(8));
        SelectObject(mem_dc, old_br);
        let _ = DeleteObject(tr_brush.into());

        let ac_brush = CreateSolidBrush(accent_col);
        let old_br2 = SelectObject(mem_dc, ac_brush.into());
        if snap.indeterminate {
            let seg_w = (bar_w / 3).max(s(40));
            let travel = bar_w + seg_w;
            let pos = ((wd.anim_tick as i32) * s(9)) % travel;
            let x1 = (bar_left + pos - seg_w).clamp(bar_left, bar_right);
            let x2 = (bar_left + pos).clamp(bar_left, bar_right);
            if x2 > x1 + s(4) {
                let _ = RoundRect(mem_dc, x1, bar_top, x2, bar_bottom, s(8), s(8));
            }
        } else {
            let frac = if snap.total_bytes > 0 {
                (snap.done_bytes as f64 / snap.total_bytes as f64).clamp(0.0, 1.0)
            } else if snap.total_files > 0 {
                (snap.done_files as f64 / snap.total_files as f64).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let fill_w = ((bar_w as f64) * frac).round() as i32;
            if fill_w > s(4) {
                let _ = RoundRect(
                    mem_dc,
                    bar_left,
                    bar_top,
                    (bar_left + fill_w).min(bar_right),
                    bar_bottom,
                    s(8),
                    s(8),
                );
            }
        }
        SelectObject(mem_dc, old_br2);
        let _ = DeleteObject(ac_brush.into());
        SelectObject(mem_dc, old_pen);
    }

    // Bottom info + Cancel button
    let btn_w = s(78);
    let btn_h = s(30);
    let btn_rect = RECT {
        left: w - pad - btn_w,
        top: h - s(16) - btn_h,
        right: w - pad,
        bottom: h - s(16),
    };
    wd.cancel_rect = btn_rect;

    let pct_text = if snap.indeterminate {
        "正在准备…".to_owned()
    } else if snap.total_bytes > 0 {
        let pct = ((snap.done_bytes as f64 / snap.total_bytes as f64) * 100.0)
            .clamp(0.0, 100.0)
            .round() as u32;
        format!(
            "{pct}% · {} / {}",
            format_bytes_zh(snap.done_bytes),
            format_bytes_zh(snap.total_bytes)
        )
    } else if snap.total_files > 0 {
        let pct = ((snap.done_files as f64 / snap.total_files as f64) * 100.0)
            .clamp(0.0, 100.0)
            .round() as u32;
        format!("{pct}% · {} / {} 项", snap.done_files, snap.total_files)
    } else {
        "处理中…".to_owned()
    };

    unsafe {
        SelectObject(mem_dc, f_sub.into());
        draw_str(
            mem_dc,
            &pct_text,
            RECT {
                left: pad,
                top: btn_rect.top,
                right: btn_rect.left - s(12),
                bottom: btn_rect.bottom,
            },
            muted_col,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );

        let pen: HPEN = CreatePen(PS_SOLID, 1, btn_border);
        let old_p = SelectObject(mem_dc, pen.into());
        let br: HBRUSH = CreateSolidBrush(btn_bg);
        let old_b = SelectObject(mem_dc, br.into());
        let _ = RoundRect(
            mem_dc,
            btn_rect.left,
            btn_rect.top,
            btn_rect.right,
            btn_rect.bottom,
            s(6),
            s(6),
        );
        SelectObject(mem_dc, old_b);
        SelectObject(mem_dc, old_p);
        let _ = DeleteObject(br.into());
        let _ = DeleteObject(pen.into());

        SelectObject(mem_dc, f_btn.into());
        draw_str(
            mem_dc,
            "取消",
            btn_rect,
            text_col,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );

        SelectObject(mem_dc, old_font);
        let _ = DeleteObject(f_title.into());
        let _ = DeleteObject(f_sub.into());
        let _ = DeleteObject(f_btn.into());

        let _ = windows::Win32::Graphics::Gdi::BitBlt(
            hdc,
            0,
            0,
            w,
            h,
            Some(mem_dc),
            0,
            0,
            windows::Win32::Graphics::Gdi::SRCCOPY,
        );
        let _ = SelectObject(mem_dc, old_bmp);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem_dc);
        let _ = EndPaint(hwnd, &ps);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compresses_folder_with_unicode_name_via_native_zip_worker() {
        let base = std::env::temp_dir().join(format!("winglow-zip-test-{}", uuid::Uuid::new_v4()));
        let folder = base.join("新建测试[2026]");
        fs::create_dir_all(folder.join("空子目录")).unwrap();
        fs::write(folder.join("说明.txt"), b"hello winglow zip").unwrap();

        let shared = Arc::new(SharedState {
            progress: Mutex::new(ProgressSnapshot::default()),
            cancel_flag: AtomicBool::new(false),
            active_child: Mutex::new(None),
        });
        run_compress(std::slice::from_ref(&folder), "zip", &shared).unwrap();
        let out_zip = base.join("新建测试[2026].zip");
        assert!(out_zip.is_file());
        {
            let snap = shared.progress.lock().unwrap();
            assert_eq!(snap.total_files, 1);
            assert_eq!(snap.done_files, 1);
        }
        let _ = fs::remove_dir_all(&base);
    }
}
