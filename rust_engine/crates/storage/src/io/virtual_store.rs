// Copyright(C) 2026 InfiniFlow, Inc. All rights reserved.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! File access layer — the counterpart of the reference's `VirtualStore`
//! (`src/storage/io/virtual_store.cppm` / `virtual_store_impl.cpp`).
//!
//! The C++ build has one `VirtualStore` with a local and an object-store
//! backend. In Rust local files are plain `std::fs` operations, and the
//! object-store path lives in [`crate::s3`]; this module covers the local
//! semantics the unit tests pin (open/append/read, directory management,
//! rename, truncate, merge, cleanup and the restore snapshot compression
//! format).
//!
//! C++: `src/storage/io/virtual_store_impl.cpp:38` (`String2StorageType`) and
//! `:81` (`ToString(StorageType)`).

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use ::common::{Error, Result};

/// C++: `StorageType` (`src/storage/io/virtual_store.cppm`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StorageType {
    #[default]
    Local,
    Minio,
    AwsS3,
    AzureBlob,
    Gcs,
    Oss,
    Cos,
    Obs,
    Hdfs,
    Nfs,
    Invalid,
}

/// C++: `String2StorageType` (`virtual_store_impl.cpp:38`). Only `local` and
/// `minio` have a dedicated type in the reference; every other cloud name maps
/// to `kLocal` until its backend is enabled.
pub fn string_to_storage_type(storage_type: &str) -> StorageType {
    match storage_type {
        "local" => StorageType::Local,
        "minio" => StorageType::Minio,
        "aws_s3" | "azure_blob" | "gcs" | "oss" | "cos" | "obs" | "hdfs" | "nfs" => {
            StorageType::Local
        }
        _ => StorageType::Invalid,
    }
}

impl StorageType {
    /// C++: `ToString(StorageType)` (`virtual_store_impl.cpp:81`).
    pub fn as_str(self) -> &'static str {
        match self {
            StorageType::Local => "local",
            StorageType::Minio => "minio",
            StorageType::AwsS3 => "aws s3",
            StorageType::AzureBlob => "azure blob",
            StorageType::Gcs => "google cloud storage",
            StorageType::Oss => "aliyun object storage service",
            StorageType::Cos => "tencent cloud object storage",
            StorageType::Obs => "huawei object storage service",
            StorageType::Hdfs => "hadoop file system",
            StorageType::Nfs => "network file system",
            StorageType::Invalid => "invalid",
        }
    }
}

/// C++: `FileAccessMode` (`src/storage/io/local_file_handle.cppm`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileAccessMode {
    Read,
    Write,
    Append,
}

/// An open file handle, the counterpart of the reference's `LocalFileHandle`.
#[derive(Debug)]
pub struct FileHandle {
    path: PathBuf,
    file: File,
    mode: FileAccessMode,
}

impl FileHandle {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// C++ `LocalFileHandle::Append`: writes at the current position.
    pub fn append(&mut self, data: &[u8]) -> Result<()> {
        self.file
            .write_all(data)
            .map_err(|e| Error::io(&self.path, e))
    }

    /// C++ `LocalFileHandle::Sync`.
    pub fn sync(&mut self) -> Result<()> {
        self.file.sync_all().map_err(|e| Error::io(&self.path, e))
    }

    /// C++ `LocalFileHandle::Read(buffer, nbytes)`: reads up to `len` bytes
    /// from the current offset and returns how many were read.
    pub fn read(&mut self, len: usize) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let n = self
            .file
            .read(&mut buf)
            .map_err(|e| Error::io(&self.path, e))?;
        buf.truncate(n);
        Ok(buf)
    }

    /// C++ `LocalFileHandle::Seek`.
    pub fn seek(&mut self, offset: u64) -> Result<u64> {
        self.file
            .seek(SeekFrom::Start(offset))
            .map_err(|e| Error::io(&self.path, e))
    }

    /// C++ `LocalFileHandle::FileSize`.
    pub fn file_size(&self) -> Result<u64> {
        Ok(self
            .file
            .metadata()
            .map_err(|e| Error::io(&self.path, e))?
            .len())
    }

    pub fn mode(&self) -> FileAccessMode {
        self.mode
    }

    /// C++ `LocalFileHandle::MmapRead`: a no-op in the reference build.
    pub fn mmap_read(&self, _name: impl AsRef<Path>) -> Result<()> {
        Ok(())
    }

    /// C++ `LocalFileHandle::Unmmap`: a no-op in the reference build.
    pub fn unmmap(&self, _name: impl AsRef<Path>) -> Result<()> {
        Ok(())
    }
}

/// C++: `VirtualStore` (`src/storage/io/virtual_store.cppm`).
pub struct VirtualStore;

impl VirtualStore {
    /// C++ `VirtualStore::Open` (`virtual_store_impl.cpp`).
    pub fn open(path: impl AsRef<Path>, mode: FileAccessMode) -> Result<FileHandle> {
        let path = path.as_ref().to_path_buf();
        let file = match mode {
            FileAccessMode::Read => OpenOptions::new().read(true).open(&path),
            // The reference opens `kWrite` as `O_RDWR | O_CREAT` with no
            // `O_TRUNC`, so an existing file keeps its contents and the caller
            // overwrites from offset 0.
            FileAccessMode::Write => OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&path),
            FileAccessMode::Append => OpenOptions::new().append(true).open(&path),
        }
        .map_err(|e| Error::io(&path, e))?;
        Ok(FileHandle { path, file, mode })
    }

    /// C++ `VirtualStore::Exists`.
    pub fn exists(path: impl AsRef<Path>) -> bool {
        path.as_ref().exists()
    }

    /// C++ `VirtualStore::DeleteFile`.
    pub fn delete_file(path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::io(path, e)),
        }
    }

    /// C++ `VirtualStore::MakeDirectory`: creates every missing parent.
    pub fn make_directory(path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        std::fs::create_dir_all(path).map_err(|e| Error::io(path, e))
    }

    /// C++ `VirtualStore::RemoveDirectory`.
    pub fn remove_directory(path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        match std::fs::remove_dir_all(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::io(path, e)),
        }
    }

    /// C++ `VirtualStore::CleanupDirectory`: removes the directory's contents
    /// but keeps the directory itself.
    pub fn cleanup_directory(path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        let entries = match std::fs::read_dir(path) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(Error::io(path, e)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| Error::io(path, e))?;
            let entry_path = entry.path();
            if entry_path.is_dir() {
                std::fs::remove_dir_all(&entry_path).map_err(|e| Error::io(&entry_path, e))?;
            } else {
                std::fs::remove_file(&entry_path).map_err(|e| Error::io(&entry_path, e))?;
            }
        }
        Ok(())
    }

    /// C++ `VirtualStore::Rename`.
    pub fn rename(old_path: impl AsRef<Path>, new_path: impl AsRef<Path>) -> Result<()> {
        let old_path = old_path.as_ref();
        let new_path = new_path.as_ref();
        std::fs::rename(old_path, new_path).map_err(|e| Error::io(old_path, e))
    }

    /// C++ `VirtualStore::Truncate`: sets the file length to `size` bytes.
    pub fn truncate(path: impl AsRef<Path>, size: u64) -> Result<()> {
        let path = path.as_ref();
        let file = OpenOptions::new()
            .write(true)
            .open(path)
            .map_err(|e| Error::io(path, e))?;
        file.set_len(size).map_err(|e| Error::io(path, e))
    }

    /// C++ `VirtualStore::Merge` (`virtual_store_impl.cpp:314`): appends the
    /// whole of `src_path` to `dst_path`.
    pub fn merge(dst_path: impl AsRef<Path>, src_path: impl AsRef<Path>) -> Result<()> {
        let dst_path = dst_path.as_ref();
        let src_path = src_path.as_ref();
        let mut src = File::open(src_path).map_err(|e| Error::io(src_path, e))?;
        let mut dst = OpenOptions::new()
            .append(true)
            .open(dst_path)
            .map_err(|e| Error::io(dst_path, e))?;
        std::io::copy(&mut src, &mut dst).map_err(|e| Error::io(dst_path, e))?;
        dst.sync_all().map_err(|e| Error::io(dst_path, e))
    }

    /// C++ `VirtualStore::BeginCompress` (`virtual_store_impl.cpp:449`).
    pub fn begin_compress(compressed_file: impl AsRef<Path>) -> Result<Compressor> {
        let path = compressed_file.as_ref().to_path_buf();
        let file = File::create(&path).map_err(|e| Error::io(&path, e))?;
        Ok(Compressor { path, file })
    }

    /// C++ `VirtualStore::AddFileCompress` (`virtual_store_impl.cpp:454`): one
    /// record = `filename_len:u64 | filename | raw_len:u64 | md5[16] |
    /// compressed_len:i32 | lz4_block`.
    pub fn add_file_compress(
        compressor: &mut Compressor,
        input_file: impl AsRef<Path>,
    ) -> Result<()> {
        let input_file = input_file.as_ref();
        let raw = std::fs::read(input_file).map_err(|e| Error::io(input_file, e))?;
        let name = input_file.to_string_lossy();
        let md5 = md5_bytes(&raw);

        compressor
            .file
            .write_all(&(name.len() as u64).to_le_bytes())
            .and_then(|_| compressor.file.write_all(name.as_bytes()))
            .and_then(|_| compressor.file.write_all(&(raw.len() as u64).to_le_bytes()))
            .and_then(|_| compressor.file.write_all(&md5))
            .map_err(|e| Error::io(&compressor.path, e))?;

        let compressed = lz4_flex::block::compress(&raw);
        compressor
            .file
            .write_all(&(compressed.len() as i32).to_le_bytes())
            .and_then(|_| compressor.file.write_all(&compressed))
            .map_err(|e| Error::io(&compressor.path, e))
    }

    /// C++ `VirtualStore::EndCompress` (`virtual_store_impl.cpp:498`).
    pub fn end_compress(mut compressor: Compressor) -> Result<()> {
        compressor
            .file
            .flush()
            .and_then(|_| compressor.file.sync_all())
            .map_err(|e| Error::io(&compressor.path, e))
    }
}

/// An in-progress `BeginCompress` output stream.
#[derive(Debug)]
pub struct Compressor {
    path: PathBuf,
    file: File,
}

impl Compressor {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// RFC 1321 MD5 over raw bytes, used by the snapshot compression format.
/// Lower-case hex MD5, the form S3 reports as an object's ETag.
pub fn md5_hex(input: &[u8]) -> String {
    common::md5::md5_hex(input)
}

fn md5_bytes(input: &[u8]) -> [u8; 16] {
    common::md5::md5_bytes(input)
}

#[cfg(test)]
#[path = "virtual_store_tests_ut.rs"]
mod tests;
