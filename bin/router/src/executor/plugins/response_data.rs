//! What plugins read of response data.

/// What kind of JSON value a value is
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DataKind {
    Null,
    Boolean,
    Number,
    String,
    List,
    Object,
}
