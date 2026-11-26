// Copyright 2022 Gregory Szorc.
//
// Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.
#[cfg(unix)]
use {crate::cksum::cksum, std::os::unix::fs::MetadataExt, std::path::Path};

use {
    crate::{
        error::Error,
        format::{BlockFileInfo, BlockFileTypeData, FileArchitectureInfo},
    },
    chrono::{DateTime, TimeZone, Utc},
    simple_file_manifest::{
        S_IRGRP, S_IROTH, S_IRUSR, S_IWGRP, S_IWOTH, S_IWUSR, S_IXGRP, S_IXOTH, S_IXUSR,
    },
    std::ffi::CString,
};

/// The type of path in a BOM.
#[derive(Clone, Copy, Debug)]
pub enum BomPathType {
    /// A regular file.
    File,

    /// A directory.
    Directory,

    /// A symlink.
    Link,

    /// A device.
    Dev,

    /// Some other type we don't know about.
    Other(u8),
}

impl From<u8> for BomPathType {
    fn from(v: u8) -> Self {
        match v {
            1 => Self::File,
            2 => Self::Directory,
            3 => Self::Link,
            4 => Self::Dev,
            _ => Self::Other(v),
        }
    }
}

impl From<BomPathType> for u8 {
    fn from(t: BomPathType) -> Self {
        match t {
            BomPathType::File => 1,
            BomPathType::Directory => 2,
            BomPathType::Link => 3,
            BomPathType::Dev => 4,
            BomPathType::Other(v) => v,
        }
    }
}

#[derive(Clone, Debug)]
pub enum BomFileTypeData {
    Directory,
    File {
        crc32: Option<u32>,
        architecture: Option<FileArchitectureInfo>,
    },
    Symlink {
        crc32: u32,
        link_name: String,
    },
    Device {
        device_number: u32,
    },
}

impl<'a> From<BlockFileTypeData<'a>> for BomFileTypeData {
    fn from(value: BlockFileTypeData) -> Self {
        match value {
            BlockFileTypeData::Directory => Self::Directory,
            BlockFileTypeData::File {
                checksum,
                architecture,
            } => Self::File {
                crc32: checksum,
                architecture,
            },
            BlockFileTypeData::Symlink {
                checksum,
                link_name_length: _,
                link_name,
            } => {
                let link_name = link_name
                    .to_str()
                    .expect("valid UTF-8 Symlink target")
                    .to_string();
                Self::Symlink {
                    crc32: checksum,
                    link_name,
                }
            }
            BlockFileTypeData::Device { device_number } => Self::Device { device_number },
        }
    }
}

#[derive(Clone, Debug)]
pub struct BomFileInfo {
    pub(crate) file_mode: u16,
    pub(crate) user_id: u32,
    pub(crate) group_id: u32,
    pub(crate) mtime: DateTime<Utc>,
    pub(crate) size: usize,
    pub(crate) type_data: BomFileTypeData,
}

impl<'a> TryFrom<&BlockFileInfo<'a>> for BomFileInfo {
    type Error = Error;
    fn try_from(file_info: &BlockFileInfo) -> Result<Self, Self::Error> {
        let mtime = Utc
            .timestamp_opt(file_info.mtime as _, 0)
            .single()
            .ok_or(Error::BadTime)?;
        Ok(BomFileInfo {
            file_mode: file_info.mode,
            user_id: file_info.user,
            group_id: file_info.group,
            mtime,
            size: file_info.size as _,
            type_data: file_info.type_data.clone().into(),
        })
    }
}

/// Represents a full path in a BOM.
///
/// This is a higher-level data structure with a Rust friendly API. It has
/// fields for all the data constituting a path in a BOM.
#[derive(Clone, Debug)]
pub struct BomPath {
    /// The type of path.
    pub(crate) path_type: BomPathType,

    /// The full path.
    pub(crate) path: String,
    pub(crate) file_info: Option<BomFileInfo>,
}

impl BomPath {
    /// Construct an instance from a low-level BOM record.
    pub fn from_record(
        path: String,
        record: &crate::format::BomBlockPathRecord,
    ) -> Result<Self, Error> {
        let file_info: Option<BomFileInfo> = if let Some(file_info) = &record.file_info {
            Some(file_info.try_into()?)
        } else {
            None
        };

        let path_type = BomPathType::from(record.path_type);

        Ok(Self {
            path_type,
            path,
            file_info,
        })
    }

    #[cfg(unix)]
    pub fn from_filesystem(path: &Path, relative_to: &Path) -> Result<BomPath, Error> {
        let metadata = std::fs::symlink_metadata(path)?;
        let ft = metadata.file_type();
        let (path_type, type_data) = if ft.is_dir() {
            (BomPathType::Directory, BomFileTypeData::Directory)
        } else if ft.is_symlink() {
            todo!("Symlink not implemented");
            // (BomPathType::Link, ?)
        } else {
            // At this point it has to be a file or we need to abort
            assert!(
                ft.is_file(),
                "'{}' should be regular file",
                path.to_string_lossy()
            );
            let data = std::fs::read(path)?;
            (
                BomPathType::File,
                BomFileTypeData::File {
                    crc32: Some(cksum(data.as_slice())?),
                    architecture: FileArchitectureInfo::from_bytes(data.as_slice())?,
                },
            )
        };

        let relative = path.strip_prefix(relative_to).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "source path is outside of the BOM root",
            )
        })?;

        let bom_path = if relative.as_os_str().is_empty() {
            ".".to_string()
        } else {
            relative
                .to_str()
                .ok_or_else(|| {
                    Error::BadPath(
                        relative.to_string_lossy().to_string(),
                        "path is not valid UTF-8",
                    )
                })?
                .to_string()
        };

        Ok(BomPath {
            path_type: path_type,
            path: bom_path,
            file_info: Some(BomFileInfo {
                file_mode: metadata.mode() as u16,
                user_id: metadata.uid(),
                group_id: metadata.gid(),
                mtime: metadata.modified()?.into(),
                size: metadata.size() as usize,
                type_data,
            }),
        })
    }

    /// The type of this path.
    pub fn path_type(&self) -> BomPathType {
        self.path_type
    }

    /// The full path of this instance.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// File mode bitfield.
    pub fn file_mode(&self) -> u16 {
        self.file_info.as_ref().expect("stat must be set").file_mode
    }

    /// Set the file mode to an explicit value.
    pub fn set_file_mode(&mut self, mode: u16) -> u16 {
        let stat = self.file_info.as_mut().expect("stat must be set");
        let old = stat.file_mode;
        stat.file_mode = mode;
        old
    }

    /// Obtain the symbolic file mode for this path.
    ///
    /// e.g. a string like `drwxr-xr-x`.
    pub fn symbolic_mode(&self) -> String {
        let mut mode = String::with_capacity(10);

        mode.push(match self.path_type {
            BomPathType::Directory => 'd',
            BomPathType::File => '-',
            BomPathType::Link => 'l',
            BomPathType::Dev => '?',
            BomPathType::Other(_) => '?',
        });

        mode.push(if self.file_mode() as u32 & S_IRUSR != 0 {
            'r'
        } else {
            '-'
        });
        mode.push(if self.file_mode() as u32 & S_IWUSR != 0 {
            'w'
        } else {
            '-'
        });
        mode.push(if self.file_mode() as u32 & S_IXUSR != 0 {
            'x'
        } else {
            '-'
        });
        mode.push(if self.file_mode() as u32 & S_IRGRP != 0 {
            'r'
        } else {
            '-'
        });
        mode.push(if self.file_mode() as u32 & S_IWGRP != 0 {
            'w'
        } else {
            '-'
        });
        mode.push(if self.file_mode() as u32 & S_IXGRP != 0 {
            'x'
        } else {
            '-'
        });
        mode.push(if self.file_mode() as u32 & S_IROTH != 0 {
            'r'
        } else {
            '-'
        });
        mode.push(if self.file_mode() as u32 & S_IWOTH != 0 {
            'w'
        } else {
            '-'
        });
        mode.push(if self.file_mode() as u32 & S_IXOTH != 0 {
            'x'
        } else {
            '-'
        });

        mode
    }

    /// Numeric user identifier (UID) that owns this path.
    pub fn user_id(&self) -> u32 {
        self.file_info.as_ref().expect("stat must be set").user_id
    }

    /// Set the user identifier (UID) that owns this path.
    pub fn set_user_id(&mut self, uid: u32) -> u32 {
        let stat = self.file_info.as_mut().expect("stat must be set");
        let old = stat.user_id;
        stat.user_id = uid;
        old
    }

    /// Numeric group identifier (GID) that owns this path.
    pub fn group_id(&self) -> u32 {
        self.file_info.as_ref().expect("stat must be set").group_id
    }

    /// Set the group identifier (GID) that owns this path.
    pub fn set_group_id(&mut self, gid: u32) -> u32 {
        let stat = self.file_info.as_mut().expect("stat must be set");
        let old = stat.user_id;
        stat.group_id = gid;
        old
    }

    /// Modified time of this path.
    pub fn modified_time(&self) -> DateTime<Utc> {
        self.file_info.as_ref().expect("stat must be set").mtime
    }

    /// Set the modified time of this path.
    pub fn set_modified_time(&mut self, mtime: DateTime<Utc>) -> DateTime<Utc> {
        let stat = self.file_info.as_mut().expect("stat must be set");
        let old = stat.mtime;
        stat.mtime = mtime;
        old
    }

    /// Size of path in bytes.
    pub fn size(&self) -> usize {
        self.file_info.as_ref().expect("stat must be set").size
    }

    /// Set the size of this path.
    pub fn set_size(&mut self, size: usize) -> usize {
        let stat = self.file_info.as_mut().expect("stat must be set");
        let old = stat.size;
        stat.size = size;
        old
    }

    /// CRC32 of this path.
    ///
    /// Should only be set for files and links.
    pub fn crc32(&self) -> Option<u32> {
        match self.file_info.as_ref()?.type_data {
            BomFileTypeData::File { crc32, .. } => crc32,
            BomFileTypeData::Symlink { crc32, .. } => Some(crc32),
            _ => None,
        }
    }

    /// Set the CRC32 of this path.
    pub fn set_crc32(&mut self, value: Option<u32>) -> Option<u32> {
        match &mut self.file_info.as_mut()?.type_data {
            BomFileTypeData::File { crc32, .. } => {
                let old = *crc32;
                *crc32 = value;
                old
            }
            BomFileTypeData::Symlink { crc32, .. } => {
                let value = value?;
                let old = *crc32;
                *crc32 = value;
                Some(old)
            }
            _ => None,
        }
    }

    /// The path that this link refers to.
    pub fn link_name(&self) -> Option<&str> {
        match self.file_info.as_ref()?.type_data {
            BomFileTypeData::Symlink { ref link_name, .. } => Some(link_name),
            _ => None,
        }
    }

    /// The path that this link refers to, as a [CString].
    pub fn link_name_cstring(&self) -> Option<CString> {
        if let Some(link_name) = self.link_name() {
            let mut data = Vec::<u8>::with_capacity(link_name.len() + 1);
            data.extend(link_name.as_bytes());
            Some(CString::new(data).expect("should be valid C string"))
        } else {
            None
        }
    }

    /// Set the link name for this path.
    pub fn set_link_name(&mut self, value: Option<String>) -> Option<String> {
        let value = value?;

        match &mut self.file_info.as_mut()?.type_data {
            BomFileTypeData::Symlink { link_name, .. } => Some(std::mem::replace(link_name, value)),
            _ => None,
        }
    }
}
