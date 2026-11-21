//! Operand vocabulary. Names and operands use target-native bytes.
use super::WirePath;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SourceShape {
    Directory { basename: Option<WirePath> },
    Leaf { name: WirePath },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperandRequest {
    Source { contents: bool },
    Destination { source: SourceShape },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolvedOperand {
    Tree,
    Entry { name: WirePath },
}
