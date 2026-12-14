//! Listing and extracting an archive.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use futures::StreamExt;
use futures::TryStreamExt;
use vortex::array::ArrayRef;
use vortex::array::VortexSessionExecute;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::arrays::StructArray;
use vortex::array::arrays::VarBinViewArray;
use vortex::array::arrays::struct_::StructArrayExt;
use vortex::buffer::Buffer;
use vortex::expr::get_item;
use vortex::expr::root;
use vortex::file::OpenOptionsSessionExt;
use vortex::file::VortexFile;
use vortex::scan::strict_sorted_buffer::StrictSortedBuffer;
use vortex::session::VortexSession;

use crate::schema::CONTENTS;
use crate::schema::MODE;
use crate::schema::PATH;
use crate::schema::S_IFDIR;
use crate::schema::S_IFLNK;
use crate::schema::S_IFMT;
use crate::schema::S_IFREG;
use crate::schema::UID;
use crate::schema::parse_mode;

/// An open archive.
pub struct Archive {
    file: VortexFile,
    session: VortexSession,
}

/// What [`Archive::extract`] wrote.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExtractSummary {
    /// Number of entries written.
    pub entries: u64,
    /// Total bytes of file contents written.
    pub content_bytes: u64,
}

impl Archive {
    /// Open the archive at `path`. Only the footer is read.
    pub async fn open(session: &VortexSession, path: &Path) -> Result<Self> {
        let file = session
            .open_options()
            .open_path(path)
            .await
            .with_context(|| format!("opening {}", path.display()))?;
        Ok(Self {
            file,
            session: session.clone(),
        })
    }

    /// Number of entries in the archive.
    pub fn len(&self) -> u64 {
        self.file.row_count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// All entry paths, in archive order. Reads only the `path` column.
    pub async fn paths(&self) -> Result<Vec<String>> {
        let projection = get_item(PATH, root()).bind(self.file.dtype())?;
        let mut stream = self
            .file
            .scan()?
            .with_projection(projection)
            .into_array_stream()?;
        let mut ctx = self.session.create_execution_ctx();
        let mut paths = Vec::with_capacity(usize::try_from(self.len())?);
        while let Some(chunk) = stream.try_next().await? {
            let chunk = chunk.execute::<VarBinViewArray>(&mut ctx)?;
            for index in 0..chunk.len() {
                paths.push(String::from_utf8(chunk.bytes_at(index).to_vec())?);
            }
        }
        Ok(paths)
    }

    /// The rows selected by `members`: an entry is selected when it is a member or sits under a
    /// member directory. Every member must select something.
    async fn select(&self, members: &[String]) -> Result<Vec<u64>> {
        let members: Vec<&str> = members.iter().map(|m| m.trim_end_matches('/')).collect();
        let mut found = vec![false; members.len()];
        let mut rows = Vec::new();
        for (row, path) in self.paths().await?.iter().enumerate() {
            let mut selected = false;
            for (member, found) in members.iter().zip(&mut found) {
                let is_match = path
                    .strip_prefix(member)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
                *found |= is_match;
                selected |= is_match;
            }
            if selected {
                rows.push(row as u64);
            }
        }
        if let Some(missing) = members.iter().zip(&found).find(|(_, found)| !**found) {
            bail!("{}: not found in archive", missing.0);
        }
        Ok(rows)
    }

    /// Extract into `dest`. With no `members` the whole archive is extracted; otherwise only the
    /// named entries and anything beneath them, reading just the chunks that hold them.
    pub async fn extract(
        &self,
        dest: &Path,
        members: &[String],
        verbose: bool,
    ) -> Result<ExtractSummary> {
        let mut scan = self.file.scan()?;
        if !members.is_empty() {
            let rows = self.select(members).await?;
            scan = scan.with_row_indices(StrictSortedBuffer::try_new(Buffer::from(rows))?);
        }
        // Chunks are independent, so they are decoded and written out of order, several at once.
        let concurrency = std::thread::available_parallelism().map_or(1, |n| n.get());
        let stream = scan.with_ordered(false).into_array_stream()?;

        let extractor = Arc::new(Extractor {
            dest: dest.to_path_buf(),
            verbose,
            // Only root restores ownership, as with `tar`.
            chown: unsafe { libc::geteuid() } == 0,
            created_dirs: Mutex::default(),
            dir_modes: Mutex::default(),
        });
        let session = self.session.clone();
        let summaries: Vec<ExtractSummary> = stream
            .map_err(anyhow::Error::from)
            .map(|chunk| {
                let extractor = Arc::clone(&extractor);
                let session = session.clone();
                async move {
                    let chunk = chunk?;
                    tokio::task::spawn_blocking(move || extractor.write_chunk(&session, chunk))
                        .await?
                }
            })
            .buffer_unordered(concurrency)
            .try_collect()
            .await?;
        extractor.finish_dirs()?;

        Ok(summaries
            .into_iter()
            .fold(ExtractSummary::default(), |total, chunk| ExtractSummary {
                entries: total.entries + chunk.entries,
                content_bytes: total.content_bytes + chunk.content_bytes,
            }))
    }
}

struct Extractor {
    dest: PathBuf,
    verbose: bool,
    chown: bool,
    /// Directories already known to exist, so each is created once across all chunks.
    created_dirs: Mutex<HashSet<PathBuf>>,
    /// Directory permissions, applied only after every file is written: a read-only directory
    /// must not block the files that go inside it.
    dir_modes: Mutex<Vec<(PathBuf, u32)>>,
}

impl Extractor {
    /// Where an entry lands. Entries that would escape `dest` are rejected.
    fn target(&self, name: &str) -> Result<PathBuf> {
        let path = Path::new(name);
        if !path.components().all(|c| matches!(c, Component::Normal(_))) {
            bail!("refusing to extract unsafe path: {name}");
        }
        Ok(self.dest.join(path))
    }

    fn ensure_dir(&self, dir: &Path) -> io::Result<()> {
        if self.created_dirs.lock().unwrap().contains(dir) {
            return Ok(());
        }
        fs::create_dir_all(dir)?;
        self.created_dirs.lock().unwrap().insert(dir.to_path_buf());
        Ok(())
    }

    fn write_chunk(&self, session: &VortexSession, chunk: ArrayRef) -> Result<ExtractSummary> {
        let mut ctx = session.create_execution_ctx();
        let chunk = chunk.execute::<StructArray>(&mut ctx)?;
        let field = |name: &str| {
            chunk
                .unmasked_field_by_name(name)
                .cloned()
                .map_err(anyhow::Error::from)
        };
        let paths = field(PATH)?.execute::<VarBinViewArray>(&mut ctx)?;
        let uids = field(UID)?.execute::<PrimitiveArray>(&mut ctx)?;
        let uids = uids.as_slice::<u32>();
        let modes = field(MODE)?.execute::<VarBinViewArray>(&mut ctx)?;
        let contents = field(CONTENTS)?.execute::<VarBinViewArray>(&mut ctx)?;

        let mut summary = ExtractSummary::default();
        // Consecutive entries usually share a parent, so remembering the last one skips the lock.
        let mut last_parent = PathBuf::new();
        for row in 0..chunk.len() {
            let name = paths.bytes_at(row);
            let name = std::str::from_utf8(&name)?;
            let mode = modes.bytes_at(row);
            let mode = std::str::from_utf8(&mode)
                .ok()
                .and_then(parse_mode)
                .ok_or_else(|| anyhow!("{name}: invalid mode"))?;
            let target = self.target(name)?;
            if self.verbose {
                eprintln!("x {name}");
            }

            if mode & S_IFMT == S_IFDIR {
                self.ensure_dir(&target)?;
                self.dir_modes.lock().unwrap().push((target.clone(), mode));
            } else {
                if let Some(parent) = target.parent()
                    && parent != last_parent
                {
                    self.ensure_dir(parent)?;
                    last_parent = parent.to_path_buf();
                }
                let data = contents.bytes_at(row);
                match mode & S_IFMT {
                    S_IFREG => {
                        fs::write(&target, &data)
                            .with_context(|| format!("writing {}", target.display()))?;
                        fs::set_permissions(&target, fs::Permissions::from_mode(mode & 0o7777))?;
                        summary.content_bytes += data.len() as u64;
                    }
                    S_IFLNK => {
                        match fs::remove_file(&target) {
                            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                                return Err(error.into());
                            }
                            _ => {}
                        }
                        std::os::unix::fs::symlink(OsStr::from_bytes(&data), &target)?;
                    }
                    _ => bail!("{name}: unsupported file type in mode {mode:o}"),
                }
            }
            if self.chown {
                std::os::unix::fs::lchown(&target, Some(uids[row]), None)?;
            }
            summary.entries += 1;
        }
        Ok(summary)
    }

    /// Apply directory permissions, deepest first.
    fn finish_dirs(&self) -> Result<()> {
        let mut dirs = std::mem::take(&mut *self.dir_modes.lock().unwrap());
        dirs.sort_by(|a, b| b.0.cmp(&a.0));
        for (dir, mode) in dirs {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode & 0o7777))?;
        }
        Ok(())
    }
}
