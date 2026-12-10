use crate::query_planner::planner::doc;

/// `operation` as is, after checking it parses. Panics when it doesn't (tests and tools)
#[inline]
pub fn parse_operation(operation: &str) -> String {
    if let Err(err) = doc::parse(operation) {
        panic!("invalid operation: {err:?}\n{operation}");
    }
    operation.to_string()
}
