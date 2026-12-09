mod import_extractor;

pub use import_extractor::{
    ExportAllEntry, ExportEntry, ExportEntryKind, FileExports, ImportInfo, ImportType, ParsedFile,
    parse_file, parse_file_full, parse_source, parse_source_full,
};

use thiserror::Error;

#[derive(Error, Debug)]
pub enum ParseError {
    #[error("Failed to read file: {0}")]
    IoError(#[from] std::io::Error),
    #[error("Failed to parse file: {0}")]
    SyntaxError(String),
}
