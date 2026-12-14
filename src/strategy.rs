//! The fixed write strategy for archive tables.
//!
//! The stock Vortex writer samples every chunk against a catalogue of schemes to pick an
//! encoding. An archive has a fixed schema whose columns have well-known shapes, so instead each
//! column is hard-wired to one encoding tree and no time is spent on sampling:
//!
//! | column     | encoding                                   |
//! |------------|--------------------------------------------|
//! | `path`     | FSST                                       |
//! | `uid`      | dictionary, with run-end encoded codes     |
//! | `mode`     | dictionary, with FSST encoded values       |
//! | `contents` | Zstd (the encoding the compact compressor uses for binary) |

use std::sync::Arc;

use vortex::array::ArrayRef;
use vortex::array::ExecutionCtx;
use vortex::array::IntoArray;
use vortex::array::arrays::DictArray;
use vortex::array::arrays::PrimitiveArray;
use vortex::array::arrays::VarBinArray;
use vortex::array::arrays::VarBinViewArray;
use vortex::array::arrays::dict::DictArraySlotsExt;
use vortex::array::arrays::primitive::PrimitiveArrayExt;
use vortex::array::arrays::varbin::VarBinArraySlotsExt;
use vortex::array::builders::dict::UNCONSTRAINED;
use vortex::array::builders::dict::dict_encode_with_constraints;
use vortex::dtype::FieldPath;
use vortex::encodings::fsst::FSST;
use vortex::encodings::fsst::FSSTArrayExt;
use vortex::encodings::fsst::FSSTArraySlotsExt;
use vortex::encodings::fsst::fsst_compress;
use vortex::encodings::fsst::fsst_train_compressor;
use vortex::encodings::runend::RunEnd;
use vortex::encodings::zstd::Zstd;
use vortex::error::VortexResult;
use vortex::layout::LayoutStrategy;
use vortex::layout::layouts::buffered::BufferedStrategy;
use vortex::layout::layouts::chunked::writer::ChunkedLayoutStrategy;
use vortex::layout::layouts::collect::CollectStrategy;
use vortex::layout::layouts::compressed::CompressingStrategy;
use vortex::layout::layouts::compressed::CompressorPlugin;
use vortex::layout::layouts::flat::writer::FlatLayoutStrategy;
use vortex::layout::layouts::repartition::RepartitionStrategy;
use vortex::layout::layouts::repartition::RepartitionWriterOptions;
use vortex::layout::layouts::table::TableStrategy;

use crate::schema::CONTENTS;
use crate::schema::MODE;
use crate::schema::PATH;
use crate::schema::UID;

/// Rows per chunk for the metadata columns (`path`, `uid`, `mode`).
///
/// These columns are tiny next to `contents`, so large chunks cost nothing on a selective read
/// and give FSST and the dictionaries more to work with.
const METADATA_ROWS_PER_CHUNK: usize = 1 << 16;

/// Compressed bytes of a metadata column buffered so its chunks land next to each other on disk.
const METADATA_BUFFER_BYTES: u64 = 2 << 20;

/// Knobs for the archive write strategy.
#[derive(Debug, Clone, Copy)]
pub struct ArchiveOptions {
    /// Zstd level for `contents`.
    pub zstd_level: i32,
    /// Target uncompressed size of one `contents` chunk. A selective read has to fetch and
    /// decompress the whole chunk holding a file, so this trades ratio against latency.
    pub block_size: usize,
}

impl Default for ArchiveOptions {
    fn default() -> Self {
        Self {
            zstd_level: 3,
            block_size: 1 << 20,
        }
    }
}

/// FSST with a symbol table trained on this chunk.
fn compress_fsst(array: &ArrayRef, ctx: &mut ExecutionCtx) -> VortexResult<ArrayRef> {
    let compressor = fsst_train_compressor(array, ctx)?;
    let fsst = fsst_compress(array, &compressor, ctx)?;

    // `fsst_compress` leaves the lengths and code offsets at their widest type; narrowing them
    // is a single min/max pass, not a compression decision.
    let lengths = fsst
        .uncompressed_lengths()
        .clone()
        .execute::<PrimitiveArray>(ctx)?
        .narrow(ctx)?;
    let codes = fsst.codes();
    let offsets = codes
        .offsets()
        .clone()
        .execute::<PrimitiveArray>(ctx)?
        .narrow(ctx)?;
    let codes = VarBinArray::try_new(
        offsets.into_array(),
        codes.bytes().clone(),
        codes.dtype().clone(),
        codes.validity()?,
        ctx,
    )?;
    Ok(FSST::try_new_with_symbol_table(
        fsst.dtype().clone(),
        fsst.symbol_table(),
        codes,
        lengths.into_array(),
        ctx,
    )?
    .into_array())
}

/// `path`: always FSST.
fn compress_path(array: &ArrayRef, ctx: &mut ExecutionCtx) -> VortexResult<ArrayRef> {
    compress_fsst(array, ctx)
}

/// `uid`: dictionary whose codes are run-end encoded.
fn compress_uid(array: &ArrayRef, ctx: &mut ExecutionCtx) -> VortexResult<ArrayRef> {
    let dict = dict_encode_with_constraints(array, &UNCONSTRAINED, ctx)?;
    let codes = RunEnd::encode(dict.codes().clone(), ctx)?.into_array();
    Ok(DictArray::try_new(codes, dict.values().clone())?.into_array())
}

/// `mode`: dictionary whose string values are FSST encoded.
fn compress_mode(array: &ArrayRef, ctx: &mut ExecutionCtx) -> VortexResult<ArrayRef> {
    let dict = dict_encode_with_constraints(array, &UNCONSTRAINED, ctx)?;
    let values = compress_fsst(dict.values(), ctx)?;
    Ok(DictArray::try_new(dict.codes().clone(), values)?.into_array())
}

/// `contents`: one Zstd frame per chunk, no trained dictionary.
fn compress_contents(level: i32) -> impl CompressorPlugin {
    move |array: &ArrayRef, ctx: &mut ExecutionCtx| -> VortexResult<ArrayRef> {
        let values = array.clone().execute::<VarBinViewArray>(ctx)?;
        // `values_per_frame = 0` puts the whole chunk in a single frame.
        Ok(Zstd::from_var_bin_view_without_dict(&values, level, 0, ctx)?.into_array())
    }
}

/// Regroup a metadata column into large chunks, compress each with `compressor`, and write them
/// contiguously.
fn metadata_column<C: CompressorPlugin>(compressor: C) -> Arc<dyn LayoutStrategy> {
    let leaf = BufferedStrategy::new(
        ChunkedLayoutStrategy::new(FlatLayoutStrategy::default()),
        METADATA_BUFFER_BYTES,
    );
    // No per-chunk statistics: nothing prunes on them, and they would be the only sampling-like
    // pass left in the write path.
    let compress = CompressingStrategy::new(leaf, compressor).with_stats(&[]);
    Arc::new(RepartitionStrategy::new(
        compress,
        RepartitionWriterOptions {
            block_size_minimum: 0,
            block_len_multiple: METADATA_ROWS_PER_CHUNK,
            block_size_target: None,
            canonicalize: true,
        },
    ))
}

/// Build the layout strategy for an archive table.
pub fn archive_strategy(options: ArchiveOptions) -> Arc<dyn LayoutStrategy> {
    // `contents` chunks arrive from the writer already sized to `block_size`, so they are
    // compressed and written exactly as pushed: one chunk, one Zstd frame, one segment.
    let contents: Arc<dyn LayoutStrategy> = Arc::new(
        CompressingStrategy::new(
            ChunkedLayoutStrategy::new(FlatLayoutStrategy::default()),
            compress_contents(options.zstd_level),
        )
        .with_stats(&[]),
    );

    // The schema has no nullable structs and no fields beyond the four below, so the validity
    // and fallback strategies are never exercised; plain flat layouts keep them harmless.
    let flat: Arc<dyn LayoutStrategy> = Arc::new(FlatLayoutStrategy::default());
    let validity: Arc<dyn LayoutStrategy> = Arc::new(CollectStrategy::new(Arc::clone(&flat)));

    Arc::new(
        TableStrategy::new(validity, flat)
            .with_field_writer(FieldPath::from_name(PATH), metadata_column(compress_path))
            .with_field_writer(FieldPath::from_name(UID), metadata_column(compress_uid))
            .with_field_writer(FieldPath::from_name(MODE), metadata_column(compress_mode))
            .with_field_writer(FieldPath::from_name(CONTENTS), contents),
    )
}

#[cfg(test)]
mod tests {
    use vortex::VortexSessionDefault;
    use vortex::array::VortexSessionExecute;
    use vortex::buffer::Buffer;
    use vortex::session::VortexSession;

    use super::*;

    /// The encoding tree of `array`, one node per line.
    fn tree(array: &ArrayRef) -> String {
        array.display_tree().to_string()
    }

    #[test]
    fn path_is_fsst() -> VortexResult<()> {
        let session = VortexSession::default();
        let mut ctx = session.create_execution_ctx();
        let paths = VarBinViewArray::from_iter_str(
            (0..1000).map(|i| format!("src/dir{}/file{i}.rs", i % 7)),
        )
        .into_array();
        let compressed = compress_path(&paths, &mut ctx)?;
        assert!(compressed.is::<FSST>(), "{}", tree(&compressed));
        Ok(())
    }

    #[test]
    fn uid_is_dict_over_runend_codes() -> VortexResult<()> {
        let session = VortexSession::default();
        let mut ctx = session.create_execution_ctx();
        let uids =
            Buffer::from_iter((0..1000u32).map(|i| if i < 900 { 501 } else { 0 })).into_array();
        let compressed = compress_uid(&uids, &mut ctx)?;
        let dict = compressed
            .as_opt::<vortex::array::arrays::Dict>()
            .expect("dict");
        assert!(dict.codes().is::<RunEnd>(), "{}", tree(&compressed));
        assert_eq!(dict.values().len(), 2);
        Ok(())
    }

    #[test]
    fn mode_is_dict_over_fsst_values() -> VortexResult<()> {
        let session = VortexSession::default();
        let mut ctx = session.create_execution_ctx();
        let modes = VarBinViewArray::from_iter_str(
            (0..1000).map(|i| if i % 10 == 0 { "040755" } else { "100644" }),
        )
        .into_array();
        let compressed = compress_mode(&modes, &mut ctx)?;
        let dict = compressed
            .as_opt::<vortex::array::arrays::Dict>()
            .expect("dict");
        assert!(dict.values().is::<FSST>(), "{}", tree(&compressed));
        assert_eq!(dict.values().len(), 2);
        Ok(())
    }

    #[test]
    fn contents_is_zstd() -> VortexResult<()> {
        let session = VortexSession::default();
        let mut ctx = session.create_execution_ctx();
        let contents =
            VarBinViewArray::from_iter_bin((0..100).map(|i| vec![i as u8; 4096])).into_array();
        let compressed = compress_contents(3).compress_chunk(&contents, &mut ctx)?;
        assert!(compressed.is::<Zstd>(), "{}", tree(&compressed));
        assert!(compressed.nbytes() < contents.nbytes() / 10);
        Ok(())
    }
}
