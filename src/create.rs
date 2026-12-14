//! Creating an archive from a set of paths.

use std::fmt::Write as _;
use std::fs;
use std::fs::File;
use std::io::Read;
use std::ops::Range;
use std::os::unix::ffi::OsStrExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use tokio::sync::mpsc;
use vortex::array::ArrayRef;
use vortex::array::IntoArray;
use vortex::array::arrays::StructArray;
use vortex::array::arrays::VarBinViewArray;
use vortex::array::validity::Validity;
use vortex::buffer::Buffer;
use vortex::file::WriteOptionsSessionExt;
use vortex::session::VortexSession;
use walkdir::WalkDir;
use walkdir::os::unix::MetadataExt;

use crate::schema::CONTENTS;
use crate::schema::MODE;
use crate::schema::PATH;
use crate::schema::S_IFDIR;
use crate::schema::S_IFLNK;
use crate::schema::S_IFMT;
use crate::schema::S_IFREG;
use crate::schema::UID;
use crate::schema::archive_dtype;
use crate::strategy::ArchiveOptions;
use crate::strategy::archive_strategy;

/// What [`create`] wrote.
#[derive(Debug, Clone, Copy)]
pub struct CreateSummary {
    /// Number of entries (files, directories and symlinks).
    pub entries: u64,
    /// Total bytes of file contents before compression.
    pub content_bytes: u64,
    /// Size of the archive file.
    pub archive_bytes: u64,
}

/// The column buffers for the batch being filled.
///
/// One `Batch` lives for the whole walk. Each variable-length column is a single contiguous
/// buffer plus the end offset of every value, so adding a row never allocates once the buffers
/// have grown to the size of a block: file bytes are read straight into `contents`, and names
/// and modes are formatted in place. [`Batch::take_array`] copies the rows into a Vortex array
/// and clears the buffers, keeping their capacity for the next batch.
#[derive(Default)]
struct Batch {
    paths: String,
    path_ends: Vec<usize>,
    uids: Vec<u32>,
    modes: String,
    mode_ends: Vec<usize>,
    contents: Vec<u8>,
    content_ends: Vec<usize>,
}

/// The byte range of each value in a column whose values end at `ends`.
fn spans(ends: &[usize]) -> impl Iterator<Item = Range<usize>> {
    let starts = std::iter::once(0).chain(ends.iter().copied());
    starts
        .zip(ends.iter().copied())
        .map(|(start, end)| start..end)
}

impl Batch {
    fn len(&self) -> usize {
        self.uids.len()
    }

    /// Copy the buffered rows into a struct array, then reset for the next batch.
    fn take_array(&mut self, block_size: usize) -> Result<ArrayRef> {
        let array = StructArray::try_new(
            [PATH, UID, MODE, CONTENTS].into(),
            vec![
                VarBinViewArray::from_iter_str(spans(&self.path_ends).map(|s| &self.paths[s]))
                    .into_array(),
                Buffer::<u32>::copy_from(&self.uids).into_array(),
                VarBinViewArray::from_iter_str(spans(&self.mode_ends).map(|s| &self.modes[s]))
                    .into_array(),
                VarBinViewArray::from_iter_bin(
                    spans(&self.content_ends).map(|s| &self.contents[s]),
                )
                .into_array(),
            ],
            self.len(),
            Validity::NonNullable,
        )?
        .into_array();

        self.paths.clear();
        self.path_ends.clear();
        self.uids.clear();
        self.modes.clear();
        self.mode_ends.clear();
        self.contents.clear();
        self.content_ends.clear();
        // One huge file must not pin its size in memory for the rest of the walk.
        if self.contents.capacity() > block_size.saturating_mul(4) {
            self.contents.shrink_to(block_size);
        }
        Ok(array)
    }
}

/// A finished batch on its way to the writer.
struct Chunk {
    array: ArrayRef,
    content_bytes: usize,
}

/// Append the name `path` is stored under to `out`: the path as given, minus any root or `.`
/// components, so extraction is always relative (as `tar` does by default). Appends nothing for
/// a path with no name of its own, such as `.` or `/`.
fn append_archive_name(path: &Path, out: &mut String) -> Result<()> {
    let start = out.len();
    for component in path.components() {
        match component {
            Component::Normal(part) => {
                let part = part
                    .to_str()
                    .ok_or_else(|| anyhow!("path is not valid UTF-8: {}", path.display()))?;
                if out.len() > start {
                    out.push('/');
                }
                out.push_str(part);
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
            Component::ParentDir => {
                return Err(anyhow!(
                    "refusing to archive path with `..`: {}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

/// Walk `inputs`, calling `emit` with each full batch.
fn walk(
    inputs: &[PathBuf],
    block_size: usize,
    verbose: bool,
    mut emit: impl FnMut(Chunk) -> Result<()>,
) -> Result<()> {
    let mut batch = Batch::default();
    let mut flush = |batch: &mut Batch| -> Result<()> {
        let content_bytes = batch.contents.len();
        emit(Chunk {
            array: batch.take_array(block_size)?,
            content_bytes,
        })
    };

    for input in inputs {
        // Sorted so that an archive of the same tree is byte-for-byte reproducible, and so files
        // that sit together in a directory compress together.
        for entry in WalkDir::new(input).sort_by_file_name() {
            let entry = entry?;
            let path = entry.path();
            let metadata = entry.metadata()?;
            let mode = metadata.mode();
            let kind = mode & S_IFMT;
            if !matches!(kind, S_IFREG | S_IFLNK | S_IFDIR) {
                eprintln!("var: {}: unsupported file type, skipped", path.display());
                continue;
            }

            // A file that would overflow the current block starts a new one, so a big file gets
            // a block to itself rather than dragging small neighbours into it.
            let size = if kind == S_IFREG {
                usize::try_from(metadata.len())?
            } else {
                0
            };
            if batch.len() > 0 && batch.contents.len() + size > block_size {
                flush(&mut batch)?;
            }

            let name_start = batch.paths.len();
            append_archive_name(path, &mut batch.paths)?;
            if batch.paths.len() == name_start {
                continue;
            }
            if verbose {
                eprintln!("a {}", &batch.paths[name_start..]);
            }
            match kind {
                S_IFREG => {
                    File::open(path)
                        .and_then(|mut file| file.read_to_end(&mut batch.contents))
                        .with_context(|| format!("reading {}", path.display()))?;
                }
                S_IFLNK => batch
                    .contents
                    .extend_from_slice(fs::read_link(path)?.as_os_str().as_bytes()),
                _ => {}
            }
            write!(batch.modes, "{mode:06o}")?;

            batch.path_ends.push(batch.paths.len());
            batch.uids.push(metadata.uid());
            batch.mode_ends.push(batch.modes.len());
            batch.content_ends.push(batch.contents.len());
        }
    }
    if batch.len() > 0 {
        flush(&mut batch)?;
    }
    Ok(())
}

/// Archive `inputs` (files or directory trees) into a new archive at `archive`.
pub async fn create(
    session: &VortexSession,
    archive: &Path,
    inputs: &[PathBuf],
    options: ArchiveOptions,
    verbose: bool,
) -> Result<CreateSummary> {
    // The walker does blocking file IO on its own thread and hands over a few batches at a time,
    // so reading the tree overlaps with compression without buffering the tree in memory.
    let (sender, mut receiver) = mpsc::channel::<Chunk>(4);
    let walker = {
        let inputs = inputs.to_vec();
        std::thread::spawn(move || {
            walk(&inputs, options.block_size, verbose, |chunk| {
                sender
                    .blocking_send(chunk)
                    .map_err(|_| anyhow!("archive writer stopped"))
            })
        })
    };

    let file = tokio::fs::File::create(archive)
        .await
        .with_context(|| format!("creating {}", archive.display()))?;
    let mut writer = session
        .write_options()
        .with_strategy(archive_strategy(options))
        .writer(file, archive_dtype());

    let mut entries = 0u64;
    let mut content_bytes = 0u64;
    let mut write_error = None;
    while let Some(chunk) = receiver.recv().await {
        entries += chunk.array.len() as u64;
        content_bytes += chunk.content_bytes as u64;
        if let Err(error) = writer.push(chunk.array).await {
            write_error = Some(error);
            break;
        }
    }
    // Dropping the receiver unblocks a walker that is waiting to send.
    drop(receiver);
    let walked = walker.join().map_err(|_| anyhow!("walker panicked"))?;
    if let Some(error) = write_error {
        return Err(error.into());
    }
    walked?;

    let summary = writer.finish().await?;
    Ok(CreateSummary {
        entries,
        content_bytes,
        archive_bytes: summary.size(),
    })
}
