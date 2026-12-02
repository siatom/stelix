//! Local archive creation and extraction.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use serde::Serialize;
use zip::write::SimpleFileOptions;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchivePreviewEntry {
    pub path: String,
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchivePreviewFile {
    pub id: String,
    pub path: String,
}

const MAX_PREVIEW_ENTRIES: usize = 10_000;

pub fn list(path: &str) -> Result<Vec<ArchivePreviewEntry>, String> {
    let archive_path = Path::new(path);
    let name = archive_path
        .file_name()
        .ok_or("无效的压缩包路径")?
        .to_string_lossy();
    let lower = name.to_ascii_lowercase();
    let suffix = [
        ".tar.gz", ".tgz", ".tar.bz2", ".tbz2", ".tbz", ".tar.xz", ".txz", ".tar.zst", ".tzst",
        ".zip", ".tar", ".rar", ".7z", ".bz2", ".gz", ".xz", ".zst",
    ]
    .iter()
    .find(|suffix| lower.ends_with(**suffix))
    .ok_or("暂不支持此压缩格式")?;
    if suffix == &".zip" {
        let file = File::open(archive_path).map_err(|e| format!("打开压缩包失败：{e}"))?;
        let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("读取 ZIP 失败：{e}"))?;
        let mut entries = Vec::with_capacity(zip.len().min(MAX_PREVIEW_ENTRIES));
        for index in 0..zip.len().min(MAX_PREVIEW_ENTRIES) {
            let item = zip
                .by_index(index)
                .map_err(|e| format!("读取 ZIP 条目失败：{e}"))?;
            entries.push(ArchivePreviewEntry {
                path: item.name().replace('\\', "/"),
                size: item.size(),
                is_dir: item.is_dir(),
            });
        }
        return Ok(entries);
    }
    if !matches!(*suffix, ".tar.gz" | ".tgz" | ".tar") {
        return list_universal(path);
    }
    let file = File::open(archive_path).map_err(|e| format!("打开压缩包失败：{e}"))?;
    let reader: Box<dyn Read> = if lower.ends_with(".gz") || lower.ends_with(".tgz") {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    let mut tar = tar::Archive::new(reader);
    let raw = tar.entries().map_err(|e| format!("读取 TAR 失败：{e}"))?;
    let mut entries = Vec::new();
    for entry in raw.take(MAX_PREVIEW_ENTRIES) {
        let entry = entry.map_err(|e| format!("读取 TAR 条目失败：{e}"))?;
        let path = entry
            .path()
            .map_err(|e| format!("读取 TAR 路径失败：{e}"))?
            .to_string_lossy()
            .replace('\\', "/");
        let kind = entry.header().entry_type();
        entries.push(ArchivePreviewEntry {
            path,
            size: entry.header().size().unwrap_or(0),
            is_dir: kind.is_dir(),
        });
    }
    Ok(entries)
}

fn list_universal(path: &str) -> Result<Vec<ArchivePreviewEntry>, String> {
    use unarc_rs::unified::ArchiveFormat;
    let mut archive = ArchiveFormat::open_path(path).map_err(|e| format!("打开压缩包失败：{e}"))?;
    let mut entries = Vec::new();
    for item in archive.entries_iter().take(MAX_PREVIEW_ENTRIES) {
        let item = item.map_err(|e| format!("读取压缩包条目失败：{e}"))?;
        entries.push(ArchivePreviewEntry {
            path: item.name().replace('\\', "/"),
            size: item.original_size(),
            is_dir: item.is_directory(),
        });
    }
    Ok(entries)
}

pub fn create_zip(paths: &[String]) -> Result<String, String> {
    if paths.is_empty() {
        return Err("请选择要压缩的文件或文件夹".into());
    }
    let sources: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
    let first = sources.first().ok_or("没有可压缩的文件")?;
    let parent = first.parent().ok_or("无法确定压缩包保存位置")?;
    let stem = first.file_name().ok_or("无效的文件名")?.to_string_lossy();
    let output = parent.join(format!("{stem}.zip"));
    if output.exists() {
        return Err(format!("目标文件已存在：{}", output.display()));
    }
    let file = File::create(&output).map_err(|e| format!("创建压缩包失败：{e}"))?;
    let mut writer = zip::ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    let result = (|| {
        for source in &sources {
            let name = source.file_name().ok_or("无效的文件名")?.to_string_lossy();
            add_path(&mut writer, source, Path::new(&*name), options)?;
        }
        writer
            .finish()
            .map_err(|e| format!("完成压缩包失败：{e}"))?;
        Ok::<(), String>(())
    })();
    if let Err(error) = result {
        let _ = fs::remove_file(&output);
        return Err(error);
    }
    Ok(output.to_string_lossy().into_owned())
}

fn add_path<W: Write + std::io::Seek>(
    writer: &mut zip::ZipWriter<W>,
    source: &Path,
    archive_path: &Path,
    options: SimpleFileOptions,
) -> Result<(), String> {
    let metadata =
        fs::symlink_metadata(source).map_err(|e| format!("读取 {} 失败：{e}", source.display()))?;
    if metadata.file_type().is_symlink() {
        return Ok(());
    }
    if metadata.is_dir() {
        let dir_name = format!("{}/", archive_path.to_string_lossy().replace('\\', "/"));
        writer
            .add_directory(dir_name, options)
            .map_err(|e| format!("写入目录失败：{e}"))?;
        for item in fs::read_dir(source).map_err(|e| format!("读取目录失败：{e}"))? {
            let item = item.map_err(|e| format!("读取目录项失败：{e}"))?;
            add_path(
                writer,
                &item.path(),
                &archive_path.join(item.file_name()),
                options,
            )?;
        }
    } else if metadata.is_file() {
        writer
            .start_file(archive_path.to_string_lossy().replace('\\', "/"), options)
            .map_err(|e| format!("写入文件失败：{e}"))?;
        let mut file = File::open(source).map_err(|e| format!("打开文件失败：{e}"))?;
        std::io::copy(&mut file, writer).map_err(|e| format!("压缩文件失败：{e}"))?;
    }
    Ok(())
}

pub fn extract(path: &str) -> Result<String, String> {
    let archive = Path::new(path);
    let name = archive
        .file_name()
        .ok_or("无效的压缩包路径")?
        .to_string_lossy();
    let lower = name.to_ascii_lowercase();
    let suffix = [
        ".tar.bz2", ".tbz2", ".tbz", ".tar.gz", ".tgz", ".tar.xz", ".txz", ".tar.zst", ".tzst",
        ".zip", ".tar", ".rar", ".7z", ".bz2", ".gz", ".xz", ".zst",
    ]
    .iter()
    .find(|suffix| lower.ends_with(**suffix))
    .ok_or("暂不支持此压缩格式")?;
    let stem = &name[..name.len() - suffix.len()];
    let parent = archive.parent().ok_or("无法确定解压位置")?;
    let target = parent.join(stem);
    if target.exists() {
        return Err(format!("目标目录已存在：{}", target.display()));
    }
    fs::create_dir(&target).map_err(|e| format!("创建解压目录失败：{e}"))?;
    let result = extract_into(archive, &target, &lower);
    if result.is_err() {
        let _ = fs::remove_dir_all(&target);
    }
    result?;
    Ok(target.to_string_lossy().into_owned())
}

fn extract_into(archive: &Path, target: &Path, lower: &str) -> Result<(), String> {
    if lower.ends_with(".zip") {
        let file = File::open(archive).map_err(|e| format!("打开压缩包失败：{e}"))?;
        let mut zip = zip::ZipArchive::new(file).map_err(|e| format!("读取 ZIP 失败：{e}"))?;
        for i in 0..zip.len() {
            let mut item = zip
                .by_index(i)
                .map_err(|e| format!("读取 ZIP 条目失败：{e}"))?;
            let Some(relative) = item.enclosed_name().map(PathBuf::from) else {
                continue;
            };
            let output = target.join(relative);
            if item.is_dir() {
                fs::create_dir_all(&output).map_err(|e| format!("创建目录失败：{e}"))?;
            } else {
                if let Some(parent) = output.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
                }
                let mut out = File::create(output).map_err(|e| format!("创建文件失败：{e}"))?;
                std::io::copy(&mut item, &mut out).map_err(|e| format!("解压文件失败：{e}"))?;
            }
        }
        return Ok(());
    }
    if !(lower.ends_with(".tar") || lower.ends_with(".tar.gz") || lower.ends_with(".tgz")) {
        return extract_universal(archive, target);
    }
    let file = File::open(archive).map_err(|e| format!("打开压缩包失败：{e}"))?;
    let reader: Box<dyn Read> = if lower.ends_with(".gz") || lower.ends_with(".tgz") {
        Box::new(flate2::read::GzDecoder::new(file))
    } else {
        Box::new(file)
    };
    tar::Archive::new(reader)
        .unpack(target)
        .map_err(|e| format!("解压 TAR 失败：{e}"))
}

fn extract_universal(path: &Path, target: &Path) -> Result<(), String> {
    use unarc_rs::{unified::ArchiveFormat, ArchiveEntryKind};
    let mut archive = ArchiveFormat::open_path(path.to_string_lossy().as_ref())
        .map_err(|e| format!("打开压缩包失败：{e}"))?;
    while let Some(entry) = archive
        .next_entry()
        .map_err(|e| format!("读取压缩包条目失败：{e}"))?
    {
        let Some(relative) = safe_entry_path(entry.name()) else {
            archive
                .skip(&entry)
                .map_err(|e| format!("跳过不安全条目失败：{e}"))?;
            continue;
        };
        let output = target.join(relative);
        match entry.kind() {
            ArchiveEntryKind::Directory => {
                fs::create_dir_all(&output).map_err(|e| format!("创建目录失败：{e}"))?;
                archive
                    .skip(&entry)
                    .map_err(|e| format!("跳过目录失败：{e}"))?;
            }
            ArchiveEntryKind::File => {
                if let Some(parent) = output.parent() {
                    fs::create_dir_all(parent).map_err(|e| format!("创建目录失败：{e}"))?;
                }
                let mut file = File::create(output).map_err(|e| format!("创建文件失败：{e}"))?;
                archive
                    .read_to(&entry, &mut file)
                    .map_err(|e| format!("解压文件失败：{e}"))?;
            }
            _ => archive
                .skip(&entry)
                .map_err(|e| format!("跳过特殊文件失败：{e}"))?,
        }
    }
    Ok(())
}

pub fn extract_preview_file(
    archive_path: &str,
    entry_path: &str,
) -> Result<ArchivePreviewFile, String> {
    use unarc_rs::{unified::ArchiveFormat, ArchiveEntryKind};
    let requested = entry_path
        .replace('\\', "/")
        .trim_start_matches("./")
        .to_string();
    let mut archive =
        ArchiveFormat::open_path(archive_path).map_err(|e| format!("打开压缩包失败：{e}"))?;
    while let Some(entry) = archive
        .next_entry()
        .map_err(|e| format!("读取压缩包条目失败：{e}"))?
    {
        let name = entry
            .name()
            .replace('\\', "/")
            .trim_start_matches("./")
            .to_string();
        if name != requested || !matches!(entry.kind(), ArchiveEntryKind::File) {
            archive
                .skip(&entry)
                .map_err(|e| format!("跳过压缩包条目失败：{e}"))?;
            continue;
        }
        let id = uuid::Uuid::new_v4().to_string();
        let cache_dir = std::env::temp_dir().join("stelix").join("archive-preview");
        fs::create_dir_all(&cache_dir).map_err(|e| format!("创建预览缓存失败：{e}"))?;
        prune_preview_cache(&cache_dir);
        let extension = Path::new(&requested)
            .extension()
            .and_then(|value| value.to_str())
            .filter(|value| {
                !value.is_empty()
                    && value.len() <= 16
                    && value.chars().all(|ch| ch.is_ascii_alphanumeric())
            })
            .unwrap_or("");
        let output = cache_dir.join(if extension.is_empty() {
            id.clone()
        } else {
            format!("{id}.{extension}")
        });
        let mut file = File::create(&output).map_err(|e| format!("创建预览文件失败：{e}"))?;
        if let Err(error) = archive.read_to(&entry, &mut file) {
            let _ = fs::remove_file(&output);
            return Err(format!("读取压缩包内文件失败：{error}"));
        }
        return Ok(ArchivePreviewFile {
            id,
            path: output.to_string_lossy().into_owned(),
        });
    }
    Err("压缩包内找不到这个文件".into())
}

fn prune_preview_cache(cache_dir: &Path) {
    let Ok(entries) = fs::read_dir(cache_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if modified
            .elapsed()
            .is_ok_and(|age| age.as_secs() > 24 * 60 * 60)
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

pub fn remove_preview_file(id: &str) -> Result<(), String> {
    if id.len() != 36
        || !id
            .chars()
            .all(|character| character.is_ascii_hexdigit() || character == '-')
    {
        return Err("无效的预览缓存标识".into());
    }
    let cache_dir = std::env::temp_dir().join("stelix").join("archive-preview");
    if !cache_dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(cache_dir).map_err(|e| format!("读取预览缓存失败：{e}"))? {
        let entry = entry.map_err(|e| format!("读取预览缓存文件失败：{e}"))?;
        if entry.file_name().to_string_lossy().starts_with(id) {
            fs::remove_file(entry.path()).map_err(|e| format!("清理预览缓存失败：{e}"))?;
        }
    }
    Ok(())
}

fn safe_entry_path(name: &str) -> Option<PathBuf> {
    let normalized = name.replace('\\', "/");
    let mut path = PathBuf::new();
    for component in Path::new(&normalized).components() {
        match component {
            std::path::Component::Normal(part) => path.push(part),
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    (!path.as_os_str().is_empty()).then_some(path)
}
