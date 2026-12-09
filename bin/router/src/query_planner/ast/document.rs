use std::fmt::Display;

use serde::{Deserialize, Serialize};

use crate::query_planner::ast::fragment::FragmentDefinition;

use super::operation::OperationDefinition;
use super::shrink::ShrinkMemory;

pub enum Definition {
    Operation(OperationDefinition),
    Fragment(FragmentDefinition),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Document {
    pub operation: OperationDefinition,
    pub fragments: Vec<FragmentDefinition>,
}

impl ShrinkMemory for Document {
    fn shrink_memory(&mut self) {
        self.operation.shrink_memory();
        self.fragments.shrink_memory();
    }
}

impl Display for Document {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.operation)?;

        if self.fragments.is_empty() {
            Ok(())
        } else {
            writeln!(f, "\n")?;
            for fragment in &self.fragments {
                writeln!(f, "{}", fragment)?;
            }
            Ok(())
        }
    }
}
