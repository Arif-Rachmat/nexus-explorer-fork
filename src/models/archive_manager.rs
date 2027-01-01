use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use flate2::Compression;
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    TarGz,
    TarBz2,
    TarXz,
    SevenZip,
}

impl ArchiveFormat {
    pub fn from_extension(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?.to_lowercase();

        if name.ends_with(".zip") {
            Some(ArchiveFormat::Zip)
        } else if name.ends_with(".tar.gz") || name.ends_with(".tgz") {
            Some(ArchiveFormat::TarGz)
        } else if name.ends_with(".tar.bz2") || name.ends_with(".tbz2") {
            Some(ArchiveFormat::TarBz2)
        } else if name.ends_with(".tar.xz") || name.ends_with(".txz") {
            Some(ArchiveFormat::TarXz)
        } else if name.ends_with(".7z") {
            Some(ArchiveFormat::SevenZip)
        } else {
            None
        }
    }

    pub fn extension(&self) -> &'static str {
        match self {
            ArchiveFormat::Zip => ".zip",
            ArchiveFormat::TarGz => ".tar.gz",
            ArchiveFormat::TarBz2 => ".tar.bz2",
            ArchiveFormat::TarXz => ".tar.xz",
            ArchiveFormat::SevenZip => ".7z",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            ArchiveFormat::Zip => "ZIP Archive",
            ArchiveFormat::TarGz => "TAR.GZ Archive",
            ArchiveFormat::TarBz2 => "TAR.BZ2 Archive",
            ArchiveFormat::TarXz => "TAR.XZ Archive",
            ArchiveFormat::SevenZip => "7-Zip Archive",
        }
    }
}

#[derive(Debug, Clone)]
pub struct CompressOptions {
    pub format: ArchiveFormat,
    pub compression_level: u8,
    pub password: Option<String>,
}

impl Default for CompressOptions {
    fn default() -> Self {
        Self {
            format: ArchiveFormat::Zip,
            compression_level: 6,
            password: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverwriteMode {
    Skip,
    Replace,
    ReplaceIfNewer,
}

#[derive(Debug, Clone)]
pub struct ExtractOptions {
    pub destination: PathBuf,
    pub password: Option<String>,
    pub overwrite: OverwriteMode,
}

#[derive(Debug, Clone)]
pub struct ArchiveEntry {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub compressed_size: u64,
    pub modified: Option<SystemTime>,
    pub is_encrypted: bool,
}

#[derive(Debug, Clone)]
pub struct ArchiveProgress {
    pub current_file: String,
    pub current_file_index: usize,
    pub total_files: usize,
    pub bytes_processed: u64,
    pub total_bytes: u64,
    pub percentage: f64,
}

impl ArchiveProgress {
    pub fn new(total_files: usize, total_bytes: u64) -> Self {
        Self {
            current_file: String::new(),
            current_file_index: 0,
            total_files,
            bytes_processed: 0,
            total_bytes,
            percentage: 0.0,
        }
    }

    pub fn update(&mut self, file: &str, index: usize, bytes: u64) {
        self.current_file = file.to_string();
        self.current_file_index = index;
        self.bytes_processed = bytes;
        if self.total_bytes > 0 {
            self.percentage = (bytes as f64 / self.total_bytes as f64) * 100.0;
        } else if self.total_files > 0 {
            self.percentage = (index as f64 / self.total_files as f64) * 100.0;
        }
    }
}

#[derive(Debug, Error)]
pub enum ArchiveError {
    #[error("Invalid archive: {0}")]
    InvalidArchive(String),

    #[error("Password required")]
    PasswordRequired,

    #[error("Wrong password")]
    WrongPassword,

    #[error("Extraction failed: {0}")]
    ExtractionFailed(String),

    #[error("Compression failed: {0}")]
    CompressionFailed(String),

    #[error("Unsupported format: {0}")]
    UnsupportedFormat(String),

    #[error("IO error: {0}")]
    IoError(#[from] io::Error),

    #[error("ZIP error: {0}")]
    ZipError(#[from] zip::result::ZipError),
}

// Check each existing component before applying overwrite policy. A lexical
// prefix alone cannot confine writes through an existing directory symlink.
fn extraction_path(root: &Path, name: &Path) -> io::Result<PathBuf> {
    use std::path::Component;
    let mut path = root.to_owned();
    for part in name.components() {
        match part {
            Component::CurDir => continue,
            Component::Normal(segment) => {
                #[cfg(windows)]
                if segment.to_string_lossy().contains(':') {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "Drive prefix or stream in entry",
                    ));
                }
                path.push(segment);
            }
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Invalid archive path",
                ))
            }
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Archive path crosses a symbolic link",
                ))
            }
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(path)
}

// Publish only after the decoder reaches EOF. A failed read must leave
// the previous file intact, including when it has other hard links.
fn publish_file(reader: &mut dyn Read, path: &Path, overwrite: OverwriteMode) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut staged = tempfile::NamedTempFile::new_in(parent)?;
    io::copy(reader, &mut staged)?;
    staged.flush()?;
    if overwrite == OverwriteMode::Skip {
        staged.persist_noclobber(path)?;
    } else {
        staged.persist(path)?;
    }
    Ok(())
}

fn seven_zip_time(entry: &sevenz_rust::SevenZArchiveEntry) -> Option<SystemTime> {
    if !entry.has_last_modified_date {
        return None;
    }
    let seconds = entry.last_modified_date.to_unix_time();
    let duration = std::time::Duration::from_secs(seconds.unsigned_abs());
    if seconds < 0 {
        SystemTime::UNIX_EPOCH.checked_sub(duration)
    } else {
        SystemTime::UNIX_EPOCH.checked_add(duration)
    }
}

pub struct ArchiveManager {
    supported_formats: Vec<ArchiveFormat>,
}

impl Default for ArchiveManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ArchiveManager {
    pub fn new() -> Self {
        Self {
            supported_formats: vec![
                ArchiveFormat::Zip,
                ArchiveFormat::TarGz,
                ArchiveFormat::SevenZip,
            ],
        }
    }

    pub fn supported_formats(&self) -> &[ArchiveFormat] {
        &self.supported_formats
    }

    pub fn is_archive(&self, path: &Path) -> bool {
        ArchiveFormat::from_extension(path).is_some()
    }

    pub fn list_contents(&self, archive_path: &Path) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        let format = ArchiveFormat::from_extension(archive_path).ok_or_else(|| {
            ArchiveError::UnsupportedFormat(
                archive_path
                    .extension()
                    .map(|e| e.to_string_lossy().to_string())
                    .unwrap_or_else(|| "unknown".to_string()),
            )
        })?;

        match format {
            ArchiveFormat::Zip => self.list_zip_contents(archive_path),
            ArchiveFormat::TarGz => self.list_tar_gz_contents(archive_path),
            ArchiveFormat::SevenZip => self.list_7z_contents(archive_path),
            _ => Err(ArchiveError::UnsupportedFormat(
                format.display_name().to_string(),
            )),
        }
    }

    fn list_zip_contents(&self, archive_path: &Path) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        let file = File::open(archive_path)?;
        let reader = BufReader::new(file);
        let mut archive = zip::ZipArchive::new(reader)?;

        let mut entries = Vec::with_capacity(archive.len());

        for i in 0..archive.len() {
            let file = archive.by_index(i)?;
            entries.push(ArchiveEntry {
                path: file.name().to_string(),
                is_dir: file.is_dir(),
                size: file.size(),
                compressed_size: file.compressed_size(),
                modified: file.last_modified().and_then(|dt| {
                    use std::time::{Duration, UNIX_EPOCH};
                    let secs = dt.to_time().map(|t| t.unix_timestamp() as u64).unwrap_or(0);
                    if secs > 0 {
                        Some(UNIX_EPOCH + Duration::from_secs(secs))
                    } else {
                        None
                    }
                }),
                is_encrypted: file.encrypted(),
            });
        }

        Ok(entries)
    }

    fn list_tar_gz_contents(&self, archive_path: &Path) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        let file = File::open(archive_path)?;
        let reader = BufReader::new(file);
        let decoder = GzDecoder::new(reader);
        let mut archive = tar::Archive::new(decoder);

        let mut entries = Vec::new();

        for entry_result in archive.entries()? {
            let entry = entry_result?;
            let header = entry.header();

            entries.push(ArchiveEntry {
                path: entry.path()?.to_string_lossy().to_string(),
                is_dir: header.entry_type().is_dir(),
                size: header.size()?,
                compressed_size: header.size()?,
                modified: header.mtime().ok().map(|secs| {
                    use std::time::{Duration, UNIX_EPOCH};
                    UNIX_EPOCH + Duration::from_secs(secs)
                }),
                is_encrypted: false,
            });
        }

        Ok(entries)
    }

    fn list_7z_contents(&self, archive_path: &Path) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        let archive = sevenz_rust::Archive::open(archive_path)
            .map_err(|e| ArchiveError::InvalidArchive(e.to_string()))?;
        Ok(archive
            .files
            .iter()
            .enumerate()
            .map(|(i, entry)| {
                let encrypted = archive
                    .stream_map
                    .file_folder_index
                    .get(i)
                    .copied()
                    .flatten()
                    .and_then(|index| archive.folders.get(index))
                    .is_some_and(|folder| {
                        folder.coders.iter().any(|coder| {
                            coder.decompression_method_id()
                                == sevenz_rust::SevenZMethod::ID_AES256SHA256
                        })
                    });
                ArchiveEntry {
                    path: entry.name().to_string(),
                    is_dir: entry.is_directory(),
                    size: entry.size(),
                    compressed_size: entry.compressed_size,
                    modified: seven_zip_time(entry),
                    is_encrypted: encrypted,
                }
            })
            .collect())
    }

    pub fn get_total_uncompressed_size(&self, entries: &[ArchiveEntry]) -> u64 {
        entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum()
    }

    pub fn compress<F>(
        &self,
        paths: &[PathBuf],
        output: &Path,
        options: &CompressOptions,
        progress_callback: F,
    ) -> Result<(), ArchiveError>
    where
        F: Fn(ArchiveProgress),
    {
        match options.format {
            ArchiveFormat::Zip => self.compress_zip(paths, output, options, progress_callback),
            ArchiveFormat::TarGz => self.compress_tar_gz(paths, output, options, progress_callback),
            ArchiveFormat::SevenZip => self.compress_7z(paths, output, options, progress_callback),
            _ => Err(ArchiveError::UnsupportedFormat(
                options.format.display_name().to_string(),
            )),
        }
    }

    fn collect_files(&self, paths: &[PathBuf]) -> io::Result<Vec<(PathBuf, PathBuf)>> {
        let mut files = Vec::new();

        for path in paths {
            if path.is_file() {
                let name = path
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| path.clone());
                files.push((path.clone(), name));
            } else if path.is_dir() {
                let base_name = path
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| PathBuf::from("archive"));
                self.collect_dir_files(path, &base_name, &mut files)?;
            }
        }

        Ok(files)
    }

    fn collect_dir_files(
        &self,
        dir: &Path,
        base: &Path,
        files: &mut Vec<(PathBuf, PathBuf)>,
    ) -> io::Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let relative = base.join(entry.file_name());

            if path.is_file() {
                files.push((path, relative));
            } else if path.is_dir() {
                self.collect_dir_files(&path, &relative, files)?;
            }
        }
        Ok(())
    }

    fn compress_zip<F>(
        &self,
        paths: &[PathBuf],
        output: &Path,
        options: &CompressOptions,
        progress_callback: F,
    ) -> Result<(), ArchiveError>
    where
        F: Fn(ArchiveProgress),
    {
        let files = self.collect_files(paths)?;
        let total_bytes: u64 = files
            .iter()
            .filter_map(|(p, _)| fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();

        let mut progress = ArchiveProgress::new(files.len(), total_bytes);

        let file = File::create(output)?;
        let writer = BufWriter::new(file);
        let mut zip = zip::ZipWriter::new(writer);

        let zip_options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .compression_level(Some(options.compression_level as i64));

        let mut bytes_written = 0u64;

        for (index, (source_path, archive_path)) in files.iter().enumerate() {
            let archive_name = archive_path.to_string_lossy();
            progress.update(&archive_name, index, bytes_written);
            progress_callback(progress.clone());

            zip.start_file(&*archive_name, zip_options)?;

            let mut source_file = File::open(source_path)?;
            let mut buffer = vec![0u8; 8192];

            loop {
                let bytes_read = source_file.read(&mut buffer)?;
                if bytes_read == 0 {
                    break;
                }
                zip.write_all(&buffer[..bytes_read])?;
                bytes_written += bytes_read as u64;
            }
        }

        zip.finish()?;

        progress.update("Complete", files.len(), total_bytes);
        progress.percentage = 100.0;
        progress_callback(progress);

        Ok(())
    }

    fn compress_tar_gz<F>(
        &self,
        paths: &[PathBuf],
        output: &Path,
        options: &CompressOptions,
        progress_callback: F,
    ) -> Result<(), ArchiveError>
    where
        F: Fn(ArchiveProgress),
    {
        let files = self.collect_files(paths)?;
        let total_bytes: u64 = files
            .iter()
            .filter_map(|(p, _)| fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();

        let mut progress = ArchiveProgress::new(files.len(), total_bytes);

        let file = File::create(output)?;
        let writer = BufWriter::new(file);
        let level = match options.compression_level {
            0..=3 => Compression::fast(),
            4..=6 => Compression::default(),
            _ => Compression::best(),
        };
        let encoder = GzEncoder::new(writer, level);
        let mut tar = tar::Builder::new(encoder);

        let mut bytes_written = 0u64;

        for (index, (source_path, archive_path)) in files.iter().enumerate() {
            let archive_name = archive_path.to_string_lossy();
            progress.update(&archive_name, index, bytes_written);
            progress_callback(progress.clone());

            let metadata = fs::metadata(source_path)?;
            bytes_written += metadata.len();

            tar.append_path_with_name(source_path, archive_path)
                .map_err(|e| ArchiveError::CompressionFailed(e.to_string()))?;
        }

        tar.finish()?;

        progress.update("Complete", files.len(), total_bytes);
        progress.percentage = 100.0;
        progress_callback(progress);

        Ok(())
    }

    fn compress_7z<F>(
        &self,
        paths: &[PathBuf],
        output: &Path,
        _options: &CompressOptions,
        progress_callback: F,
    ) -> Result<(), ArchiveError>
    where
        F: Fn(ArchiveProgress),
    {
        let files = self.collect_files(paths)?;
        let total_bytes: u64 = files
            .iter()
            .filter_map(|(p, _)| fs::metadata(p).ok())
            .map(|m| m.len())
            .sum();

        let mut progress = ArchiveProgress::new(files.len(), total_bytes);
        progress_callback(progress.clone());

        let temp_dir = std::env::temp_dir().join(format!("nexus_7z_{}", std::process::id()));
        fs::create_dir_all(&temp_dir)?;

        let mut bytes_copied = 0u64;

        for (index, (source_path, archive_path)) in files.iter().enumerate() {
            let dest_path = temp_dir.join(archive_path);

            if let Some(parent) = dest_path.parent() {
                fs::create_dir_all(parent)?;
            }

            fs::copy(source_path, &dest_path)?;

            let metadata = fs::metadata(source_path)?;
            bytes_copied += metadata.len();

            progress.update(&archive_path.to_string_lossy(), index, bytes_copied);
            progress_callback(progress.clone());
        }

        sevenz_rust::compress_to_path(&temp_dir, output)
            .map_err(|e| ArchiveError::CompressionFailed(e.to_string()))?;

        let _ = fs::remove_dir_all(&temp_dir);

        progress.update("Complete", files.len(), total_bytes);
        progress.percentage = 100.0;
        progress_callback(progress);

        Ok(())
    }

    pub fn extract<F>(
        &self,
        archive_path: &Path,
        options: &ExtractOptions,
        progress_callback: F,
    ) -> Result<(), ArchiveError>
    where
        F: Fn(ArchiveProgress),
    {
        let format = ArchiveFormat::from_extension(archive_path).ok_or_else(|| {
            ArchiveError::UnsupportedFormat(
                archive_path
                    .extension()
                    .map(|e| e.to_string_lossy().to_string())
                    .unwrap_or_else(|| "unknown".to_string()),
            )
        })?;

        fs::create_dir_all(&options.destination)?;

        match format {
            ArchiveFormat::Zip => self.extract_zip(archive_path, options, progress_callback),
            ArchiveFormat::TarGz => self.extract_tar_gz(archive_path, options, progress_callback),
            ArchiveFormat::SevenZip => self.extract_7z(archive_path, options, progress_callback),
            _ => Err(ArchiveError::UnsupportedFormat(
                format.display_name().to_string(),
            )),
        }
    }

    fn extract_zip<F>(
        &self,
        archive_path: &Path,
        options: &ExtractOptions,
        progress_callback: F,
    ) -> Result<(), ArchiveError>
    where
        F: Fn(ArchiveProgress),
    {
        let file = File::open(archive_path)?;
        let reader = BufReader::new(file);
        let mut archive = zip::ZipArchive::new(reader)?;

        let total_files = archive.len();
        let mut total_bytes: u64 = 0;
        for i in 0..total_files {
            if let Ok(f) = archive.by_index(i) {
                total_bytes += f.size();
            }
        }

        let mut progress = ArchiveProgress::new(total_files, total_bytes);
        let mut bytes_extracted = 0u64;

        for i in 0..total_files {
            let mut file = archive.by_index(i)?;
            let file_name = file.name().to_string();

            progress.update(&file_name, i, bytes_extracted);
            progress_callback(progress.clone());

            if file.encrypted() {
                return Err(ArchiveError::PasswordRequired);
            }

            let out_path = extraction_path(&options.destination, Path::new(&file_name))?;

            if out_path.exists() {
                match options.overwrite {
                    OverwriteMode::Skip => {
                        bytes_extracted += file.size();
                        continue;
                    }
                    OverwriteMode::ReplaceIfNewer => {
                        if let (Ok(existing_meta), Some(archive_time)) =
                            (fs::metadata(&out_path), file.last_modified())
                        {
                            if let Ok(existing_time) = existing_meta.modified() {
                                use std::time::{Duration, UNIX_EPOCH};
                                let archive_secs = archive_time
                                    .to_time()
                                    .map(|t| t.unix_timestamp() as u64)
                                    .unwrap_or(0);
                                let archive_system_time =
                                    UNIX_EPOCH + Duration::from_secs(archive_secs);
                                if existing_time >= archive_system_time {
                                    bytes_extracted += file.size();
                                    continue;
                                }
                            }
                        }
                    }
                    OverwriteMode::Replace => {}
                }
            }

            if file.is_dir() {
                fs::create_dir_all(&out_path)?;
            } else {
                publish_file(&mut file, &out_path, options.overwrite)?;
            }

            bytes_extracted += file.size();
        }

        progress.update("Complete", total_files, total_bytes);
        progress.percentage = 100.0;
        progress_callback(progress);

        Ok(())
    }

    fn extract_tar_gz<F>(
        &self,
        archive_path: &Path,
        options: &ExtractOptions,
        progress_callback: F,
    ) -> Result<(), ArchiveError>
    where
        F: Fn(ArchiveProgress),
    {
        let file = File::open(archive_path)?;
        let reader = BufReader::new(file);
        let decoder = GzDecoder::new(reader);
        let mut archive = tar::Archive::new(decoder);

        let entries_info: Vec<(String, u64, bool)> = archive
            .entries()?
            .filter_map(|e| e.ok())
            .map(|e| {
                let path = e
                    .path()
                    .ok()
                    .map(|p| p.to_string_lossy().to_string())
                    .unwrap_or_default();
                let size = e.header().size().unwrap_or(0);
                let is_dir = e.header().entry_type().is_dir();
                (path, size, is_dir)
            })
            .collect();

        let total_files = entries_info.len();
        let total_bytes: u64 = entries_info.iter().map(|(_, s, _)| *s).sum();

        let file = File::open(archive_path)?;
        let reader = BufReader::new(file);
        let decoder = GzDecoder::new(reader);
        let mut archive = tar::Archive::new(decoder);

        let mut progress = ArchiveProgress::new(total_files, total_bytes);
        let mut bytes_extracted = 0u64;

        for (index, entry_result) in archive.entries()?.enumerate() {
            let mut entry = entry_result?;
            let path = entry.path()?.to_string_lossy().to_string();
            let size = entry.header().size().unwrap_or(0);

            progress.update(&path, index, bytes_extracted);
            progress_callback(progress.clone());

            let out_path = extraction_path(&options.destination, &entry.path()?)?;

            if out_path.exists() {
                match options.overwrite {
                    OverwriteMode::Skip => {
                        bytes_extracted += size;
                        continue;
                    }
                    OverwriteMode::ReplaceIfNewer => {
                        if let (Ok(existing_meta), Ok(archive_mtime)) =
                            (fs::metadata(&out_path), entry.header().mtime())
                        {
                            if let Ok(existing_time) = existing_meta.modified() {
                                use std::time::{Duration, UNIX_EPOCH};
                                let archive_system_time =
                                    UNIX_EPOCH + Duration::from_secs(archive_mtime);
                                if existing_time >= archive_system_time {
                                    bytes_extracted += size;
                                    continue;
                                }
                            }
                        }
                    }
                    OverwriteMode::Replace => {}
                }
            }

            if !entry.unpack_in(&options.destination)? {
                return Err(ArchiveError::InvalidArchive(path));
            }

            bytes_extracted += size;
        }

        progress.update("Complete", total_files, total_bytes);
        progress.percentage = 100.0;
        progress_callback(progress);

        Ok(())
    }

    fn extract_7z<F>(
        &self,
        archive_path: &Path,
        options: &ExtractOptions,
        progress_callback: F,
    ) -> Result<(), ArchiveError>
    where
        F: Fn(ArchiveProgress),
    {
        let entries = self.list_7z_contents(archive_path)?;
        let total_files = entries.len();
        let total_bytes: u64 = entries.iter().map(|e| e.size).sum();

        let mut progress = ArchiveProgress::new(total_files, total_bytes);
        progress_callback(progress.clone());

        let mut current_index = 0usize;
        let mut bytes_extracted = 0u64;

        sevenz_rust::decompress_file_with_extract_fn(
            archive_path,
            &options.destination,
            |entry, reader, _| {
                let file_name = entry.name();
                progress.update(file_name, current_index, bytes_extracted);
                progress_callback(progress.clone());

                let out_path = extraction_path(&options.destination, Path::new(file_name))?;
                let skip = match options.overwrite {
                    OverwriteMode::Replace => false,
                    OverwriteMode::Skip => out_path.try_exists()?,
                    OverwriteMode::ReplaceIfNewer if out_path.try_exists()? => {
                        let existing = fs::metadata(&out_path)?.modified()?;
                        seven_zip_time(entry).is_none_or(|modified| modified <= existing)
                    }
                    OverwriteMode::ReplaceIfNewer => false,
                };
                if skip {
                    io::copy(reader, &mut io::sink())?;
                    bytes_extracted += entry.size();
                    current_index += 1;
                    return Ok(true);
                }

                if entry.is_directory() {
                    fs::create_dir_all(&out_path)?;
                } else {
                    publish_file(reader, &out_path, options.overwrite)?;
                }

                bytes_extracted += entry.size();
                current_index += 1;
                Ok(true)
            },
        )
        .map_err(|e| ArchiveError::ExtractionFailed(e.to_string()))?;

        progress.update("Complete", total_files, total_bytes);
        progress.percentage = 100.0;
        progress_callback(progress);

        Ok(())
    }

    pub fn extract_file(
        &self,
        archive_path: &Path,
        file_path: &str,
        destination: &Path,
    ) -> Result<(), ArchiveError> {
        let format = ArchiveFormat::from_extension(archive_path)
            .ok_or_else(|| ArchiveError::UnsupportedFormat("unknown".to_string()))?;

        match format {
            ArchiveFormat::Zip => self.extract_zip_file(archive_path, file_path, destination),
            _ => Err(ArchiveError::UnsupportedFormat(
                "Single file extraction only supported for ZIP".to_string(),
            )),
        }
    }

    fn extract_zip_file(
        &self,
        archive_path: &Path,
        file_path: &str,
        destination: &Path,
    ) -> Result<(), ArchiveError> {
        let file = File::open(archive_path)?;
        let reader = BufReader::new(file);
        let mut archive = zip::ZipArchive::new(reader)?;

        let mut zip_file = archive.by_name(file_path)?;

        publish_file(&mut zip_file, destination, OverwriteMode::Replace)?;
        Ok(())
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    #[test]
    fn confine_entries_to_destination() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(
            extraction_path(root, Path::new("./a/b")).unwrap(),
            root.join("a/b")
        );
        #[cfg(windows)]
        for name in ["folder/C:/other", "file:stream"] {
            assert!(extraction_path(root, Path::new(name)).is_err());
        }
        for name in ["../other", "a/../../other", "/other"] {
            assert!(extraction_path(root, Path::new(name)).is_err());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(root, root.join("link")).unwrap();
            assert!(extraction_path(root, Path::new("link/file")).is_err());
        }
    }
}

#[test]
fn failed_decode_keeps_previous_file() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("original");
    fs::write(&path, b"original").unwrap();
    struct Failed;
    impl Read for Failed {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::InvalidData, "decode failed"))
        }
    }
    let mut stream = b"partial".as_slice().chain(Failed);
    assert!(publish_file(&mut stream, &path, OverwriteMode::Replace).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"original");
    assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
}
