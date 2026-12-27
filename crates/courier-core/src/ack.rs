//! Pure-ACK anti-loop suppression matcher enforcing Invariant (8).

use crate::PureAckRules;
use anyhow::{Context, Result};
use regex::Regex;

/// Pre-compiled regex set for matching pure-ACK filenames and file headers.
#[derive(Debug, Clone)]
pub struct CompiledPureAckMatcher {
    filename_regexes: Vec<Regex>,
    header_regexes: Vec<Regex>,
}

impl CompiledPureAckMatcher {
    pub fn compile(rules: &PureAckRules) -> Result<Self> {
        let compile = |patterns: &[String], part: &str| -> Result<Vec<Regex>> {
            let regexes = patterns
                .iter()
                .map(|pat| Regex::new(pat).with_context(|| format!("invalid pure_ack {part} regex: {pat}")));
            regexes.collect()
        };
        Ok(Self {
            filename_regexes: compile(&rules.filename_patterns, "filename")?,
            header_regexes: compile(&rules.header_patterns, "header")?,
        })
    }

    pub fn is_match(&self, filename: &str, header_preview: &[u8]) -> bool {
        if self.filename_regexes.iter().any(|re| re.is_match(filename)) {
            return true;
        }
        let text = String::from_utf8_lossy(header_preview);
        !header_preview.is_empty() && self.header_regexes.iter().any(|re| re.is_match(&text))
    }
}

/// Convenience helper for one-off checks against `PureAckRules`.
pub fn is_pure_ack(name: &str, header_bytes: &[u8], rules: &PureAckRules) -> Result<bool> {
    let matcher = CompiledPureAckMatcher::compile(rules)?;
    Ok(matcher.is_match(name, header_bytes))
}
