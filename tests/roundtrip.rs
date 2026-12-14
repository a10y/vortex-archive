//! End-to-end tests: archive a tree, then list and extract it.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::path::PathBuf;

use anyhow::Result;
use vortex_archive::Archive;
use vortex_archive::ArchiveOptions;

/// Build a tree with nested directories, an empty file, a file larger than a block, an
/// executable, a symlink and an empty read-only directory.
fn make_tree(root: &Path) -> Result<()> {
    fs::create_dir_all(root.join("tree/a/b"))?;
    fs::create_dir_all(root.join("tree/locked"))?;
    fs::write(root.join("tree/hello.txt"), "hello\n")?;
    fs::write(root.join("tree/empty"), "")?;
    fs::write(root.join("tree/a/run.sh"), "#!/bin/sh\n")?;
    fs::set_permissions(
        root.join("tree/a/run.sh"),
        fs::Permissions::from_mode(0o755),
    )?;
    let big: Vec<u8> = (0..300_000u32).flat_map(|i| i.to_le_bytes()).collect();
    fs::write(root.join("tree/a/b/big.bin"), big)?;
    for i in 0..200 {
        fs::write(
            root.join(format!("tree/a/b/small{i:03}.txt")),
            format!("file {i}\n").repeat(i),
        )?;
    }
    symlink("../run.sh", root.join("tree/a/b/link"))?;
    fs::set_permissions(root.join("tree/locked"), fs::Permissions::from_mode(0o555))?;
    Ok(())
}

/// Every entry under `root` as `(relative path, mode, contents or link target)`, sorted.
fn snapshot(root: &Path) -> Result<Vec<(PathBuf, u32, Vec<u8>)>> {
    let mut entries = Vec::new();
    for entry in walkdir::WalkDir::new(root).min_depth(1).sort_by_file_name() {
        let entry = entry?;
        let metadata = fs::symlink_metadata(entry.path())?;
        let contents = if metadata.is_file() {
            fs::read(entry.path())?
        } else if metadata.is_symlink() {
            fs::read_link(entry.path())?
                .into_os_string()
                .into_encoded_bytes()
        } else {
            Vec::new()
        };
        entries.push((
            entry.path().strip_prefix(root)?.to_path_buf(),
            metadata.permissions().mode(),
            contents,
        ));
    }
    Ok(entries)
}

/// Archive `tree` (relative to `root`) into `root/tree.var`.
async fn archive_tree(root: &Path, options: ArchiveOptions) -> Result<PathBuf> {
    let archive = root.join("tree.var");
    // Entry names are relative to the working directory, as with `tar`.
    std::env::set_current_dir(root)?;
    let session = vortex_archive::session();
    let summary =
        vortex_archive::create(&session, &archive, &[PathBuf::from("tree")], options, false)
            .await?;
    assert_eq!(summary.archive_bytes, fs::metadata(&archive)?.len());
    Ok(archive)
}

// One test function: the tests share the process working directory.
#[tokio::test(flavor = "multi_thread")]
async fn roundtrip() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    make_tree(&root)?;
    let expected = snapshot(&root.join("tree"))?;

    // A small block size forces many content chunks, and a big file that spans none of them.
    let options = ArchiveOptions {
        block_size: 16 << 10,
        ..Default::default()
    };
    let archive = archive_tree(&root, options).await?;
    let session = vortex_archive::session();
    let archive = Archive::open(&session, &archive).await?;

    // Listing: the root directory plus everything under it, in sorted walk order.
    let paths = archive.paths().await?;
    assert_eq!(paths.len(), expected.len() + 1);
    assert_eq!(paths[0], "tree");
    assert!(paths.contains(&"tree/a/b/link".to_string()));

    // Full extraction reproduces contents, modes and symlinks.
    let out = root.join("out");
    let summary = archive.extract(&out, &[], false).await?;
    assert_eq!(summary.entries, paths.len() as u64);
    assert_eq!(snapshot(&out.join("tree"))?, expected);

    // A single file.
    let one = root.join("one");
    let summary = archive
        .extract(&one, &["tree/a/b/small100.txt".to_string()], false)
        .await?;
    assert_eq!(summary.entries, 1);
    assert_eq!(
        fs::read_to_string(one.join("tree/a/b/small100.txt"))?,
        "file 100\n".repeat(100)
    );
    assert_eq!(
        snapshot(&one)?.len(),
        4,
        "only the file and its three parents"
    );

    // A directory member selects everything beneath it, and nothing that merely shares a prefix.
    let sub = root.join("sub");
    archive
        .extract(&sub, &["tree/a/".to_string()], false)
        .await?;
    let got = snapshot(&sub.join("tree/a"))?;
    let want = snapshot(&root.join("tree/a"))?;
    assert_eq!(got, want);
    assert!(!sub.join("tree/hello.txt").exists());

    // A missing member is an error.
    let missing = archive
        .extract(&root.join("none"), &["tree/nope".to_string()], false)
        .await;
    assert!(missing.is_err());

    // So the temporary directory can be removed.
    for locked in [root.join("tree/locked"), out.join("tree/locked")] {
        fs::set_permissions(locked, fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}
