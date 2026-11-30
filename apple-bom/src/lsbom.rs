// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.

#[allow(unused)]
mod cksum;
#[allow(unused)]
mod error;
#[allow(unused)]
mod format;
#[allow(unused)]
mod path;

use {
    crate::{format::ParsedBom, path::BomPathType},
    clap::Parser,
    std::path::PathBuf,
};

type BomResult<T> = Result<T, error::Error>;

#[derive(Parser)]
#[command(name = "lsbom")]
struct Cli {
    /// bom file to list
    bom: PathBuf,
}

fn lsbom(bom_data: &[u8]) -> BomResult<String> {
    let bom = ParsedBom::parse(bom_data)?;

    let output = bom
        .paths()?
        .into_iter()
        .map(|p| {
            let path = p.path();
            let mut output = format!("{path}");
            if let Some(ref file_info) = p.file_info {
                let file_mode = file_info.file_mode;
                let uid = file_info.user_id;
                let gid = file_info.group_id;
                output = format!("{output}\t{file_mode:o}\t{uid}/{gid}");

                match p.path_type() {
                    BomPathType::File | BomPathType::Link => {
                        let size = file_info.size;
                        let checksum = p.crc32().unwrap_or(0);
                        output = format!("{output}\t{size}\t{checksum}");
                    }
                    _ => {}
                };
            }

            if let Some(link_name) = p.link_name() {
                output = format!("{output}\t{link_name}");
            }

            output
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(output)
}

fn main_impl() -> BomResult<()> {
    let cli = Cli::parse();
    let bom_data = std::fs::read(&cli.bom)?;
    println!("{}", lsbom(&bom_data)?);

    Ok(())
}

fn main() {
    let exit_code = match main_impl() {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("Error: {err:?}");
            1
        }
    };

    std::process::exit(exit_code)
}

#[cfg(test)]
mod test {
    use super::*;

    const PYTHON_DATA: &[u8] = include_bytes!("testdata/python-applications.bom");
    const PYTHON_OUTPUT: &str = include_str!("testdata/lsbom/python-applications.txt");
    #[test]
    fn python() -> BomResult<()> {
        let out = lsbom(PYTHON_DATA)?;
        let mut lines: Vec<_> = out.lines().collect();
        lines.sort();

        let mut want_lines: Vec<_> = PYTHON_OUTPUT.lines().collect();
        want_lines.sort();

        assert_eq!(lines.len(), want_lines.len(), "listing length");

        for (i, (got, want)) in lines.into_iter().zip(want_lines.into_iter()).enumerate() {
            assert_eq!(got, want, "Mismatch in line {}", i);
        }
        Ok(())
    }
}
