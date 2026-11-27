#![cfg(target_os = "macos")]

use apple_bom::{format::ParsedBom, path::BomPathType};
use std::{collections::HashMap, fs, path::Path, process::Command};

#[test]
fn reads_apple_mkbom_output() -> Result<(), Box<dyn std::error::Error>> {
    let mkbom = Path::new("/usr/bin/mkbom");
    if !mkbom.try_exists()? {
        eprintln!("Skipping BOM interoperability test: /usr/bin/mkbom is missing");
        return Ok(());
    }

    let temp = tempfile::tempdir()?;
    let root = temp.path().join("root");
    let bom = temp.path().join("test.bom");

    fs::create_dir(&root)?;
    fs::write(root.join("file.txt"), b"abc")?;
    let output = Command::new(mkbom).arg(&root).arg(&bom).output()?;
    assert!(
        output.status.success(),
        "mkbom failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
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
