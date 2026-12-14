//! `var`: a `tar`-like front end for Vortex archives.
//!
//! ```text
//! var -cf archive.var dir/ file      # create
//! var -xf archive.var [-C dest]      # extract everything
//! var -xf archive.var dir/sub file   # extract some members
//! var -tf archive.var                # list
//! ```

use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use anyhow::bail;
use clap::ArgGroup;
use clap::Parser;
use vortex_archive::Archive;
use vortex_archive::ArchiveOptions;

#[derive(Parser, Debug)]
#[command(name = "var", version, about = "Archive files into a Vortex table")]
#[command(group(ArgGroup::new("operation").required(true).args(["create", "extract", "list"])))]
struct Args {
    /// Create a new archive from PATHS.
    #[arg(short = 'c', long)]
    create: bool,

    /// Extract from the archive: everything, or only the PATHS given.
    #[arg(short = 'x', long)]
    extract: bool,

    /// List the contents of the archive.
    #[arg(short = 't', long)]
    list: bool,

    /// The archive file.
    #[arg(short = 'f', long, value_name = "ARCHIVE")]
    file: PathBuf,

    /// Change to DIR before archiving or extracting.
    #[arg(short = 'C', long, value_name = "DIR")]
    directory: Option<PathBuf>,

    /// List each entry as it is processed.
    #[arg(short = 'v', long)]
    verbose: bool,

    /// Zstd level for file contents.
    #[arg(long, default_value_t = ArchiveOptions::default().zstd_level)]
    level: i32,

    /// Target uncompressed bytes of file contents per block. Smaller blocks make extracting a
    /// single file cheaper; larger blocks compress better.
    #[arg(long, value_name = "BYTES", default_value_t = ArchiveOptions::default().block_size)]
    block_size: usize,

    /// With -c: files and directories to archive. With -x: members to extract.
    #[arg(value_name = "PATHS")]
    paths: Vec<PathBuf>,
}

/// `tar` accepts its operation bundle without a dash (`tar cvf a.tar dir`); so does `var`.
fn normalize_args() -> Vec<String> {
    let mut args: Vec<String> = std::env::args().collect();
    if let Some(first) = args.get_mut(1)
        && !first.starts_with('-')
        && first.chars().all(|c| "cxtvf".contains(c))
    {
        first.insert(0, '-');
    }
    args
}

async fn run(args: Args) -> Result<()> {
    // The archive path is relative to where `var` was started, not to `-C`.
    let archive = std::path::absolute(&args.file)?;
    if let Some(directory) = &args.directory {
        if args.extract {
            std::fs::create_dir_all(directory)?;
        }
        std::env::set_current_dir(directory)?;
    }
    let session = vortex_archive::session();

    if args.create {
        if args.paths.is_empty() {
            bail!("refusing to create an empty archive");
        }
        let options = ArchiveOptions {
            zstd_level: args.level,
            block_size: args.block_size,
        };
        vortex_archive::create(&session, &archive, &args.paths, options, args.verbose).await?;
    } else if args.extract {
        let members = args
            .paths
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        Archive::open(&session, &archive)
            .await?
            .extract(&PathBuf::from("."), &members, args.verbose)
            .await?;
    } else {
        let paths = Archive::open(&session, &archive).await?.paths().await?;
        let mut stdout = std::io::stdout().lock();
        for path in paths {
            writeln!(stdout, "{path}")?;
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args = Args::parse_from(normalize_args());
    match run(args).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("var: {error:#}");
            ExitCode::FAILURE
        }
    }
}
