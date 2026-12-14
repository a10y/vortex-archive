//! The fixed schema of an archive table.

use vortex::dtype::DType;
use vortex::dtype::Nullability::NonNullable;
use vortex::dtype::PType;
use vortex::dtype::StructFields;

/// Path of the entry, relative, `/`-separated, as given on the command line.
pub const PATH: &str = "path";
/// Numeric owner of the entry.
pub const UID: &str = "uid";
/// The full `st_mode` as a six digit octal string, e.g. `100644` for a regular file, `040755`
/// for a directory and `120777` for a symlink. It carries the file type as well as the
/// permission bits, which is what lets a four column schema describe a whole tree.
pub const MODE: &str = "mode";
/// File bytes for a regular file, the link target for a symlink, empty for a directory.
pub const CONTENTS: &str = "contents";

/// The dtype of every archive: `{path: utf8, uid: u32, mode: utf8, contents: binary}`.
pub fn archive_dtype() -> DType {
    DType::Struct(
        StructFields::from_iter([
            (PATH, DType::Utf8(NonNullable)),
            (UID, DType::Primitive(PType::U32, NonNullable)),
            (MODE, DType::Utf8(NonNullable)),
            (CONTENTS, DType::Binary(NonNullable)),
        ]),
        NonNullable,
    )
}

/// File type bits of `st_mode`.
pub const S_IFMT: u32 = 0o170000;
pub const S_IFDIR: u32 = 0o040000;
pub const S_IFREG: u32 = 0o100000;
pub const S_IFLNK: u32 = 0o120000;

/// Parse a stored `mode` value back to `st_mode`.
pub fn parse_mode(mode: &str) -> Option<u32> {
    u32::from_str_radix(mode, 8).ok()
}
