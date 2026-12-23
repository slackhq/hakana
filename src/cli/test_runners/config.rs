use std::{error::Error, fs::File, io::BufReader, path::Path};

use rustc_hash::FxHashMap;
use serde::Deserialize;

#[derive(Deserialize, Debug, Default)]
pub struct TestConfig {
    pub max_depth: Option<u8>,
    pub ignore_mixed_issues: Option<bool>,
    pub max_changes_allowed: Option<usize>,
    pub strict_falsable_types: Option<bool>,
    pub find_unused_expressions: Option<bool>,
    pub parameter_fix_allowlist: Option<Vec<String>>,
    pub allowed_issues: Option<Vec<String>>,
    #[serde(default)]
    pub test_files: Vec<String>,
    #[serde(default)]
    pub plugins: FxHashMap<String, serde_json::Value>,
}

pub(crate) fn read_from_file(path: &Path) -> Result<TestConfig, Box<dyn Error>> {
    // Open the file in read-only mode with buffer.
    let file = File::open(path)?;
    let reader = BufReader::new(file);

    Ok(serde_json::from_reader(reader)?)
}
