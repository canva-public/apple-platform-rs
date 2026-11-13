use {
    crate::{
        format::{XarChecksum, XarHeader},
        table_of_contents::{
            Checksum, ChecksumType, File, FileChecksum, FileData, FileEncoding, TableOfContents,
            XarToC,
        },
        XarResult,
    },
    flate2::{write::ZlibEncoder, Compression},
    scroll::IOwrite,
    sha1::{Digest, Sha1},
    std::{
        fs::File as SourceFile,
        io::{self, Cursor, Read, Seek, SeekFrom, Write},
        path::Path,
    },
};

#[derive(Clone, Copy, Debug)]
pub enum XarCompression {
    /// Store the file unchanged, suitable for already compressed payloads.
    None,
    /// Compress with zlib (XAR labels this encoding `application/x-gzip`).
    Zlib,
}

#[derive(Default)]
pub struct XarWriter {
    files: Vec<(File, Box<dyn Read>)>,
}

impl XarWriter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a regular file under a single top-level name. Names must be unique.
    pub fn add_file(&mut self, name: &str, path: impl AsRef<Path>) -> XarResult<()> {
        self.add_file_with_compression(name, path, XarCompression::None)
    }

    /// Add a regular file with an explicit compression.
    pub fn add_file_with_compression(
        &mut self,
        name: &str,
        path: impl AsRef<Path>,
        compression: XarCompression,
    ) -> XarResult<()> {
        if name.is_empty()
            || matches!(name, "." | "..")
            || name.contains(['/', '\\', '\0'])
            || self.files.iter().any(|(entry, _)| entry.names[0] == name)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid or duplicate XAR member name",
            )
            .into());
        }
        let mut source = SourceFile::open(path)?;
        if !source.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "XAR source must be a regular file",
            )
            .into());
        }
        let mut digest = Sha1::new();
        let mut length = 0;
        let mut compressor = match compression {
            XarCompression::None => None,
            XarCompression::Zlib => Some(ZlibEncoder::new(Vec::new(), Compression::default())),
        };
        let mut buffer = [0; 65536];
        loop {
            let count = match source.read(&mut buffer) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            if count == 0 {
                break;
            }
            digest.update(&buffer[..count]);
            if let Some(compressor) = &mut compressor {
                compressor.write_all(&buffer[..count])?;
            }
            length += count as u64;
        }
        source.seek(SeekFrom::Start(0))?;
        let checksum = FileChecksum {
            style: ChecksumType::Sha1,
            checksum: digest
                .finalize()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect(),
        };
        let (source, archived_checksum, archived_length, encoding): (
            Box<dyn Read>,
            FileChecksum,
            u64,
            &str,
        ) = if let Some(compressor) = compressor {
            let compressed = compressor.finish()?;
            let archived_checksum = FileChecksum {
                style: ChecksumType::Sha1,
                checksum: Sha1::digest(&compressed)
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
            };
            let archived_length = compressed.len() as u64;
            (
                Box::new(Cursor::new(compressed)),
                archived_checksum,
                archived_length,
                "application/x-gzip",
            )
        } else {
            (
                Box::new(source),
                checksum.clone(),
                length,
                "application/octet-stream",
            )
        };
        self.files.push((
            File {
                id: self.files.len() as u64 + 1,
                names: vec![name.to_string()],
                file_type: "file".into(),
                mode: Some("0644".into()),
                uid: Some(0),
                gid: Some(0),
                data: Some(FileData {
                    offset: 0,
                    size: length,
                    length: archived_length,
                    extracted_checksum: checksum,
                    archived_checksum,
                    encoding: FileEncoding {
                        style: encoding.into(),
                    },
                }),
                ctime: None,
                mtime: None,
                atime: None,
                deviceno: None,
                inode: None,
                user: None,
                group: None,
                size: None,
                ea: None,
                finder_create_time: None,
                files: vec![],
            },
            source,
        ));
        Ok(())
    }

    /// Write the header, compressed table of contents, checksum and file data.
    pub fn finish(mut self, writer: &mut impl Write) -> XarResult<()> {
        let checksum_type = ChecksumType::Sha1;
        let mut offset = 20; // The heap starts with the SHA-1 table-of-contents digest.
        for (entry, _) in &mut self.files {
            if let Some(data) = &mut entry.data {
                data.offset = offset;
                offset += data.length;
            }
        }
        let toc = TableOfContents::new(XarToC {
            creation_time: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            checksum: Checksum {
                style: checksum_type,
                offset: 0,
                size: 20,
            },
            files: self.files.iter().map(|(entry, _)| entry.clone()).collect(),
            signature: None,
            x_signature: None,
        });
        let xml = toc.to_xml()?;
        let mut compressor = ZlibEncoder::new(Vec::new(), Compression::default());
        compressor.write_all(&xml)?;
        let compressed = compressor.finish()?;
        let digest = checksum_type.digest_data(&compressed)?;
        writer.iowrite_with(
            XarHeader {
                magic: u32::from_be_bytes(*b"xar!"),
                size: 28,
                version: 1,
                toc_length_compressed: compressed.len() as u64,
                toc_length_uncompressed: xml.len() as u64,
                checksum_algorithm_id: XarChecksum::Sha1.into(),
            },
            scroll::BE,
        )?;
        writer.write_all(&compressed)?;
        writer.write_all(&digest)?;
        for (entry, source) in &mut self.files {
            let copied = io::copy(source, writer)?;
            if copied != entry.data.as_ref().expect("file has data").length {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "XAR source file size changed",
                )
                .into());
            }
        }
        Ok(())
    }
}
