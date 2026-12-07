use std::io::Read;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Args)]
pub struct SelfImprovementArgs {
    #[arg(long, env = "OZ_RUN_ID")]
    pub run_id: String,

    #[command(subcommand)]
    pub command: SelfImprovementCommand,
}

#[derive(Debug, Clone, Subcommand)]
pub enum SelfImprovementCommand {
    /// Submit the complete assessment before finishing a Self-improvement run.
    Report {
        /// JSON report file, or - to read standard input.
        #[arg(long)]
        file: PathBuf,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelfImprovementReport {
    pub changes: Vec<SelfImprovementChange>,
    pub finding_decisions: Vec<SelfImprovementFindingDecision>,
    pub reasoning_summary: String,
}

impl SelfImprovementReport {
    pub fn from_reader(reader: impl Read) -> Result<Self> {
        const MAX_REPORT_BYTES: u64 = 1 << 20;
        let mut bytes = Vec::new();
        reader
            .take(MAX_REPORT_BYTES + 1)
            .read_to_end(&mut bytes)
            .context("Could not read Self-improvement report")?;
        ensure!(
            bytes.len() as u64 <= MAX_REPORT_BYTES,
            "Self-improvement report must not exceed 1 MiB"
        );
        serde_json::from_slice(&bytes).context("Invalid Self-improvement report JSON")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelfImprovementChange {
    pub url: String,
    pub problem: String,
    pub solution: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelfImprovementFindingDecision {
    pub source_run_id: String,
    pub scorer_id: i64,
    pub outcome: FindingOutcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<String>,
    pub rationale: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FindingOutcome {
    Included,
    Excluded,
}

#[cfg(test)]
#[path = "self_improvement_tests.rs"]
mod tests;
