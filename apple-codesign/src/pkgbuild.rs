use {
    crate::error::Result,
    std::{
        fs::{self, File},
        path::{Path, PathBuf},
    },
};

pub struct Pkgbuild {
    pub root: PathBuf,
    pub identifier: String,
    pub version: String,
    pub scripts: Option<PathBuf>,
    pub package_output_path: PathBuf,
}

impl Pkgbuild {
    pub fn run(&self) -> Result<()> {
        let build_dir = tempfile::Builder::new().prefix("pkgbuild-").tempdir()?;
        self.create_bom(build_dir.path())?;
        self.create_payload(build_dir.path())?;
        self.create_scripts(build_dir.path())?;
        self.create_package_info(build_dir.path())?;
        // TODO: Populate Bom and PackageInfo, then assemble package_output_path as XAR.
        // Until then, keep successful builds for inspection.
        let build_dir = build_dir.keep();
        println!("Package build files: {}", build_dir.display());
        Ok(())
    }

    fn create_bom(&self, build_dir: &Path) -> Result<()> {
        File::create(build_dir.join("Bom"))?;
        Ok(())
    }

    fn create_payload(&self, build_dir: &Path) -> Result<()> {
        create_archive(&self.root, &build_dir.join("Payload"), true)
    }

    fn create_scripts(&self, build_dir: &Path) -> Result<()> {
        if let Some(scripts) = &self.scripts {
            create_archive(scripts, &build_dir.join("Scripts"), false)?;
        }
        Ok(())
    }

    fn create_package_info(&self, build_dir: &Path) -> Result<()> {
        File::create(build_dir.join("PackageInfo"))?;
        Ok(())
    }
}

fn archive_writer(output: &Path) -> Result<flate2::write::GzEncoder<std::io::BufWriter<File>>> {
    Ok(flate2::GzBuilder::new().write(
        std::io::BufWriter::new(File::create(output)?),
        flate2::Compression::default(),
    ))
}

fn finish_archive(
    mut archive: cpio_archive::OdcBuilder<flate2::write::GzEncoder<std::io::BufWriter<File>>>,
    bytes_written: u64,
) -> Result<()> {
    use std::io::Write;
    let total = bytes_written + archive.finish()?;
    let mut gzip = archive.into_inner()?;
    // cpio pads its output to a 512-byte block boundary.
    let padding = (512 - total % 512) % 512;
    gzip.write_all(&[0; 512][..padding as usize])?;
    gzip.finish()?.flush()?;
    Ok(())
}

#[cfg(unix)]
fn create_archive(root: &Path, output: &Path, root_owner: bool) -> Result<()> {
    use {
        std::{collections::HashMap, io, os::unix::fs::MetadataExt},
        walkdir::WalkDir,
    };
    if !fs::symlink_metadata(root)?.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("archive root must be a directory: {}", root.display()),
        )
        .into());
    }
    // Sort complete relative names, matching LC_ALL=C sort rather than sorting
    // each directory separately. WalkDir does not follow symlinks.
    let mut entries = WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .map(|entry| {
            let entry = entry?;
            let relative = entry.path().strip_prefix(root).expect("entry within root");
            let name = if relative.as_os_str().is_empty() {
                ".".to_string()
            } else {
                format!(
                    "./{}",
                    relative.to_str().ok_or_else(|| io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "cpio entry name is not valid UTF-8"
                    ))?
                )
            };
            Ok((name, entry.into_path()))
        })
        .collect::<Result<Vec<_>>>()?;
    entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

    let mut archive = cpio_archive::OdcBuilder::new(archive_writer(output)?);
    let mut inodes = HashMap::new();
    let mut bytes_written = 0;
    for (name, path) in entries {
        let metadata = fs::symlink_metadata(&path)?;
        let mut header = archive.next_header();
        // ODC inode fields are only 18 bits. Map filesystem identities to small
        // inode numbers, retaining the relationship between hard links.
        let next_inode = inodes.len() as u32;
        header.inode = *inodes
            .entry((metadata.dev(), metadata.ino()))
            .or_insert(next_inode);
        header.name = name;
        header.mode = metadata.mode();
        header.uid = if root_owner { 0 } else { metadata.uid() };
        header.gid = if root_owner { 0 } else { metadata.gid() };
        header.nlink =
            u32::try_from(metadata.nlink()).map_err(|_| cpio_archive::Error::ValueTooLarge)?;
        header.mtime =
            u32::try_from(metadata.mtime()).map_err(|_| cpio_archive::Error::ValueTooLarge)?;
        if [
            header.inode,
            header.mode,
            header.uid,
            header.gid,
            header.nlink,
        ]
        .iter()
        .any(|value| *value >= 1 << 18)
            || header.name.len() + 1 >= 1 << 18
        {
            return Err(cpio_archive::Error::ValueTooLarge.into());
        }
        if metadata.is_file() {
            header.file_size = metadata.len();
            if header.file_size >= 1 << 33 {
                return Err(cpio_archive::Error::ValueTooLarge.into());
            }
            bytes_written += archive.append_header_with_reader(header, &mut File::open(&path)?)?;
        } else if metadata.is_symlink() {
            use std::os::unix::ffi::OsStrExt;
            let target = fs::read_link(&path)?;
            let data = target.as_os_str().as_bytes();
            header.file_size = data.len() as u64;
            bytes_written += archive.append_header_with_data(header, data)?;
        } else if metadata.is_dir() {
            bytes_written += archive.append_header_with_data(header, [])?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("unsupported cpio file type: {}", path.display()),
            )
            .into());
        }
    }
    finish_archive(archive, bytes_written)
}

#[cfg(not(unix))]
fn create_archive(_root: &Path, _output: &Path, _root_owner: bool) -> Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "pkgbuild currently requires Unix file metadata",
    )
    .into())
}
