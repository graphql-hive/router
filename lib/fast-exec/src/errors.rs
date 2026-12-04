//! Subgraph errors, kept as the JSON the subgraph sent.

use crate::parse::object_entries;

/// Copies an error object without its `path`.
pub fn without_path(item: &[u8], out: &mut Vec<u8>) {
    out.push(b'{');
    let mut comma = false;
    let ok = object_entries(item, |key, start, end| {
        if key == b"path" {
            return;
        }
        if comma {
            out.push(b',');
        }
        comma = true;
        out.push(b'"');
        out.extend_from_slice(key);
        out.extend_from_slice(b"\":");
        out.extend_from_slice(&item[start as usize..end as usize]);
    });
    if ok.is_none() {
        out.truncate(out.len() - 1);
        out.extend_from_slice(item);
        return;
    }
    out.push(b'}');
}
