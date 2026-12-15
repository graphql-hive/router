//! The incremental delivery format: pending, completed and incremental entries.

use super::*;

pub(super) fn write_pending(run: &OperationRun, pending: &[Pending], out: &mut Vec<u8>) {
    out.extend_from_slice(b"\"pending\":[");
    for (n, p) in pending.iter().enumerate() {
        if n > 0 {
            out.push(b',');
        }
        write_id(out, p.id);
        out.extend_from_slice(b",\"path\":");
        p.at.write_path_json(out);
        write_label(run.program, &p.at, out);
        out.push(b'}');
    }
    out.push(b']');
}

/// `{"id":"<id>"`
pub(super) fn write_id(out: &mut Vec<u8>, id: u32) {
    out.extend_from_slice(b"{\"id\":\"");
    out.extend_from_slice(itoa::Buffer::new().format(id).as_bytes());
    out.push(b'"');
}

/// `errors`, then `last`, already JSON
pub(super) fn write_failed(out: &mut Vec<u8>, errors: &[GraphQLError], last: &str) {
    out.extend_from_slice(b",\"errors\":[");
    for error in errors {
        let _ = sonic_rs::to_writer(&mut *out, error);
        out.push(b',');
    }
    out.extend_from_slice(last.as_bytes());
    out.push(b']');
}

pub(super) fn write_errors(out: &mut Vec<u8>, errors: &[GraphQLError]) {
    if errors.is_empty() {
        return;
    }
    out.extend_from_slice(b",\"errors\":");
    let _ = sonic_rs::to_writer(&mut *out, errors);
}

/// The errors of a part that went null, a generic one when it has none of its own
pub(super) fn write_null_errors(i: &DeferInstance, errors: &[GraphQLError], out: &mut Vec<u8>) {
    if !errors.is_empty() {
        return write_errors(out, errors);
    }
    out.extend_from_slice(b",\"errors\":[{\"message\":");
    json_string(out, NULL_ERROR);
    out.extend_from_slice(b",\"path\":");
    i.write_path_json(out);
    out.extend_from_slice(b"}]");
}

pub(super) fn write_label(program: &ExecutionProgram, i: &DeferInstance, out: &mut Vec<u8>) {
    if let Some(label) = &program.blocks[i.block as usize].label {
        out.extend_from_slice(b",\"label\":");
        json_string(out, label);
    }
}

pub(super) fn write_has_next(out: &mut Vec<u8>, has_next: bool) {
    out.extend_from_slice(if has_next {
        b",\"hasNext\":true"
    } else {
        b",\"hasNext\":false"
    });
}
