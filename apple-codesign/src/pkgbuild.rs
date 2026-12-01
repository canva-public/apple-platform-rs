use {
    crate::error::Result,
    apple_bom::ParsedBom,
    apple_flat_package::{
        package_info::{InstallScript, Payload, Script, Scripts},
        PackageInfo,
    },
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
        self.create_pkg(build_dir.path())?;
        println!("Package written: {}", self.package_output_path.display());
        Ok(())
    }

    fn create_bom(&self, build_dir: &Path) -> Result<()> {
        let mut bom = apple_bom::builder::BomBuilder::default();
        bom.add_directory(&self.root)?;
        // Match the ownership normalization used when creating Payload.
        bom.set_ownership(0, 0);
        fs::write(build_dir.join("Bom"), bom.build_bom()?)?;
        Ok(())
    }

    fn create_pkg(&self, build_dir: &Path) -> Result<()> {
        use {
            apple_xar::writer::{XarCompression, XarWriter},
            std::io::{BufWriter, Write},
        };

        let mut archive = XarWriter::new();
        for name in ["Bom", "PackageInfo"] {
            archive.add_file_with_compression(name, build_dir.join(name), XarCompression::Zlib)?;
        }
        archive.add_file("Payload", build_dir.join("Payload"))?;
        if self.scripts.is_some() {
            archive.add_file("Scripts", build_dir.join("Scripts"))?;
        }
        let mut output = BufWriter::new(File::create(&self.package_output_path)?);
        archive.finish(&mut output)?;
        output.flush()?;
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
        let bom_path = build_dir.join("Bom");
        let payload = Some(self.get_payload(&bom_path)?);
        let scripts = self.get_scripts()?;
        let info = PackageInfo {
            auth: "root".to_string(),
            format_version: 2,
            generator_version: Some(format!("rcodesign-{}", env!("CARGO_PKG_VERSION"))),
            identifier: self.identifier.clone(),
            overwrite_permissions: Some(true),
            relocatable: Some(false),
            version: self.version.clone(),
            payload,
            scripts,
            ..Default::default()
        };
        let info_writer = File::create(build_dir.join("PackageInfo"))?;
        info.write_xml(info_writer)?;
        Ok(())
    }

    fn get_payload(&self, bom_path: &Path) -> Result<Payload> {
        let bom_data = fs::read(bom_path)?;
        let bom = ParsedBom::parse(&bom_data)?;
        let paths = bom.paths()?;
        let number_of_files = paths.len() as u64;

        // Apple seems to round each file's size up to the nearest 512 byte block, so a file with one
        // byte counts as 512 bytes. But 513 counts as 1024. So for each file we count the number of
        // 512 byte blocks, rounding up. Then we divide the final result by 2, producing kBytes.
        // This should just be an estimate of install size, but if Apple tooling has issues with it,
        // we might need to make it more accurate.
        let blocks = paths
            .iter()
            .map(|path| match path.path_type() {
                apple_bom::BomPathType::Directory | apple_bom::BomPathType::File => {
                    path.size().div_ceil(512)
                }
                _ => 0,
            })
            .sum::<usize>() as u64;
        let install_kbytes = blocks.div_ceil(2);

        Ok(Payload {
            number_of_files,
            install_kbytes,
        })
    }

    fn get_scripts(&self) -> Result<Scripts> {
        let mut scripts = Scripts::default();
        let scripts_dir = match self.scripts {
            None => return Ok(scripts),
            Some(ref s) => s,
        };

        for entry in fs::read_dir(scripts_dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                match &entry.file_name().to_str() {
                    Some("preinstall") => {
                        scripts.scripts.push(Script::PreInstall(InstallScript {
                            file: "./preinstall".to_string(),
                            ..Default::default()
                        }));
                    }
                    Some("postinstall") => {
                        scripts.scripts.push(Script::PostInstall(InstallScript {
                            file: "./postinstall".to_string(),
                            ..Default::default()
                        }));
                    }
                    _ => continue,
                }
            }
        }
        Ok(scripts)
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
