//! A part's `data`, the primary part's or a deferred one's, written by `projection::writer`.

use super::*;

/// The primary part's `data`
/// `patches`: what plugins changed in it
pub(crate) fn primary<'p>(
    run: &OperationRun<'p, '_>,
    rejected: Option<&Trie>,
    patches: Option<&Patch>,
    out: &mut Vec<u8>,
) -> PartWriteResult<'p> {
    let mut w = PartWriter::new(run, rejected, Part::Primary, None);
    w.announcing = true;
    w.root(patches, out);
    w.done()
}

pub(super) fn patch_at<'a>(patches: &'a Patch, path: &[Seg]) -> Option<&'a Patch> {
    let mut node = patches;
    for item in path {
        node = match item {
            Seg::String(key) => node.key(key)?,
            Seg::Index(i) => node.index(*i as u32)?,
        };
    }
    Some(node)
}

/// A deferred part's `data`, its object's fields
/// `patches`: what plugins changed in the primary part, from the root.
/// `went_out`: the parts written with data before this one,
/// in an earlier payload or earlier in this one: (block, its object)
pub(crate) fn part<'p>(
    run: &OperationRun<'p, '_>,
    rejected: Option<&Trie>,
    patches: Option<&Patch>,
    went_out: &rustc_hash::FxHashSet<(u16, u32)>,
    at: &DeferInstance,
    out: &mut Vec<u8>,
) -> Result<PartWriteResult<'p>, Failed<'p>> {
    let mut w = PartWriter::new(run, rejected, Part::Deferred(at.block), Some(went_out));
    w.announcing = true;
    w.start = &at.path;
    // the objects above the part's own, its own goes on when it's written
    w.objects
        .extend_from_slice(&at.objects[..at.objects.len().saturating_sub(1)]);
    let patch = patches.and_then(|p| patch_at(p, &at.path));
    let mark = out.len();
    let written = if rejected.is_some() || patch.is_some() {
        w.object::<true, true>(
            &Place::start(),
            at.layout,
            at.ty,
            at.first,
            at.rejected_at,
            patch,
            out,
        )
    } else {
        w.object::<false, true>(&Place::start(), at.layout, at.ty, at.first, None, None, out)
    };
    if matches!(written, Written::Null | Written::SentNull) {
        out.truncate(mark);
        return Err(Failed(w.done().nulls));
    }
    Ok(w.done())
}
