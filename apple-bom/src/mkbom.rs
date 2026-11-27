// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.

#[cfg(unix)]
use {
    apple_bom::{builder::BomBuilder, Error},
    clap::Parser,
    std::{fs, path::PathBuf},
};

#[cfg(unix)]
#[derive(Parser)]
#[command(name = "mkbom")]
struct Cli {
    /// Source directory to record.
    directory: PathBuf,
    /// BOM file to write.
    bom: PathBuf,
}

#[cfg(unix)]
fn run() -> Result<(), Error> {
    let cli = Cli::parse();
    let mut builder = BomBuilder::default();
    builder.add_directory(&cli.directory)?;
    fs::write(&cli.bom, builder.build_bom()?)?;
    Ok(())
}

#[cfg(unix)]
fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}

#[cfg(not(unix))]
fn main() {
    eprintln!("mkbom requires a Unix host");
    std::process::exit(1);
}
