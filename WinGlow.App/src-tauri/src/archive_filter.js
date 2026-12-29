import { menu_controller, fs, breeze, win32, subproc } from "mshell";

// WinGlow can ask the running Breeze runtime to open its native visual settings
// window. Breeze exposes that page only inside its injected JavaScript runtime.
const dataDirectory = breeze.data_directory();
let hiddenRules = { exact: [], patterns: [], enabled: [] };
const normalize = value => String(value ?? "").split("\t")[0].replace(/[\u200B-\u200D\uFEFF]/g, "").replace(/\([&＆][^)]*\)|[&＆]|[.。…\s]/g, "").toLowerCase();
const cleanLabel = value => String(value ?? "").split("\t")[0].replace(/[\u200B-\u200D\uFEFF]/g, "").replace(/\([&＆][^)]*\)|[&＆]/g, "").trim().toLowerCase();

function reloadRules() {
  try {
    const text = fs.read(dataDirectory + "/WinGlow-MenuRules.json");
    if (text.length > 65536) return hiddenRules;
    const rules = JSON.parse(text);
    if (![rules.exact, rules.patterns, rules.enabled ?? []].every(values => Array.isArray(values) && values.every(value => typeof value === "string"))) return hiddenRules;
    for (const pattern of rules.patterns) new RegExp(pattern, "i");
    hiddenRules = rules;
  } catch {}
  return hiddenRules;
}
// Load once and refresh only when WinGlow replaces the rules file. This keeps
// file I/O off the synchronous Explorer menu-construction path.
reloadRules();
try {
  fs.watch(dataDirectory, path => {
    const name = String(path).replaceAll("\\", "/").split("/").pop();
    if (/^WinGlow-MenuRules\.json$/i.test(name ?? "")) {
      reloadRules();
      return;
    }
    const match = /^WinGlow-Open-Config-([0-9a-f-]{36})\.request$/i.exec(name ?? "");
    if (!match) return;
    const requestPath = `${dataDirectory}/${name}`;
    const responsePath = `${requestPath}.done`;
    try {
      const requestId = fs.read(requestPath).trim();
      fs.remove(requestPath);
      if (requestId !== match[1] || typeof globalThis.showConfigPage !== "function") return;
      globalThis.showConfigPage();
      fs.write(responsePath, requestId);
    } catch {}
  });
} catch {}

function hideDisabled(menu, rules) {
  const enabledNames = new Set((rules.enabled ?? []).map(normalize));
  const hiddenNames = new Set(rules.exact.map(normalize));
  const hiddenPatterns = rules.patterns.map(pattern => new RegExp(pattern, "i"));
  for (const item of menu.items) {
    const data = item.data();
    const names = [data.name, data.origin_name].map(normalize);
    if (!names.some(name => enabledNames.has(name)) && names.some(name => hiddenNames.has(name) || hiddenPatterns.some(pattern => pattern.test(name)))) {
      item.remove();
    } else if (typeof data.submenu === "function") {
      const original = data.submenu;
      item.update_data({ submenu: child => { original(child); hideDisabled(child, rules); } });
    }
  }
}

const ARCHIVE_ICON = `<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><path fill="currentColor" d="M2.5 2A1.5 1.5 0 0 0 1 3.5v9A1.5 1.5 0 0 0 2.5 14h11a1.5 1.5 0 0 0 1.5-1.5V5.621a1.5 1.5 0 0 0-.44-1.06l-2.12-2.122A1.5 1.5 0 0 0 11.378 2H2.5Zm0 1h4.5v1.25h1.5V3h2.879a.5.5 0 0 1 .353.146l2.122 2.122a.5.5 0 0 1 .146.353V12.5a.5.5 0 0 1-.5.5h-11a.5.5 0 0 1-.5-.5v-9a.5.5 0 0 1 .5-.5Zm4.5 2.5v1.25h1.5V5.5H7Zm1.5 1.5H7v1.25h1.5V7Zm-2 1.75A.75.75 0 0 0 5.75 9.5v1.75c0 .414.336.75.75.75h2.5a.75.75 0 0 0 .75-.75V9.5a.75.75 0 0 0-.75-.75h-2.5Z"/></svg>`;
const EXTRACT_ICON = `<svg xmlns="http://www.w3.org/2000/svg" width="16" height="16" viewBox="0 0 16 16"><path fill="currentColor" d="M8 1.5a.5.5 0 0 1 .354.146l2.5 2.5a.5.5 0 1 1-.708.708L8.5 3.207V9.5a.5.5 0 0 1-1 0V3.207L5.854 4.854a.5.5 0 1 1-.708-.708l2.5-2.5A.5.5 0 0 1 8 1.5ZM2.5 10a.5.5 0 0 1 .5.5v2a.5.5 0 0 0 .5.5h9a.5.5 0 0 0 .5-.5v-2a.5.5 0 0 1 1 0v2A1.5 1.5 0 0 1 12.5 14h-9A1.5 1.5 0 0 1 2 12.5v-2a.5.5 0 0 1 .5-.5Z"/></svg>`;
const B64_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

function toUtf16LeBase64(text) {
  const bytes = [];
  for (let i = 0; i < text.length; i++) {
    const code = text.charCodeAt(i);
    bytes.push(code & 0xff, (code >> 8) & 0xff);
  }
  let out = "";
  for (let i = 0; i < bytes.length; i += 3) {
    const b0 = bytes[i];
    const b1 = i + 1 < bytes.length ? bytes[i + 1] : 0;
    const b2 = i + 2 < bytes.length ? bytes[i + 2] : 0;
    const n = (b0 << 16) | (b1 << 8) | b2;
    out += B64_ALPHABET[(n >> 18) & 63] + B64_ALPHABET[(n >> 12) & 63];
    out += i + 1 < bytes.length ? B64_ALPHABET[(n >> 6) & 63] : "=";
    out += i + 2 < bytes.length ? B64_ALPHABET[n & 63] : "=";
  }
  return out;
}

function psSingleQuote(value) {
  return `'${String(value).replaceAll("'", "''")}'`;
}

function dismissMenus(rootMenu, subMenu) {
  try { subMenu?.close?.(); } catch {}
  try { rootMenu?.close?.(); } catch {}
  try { rootMenu?.get_widget?.()?.close?.(); } catch {}
}

function findWinGlowExe() {
  const candidates = [];
  try {
    const localApp = typeof win32 !== "undefined" ? win32?.env?.("LOCALAPPDATA") : "";
    if (localApp) candidates.push(`${localApp}\\WinGlow\\WinGlow.exe`);
  } catch {}
  if (typeof win32 !== "undefined" && typeof win32?.reg_get_string === "function") {
    for (const rootKey of [
      "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\WinGlow",
      "HKLM\\Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\WinGlow",
    ]) {
      try {
        const loc = win32.reg_get_string(rootKey, "InstallLocation");
        if (loc) candidates.push(`${loc}\\WinGlow.exe`);
      } catch {}
    }
  }
  for (const path of candidates) {
    try {
      if (path && fs.exists(path)) return path;
    } catch {}
  }
  return null;
}

function runFallbackPowerShell(mode, targets, ext, fv) {
  if (typeof subproc === "undefined" || typeof subproc?.run_async !== "function") return;
  const sysRoot = (typeof win32 !== "undefined" && typeof win32?.env === "function" ? win32.env("SystemRoot") : "") || "C:\\Windows";
  const ps = mode === "extract"
    ? [
        "$ErrorActionPreference = 'Stop'",
        `$src = ${psSingleQuote(targets[0])}`,
        "$parent = [System.IO.Path]::GetDirectoryName($src)",
        "$name = [System.IO.Path]::GetFileName($src)",
        "$stem = $name -replace '(?i)\\.tar\\.(gz|bz2|xz|zst)$', ''",
        "if ($stem -eq $name) { $stem = [System.IO.Path]::GetFileNameWithoutExtension($src) }",
        "if (-not $stem) { $stem = 'extracted' }",
        "$dest = Join-Path $parent $stem",
        "$n = 2; while (Test-Path -LiteralPath $dest) { $dest = Join-Path $parent \"$stem ($n)\"; $n++ }",
        "New-Item -ItemType Directory -Path $dest -Force | Out-Null",
        "& (Join-Path $env:SystemRoot 'System32\\tar.exe') -xf $src -C $dest",
      ].join("\n")
    : [
        "$ErrorActionPreference = 'Stop'",
        `$targets = @(${targets.map(psSingleQuote).join(",")})`,
        `$ext = ${psSingleQuote(ext)}`,
        "$parent = [System.IO.Path]::GetDirectoryName($targets[0])",
        "$p = $targets[0]",
        "$stem = if ($targets.Count -eq 1) { if (Test-Path -LiteralPath $p -PathType Container) { [System.IO.Path]::GetFileName($p) } else { [System.IO.Path]::GetFileNameWithoutExtension($p) } } else { [System.IO.Path]::GetFileName($parent) }",
        "if (-not $stem) { $stem = 'archive' }",
        "$out = Join-Path $parent \"$stem.$ext\"",
        "$n = 2; while (Test-Path -LiteralPath $out) { $out = Join-Path $parent \"$stem ($n).$ext\"; $n++ }",
        "$leaves = @($targets | ForEach-Object { [System.IO.Path]::GetFileName($_) })",
        "& (Join-Path $env:SystemRoot 'System32\\tar.exe') -a -cf $out -C $parent -- @leaves",
      ].join("\n");
  const encoded = toUtf16LeBase64(ps);
  subproc.run_async(
    `"${sysRoot}\\System32\\conhost.exe" --headless powershell.exe -NoProfile -NonInteractive -EncodedCommand ${encoded}`,
    () => { try { fv?.refresh?.(); } catch {} }
  );
}

function launchArchiveTask(mode, format, targets, fv) {
  if (typeof subproc === "undefined" || typeof subproc?.run_async !== "function") return;
  const exe = findWinGlowExe();
  const tempDir = (typeof win32 !== "undefined" && typeof win32?.env === "function" ? win32.env("TEMP") : "") || (dataDirectory + "/tmp");
  if (exe && tempDir) {
    try {
      fs.mkdir(tempDir);
      const token = `${Date.now()}-${Math.floor(Math.random() * 1000000)}`;
      const taskPath = `${tempDir}\\winglow-archive-${token}.json`;
      fs.write(taskPath, JSON.stringify({ mode, format, targets }));
      subproc.run_async(`"${exe}" --archive-task "${taskPath}"`, () => {
        try { fv?.refresh?.(); } catch {}
      });
      return;
    } catch {}
  }
  runFallbackPowerShell(mode, targets, format, fv);
}

function resolveFilesystemTargets(context, actions) {
  const fv = context?.folder_view;
  if (!fv) return [];
  const isBackground = actions.some(a =>
    ["31161@SHELL32.dll"].includes(a.data.name_resid) ||
    /^(刷新|新建|新建\+|查看|排序方式|分组依据|refresh|view|sort by|group by|new)$/i.test(a.name)
  );
  const looksLikeItemMenu = actions.some(a =>
    /^(剪切|复制|删除|重命名|打开|打开方式|cut|copy|delete|rename|open|properties)$/i.test(a.name) ||
    ["33555@SHELL32.dll", "33554@SHELL32.dll", "30328@SHELL32.dll"].includes(a.data.name_resid)
  );
  if (isBackground || !looksLikeItemMenu) return [];

  const rawSelected = typeof fv.selected_files === "function" ? fv.selected_files() : fv.selected_files;
  let targets = Array.isArray(rawSelected) ? rawSelected.filter(p => typeof p === "string" && p.length > 0) : [];
  if (targets.length === 0) {
    const focused = typeof fv.focused_file_path === "function" ? fv.focused_file_path() : fv.focused_file_path;
    if (typeof focused === "string" && focused.length > 0) targets = [focused];
  }
  return targets.filter(p =>
    (/^[a-zA-Z]:[\\/]/.test(p) || /^\\\\/.test(p)) &&
    !/^[a-zA-Z]:\\?$/.test(p) &&
    !p.startsWith("::{")
  );
}

// Categorize top-level file/folder menu items into an intuitive Windows 11 layout:
// 0 Open/Pin -> 1 Clipboard/Path -> 2 Archive -> 3 File Ops -> 4 Tools/Print -> 5 Uncommon -> 6 Properties
function classifyItemOrder(data) {
  const name = cleanLabel(data.name);
  const resid = data.name_resid || "";

  // 0: Primary open, run-as, open-with, pin
  if (/^(打开|open)$/i.test(name) || resid === "51623@SHELL32.dll") return [0, 0];
  if (/^在新(?:标签页|窗口|进程)中打开/.test(name) || ["8535@windows.storage.dll", "8533@windows.storage.dll"].includes(resid)) return [0, 1];
  if (/^(以管理员身份运行|run as administrator)$/.test(name)) return [0, 2];
  if (/^(打开方式|open with)$/.test(name)) return [0, 3];
  if (/^(打开文件所在的位置|open file location)$/.test(name)) return [0, 4];
  if (/^(固定到快速访问|从快速访问取消固定|添加到收藏夹|pin to quick access|unpin from quick access)/.test(name)) return [0, 5];

  // 1: Clipboard & path (keep Cut & Copy right next to each other!)
  if (/^(剪切|cut)$/i.test(name)) return [1, 0];
  if (/^(复制|copy)$/i.test(name)) return [1, 1];
  if (/^(粘贴|粘贴快捷方式|paste)/i.test(name)) return [1, 2];
  if (/^(复制文件地址|复制路径|copy as path)$/i.test(name)) return [1, 3];

  // 2: Compression / extraction
  if (name === "压缩为" || /^(解压到同名文件夹|全部提取|extract all)/.test(name)) return [2, name === "压缩为" ? 0 : 1];
  if (/^(添加到压缩|压缩文件|add to archive|解压文件|解压到|extract files|extract to|unzip)/.test(name)) return [2, 2];

  // 3: File management actions
  if (/^(创建快捷方式|create shortcut)$/i.test(name)) return [3, 0];
  if (/^(重命名|rename)$/i.test(name)) return [3, 1];
  if (/^(删除|delete)$/i.test(name)) return [3, 2];

  // 5: Low-frequency submenu near bottom
  if (/^(不常用|uncommon)$/.test(name)) return [5, 0];

  // 6: Properties always at very bottom
  if (/^(属性|properties)$/i.test(name)) return [6, 0];

  // 4: Print & other secondary / third-party tools
  return [4, 0];
}

function reorganizeItemMenu(menu) {
  const items = menu.get_items ? menu.get_items() : menu.items;
  if (!items || items.length === 0) return;

  const nonSpacers = [];
  let idx = 0;
  for (const item of items) {
    const data = item.data();
    if (data.type === "spacer") continue;
    const [group, sub] = classifyItemOrder(data);
    nonSpacers.push({ data, group, sub, idx: idx++ });
  }
  if (nonSpacers.length === 0) return;

  nonSpacers.sort((a, b) => (a.group - b.group) || (a.sub - b.sub) || (a.idx - b.idx));

  for (const item of items) {
    item.remove();
  }

  let prevGroup = null;
  for (const entry of nonSpacers) {
    if (prevGroup !== null && entry.group !== prevGroup) {
      menu.append_menu({ type: "spacer" });
    }
    menu.append_menu(entry.data);
    prevGroup = entry.group;
  }
}

// Compact redundant third-party archive verbs when present, and ensure Windows 11's
// built-in compression/extraction options stay accessible on folders & files.
export function compactArchiveMenu(menu, context) {
  const rawItems = menu.get_items ? menu.get_items() : menu.items;
  const entries = rawItems.map(item => ({ item, data: item.data() }));
  const actions = entries.map(entry => ({ ...entry, name: cleanLabel(entry.data.name) }));
  const compress = actions.filter(e =>
    typeof e.data.submenu !== "function" &&
    /压缩|壓縮|add to (?:archive|["“])|添加到.*\.(?:zip|7z|rar)|compress/.test(e.name) &&
    !/解压|解壓|decompress|uncompress|extract|unzip|批量压缩/.test(e.name)
  );
  const extract = actions.filter(e => typeof e.data.submenu !== "function" && /解压|解壓|extract|unzip/.test(e.name));
  const preferredCompress = compress.find(e => /^(添加到压缩(?:文件|包)|添加到壓縮|压缩文件|add to archive)/.test(e.name)) ?? compress[0];
  const preferredExtract = extract.find(e => /^(解压文件|解压到|解壓|extract files|extract to|unzip to)/.test(e.name) && !/当前|每个|here|each|\%/.test(e.name)) ?? extract[0];
  for (const entry of [...compress, ...extract]) {
    if (entry !== preferredCompress && entry !== preferredExtract) entry.item.remove();
  }
  for (const entry of actions) {
    if (/^(使用|用|open with|open archive).*?(?:360.*(?:压缩|zip)|7-zip|winrar|czip)/.test(entry.name)) entry.item.remove();
    // 360/CZIP's "other compression commands" only duplicates existing creation
    // commands. Do not leave an empty expandable row in the folder menu.
    if (/其他压缩命令|other compression commands/.test(entry.name) && preferredCompress) {
      entry.item.remove();
      continue;
    }
    if (typeof entry.data.submenu === "function" && entry.name !== "压缩为" && !compress.includes(entry) && !extract.includes(entry)) {
      const original = entry.data.submenu;
      entry.item.update_data({ submenu: child => { original(child); compactArchiveMenu(child); } });
    }
  }

  if (!context) return;
  const targets = resolveFilesystemTargets(context, actions);
  if (targets.length === 0) return;

  const fv = context.folder_view;
  const hasAnyCompress =
    Boolean(preferredCompress) ||
    actions.some(e => e.name === "压缩为" || /nanazip|bandizip|7-zip|winrar|360.*压缩/i.test(e.name));
  if (!hasAnyCompress) {
    menu.append_menu({
      name: "压缩为",
      icon_svg: ARCHIVE_ICON,
      submenu(sub) {
        sub.append_menu({
          name: "ZIP 文件 (.zip)",
          icon_svg: ARCHIVE_ICON,
          action() {
            dismissMenus(menu, sub);
            launchArchiveTask("compress", "zip", targets, fv);
          },
        });
        sub.append_menu({
          name: "7z 文件 (.7z)",
          action() {
            dismissMenus(menu, sub);
            launchArchiveTask("compress", "7z", targets, fv);
          },
        });
        sub.append_menu({
          name: "TAR 文件 (.tar)",
          action() {
            dismissMenus(menu, sub);
            launchArchiveTask("compress", "tar", targets, fv);
          },
        });
      },
    });
  }

  const isSingleArchive = targets.length === 1 && /\.(?:zip|7z|tar|tgz|tar\.gz|tar\.bz2|tar\.xz|tar\.zst|rar|cab|iso)$/i.test(targets[0]);
  if (isSingleArchive && !preferredExtract) {
    menu.append_menu({
      name: "解压到同名文件夹",
      icon_svg: EXTRACT_ICON,
      action() {
        dismissMenus(menu, null);
        launchArchiveTask("extract", "", targets, fv);
      },
    });
  }

  reorganizeItemMenu(menu);
}

menu_controller.add_menu_listener(e => {
  hideDisabled(e.menu, hiddenRules);
  compactArchiveMenu(e.menu, e.context);
});
