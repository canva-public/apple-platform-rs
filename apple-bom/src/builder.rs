// Copyright 2022 Gregory Szorc.
//
// Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.

#[cfg(unix)]
use std::fs::read_dir;

use {
    crate::{
        cksum::cksum,
        error::Error,
        format::{
            BlockFileTypeData, BomBlock, BomBlockBomInfo, BomBlockFile, BomBlockPathInfoIndex,
            BomBlockPathRecord, BomBlockPathRecordPointer, BomBlockPaths, BomBlockTree,
            BomBlockTreePointer, BomBlockVIndex, BomBlocksEntry, BomBlocksIndex, BomCpuType,
            BomHeader, BomInfoEntry, BomPathsEntry, BomVar, BomVarsIndex,
        },
        path::{BomFileInfo, BomPath, BomPathType},
    },
    chrono::{DateTime, Utc},
    scroll::IOwrite,
    simple_file_manifest::{S_IFDIR, S_IRGRP, S_IROTH, S_IRUSR, S_IWUSR, S_IXGRP, S_IXUSR},
    std::{
        borrow::Cow,
        collections::{BTreeMap, HashMap},
        ffi::CString,
        io::{Cursor, Write},
        path::Path,
    },
};

fn validate_bom_path(s: &str) -> Result<(), Error> {
    if s.starts_with('.') {
        Err(Error::BadPath(s.to_string(), "path cannot start with ."))
    } else if s.starts_with('/') {
        Err(Error::BadPath(s.to_string(), "path cannot start with /"))
    } else if s.contains('\\') {
        Err(Error::BadPath(s.to_string(), "path cannot contain \\"))
    } else {
        Ok(())
    }
}

/// Entity for constructing new BOM data structures.
#[derive(Clone, Debug)]
pub struct BomBuilder {
    /// Paths to materialize.
    ///
    /// Directories are not tracked explicitly. Rather they are derived
    /// at BOM generation time.
    paths: BTreeMap<String, BomPath>,

    default_mtime: DateTime<Utc>,

    default_uid: u32,
    default_gid: u32,

    default_mode_file: u16,
    default_mode_dir: u16,
}

impl Default for BomBuilder {
    fn default() -> Self {
        Self {
            paths: Default::default(),
            default_mtime: Utc::now(),
            default_uid: 0,
            default_gid: 0,
            // -rw-r--r--
            default_mode_file: (S_IRUSR | S_IWUSR | S_IRGRP | S_IROTH) as u16,
            // drwxr-xr-x
            default_mode_dir: (S_IFDIR
                | S_IRUSR
                | S_IWUSR
                | S_IXUSR
                | S_IRGRP
                | S_IXGRP
                | S_IROTH
                | S_IXGRP) as u16,
        }
    }
}

impl BomBuilder {
    fn default_file_path(&self) -> BomPath {
        BomPath {
            path_type: BomPathType::File,
            path: "".to_string(),
            file_info: Some(BomFileInfo {
                file_mode: self.default_mode_file,
                user_id: self.default_uid,
                group_id: self.default_gid,
                mtime: self.default_mtime,
                size: 0,
                type_data: crate::path::BomFileTypeData::File {
                    crc32: None,
                    architecture: None,
                },
            }),
        }
    }

    /// Set the default file mode to use for files.
    pub fn default_mode_file(&mut self, mode: u16) {
        self.default_mode_file = mode;
    }

    /// Set the default file mode to use for directories.
    pub fn default_mode_directory(&mut self, mode: u16) {
        self.default_mode_dir = mode;
    }

    /// Set the default user ID (UID).
    pub fn default_user_id(&mut self, uid: u32) {
        self.default_uid = uid;
    }

    /// Set the default group ID (GID).
    pub fn default_group_id(&mut self, gid: u32) {
        self.default_gid = gid;
    }

    /// Set the owner and group of all entries already added to the BOM.
    pub fn set_ownership(&mut self, uid: u32, gid: u32) {
        for path in self.paths.values_mut() {
            path.set_user_id(uid);
            path.set_group_id(gid);
        }
    }

    /// Set the default modified time.
    pub fn default_mtime(&mut self, mtime: DateTime<Utc>) {
        self.default_mtime = mtime;
    }

    /// Add a file to this BOM with file content derived from a filesystem path.
    ///
    /// A mutable reference to the just-added entry is returned to allow
    /// for further customization.
    pub fn add_file_from_path(
        &mut self,
        bom_path: impl ToString,
        path: impl AsRef<Path>,
    ) -> Result<&mut BomPath, Error> {
        let bom_path = bom_path.to_string();
        validate_bom_path(&bom_path)?;
        let path = path.as_ref();

        let metadata = std::fs::symlink_metadata(path)?;
        let crc32 = cksum(std::fs::File::open(path)?)?;

        let mut path = self.default_file_path();
        path.path = bom_path.clone();
        path.set_size(metadata.len() as usize);
        path.set_crc32(Some(crc32));

        self.paths.insert(bom_path.clone(), path);

        Ok(self.paths.get_mut(&bom_path).unwrap())
    }

    #[cfg(unix)]
    pub fn add_directory(&mut self, root: impl AsRef<Path>) -> Result<(), Error> {
        let root = root.as_ref();
        if !root.is_dir() {
            return Err(Error::CliBadArgs(format!(
                "Path '{}' is not a directory",
                root.to_string_lossy()
            )));
        }
        self.add_directory_recursive(root, root)
    }

    #[cfg(unix)]
    fn add_directory_recursive(&mut self, directory: &Path, root: &Path) -> Result<(), Error> {
        // Add entry for this directory itself
        let bom_path = BomPath::from_filesystem(directory, root)?;
        self.paths.insert(bom_path.path().to_string(), bom_path);

        for entry in read_dir(directory)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                self.add_directory_recursive(&entry.path(), root)?;
                // Directory adds itself at start of function, skip rest of loop
                continue;
            }
            let bom_path = BomPath::from_filesystem(&entry.path(), root)?;
            self.paths.insert(bom_path.path().to_string(), bom_path);
        }
        Ok(())
    }

    /// Add a file to this BOM with content specified from a slice.
    ///
    /// A mutable reference to the just-added entry is returned to allow
    /// for further customization.
    pub fn add_file_from_data(
        &mut self,
        bom_path: impl ToString,
        data: impl AsRef<[u8]>,
    ) -> Result<&mut BomPath, Error> {
        let bom_path = bom_path.to_string();
        validate_bom_path(&bom_path)?;

        let data = data.as_ref();

        let mut path = self.default_file_path();
        path.path = bom_path.clone();
        path.set_size(data.len());
        path.set_crc32(Some(cksum(data)?));

        self.paths.insert(bom_path.clone(), path);

        Ok(self.paths.get_mut(&bom_path).unwrap())
    }

    /// Serialize the BOM data structure to bytes.
    pub fn build_bom(&self) -> Result<Vec<u8>, Error> {
        // Index is the path ID. Value is the filename as stored in the BOM.
        let mut path_to_path_id = HashMap::with_capacity(self.paths.len() + 1);
        let mut records = Vec::with_capacity(self.paths.len() + 1);

        // First loop allocates IDs for each path
        for (index_path, _) in &self.paths {
            path_to_path_id.insert(index_path.to_string(), path_to_path_id.len() as u32 + 1);
        }

        for (index_path, entry) in &self.paths {
            // Special handling for root directory
            if index_path == "." {
                let path_record: BomBlockPathRecord = entry.into();
                let file = BomBlockFile {
                    parent_path_id: 0,
                    name: Cow::from(
                        CString::new(b".".to_vec()).expect("string is null terminated"),
                    ),
                };

                let root_id = *path_to_path_id
                    .get(index_path)
                    .expect("root path should always be present");

                records.push((root_id, path_record, file));
                continue;
            }

            let (parent_path, basename) = index_path
                .rsplit_once("/")
                .unwrap_or((".", index_path.as_str()));

            let parent_path_id = *path_to_path_id
                .get(parent_path)
                .expect("parent path should always be present");

            let path_id = *path_to_path_id
                .get(index_path)
                .expect("index path should always be present");

            let file = BomBlockFile {
                parent_path_id,
                name: Cow::from(CString::new(basename).expect("string is null terminated")),
            };
            let path_record: BomBlockPathRecord = entry.into();
            records.push((path_id, path_record, file));
        }

        records.sort_by(|(_, _, left), (_, _, right)| {
            (left.parent_path_id, left.name.to_bytes())
                .cmp(&(right.parent_path_id, right.name.to_bytes()))
        });

        // We now have all our paths assembled. It is now time to produce the blocks.
        let mut blocks = vec![];
        let mut paths_entries = Vec::with_capacity(records.len());

        // Block at index 0 is the special empty block.
        blocks.push(BomBlock::Empty);

        let mut architecture_entries: HashMap<BomCpuType, u32> = HashMap::new();

        for (_, path_record, _) in records.iter() {
            let file_info = if let Some(ref file_info) = path_record.file_info {
                file_info
            } else {
                continue;
            };
            match file_info.type_data {
                // These don't contribute size
                BlockFileTypeData::Device { .. } => continue,
                BlockFileTypeData::Directory => continue,
                BlockFileTypeData::Symlink { .. } => todo!("symlink not supported yet"),
                BlockFileTypeData::File {
                    ref architecture, ..
                } => {
                    if let Some(architecture) = architecture {
                        for entry in architecture.entries.iter() {
                            let total_entry =
                                architecture_entries.entry(entry.cpu_type).or_insert(0u32);
                            *total_entry = *total_entry + entry.slice_size;
                        }
                    } else {
                        let entry = architecture_entries
                            .entry(BomCpuType::Generic)
                            .or_insert(0u32);
                        *entry = *entry + file_info.size;
                    }
                }
            }
        }

        let mut architecture_entries: Vec<BomInfoEntry> = architecture_entries
            .into_iter()
            .map(|(cpu_type, total)| BomInfoEntry {
                cpu_type,
                b: 0,
                size: total,
                d: 0,
            })
            .collect();
        // Apple seems to sort them this way, though it probably doesn't matter
        architecture_entries.sort_by_key(|entry| u32::from(entry.cpu_type));

        // By convention, block at index 1 is BomInfo.
        blocks.push(BomBlock::BomInfo(BomBlockBomInfo {
            version: 1,
            // 1 extra record for the null path.
            number_of_paths: records.len() as u32 + 1,
            number_of_info_entries: architecture_entries.len() as u32,
            entries: architecture_entries,
        }));

        let mut vars_index = BomVarsIndex {
            count: 1,
            vars: vec![BomVar::new((blocks.len() - 1) as _, "BomInfo")?],
        };

        // If we wanted to adhere to the order in Apple's tooling, we would emit
        // data structures referred to by the BOM variables next. But since
        // order doesn't appear to matter, we take the simpler approach and emit
        // them last, after all paths entries.

        for (path_id, path_record, file) in records {
            let path_record_index = blocks.len() as u32;
            blocks.push(BomBlock::PathRecord(path_record));
            let file_index = blocks.len() as u32;
            blocks.push(BomBlock::File(file));
            let path_info_index = blocks.len() as u32;
            blocks.push(BomBlock::PathInfoIndex(BomBlockPathInfoIndex {
                path_id,
                path_record_index,
            }));

            paths_entries.push(BomPathsEntry {
                block_index: path_info_index,
                file_index,
            });
        }

        // There are additional Tree, Paths, PathRecordPointer, and TreePointer
        // blocks for each tracked path. Why these exist, we're not sure. But we
        // provide them for parity with Apple tooling.
        let path_record_indices = blocks
            .iter()
            .enumerate()
            .filter_map(|(i, block)| {
                if matches!(block, BomBlock::PathRecord(_)) {
                    Some(i as u32)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        for block_path_record_index in path_record_indices {
            let block_tree_index = blocks.len() as u32;
            blocks.push(BomBlock::Tree(BomBlockTree {
                block_paths_index: blocks.len() as u32 + 1,
                block_size: 64,
                ..Default::default()
            }));
            blocks.push(BomBlock::Paths(BomBlockPaths {
                is_path_info: 1,
                ..Default::default()
            }));
            blocks.push(BomBlock::PathRecordPointer(BomBlockPathRecordPointer {
                block_path_record_index,
            }));
            blocks.push(BomBlock::TreePointer(BomBlockTreePointer {
                block_tree_index,
            }));
        }

        // The Paths variable points to a Tree + Paths.
        //
        // The Paths blocks are a bit complicated. The primary Paths is a pointer
        // to another one. And, due to the 4096 block size limit, there can be multiple
        // Paths blocks.
        const PATHS_BLOCK_SIZE: u32 = 4096;

        // A tree node has a 12 byte header with an 8 byte vector, so based on the block size we can
        // calculate how many elements we can fit into a single tree node.
        const MAX_TREE_CHILD_NODES: usize = ((PATHS_BLOCK_SIZE - 12) / 8) as usize;

        // Build the tree from the bottom up, starting with leaf nodes
        let leaf_count = paths_entries.len().div_ceil(MAX_TREE_CHILD_NODES).max(1);

        // When building our tree, we need to know what child nodes to store in, so at each level,
        // we keep metadata about nodes we inserted as blocks already. The next level up can then
        // build its own blocks out of these values and then store its own Subtree data.
        struct Subtree {
            // The ID of the block we inserted (the node itself)
            block_id: u32,
            // A direct pointer at the largest file name block this tree stores.
            maximum_key_block_id: u32,
        }
        // level holds all elements we inserted at the current level. Initially this will keep track
        // of the leaf nodes we inserted.
        let mut level: Vec<Subtree> = Vec::with_capacity(leaf_count);

        for index in 0..leaf_count {
            let start = index * MAX_TREE_CHILD_NODES;
            let end = (start + MAX_TREE_CHILD_NODES).min(paths_entries.len());
            let paths = &paths_entries[start..end];

            // We haven't inserted this block yet, so it's ID is the current size of the blocks
            // array.
            let block_id = blocks.len() as u32;

            // The previous block got the previous ID, but if it's the first node, it has no
            // previous block
            let previous_block = if index == 0 { 0 } else { block_id - 1 };
            // Same for next block
            let next_block = if index == leaf_count - 1 {
                0
            } else {
                block_id + 1
            };

            // This is the largest file name reference this block holds. Used for tree searching
            let maximum_key_block_id = paths.last().map(|entry| entry.file_index).unwrap_or(0);

            blocks.push(BomBlock::Paths(BomBlockPaths {
                is_path_info: 1,
                count: paths.len() as u16,
                // By setting these fields at the leaf nodes, it's possible to find the
                // first/leftmost child and then walk the tree sequentially left-to-right by
                // following the next block. No need to walk up the tree again.
                next_paths_block_index: next_block as u32,
                previous_paths_block_index: previous_block as u32,
                paths: paths.to_vec(),
            }));
            level.push(Subtree {
                block_id,
                maximum_key_block_id,
            });
        }

        // Now we walk up the tree, building nodes that hold their children, starting with leaf
        // nodes we created above

        // As long as the last level we built ended up with more than one node, we still haven't
        // reached a root node yet (a single node pointing to the entire tree).
        while level.len() > 1 {
            // At each level, we find out how many nodes we're going to need for it based on the
            // nodes stored at the last level and the maximum nodes we can hold.
            let parent_node_count = level.len().div_ceil(MAX_TREE_CHILD_NODES);

            // This is going to be our new "level" when we're done (the parent level)
            let mut parents: Vec<Subtree> = Vec::with_capacity(parent_node_count);

            for index in 0..parent_node_count {
                let start = index * MAX_TREE_CHILD_NODES;
                let end = (start + MAX_TREE_CHILD_NODES).min(level.len());
                let children = &level[start..end];

                // We definitely have at least one child (or it's an error)
                // The maximum_key_block_id here is always non-zero as we only set it to zero for
                // BomPathsEntry as explained below.
                let maximum_key_block_id = children.last().unwrap().maximum_key_block_id;

                let paths: Vec<BomPathsEntry> = children
                    .iter()
                    .enumerate()
                    .map(|(index, child)| {
                        // This is a reference to another BomBlockPaths block, i.e. not a leaf. The
                        // fields have a different meaning.
                        BomPathsEntry {
                            // This is the child block ID
                            block_index: child.block_id,
                            // This is a block ID for the largest child in the entire subtree, i.e.
                            // it points directly at last path in sorting order for this subtree. Used
                            // to search the tree efficiently.
                            // The value is 0 for the last child (at least that's what Apple does)
                            file_index: if index + 1 == children.len() {
                                0
                            } else {
                                child.maximum_key_block_id
                            },
                        }
                    })
                    .collect();

                let block_id = blocks.len() as u32;

                // The previous block got the previous ID, but if it's the first node, it has no
                // previous block
                let previous_block = if index == 0 { 0 } else { block_id - 1 };
                // Same for next block
                let next_block = if index == parent_node_count - 1 {
                    0
                } else {
                    block_id + 1
                };

                blocks.push(BomBlock::Paths(BomBlockPaths {
                    is_path_info: 0,
                    // This looks a bit odd, but Apple always expects at least one element (the
                    // final one, where the file_index is 0, see above on maximum_key_block_id).
                    // As a result, we reduce the count by 1, but write the full paths array below.
                    count: (paths.len() - 1) as u16,
                    next_paths_block_index: next_block as u32,
                    previous_paths_block_index: previous_block as u32,
                    paths: paths,
                }));
                parents.push(Subtree {
                    block_id,
                    maximum_key_block_id,
                });
            }

            // If we only inserted one parent, we just found our root node and the loop will stop
            level = parents;
        }

        let root_node_block_id = level.first().unwrap().block_id;

        blocks.push(BomBlock::Tree(BomBlockTree {
            block_paths_index: root_node_block_id,
            block_size: PATHS_BLOCK_SIZE,
            path_count: paths_entries.len() as u32,
            ..Default::default()
        }));
        vars_index.count += 1;
        vars_index
            .vars
            .push(BomVar::new((blocks.len() - 1) as _, "Paths")?);

        // Add records for other variables.

        // HLIndex is Tree + Paths.
        blocks.push(BomBlock::Tree(BomBlockTree {
            block_paths_index: blocks.len() as u32 + 1,
            block_size: PATHS_BLOCK_SIZE,
            ..Default::default()
        }));
        vars_index.count += 1;
        vars_index
            .vars
            .push(BomVar::new((blocks.len() - 1) as _, "HLIndex")?);
        blocks.push(BomBlock::Paths(BomBlockPaths {
            is_path_info: 1,
            ..Default::default()
        }));

        // VIndex is VIndex + Tree + Paths.
        blocks.push(BomBlock::VIndex(BomBlockVIndex {
            a: 1,
            tree_block_index: blocks.len() as u32 + 1,
            b: 0,
            c: 0,
        }));
        vars_index.count += 1;
        vars_index
            .vars
            .push(BomVar::new((blocks.len() - 1) as _, "VIndex")?);
        blocks.push(BomBlock::Tree(BomBlockTree {
            block_paths_index: blocks.len() as u32 + 1,
            block_size: PATHS_BLOCK_SIZE,
            ..Default::default()
        }));
        blocks.push(BomBlock::Paths(BomBlockPaths {
            is_path_info: 1,
            ..Default::default()
        }));

        // Size64 is Tree + Paths.
        blocks.push(BomBlock::Tree(BomBlockTree {
            block_paths_index: blocks.len() as u32 + 1,
            block_size: PATHS_BLOCK_SIZE,
            ..Default::default()
        }));
        vars_index.count += 1;
        vars_index
            .vars
            .push(BomVar::new((blocks.len() - 1) as _, "Size64")?);
        blocks.push(BomBlock::Paths(BomBlockPaths {
            is_path_info: 1,
            ..Default::default()
        }));

        // Now that we've assembled all the blocks as data structures, it is time to write
        // them out.
        //
        // The header contains offsets and sizes of variable length data, which we won't
        // know until we produced it. Furthermore, the blocks index refers to file level
        // offsets. There's kind of a chicken and egg problem here. We side step it by
        // starting blocks data at a fixed file offset, giving plenty of room for the
        // file header.
        const BLOCK_DATA_FILE_OFFSET: u32 = 512;

        let mut blocks_index = BomBlocksIndex::default();
        let mut blocks_writer = Cursor::new(Vec::<u8>::new());

        for block in &blocks {
            let start_offset = blocks_writer.position();
            block.write(&mut blocks_writer)?;
            let end_offset = blocks_writer.position();

            blocks_index.count += 1;
            blocks_index.blocks.push(BomBlocksEntry {
                file_offset: BLOCK_DATA_FILE_OFFSET + start_offset as u32,
                length: (end_offset - start_offset) as _,
            });
        }

        let blocks_data = blocks_writer.into_inner();
        let vars_index_data = vars_index.to_vec()?;
        let blocks_index_data = blocks_index.to_vec()?;

        // The vars index is small. We can put it after the header.
        const VARS_INDEX_OFFSET: u32 = 128;

        // The blocks index goes after the blocks data. We align on 64 byte boundary
        // because why not.
        let blocks_index_offset = BLOCK_DATA_FILE_OFFSET
            + blocks_data.len() as u32
            + (64 - blocks_data.len() % 64) as u32;

        let header = BomHeader {
            magic: *b"BOMStore",
            version: 1,
            number_of_blocks: blocks.len() as _,
            blocks_index_offset,
            blocks_index_length: blocks_index_data.len() as _,
            vars_index_offset: VARS_INDEX_OFFSET,
            vars_index_length: vars_index_data.len() as _,
        };

        // We have all the requisite parts. Time to write it.
        let mut writer = Cursor::new(Vec::<u8>::new());
        writer.iowrite_with(header, scroll::BE)?;

        // Pad to vars index.
        for _ in 0..VARS_INDEX_OFFSET - writer.position() as u32 {
            writer.write_all(b"\0")?;
        }

        writer.write_all(&vars_index_data)?;

        // Pad to blocks data.
        for _ in 0..BLOCK_DATA_FILE_OFFSET - writer.position() as u32 {
            writer.write_all(b"\0")?;
        }

        writer.write_all(&blocks_data)?;

        // Pad to blocks index.
        for _ in 0..blocks_index_offset - writer.position() as u32 {
            writer.write_all(b"\0")?;
        }

        writer.write_all(&blocks_index_data)?;

        Ok(writer.into_inner())
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::BomBuilder;
    use crate::{Error, ParsedBom};
    use std::fs;

    #[test]
    fn list_paths_in_tree() -> Result<(), Error> {
        // Make enough files to require a tree so we can confirm we can still find all the files.
        const FILE_COUNT: usize = 600;
        let temp = tempfile::tempdir()?;
        let root = temp.path().join("root");
        let nested = root.join("nested");
        fs::create_dir_all(&nested)?;
        for index in 0..FILE_COUNT {
            fs::write(nested.join(format!("file-{index:03}")), b"abc")?;
        }

        let mut builder = BomBuilder::default();
        builder.add_directory(&root)?;
        let bytes = builder.build_bom()?;
        let paths = ParsedBom::parse(&bytes)?.paths()?;
        assert_eq!(paths.len(), FILE_COUNT + 2);
        assert_eq!(paths[0].path(), ".");
        assert_eq!(paths[1].path(), "./nested");
        for (index, path) in paths[2..].iter().enumerate() {
            assert_eq!(path.path(), format!("./nested/file-{index:03}"));
        }

        Ok(())
    }
}
