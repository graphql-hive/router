//! Federation query planner. Parses the supergraph and the operation into
//! compact, interned structures and plans straight from those.

pub mod check;
pub mod cond;
pub mod display;
pub mod lex;
pub mod op;
pub mod plan;
pub mod print;
pub mod schema;
#[cfg(test)]
mod tests;
