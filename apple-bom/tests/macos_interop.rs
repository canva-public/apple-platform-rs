#![cfg(target_os = "macos")]

use apple_bom::{builder::BomBuilder, format::ParsedBom, path::BomPathType};
use std::{
    collections::HashMap, fs, io, os::unix::fs::PermissionsExt, path::Path, process::Command,
};

const MKBOM: &str = "/usr/bin/mkbom";
const LSBOM: &str = "/usr/bin/lsbom";

#[test]
fn reads_apple_mkbom_output() -> Result<(), Box<dyn std::error::Error>> {
    if !Path::new(MKBOM).try_exists()? {
        eprintln!("Skipping BOM interoperability test: {MKBOM} is missing");
        return Ok(());
    }

    let temp = tempfile::tempdir()?;
    let root = temp.path().join("root");
    let bom = temp.path().join("test.bom");

    fs::create_dir(&root)?;
    fs::write(root.join("file.txt"), b"abc")?;
    run_apple_tool(Command::new(MKBOM).arg(&root).arg(&bom))?;
    let data = fs::read(&bom)?;
    let paths = ParsedBom::parse(&data)?.paths()?;
    let paths_by_name: HashMap<_, _> = paths.iter().map(|entry| (entry.path(), entry)).collect();
    assert_eq!(paths_by_name.len(), paths.len(), "BOM has duplicate paths");
    assert_eq!(paths_by_name.len(), 2);
    assert!(paths_by_name.contains_key("."));
    let file = paths_by_name
        .get("./file.txt")
        .expect("BOM should contain ./file.txt");
    assert!(matches!(file.path_type(), BomPathType::File));
    assert_eq!(file.size(), 3);
    assert_eq!(file.crc32(), Some(1_219_131_554));
    Ok(())
}

#[test]
fn apple_lsbom_lists_rust_output() -> Result<(), Box<dyn std::error::Error>> {
    // In this test we write our own writer against Apple's mkbom and then use Apple's lsbom to
    // compare the output of both. It should be identical.
    for tool in [MKBOM, LSBOM] {
        if !Path::new(tool).try_exists()? {
            eprintln!("Skipping BOM interoperability test: {tool} is missing");
            return Ok(());
        }
    }

    let temp = tempfile::tempdir()?;
    let root = temp.path().join("root");
    let nested = root.join("nested");
    fs::create_dir_all(&nested)?;
    fs::create_dir(root.join("empty-dir"))?;
    fs::write(root.join("empty-file"), b"")?;
    let executable = nested.join("run.sh");
    fs::write(&executable, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755))?;

    // We can fit 510 entries into one leaf node, so force a tree by creating more files than that.
    const FILE_COUNT: usize = 600;
    for index in 0..FILE_COUNT {
        fs::write(
            nested.join(format!("file-{index:03}.txt")),
            index.to_string(),
        )?;
    }

    let rust_bom = temp.path().join("rust.bom");
    let mut builder = BomBuilder::default();
    builder.add_directory(&root)?;
    fs::write(&rust_bom, builder.build_bom()?)?;

    let apple_bom = temp.path().join("apple.bom");
    run_apple_tool(Command::new(MKBOM).arg(&root).arg(&apple_bom))?;
    let apple_listing = String::from_utf8(run_apple_tool(
        Command::new(LSBOM).args(["-p", "fmugsct"]).arg(&apple_bom),
    )?)?;
    let rust_listing = String::from_utf8(run_apple_tool(
        Command::new(LSBOM).args(["-p", "fmugsct"]).arg(&rust_bom),
    )?)?;

    let [mut expected, mut actual] =
        [&apple_listing, &rust_listing].map(|s| s.lines().collect::<Vec<_>>());
    assert_eq!(expected.len(), FILE_COUNT + 5, "Apple BOM entry count");
    assert_eq!(actual.len(), expected.len(), "Rust BOM entry count");
    expected.sort_unstable();
    actual.sort_unstable();
    for (actual, expected) in actual.into_iter().zip(expected) {
        assert_eq!(actual, expected);
    }
    Ok(())
}

fn run_apple_tool(command: &mut Command) -> io::Result<Vec<u8>> {
    let output = command.output()?;
    assert!(
        output.status.success(),
        "{command:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(output.stdout)
}
