//! Stelix File Manager（星索）后端入口。
//!
//! ⚠️ 本文件（含 command 注册表）由 Phase 0 拥有并冻结。
//! 各 workstream 只实现自己模块目录下的逻辑，**不要修改 command 签名**。

mod ai_agent;
mod archive;
mod app_core;
mod clipboard;
mod cloud;
mod credentials;
mod dir_filter;
mod dir_size;
#[cfg(windows)]
mod drive_monitor;
mod elevate;
mod feedback;
mod file_locks;
mod folder_sync;
mod fs_core;
mod index_engine;
#[cfg(windows)]
mod native_drag;
mod search_backend_download;
#[cfg(not(windows))]
mod native_drag {
    #[tauri::command]
    pub async fn start_file_drag(_paths: Vec<String>) -> Result<String, String> {
        Err("当前平台不支持该拖拽方式".to_string())
    }
}
mod network;
mod persistence;
mod preview;
mod recycle_bin;
mod schedule;
mod search_engine;
mod sftp;
mod shell_icon;
#[cfg(windows)]
mod shell_menu;
mod smb_discovery;
mod ssh;
mod state;
mod thumbnail;
mod types;
mod updater;
mod watcher;
mod wsl;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use once_cell::sync::Lazy;
use tauri::{
    menu::{Menu, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    Emitter, Manager, State, WindowEvent,
};

use state::AppState;
use types::*;

use tauri_plugin_autostart::{MacosLauncher, ManagerExt};

// ---------------------------------------------------------------- 文件系统

#[tauri::command]
async fn list_dir(path: String) -> Result<DirListing, String> {
    tauri::async_runtime::spawn_blocking(move || fs_core::list_dir(&path))
        .await
        .map_err(|error| format!("目录读取任务失败: {error}"))?
}

#[tauri::command]
async fn create_zip(paths: Vec<String>) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || archive::create_zip(&paths))
        .await.map_err(|error| format!("压缩任务失败：{error}"))?
}

#[tauri::command]
async fn extract_archive(path: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || archive::extract(&path))
        .await.map_err(|error| format!("解压任务失败：{error}"))?
}

#[tauri::command]
async fn list_archive(path: String) -> Result<Vec<archive::ArchivePreviewEntry>, String> {
    tauri::async_runtime::spawn_blocking(move || archive::list(&path))
        .await.map_err(|error| format!("读取压缩包目录失败：{error}"))?
}

#[tauri::command]
async fn extract_archive_preview_file(path: String, entry_path: String) -> Result<archive::ArchivePreviewFile, String> {
    tauri::async_runtime::spawn_blocking(move || archive::extract_preview_file(&path, &entry_path))
        .await.map_err(|error| format!("提取预览文件失败：{error}"))?
}

#[tauri::command]
fn remove_archive_preview_file(id: String) -> Result<(), String> {
    archive::remove_preview_file(&id)
}

#[tauri::command]
fn get_roots() -> Vec<DriveInfo> {
    fs_core::get_roots()
}

#[tauri::command]
async fn eject_drive(mount: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(windows)]
        {
            if !matches!(mount.as_bytes(), [letter, b':', b'\\'] if letter.is_ascii_alphabetic()) {
                return Err("无效的驱动器路径".to_string());
            }
            let drive = &mount[..2];
            let script = format!("$s=(New-Object -ComObject Shell.Application).Namespace(17); $i=$s.ParseName('{}'); if ($null -eq $i) {{ exit 1 }}; $i.InvokeVerb('Eject')", drive);
            let status = std::process::Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script])
                .status()
                .map_err(|error| format!("无法弹出驱动器：{error}"))?;
            if status.success() { Ok(()) } else { Err("系统未能弹出此驱动器".to_string()) }
        }
        #[cfg(target_os = "macos")]
        {
            if !mount.starts_with("/Volumes/") || mount.contains("..") {
                return Err("此卷不可弹出".to_string());
            }
            let status = std::process::Command::new("/usr/sbin/diskutil")
                .args(["eject", &mount])
                .status()
                .map_err(|error| format!("无法弹出卷：{error}"))?;
            if status.success() { Ok(()) } else { Err("系统未能弹出此卷".to_string()) }
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        { let _ = mount; Err("当前平台不支持弹出卷".to_string()) }
    })
    .await
    .map_err(|error| format!("弹出驱动器任务失败：{error}"))?
}

/// 在指定目录内按条件筛选条目（可递归）。
///
/// Windows 上优先使用 Everything 索引（百万级条目毫秒级返回），
/// Everything 未运行 / 未索引该路径时回退到实时目录遍历。
#[tauri::command]
async fn filter_dir(
    state: State<'_, AppState>,
    path: String,
    query: SearchQuery,
    recursive: bool,
    cancel_key: Option<String>,
) -> Result<DirFilterResult, String> {
    let index = Arc::clone(&state.index);
    tauri::async_runtime::spawn_blocking(move || {
        dir_filter::filter_dir_with_index(
            index.as_ref(),
            &path,
            &query,
            recursive,
            cancel_key.as_deref(),
        )
    })
    .await
    .map_err(|error| format!("筛选任务失败: {error}"))?
}

/// 取消某个标签仍在执行的递归筛选。
#[tauri::command]
fn cancel_filter(cancel_key: String) {
    dir_filter::cancel_filter(&cancel_key);
}

/// 列出 FTP / SFTP 目录，条目带类型 / 大小 / 修改时间。
///
/// SFTP 走内置 russh 实现（不依赖 curl 对主机密钥算法的支持），FTP 仍走 curl。
#[tauri::command]
async fn list_remote_dir(request: network::RemoteRequest) -> Result<DirListing, String> {
    if request.connection.protocol == cloud::BAIDU_PROTOCOL
        || request.connection.protocol == cloud::XUNLEI_PROTOCOL
    {
        return cloud::list_remote_dir(request).await;
    }
    if request.connection.protocol == "sftp" {
        return sftp::list_remote_dir(request).await;
    }
    tauri::async_runtime::spawn_blocking(move || network::list_remote_dir(request))
        .await
        .map_err(|error| format!("远程读取任务失败: {error}"))?
}

/// 在本地与 FTP / SFTP 之间上传或下载（支持目录递归）。
///
/// SFTP 在 russh 连接内传输；FTP 交给后台线程运行 curl。每开始一个顶层条目就发一次
/// `remote:transfer` 事件，供状态栏显示当前进度。
#[tauri::command]
async fn remote_transfer(
    app: tauri::AppHandle,
    request: network::RemoteTransferRequest,
) -> Result<network::RemoteTransferResult, String> {
    use tauri::Emitter;
    if request.connection.protocol == cloud::BAIDU_PROTOCOL
        || request.connection.protocol == cloud::XUNLEI_PROTOCOL
    {
        let mut emit = |progress| {
            let _ = app.emit(app_core::events::REMOTE_TRANSFER, progress);
        };
        return Ok(cloud::transfer_remote(request, &mut emit).await);
    }
    if request.connection.protocol == "sftp" {
        let mut emit = |progress| {
            let _ = app.emit(app_core::events::REMOTE_TRANSFER, progress);
        };
        return Ok(sftp::transfer_remote(request, &mut emit).await);
    }
    tauri::async_runtime::spawn_blocking(move || {
        network::transfer_remote(request, &mut |progress| {
            let _ = app.emit(app_core::events::REMOTE_TRANSFER, progress);
        })
    })
    .await
    .map_err(|error| format!("远程传输任务失败: {error}"))
}

#[tauri::command]
async fn discover_smb_neighbors() -> Result<Vec<smb_discovery::SmbNeighbor>, String> {
    tauri::async_runtime::spawn_blocking(smb_discovery::discover)
        .await
        .map_err(|error| format!("局域网扫描任务失败: {error}"))?
}

#[tauri::command]
async fn list_smb_shares(server: String) -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(move || smb_discovery::list_shares(&server))
        .await
        .map_err(|error| format!("共享枚举任务失败: {error}"))?
}

#[tauri::command]
async fn list_wsl_distros() -> Result<Vec<String>, String> {
    tauri::async_runtime::spawn_blocking(wsl::list_distros)
        .await
        .map_err(|error| format!("WSL 枚举任务失败: {error}"))?
}

#[tauri::command]
async fn save_remote_password(host_id: String, password: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        credentials::save_remote_password(&host_id, &password)
    })
    .await
    .map_err(|error| format!("密码保存任务失败: {error}"))?
}

#[tauri::command]
async fn get_remote_password(host_id: String) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || credentials::get_remote_password(&host_id))
        .await
        .map_err(|error| format!("密码读取任务失败: {error}"))?
}

#[tauri::command]
async fn delete_remote_password(host_id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || credentials::delete_remote_password(&host_id))
        .await
        .map_err(|error| format!("密码删除任务失败: {error}"))?
}

#[tauri::command]
async fn save_remote_key_passphrase(host_id: String, passphrase: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        credentials::save_remote_key_passphrase(&host_id, &passphrase)
    })
    .await
    .map_err(|error| format!("私钥口令保存任务失败: {error}"))?
}

#[tauri::command]
async fn get_remote_key_passphrase(host_id: String) -> Result<Option<String>, String> {
    tauri::async_runtime::spawn_blocking(move || credentials::get_remote_key_passphrase(&host_id))
        .await
        .map_err(|error| format!("私钥口令读取任务失败: {error}"))?
}

#[tauri::command]
async fn delete_remote_key_passphrase(host_id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        credentials::delete_remote_key_passphrase(&host_id)
    })
    .await
    .map_err(|error| format!("私钥口令删除任务失败: {error}"))?
}

// ---------------------------------------------------------------- 云存储

/// 百度网盘 OAuth 登录：打开系统浏览器，等待本机回调并保存令牌。
#[tauri::command]
async fn cloud_baidu_login(
    app: tauri::AppHandle,
    request: cloud::BaiduLoginRequest,
) -> Result<cloud::CloudAccountInfo, String> {
    cloud::baidu::login(&app, request).await
}

#[tauri::command]
async fn cloud_xunlei_login(
    request: cloud::XunleiLoginRequest,
) -> Result<cloud::CloudAccountInfo, String> {
    cloud::xunlei::login(request).await
}

#[tauri::command]
async fn cloud_xunlei_token_login(
    request: cloud::XunleiTokenLoginRequest,
) -> Result<cloud::CloudAccountInfo, String> {
    cloud::xunlei::token_login(request).await
}

#[tauri::command]
async fn cloud_logout(account_id: String) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || cloud::logout(&account_id))
        .await
        .map_err(|error| format!("云存储退出任务失败: {error}"))?
}

// ---------------------------------------------------------------- SSH 终端

#[tauri::command]
async fn ssh_connect(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    request: ssh::SshConnectRequest,
) -> Result<ssh::SshSessionInfo, String> {
    let manager = state.ssh.clone();
    manager.connect(app, request).await
}

#[tauri::command]
fn ssh_write(state: State<'_, AppState>, session_id: String, data: String) -> Result<(), String> {
    state.ssh.write(&session_id, data)
}

#[tauri::command]
fn ssh_resize(state: State<'_, AppState>, session_id: String, cols: u32, rows: u32) {
    state.ssh.resize(&session_id, cols, rows);
}

#[tauri::command]
fn ssh_close(state: State<'_, AppState>, session_id: String) {
    state.ssh.close(&session_id);
}

/// 执行一次文件操作（复制 / 移动 / 删除 / 重命名 / 新建）。
///
/// 递归复制、移动、删除都是重负载阻塞操作，走后台线程执行，避免卡死 UI。
/// 正在执行的文件操作：opId -> 取消标记。
///
/// 复制 / 移动 / 删除可能跑很久，前端点「取消」时按 opId 找到标记置位，
/// 执行循环在下一个检查点退出（已完成的条目仍然生效，并照常回传 undo）。
static FS_CANCELS: Lazy<Mutex<HashMap<String, Arc<AtomicBool>>>> =
    Lazy::new(|| Mutex::new(HashMap::new()));

/// 执行一次文件操作（复制 / 移动 / 删除 / 重命名 / 新建）。
///
/// 递归复制、移动、删除都是重负载阻塞操作，走后台线程执行，避免卡死 UI。
/// 进度经 fs:progress 事件推送（按 opId 归属），可用 fs_cancel 中途取消。
#[tauri::command]
async fn fs_operation(app: tauri::AppHandle, op: FsOp, op_id: Option<String>) -> FsOpResult {
    let op_id = op_id.unwrap_or_default();
    let cancel = Arc::new(AtomicBool::new(false));
    if !op_id.is_empty() {
        if let Ok(mut map) = FS_CANCELS.lock() {
            map.insert(op_id.clone(), cancel.clone());
        }
    }

    let emit_app = app.clone();
    let sink: fs_core::ProgressSink = Arc::new(move |progress: FsProgress| {
        let _ = emit_app.emit("fs:progress", progress);
    });
    let ctx = fs_core::OpContext::new(op_id.clone(), op.kind(), cancel, Some(sink));

    let result = tauri::async_runtime::spawn_blocking(move || fs_core::execute(&op, &ctx))
        .await
        .unwrap_or_else(|error| FsOpResult {
            ok: false,
            errors: vec![format!("文件操作任务失败: {error}")],
            denied: Vec::new(),
            ..Default::default()
        });

    if !op_id.is_empty() {
        if let Ok(mut map) = FS_CANCELS.lock() {
            map.remove(&op_id);
        }
    }
    result
}

/// 取消一个正在执行的文件操作（按 opId 匹配）。未知 id 无副作用。
#[tauri::command]
fn fs_cancel(op_id: String) {
    if let Ok(map) = FS_CANCELS.lock() {
        if let Some(flag) = map.get(&op_id) {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

/// 预检同名冲突：返回目标位置已存在的条目，供前端选择「替换 / 跳过 / 保留两者」。
#[tauri::command]
async fn fs_check_conflicts(op: FsOp) -> Vec<ConflictItem> {
    tauri::async_runtime::spawn_blocking(move || fs_core::check_conflicts(&op))
        .await
        .unwrap_or_default()
}

/// 提权执行一次因权限不足失败的文件操作（Windows UAC）。
///
/// 前端在 `fs_operation` 返回非空 `denied` 时调用：内部用 `ShellExecuteExW(runas)`
/// 拉起本程序的一个提权子进程完成操作，主程序始终保持普通权限。
/// `async` + `spawn_blocking`：等待提权子进程时不会阻塞 UI 线程。
#[tauri::command]
async fn fs_operation_elevated(op: FsOp) -> Result<FsOpResult, String> {
    tauri::async_runtime::spawn_blocking(move || elevate::run_elevated_fs_op(&op))
        .await
        .map_err(|error| format!("提权任务失败: {error}"))?
}

// ---------------------------------------------------------------- 文件夹同步

/// 扫描左右两个文件夹的差异（只读，不修改任何文件）。
#[tauri::command]
async fn sync_scan(request: SyncRequest) -> Result<SyncPlan, String> {
    tauri::async_runtime::spawn_blocking(move || folder_sync::scan(&request))
        .await
        .map_err(|error| format!("同步扫描任务失败: {error}"))?
}

/// 执行同步：复制 / 更新 / 删除，进度经 `fs:progress` 推送，可用 `fs_cancel` 取消。
#[tauri::command]
async fn sync_execute(
    app: tauri::AppHandle,
    request: SyncExecuteRequest,
    op_id: Option<String>,
) -> SyncResult {
    let op_id = op_id.unwrap_or_default();
    let cancel = Arc::new(AtomicBool::new(false));
    if !op_id.is_empty() {
        if let Ok(mut map) = FS_CANCELS.lock() {
            map.insert(op_id.clone(), cancel.clone());
        }
    }

    let emit_app = app.clone();
    let sink: fs_core::ProgressSink = Arc::new(move |progress: FsProgress| {
        let _ = emit_app.emit("fs:progress", progress);
    });
    let ctx = fs_core::OpContext::new(op_id.clone(), "sync", cancel, Some(sink));

    let result = tauri::async_runtime::spawn_blocking(move || folder_sync::execute(&request, &ctx))
        .await
        .unwrap_or_else(|error| SyncResult {
            ok: false,
            errors: vec![format!("同步任务失败: {error}")],
            ..Default::default()
        });

    if !op_id.is_empty() {
        if let Ok(mut map) = FS_CANCELS.lock() {
            map.remove(&op_id);
        }
    }
    result
}

/// 列出系统回收站中的条目。
#[tauri::command]
async fn trash_list() -> Result<Vec<TrashEntry>, String> {
    tauri::async_runtime::spawn_blocking(recycle_bin::list)
        .await
        .map_err(|error| format!("回收站读取任务失败: {error}"))?
}

/// 还原回收站中的指定条目。
#[tauri::command]
async fn trash_restore(ids: Vec<String>) -> Result<TrashOpResult, String> {
    tauri::async_runtime::spawn_blocking(move || recycle_bin::restore(&ids))
        .await
        .map_err(|error| format!("回收站还原任务失败: {error}"))?
}

/// 永久删除回收站中的指定条目。
#[tauri::command]
async fn trash_purge(ids: Vec<String>) -> Result<TrashOpResult, String> {
    tauri::async_runtime::spawn_blocking(move || recycle_bin::purge(&ids))
        .await
        .map_err(|error| format!("回收站删除任务失败: {error}"))?
}

/// 清空回收站。
#[tauri::command]
async fn trash_empty() -> Result<TrashOpResult, String> {
    tauri::async_runtime::spawn_blocking(recycle_bin::empty)
        .await
        .map_err(|error| format!("清空回收站任务失败: {error}"))?
}

/// 取文件 / 文件夹的 Windows 系统图标，返回 `data:image/png;base64,...`。
///
/// 走后台线程：`SHGetFileInfoW` 属慢调用，且结果按图标种类缓存在 `AppState`。
/// 提取失败（非 Windows / 路径不可用）返回 `None`，前端回退到内置矢量图标。
#[tauri::command]
async fn get_file_icon(
    state: State<'_, AppState>,
    path: String,
    is_dir: bool,
    use_path_icon: bool,
    empty_trash: bool,
    trash_state: bool,
) -> Result<Option<String>, String> {
    use shell_icon::TrashIcon;

    let trash = if empty_trash {
        TrashIcon::Empty
    } else if trash_state {
        TrashIcon::State
    } else {
        TrashIcon::None
    };
    let cache = state.icons.clone();
    tauri::async_runtime::spawn_blocking(move || {
        cache.get_or_load(&path, is_dir, use_path_icon, trash)
    })
    .await
    .map_err(|error| format!("图标提取任务失败: {error}"))
}

/// 图标视图图片缩略图（`data:image/png;base64,...`）；非图片 / 远程路径 / 生成失败返回 `None`。
///
/// 解码是 CPU 与内存密集操作：限制并发数，结果按路径 + 修改时间缓存在 `AppState`。
#[tauri::command]
async fn get_thumbnail(
    state: State<'_, AppState>,
    path: String,
    size: u32,
) -> Result<Option<String>, String> {
    static SLOTS: Lazy<tokio::sync::Semaphore> = Lazy::new(|| tokio::sync::Semaphore::new(2));

    let cache = state.thumbnails.clone();
    let _slot = SLOTS
        .acquire()
        .await
        .map_err(|error| format!("缩略图队列不可用: {error}"))?;
    tauri::async_runtime::spawn_blocking(move || cache.get_or_load(&path, size))
        .await
        .map_err(|error| format!("缩略图生成任务失败: {error}"))
}

/// 读取文本类文件的预览内容（带上限与二进制识别），供预览弹窗使用。
#[tauri::command]
async fn read_text_preview(
    path: String,
    max_bytes: Option<u64>,
) -> Result<preview::TextPreview, String> {
    tauri::async_runtime::spawn_blocking(move || preview::read_text_preview(&path, max_bytes))
        .await
        .map_err(|error| format!("预览读取任务失败: {error}"))?
}

/// 保存预览中的本地图片变换；只写入明确的目标路径，不负责删除或重命名源文件。
#[tauri::command]
async fn save_image_edit(
    source: String,
    target: String,
    rotation: i32,
    flip_horizontal: bool,
    flip_vertical: bool,
    overwrite: bool,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        preview::save_image_edit(
            &source,
            &target,
            rotation,
            flip_horizontal,
            flip_vertical,
            overwrite,
        )
    })
    .await
    .map_err(|error| format!("保存图片任务失败: {error}"))?
}

#[tauri::command]
fn set_file_clipboard(paths: Vec<String>, move_files: bool) -> Result<(), String> {
    clipboard::set_files(&paths, move_files)
}

#[tauri::command]
fn get_file_clipboard() -> Result<Option<FileClipboard>, String> {
    clipboard::get_files()
        .map(|value| value.map(|(paths, move_files)| FileClipboard { paths, move_files }))
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct FileClipboard {
    paths: Vec<String>,
    move_files: bool,
}

#[tauri::command]
fn path_is_file(path: String) -> bool {
    std::path::Path::new(&path).is_file()
}

/// 展开地址栏输入里的 Windows 环境变量（`%APPDATA%`）与主目录简写（`~`）。
#[tauri::command]
fn expand_path(path: String) -> String {
    fs_core::expand_path(&path)
}

/// 在系统配置的默认终端中打开指定文件夹。
#[tauri::command]
fn open_in_terminal(path: String) -> Result<(), String> {
    let directory = std::path::Path::new(&path);
    if !directory.is_dir() {
        return Err(format!("文件夹不存在或不可访问: {path}"));
    }

    #[cfg(windows)]
    {
        // 显式启动 Windows Terminal，避免 GUI 子进程创建控制台后立即退出。
        std::process::Command::new("wt.exe")
            .arg("-d")
            .arg(directory)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("无法启动 Windows Terminal（wt.exe）: {error}"))
    }

    #[cfg(target_os = "macos")]
    {
        // `open -a Terminal <dir>` 会让终端直接以该目录作为工作目录。
        std::process::Command::new("open")
            .arg("-a")
            .arg("Terminal")
            .arg(directory)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("无法启动终端: {error}"))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        for (program, args) in [
            ("x-terminal-emulator", vec![directory.as_os_str()]),
            (
                "gnome-terminal",
                vec![
                    std::ffi::OsStr::new("--working-directory"),
                    directory.as_os_str(),
                ],
            ),
            (
                "konsole",
                vec![std::ffi::OsStr::new("--workdir"), directory.as_os_str()],
            ),
            ("xterm", vec![directory.as_os_str()]),
        ] {
            if std::process::Command::new(program)
                .args(args)
                .spawn()
                .is_ok()
            {
                return Ok(());
            }
        }
        Err("未找到可用的系统终端".to_string())
    }
}

/// 使用 Windows Shell 显示文件或文件夹的系统属性对话框。
#[tauri::command]
fn show_item_properties(path: String) -> Result<(), String> {
    let item = std::path::Path::new(&path);
    if !item.exists() {
        return Err(format!("文件或文件夹不存在: {path}"));
    }

    #[cfg(windows)]
    {
        use std::{mem::size_of, os::windows::ffi::OsStrExt};
        use windows_sys::Win32::UI::Shell::{
            ShellExecuteExW, SEE_MASK_INVOKEIDLIST, SHELLEXECUTEINFOW,
        };

        let verb: Vec<u16> = std::ffi::OsStr::new("properties")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let file: Vec<u16> = item
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = SEE_MASK_INVOKEIDLIST;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.nShow = 1; // SW_SHOWNORMAL

        if unsafe { ShellExecuteExW(&mut info) } != 0 {
            Ok(())
        } else {
            Err(format!(
                "无法打开系统属性窗口（Windows 错误码 {}）",
                unsafe { windows_sys::Win32::Foundation::GetLastError() }
            ))
        }
    }

    #[cfg(target_os = "macos")]
    {
        let script = r#"
on run argv
  tell application "Finder"
    open information window of (POSIX file (item 1 of argv) as alias)
    activate
  end tell
end run
"#;
        let output = std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .arg(item)
            .output()
            .map_err(|error| format!("无法打开 Finder 简介窗口: {error}"))?;
        if output.status.success() {
            Ok(())
        } else {
            let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
            Err(if message.is_empty() {
                "无法打开 Finder 简介窗口".to_string()
            } else {
                message
            })
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = item;
        Err("当前平台暂不支持系统属性窗口".to_string())
    }
}

/// 弹出 Windows 系统「打开方式」窗口，由系统列出已注册的应用与「选择其他应用」。
///
/// 只接受真实存在的本地文件（文件夹请走「在终端打开」等入口）。对话框是模态阻塞
/// 调用，放到后台线程执行，避免卡住 WebView IPC / 主线程。
#[tauri::command]
async fn show_open_with(path: String) -> Result<(), String> {
    let file = std::path::PathBuf::from(&path);
    if !file.is_file() {
        return Err(format!("文件不存在或不是普通文件: {path}"));
    }

    #[cfg(windows)]
    {
        tauri::async_runtime::spawn_blocking(move || show_open_with_windows(&file))
            .await
            .map_err(|error| format!("打开方式任务失败: {error}"))?
    }

    #[cfg(target_os = "macos")]
    {
        tauri::async_runtime::spawn_blocking(move || show_open_with_macos(&file))
            .await
            .map_err(|error| format!("打开方式任务失败: {error}"))?
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = file;
        Err("当前平台暂不支持系统「打开方式」窗口".to_string())
    }
}

/// macOS「打开方式」：用 AppleScript 弹出应用选择器，再用 Finder 打开文件。
#[cfg(target_os = "macos")]
fn show_open_with_macos(file: &std::path::Path) -> Result<(), String> {
    let script = r#"
on run argv
  set targetFile to POSIX file (item 1 of argv)
  set chosenApp to choose application with prompt "选择用于打开此文件的应用"
  tell application "Finder" to open targetFile using chosenApp
end run
"#;
    let output = std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .arg(file)
        .output()
        .map_err(|error| format!("无法打开应用选择器: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
    // 用户取消时 AppleScript 返回 -128，不是错误。
    if message.contains("-128") || message.contains("User canceled") {
        Ok(())
    } else if message.is_empty() {
        Err("无法打开应用选择器".to_string())
    } else {
        Err(message)
    }
}

/// `SHOpenWithDialog` 的 Windows 实现。
///
/// 用 Shell 官方 API 而不是自行枚举注册表：应用列表、图标、「始终使用此应用」
/// 选项都由系统维护，避免与应用商店 / 传统 Win32 应用的注册方式产生偏差。
#[cfg(windows)]
fn show_open_with_windows(file: &std::path::Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows_sys::Win32::UI::Shell::{
        SHOpenWithDialog, OAIF_ALLOW_REGISTRATION, OAIF_EXEC, OPENASINFO,
    };

    let file_wide: Vec<u16> = file
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let info = OPENASINFO {
        pcszFile: file_wide.as_ptr(),
        pcszClass: std::ptr::null(),
        oaifInFlags: OAIF_ALLOW_REGISTRATION | OAIF_EXEC,
    };

    // spawn_blocking 线程默认没有初始化 COM；RPC_E_CHANGED_MODE 表示线程已处于
    // 其他套间模型，此时不负责反初始化，仍继续弹窗。
    let init_hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    let initialized_here = init_hr >= 0;
    let hr = unsafe { SHOpenWithDialog(std::ptr::null_mut(), &info) };
    if initialized_here {
        unsafe { CoUninitialize() };
    }

    // 用户取消不是错误：HRESULT_FROM_WIN32(ERROR_CANCELLED)。
    const CANCELLED: i32 = 0x8007_04C7u32 as i32;
    if hr >= 0 || hr == CANCELLED {
        Ok(())
    } else {
        Err(format!(
            "无法打开系统「打开方式」窗口（HRESULT 0x{:08X}）",
            hr as u32
        ))
    }
}

/// 弹出 Windows Shell 菜单，并在末尾追加应用自定义操作。
///
/// `paths` 是整个选中集（被右键项排在首位）：系统项与 Shell 扩展作用于全部选中项，
/// 例如 7-Zip 的「添加到压缩包」会把所有条目打进同一个包。
///
/// 返回被选中的应用项 id（如 duplicate / copy-to）；选中系统项或取消时返回 null
/// （系统项由 Shell 自己执行，应用不需要介入）。
#[tauri::command]
fn show_native_shell_menu(
    app: tauri::AppHandle,
    window: tauri::Window,
    paths: Vec<String>,
    anchor: Option<ShellMenuAnchor>,
    items: Option<Vec<ShellMenuItemInput>>,
) -> Result<Option<String>, String> {
    #[cfg(windows)]
    {
        let _ = &app;
        let hwnd = window
            .hwnd()
            .map_err(|error| format!("无法获取窗口句柄: {error}"))?;
        let extra: Vec<shell_menu::MenuItem> = items
            .unwrap_or_default()
            .into_iter()
            .map(|item| shell_menu::MenuItem {
                id: item.id,
                label: item.label,
            })
            .collect();
        shell_menu::show_native(
            hwnd,
            &paths,
            anchor.map(|value| shell_menu::Anchor {
                x: value.x,
                y: value.y,
                scale: value.scale,
            }),
            &extra,
        )
    }

    // macOS / Linux：用 Tauri 原生菜单弹出应用自定义项。
    //
    // 原生菜单是异步的：选中项通过 `shell-menu:action` 事件回传（见 `run()`），
    // 因此这里返回 `Ok(None)`；前端收到事件后再执行对应动作。
    #[cfg(not(windows))]
    {
        use tauri::menu::{Menu, MenuItem};

        let _ = window;
        let _ = paths;
        let items = items.unwrap_or_default();
        if items.is_empty() {
            return Ok(None);
        }
        let menu = Menu::new(&app).map_err(|error| format!("无法创建菜单: {error}"))?;
        for item in items {
            let entry = MenuItem::with_id(
                &app,
                format!("ctx:{}", item.id),
                item.label,
                true,
                None::<&str>,
            )
            .map_err(|error| format!("无法创建菜单项: {error}"))?;
            menu.append(&entry)
                .map_err(|error| format!("无法添加菜单项: {error}"))?;
        }
        let popup = match anchor {
            Some(value) => {
                use tauri::LogicalPosition;
                // anchor 是 CSS 像素（逻辑坐标），直接使用即可。
                window.popup_menu_at(&menu, LogicalPosition::new(value.x, value.y))
            }
            None => window.popup_menu(&menu),
        };
        popup.map_err(|error| format!("无法弹出系统菜单: {error}"))?;
        Ok(None)
    }
}

/// 追加在系统右键菜单末尾的应用自定义项。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShellMenuItemInput {
    id: String,
    label: String,
}

/// “更多”按钮在 WebView 客户端坐标系中的锚点（CSS 像素 + DPI 缩放）。
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShellMenuAnchor {
    x: f64,
    y: f64,
    /// Windows Shell 菜单需要 DPI 缩放；其它平台使用逻辑坐标。
    #[cfg_attr(not(windows), allow(dead_code))]
    scale: f64,
}

// ---------------------------------------------------------------- 索引与检索

#[tauri::command]
fn start_index(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    roots: Vec<String>,
) -> Result<(), String> {
    persistence::save_index_roots(&roots)?;
    if state.index.try_start_scan(app, roots) {
        Ok(())
    } else {
        Err("index scan busy".into())
    }
}

/// 仅保存备用内存索引的根目录，供 Everything 不可用时由用户手动启用。
#[tauri::command]
fn set_index_roots(state: State<'_, AppState>, roots: Vec<String>) -> Result<(), String> {
    persistence::save_index_roots(&roots)?;
    state.index.set_roots(roots);
    Ok(())
}

/// 重新等待本机 Everything IPC 就绪，不触发本地目录扫描。
#[tauri::command]
fn retry_everything_index(app: tauri::AppHandle, state: State<'_, AppState>) {
    #[cfg(windows)]
    {
        let roots = state.index.status().roots;
        std::sync::Arc::clone(&state.index).wait_for_everything(app, roots);
    }
    #[cfg(not(windows))]
    let _ = (app, state);
}

#[tauri::command]
fn set_search_backend(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    backend: String,
) -> Result<(), String> {
    #[cfg(not(windows))]
    let _ = &app;
    if !matches!(backend.as_str(), "goz" | "everything") {
        return Err("unsupported search backend".into());
    }
    let available = match backend.as_str() {
        "goz" => state.index.goz_available(),
        "everything" => state.index.everything_available(),
        _ => false,
    };
    if !available {
        return Err(format!(
            "{backend} is not installed or its service is not running"
        ));
    }
    persistence::save_search_backend(&backend)?;
    state.index.set_search_backend(&backend);
    if backend == "everything" {
        #[cfg(windows)]
        std::sync::Arc::clone(&state.index).wait_for_everything(app, state.index.status().roots);
    }
    Ok(())
}

#[tauri::command]
fn detect_search_backends(state: State<'_, AppState>) -> SearchBackendAvailability {
    let (goz_executable_found, goz, goz_details) = state.index.goz_status();
    let everything = state.index.everything_available();
    SearchBackendAvailability {
        goz,
        everything,
        goz_executable_found,
        goz_details,
    }
}

/// 默认索引根：用户主目录（其中的 AppData 等缓存目录由索引器的跳过列表排除）。
///
/// 不再默认索引整盘 —— 全盘索引会让条目数达到数百万，内存与扫描时间成倍上涨。
fn default_index_roots() -> Vec<String> {
    dirs::home_dir()
        .map(|home| vec![home.to_string_lossy().into_owned()])
        .unwrap_or_default()
}

#[tauri::command]
fn index_status(state: State<'_, AppState>) -> IndexStatus {
    state.index.status()
}

/// 在索引中检索文件。
///
/// 检索会遍历全量索引，标注 `async` 后由 Tauri 交给线程池执行，避免阻塞主线程。
#[tauri::command(async)]
fn search_files(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    query: SearchQuery,
) -> Vec<SearchHit> {
    // 集成点：搜索框里可以直接写语法，例如
    //   `ext:pdf size:>100mb modified:today dir: 报告`
    // parse_query 把语法 token 解析为结构化条件，剩余 token 作为关键词。
    // 前端显式传入的结构化字段优先（未被语法覆盖）。
    let parsed = search_engine::parse_query(&query.text);
    let merged = SearchQuery {
        text: parsed.text,
        scope: query.scope.or(parsed.scope),
        is_dir: query.is_dir.or(parsed.is_dir),
        ext: if query.ext.is_empty() {
            parsed.ext
        } else {
            query.ext
        },
        min_size: query.min_size.or(parsed.min_size),
        max_size: query.max_size.or(parsed.max_size),
        modified_after: query.modified_after.or(parsed.modified_after),
        limit: query.limit,
    };
    state.index.search_with_events(Some(&app), &merged)
}

// ---------------------------------------------------------------- AI

#[tauri::command]
async fn ai_chat(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    request_id: String,
    messages: Vec<AiMessage>,
    context: AiContext,
) -> Result<AiReply, String> {
    let ai = state.ai.clone();
    ai.chat(app, request_id, messages, context).await
}

#[tauri::command]
fn ai_chat_cancel(state: State<'_, AppState>, id: String) {
    state.ai.cancel(&id);
}

/// 用户确认写操作后继续一个挂起的 Agent run。
#[tauri::command]
async fn ai_agent_resume(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    run_id: String,
    request_id: String,
    decisions: Vec<AiApprovalDecision>,
) -> Result<AiReply, String> {
    let ai = state.ai.clone();
    ai.resume(app, request_id, run_id, decisions).await
}

/// 放弃一个等待审批的 run（切换会话 / 新建对话 / 关闭面板时调用）。
#[tauri::command]
fn ai_agent_cancel(state: State<'_, AppState>, run_id: String) {
    state.ai.cancel_run(&run_id);
}

/// 读取最近的 AI 写操作审计记录。
#[tauri::command]
fn ai_agent_audit(state: State<'_, AppState>, limit: usize) -> Vec<AiAuditEntry> {
    state.ai.audit_log(limit)
}

#[tauri::command]
async fn ai_list_models(provider: AiProvider) -> Result<Vec<AiModel>, String> {
    ai_agent::list_models(provider).await
}

#[tauri::command]
async fn ai_execute_tool(
    state: State<'_, AppState>,
    call: AiToolCall,
    approved: bool,
) -> Result<ToolOutcome, String> {
    let index = state.index.clone();
    tauri::async_runtime::spawn_blocking(move || ai_agent::execute_tool(&call, approved, &index))
        .await
        .map_err(|error| format!("AI 工具执行失败: {error}"))?
}

#[tauri::command]
fn ai_config_get(state: State<'_, AppState>) -> AiConfig {
    state.ai.config()
}

#[tauri::command]
fn ai_config_set(state: State<'_, AppState>, config: AiConfig) -> Result<(), String> {
    state.ai.set_config(config)
}

#[tauri::command]
async fn ai_test_connection(config: AiConfig) -> Result<String, String> {
    ai_agent::test_connection(config).await
}

#[tauri::command]
fn ai_conversations_list() -> Result<Vec<AiConversationSummary>, String> {
    persistence::ai_history::list()
}

#[tauri::command]
fn ai_conversation_get(id: String) -> Result<AiConversation, String> {
    persistence::ai_history::get(&id)
}

#[tauri::command]
fn ai_conversation_save(conversation: AiConversation) -> Result<(), String> {
    persistence::ai_history::save(&conversation)
}

#[tauri::command]
fn ai_conversation_rename(id: String, title: String) -> Result<(), String> {
    persistence::ai_history::rename(&id, &title)
}

#[tauri::command]
fn ai_conversation_delete(id: String) -> Result<(), String> {
    persistence::ai_history::delete(&id)
}

/// 用大模型把自然语言需求规划为一条定时任务草稿（离线时走规则解析兜底）。
#[tauri::command]
async fn ai_plan_task(
    state: State<'_, AppState>,
    prompt: String,
    context: AiContext,
) -> Result<TaskPlanReply, String> {
    let ai = state.ai.clone();
    Ok(ai.plan_task(prompt, context).await)
}

// ---------------------------------------------------------------- 定时任务

#[tauri::command]
fn task_list(state: State<'_, AppState>) -> Vec<ScheduledTask> {
    state.tasks.list()
}

#[tauri::command]
fn task_save(state: State<'_, AppState>, task: ScheduledTask) -> Result<ScheduledTask, String> {
    state.tasks.save(task)
}

#[tauri::command]
fn task_delete(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.tasks.delete(&id)
}

#[tauri::command]
fn task_set_enabled(state: State<'_, AppState>, id: String, enabled: bool) -> Result<(), String> {
    state.tasks.set_enabled(&id, enabled)
}

/// 立即运行一次任务，返回中文结果摘要。
///
/// 任务执行可能遍历整棵目录树，走后台线程避免阻塞 UI。
#[tauri::command]
async fn task_run_now(state: State<'_, AppState>, id: String) -> Result<String, String> {
    let tasks = state.tasks.clone();
    tauri::async_runtime::spawn_blocking(move || tasks.run_now(&id))
        .await
        .map_err(|error| format!("任务执行失败: {error}"))?
}

/// 预演（dry-run）：统计将命中的文件，不产生任何副作用。
///
/// 预演要遍历目录树，标注 `async` 后由 Tauri 交给线程池执行，避免阻塞主线程。
#[tauri::command(async)]
fn task_preview(state: State<'_, AppState>, action: TaskAction) -> TaskPreview {
    state.tasks.preview(&action)
}

// ---------------------------------------------------------------- 目录变更监听

/// 全量设置需要监听的目录集合（前端每次上报完整集合，幂等）。
///
/// 只接受本地盘符目录；网络 / 远程路径在 `watcher::WatchService` 内被过滤。
/// 变更经 250ms 防抖后以 `fs:changed` 事件上报。
#[tauri::command]
fn watch_dirs_set(state: State<'_, AppState>, paths: Vec<String>) {
    state.watcher.set_dirs(&paths);
}

// ---------------------------------------------------------------- 目录大小统计

/// 请求一批目录的递归内部大小（前端只上报详情视图当前可见的目录）。
///
/// 结果经 `fs:dir-size` 事件异步回填；已缓存且未过期的目录会立即回填。
#[tauri::command]
fn dir_size_request(app: tauri::AppHandle, state: State<'_, AppState>, paths: Vec<String>) {
    state.dir_sizes.request(&app, paths);
}

/// 使一批目录的大小缓存失效（目录内容变化时调用），下次请求会重新遍历。
#[tauri::command]
fn dir_size_invalidate(state: State<'_, AppState>, paths: Vec<String>) {
    state.dir_sizes.invalidate(&paths);
}

// ---------------------------------------------------------------- 意见反馈

/// 检查本机 GitHub CLI 是否可用并已登录（供反馈表单提示）。
#[tauri::command]
async fn feedback_auth_status() -> Result<FeedbackAuth, String> {
    tauri::async_runtime::spawn_blocking(feedback::auth_status)
        .await
        .map_err(|error| format!("反馈状态检查任务失败: {error}"))
}

/// 通过本机 GitHub CLI 把反馈提交为 GitHub issue，返回 issue 编号与链接。
#[tauri::command]
async fn feedback_submit(request: FeedbackRequest) -> Result<FeedbackCreated, String> {
    tauri::async_runtime::spawn_blocking(move || feedback::submit(&request))
        .await
        .map_err(|error| format!("反馈提交任务失败: {error}"))?
}

// ---------------------------------------------------------------- 开机自启动

/// 开机自启动（Windows 走 `HKCU\...\Run` 注册表项，由 tauri-plugin-autostart 管理）。
#[tauri::command]
fn autostart_get(app: tauri::AppHandle) -> Result<bool, String> {
    app.autolaunch().is_enabled().map_err(|e| e.to_string())
}

#[tauri::command]
fn autostart_set(app: tauri::AppHandle, enabled: bool) -> Result<(), String> {
    let manager = app.autolaunch();
    if enabled {
        manager.enable()
    } else {
        manager.disable()
    }
    .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------- 系统托盘

/// 主窗口标签，与 tauri.conf.json 中窗口配置对应。
const MAIN_WINDOW_LABEL: &str = "main";

/// 显示并聚焦主窗口（从托盘恢复）。
fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// 切换主窗口显示 / 隐藏（托盘左键单击）。
fn toggle_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
        if window.is_visible().unwrap_or(false) {
            let _ = window.hide();
        } else {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
    }
}

/// macOS 应用菜单：保留 App / 编辑 / 窗口菜单，但不注册默认菜单里的
/// 「File > Close Window（⌘W）」，避免它抢走应用内「关闭标签页」快捷键。
#[cfg(target_os = "macos")]
fn setup_macos_menu(app: &tauri::AppHandle) -> tauri::Result<()> {
    use tauri::menu::{Menu, PredefinedMenuItem, Submenu};

    let app_menu = Submenu::with_items(
        app,
        "Stelix",
        true,
        &[
            &PredefinedMenuItem::about(app, None, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::hide(app, None)?,
            &PredefinedMenuItem::hide_others(app, None)?,
            &PredefinedMenuItem::show_all(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::quit(app, None)?,
        ],
    )?;
    let edit_menu = Submenu::with_items(
        app,
        "编辑",
        true,
        &[
            &PredefinedMenuItem::undo(app, None)?,
            &PredefinedMenuItem::redo(app, None)?,
            &PredefinedMenuItem::separator(app)?,
            &PredefinedMenuItem::cut(app, None)?,
            &PredefinedMenuItem::copy(app, None)?,
            &PredefinedMenuItem::paste(app, None)?,
            &PredefinedMenuItem::select_all(app, None)?,
        ],
    )?;
    let window_menu = Submenu::with_items(
        app,
        "窗口",
        true,
        &[&PredefinedMenuItem::minimize(app, None)?],
    )?;
    let menu = Menu::with_items(app, &[&app_menu, &edit_menu, &window_menu])?;
    app.set_menu(menu)?;
    Ok(())
}

/// 构建系统托盘图标与菜单。
///
/// 交互约定：
/// - 左键单击：切换主窗口显示 / 隐藏。
/// - 右键菜单：「显示主窗口」恢复窗口，「退出」真正结束进程。
///
/// 图标复用应用默认窗口图标（bundle 的 `icon.ico`），无需额外资源。
fn setup_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    let show_item = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&show_item, &quit_item])?;

    let mut builder = TrayIconBuilder::with_id("main-tray")
        .tooltip("Stelix File Manager 星索")
        .menu(&menu)
        // 菜单只在右键弹出，左键留给「切换窗口」
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => show_main_window(app),
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }

    builder.build(app)?;
    Ok(())
}

// ---------------------------------------------------------------- 入口

/// 提权子进程入口：命令行含提权开关时执行一次文件操作并写结果，返回退出码。
///
/// 返回 `None` 表示普通启动，应继续走 [`run`]。**必须在 `run()` 之前调用**，
/// 否则提权子进程会创建单实例互斥体 / 窗口 / WebView2，与主实例冲突。
pub fn try_run_elevated_helper() -> Option<i32> {
    elevate::try_run_elevated_helper()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let context = tauri::generate_context!();
    // 数据 / 配置目录按 bundle identifier 派生（如 `%LOCALAPPDATA%\com.stelix.desktop`），
    // 与 NSIS 安装目录（`%LOCALAPPDATA%\Stelix`）区分开。必须在 `AppState::new()`
    // （会读取 AI 配置）之前初始化；dev 版 identifier 不同 → 数据天然隔离。
    persistence::init_dirs(&context.config().identifier);

    tauri::Builder::default()
        // macOS 使用自定义菜单（见 setup_macos_menu）：默认菜单的 ⌘W 会与
        // 应用内「关闭标签页」快捷键冲突。
        .enable_macos_default_menu(false)
        // single-instance 必须最先注册：在其余插件与 setup 之前拦截第二个实例，
        // 并让回调在「已运行的那个实例」里执行（Windows 上它会先交接前台权，
        // 使 set_focus 生效）。重复启动时把隐藏于托盘的窗口重新唤到前台。
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        // 开机自启动：注册时带上 `--autostart` 参数，供下方 setup 判断启动来源。
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ))
        .manage(AppState::new())
        .setup(|app| {
            #[cfg(windows)]
            drive_monitor::start(app.handle().clone());
            setup_tray(app.handle())?;
            #[cfg(target_os = "macos")]
            setup_macos_menu(app.handle())?;
            // 清扫提权临时目录里上次遗留的残留文件（进程被杀时可能留下）。
            elevate::sweep_stale_temp();
            // 窗口以 visible:false 创建：先切到最大化态再显示，
            // 避免出现「先默认尺寸、后最大化」的可见跳变。
            // 由开机自启拉起时（带 --autostart）不显示窗口，静默驻留托盘。
            let launched_by_autostart = std::env::args().any(|arg| arg == "--autostart");
            if let Some(window) = app.get_webview_window(MAIN_WINDOW_LABEL) {
                if !launched_by_autostart {
                    let _ = window.maximize();
                    let _ = window.show();
                }
            }
            // Windows 默认使用 goz；Everything 可在设置中切换。其他平台沿用本地内存索引。
            {
                let roots = persistence::load_index_roots().unwrap_or_else(default_index_roots);
                persistence::remove_index_cache_files();
                let index = std::sync::Arc::clone(&app.state::<AppState>().index);
                let backend = persistence::load_search_backend();
                index.set_search_backend(&backend);
                #[cfg(windows)]
                if backend == "everything" {
                    index.wait_for_everything(app.handle().clone(), roots);
                } else {
                    index.set_roots(roots);
                }
                #[cfg(not(windows))]
                {
                    let handle = app.handle().clone();
                    std::thread::spawn(move || {
                        index.start_scan(handle, roots);
                    });
                }
            }
            // 定时任务调度线程：每 20s 检查一次到期任务，跨平台。
            let tasks = std::sync::Arc::clone(&app.state::<AppState>().tasks);
            tasks.start_loop(app.handle().clone());
            // 目录变更监听：把 notify 事件防抖后以 `fs:changed` 上报给前端。
            let watcher = std::sync::Arc::clone(&app.state::<AppState>().watcher);
            watcher.start_flush_loop(app.handle().clone());
            Ok(())
        })
        .on_menu_event(|app, event| {
            // macOS / Linux 的上下文菜单是异步的：把选中项转成前端事件。
            // 托盘菜单使用自己的回调，id 不带 ctx: 前缀，不会命中这里。
            let id = event.id().as_ref();
            if let Some(action) = id.strip_prefix("ctx:") {
                let _ = app.emit("shell-menu:action", action.to_string());
            }
        })
        .on_window_event(|window, event| {
            // 关闭窗口默认最小化到系统托盘：阻止退出，改为隐藏窗口。
            // 真正退出走托盘菜单的「退出」（app.exit(0)），不走这里。
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .invoke_handler(tauri::generate_handler![
            create_zip,
            extract_archive,
            list_archive,
            extract_archive_preview_file,
            remove_archive_preview_file,
            list_dir,
            get_roots,
            eject_drive,
            filter_dir,
            cancel_filter,
            list_remote_dir,
            remote_transfer,
            discover_smb_neighbors,
            list_smb_shares,
            list_wsl_distros,
            save_remote_password,
            get_remote_password,
            delete_remote_password,
            save_remote_key_passphrase,
            get_remote_key_passphrase,
            delete_remote_key_passphrase,
            cloud_baidu_login,
            cloud_xunlei_login,
            cloud_xunlei_token_login,
            cloud_logout,
            ssh_connect,
            ssh_write,
            ssh_resize,
            ssh_close,
            fs_operation,
            fs_operation_elevated,
            fs_cancel,
            fs_check_conflicts,
            sync_scan,
            sync_execute,
            trash_list,
            trash_restore,
            trash_purge,
            trash_empty,
            get_file_icon,
            get_thumbnail,
            read_text_preview,
            save_image_edit,
            set_file_clipboard,
            get_file_clipboard,
            path_is_file,
            expand_path,
            open_in_terminal,
            show_item_properties,
            show_open_with,
            show_native_shell_menu,
            native_drag::start_file_drag,
            start_index,
            set_index_roots,
            retry_everything_index,
            set_search_backend,
            detect_search_backends,
            search_backend_download::search_backend_download_info,
            search_backend_download::download_search_backend,
            index_status,
            search_files,
            ai_chat,
            ai_chat_cancel,
            ai_agent_resume,
            ai_agent_cancel,
            ai_agent_audit,
            ai_list_models,
            ai_execute_tool,
            ai_config_get,
            ai_config_set,
            ai_test_connection,
            ai_conversations_list,
            ai_conversation_get,
            ai_conversation_save,
            ai_conversation_rename,
            ai_conversation_delete,
            ai_plan_task,
            task_list,
            task_save,
            task_delete,
            task_set_enabled,
            task_run_now,
            task_preview,
            watch_dirs_set,
            dir_size_request,
            dir_size_invalidate,
            feedback_auth_status,
            feedback_submit,
            autostart_get,
            autostart_set,
            updater::updater_check,
            updater::updater_download,
        ])
        .run(context)
        .expect("error while running tauri application");
}
