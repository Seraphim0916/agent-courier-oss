//! Worker title settings stored in the `[worker]` table.
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

/// Optional `[worker]` settings in `config.toml` controlling conversation title display.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerSettingsConfig {
    /// Short display names keyed by model identifier (e.g. `"gpt-5.4" = "GPT 5.4"`).
    #[serde(default, alias = "model_names", skip_serializing_if = "BTreeMap::is_empty")]
    pub models: BTreeMap<String, String>,
    /// Optional per-machine suffix appended to `<label>｜<job>｜<model>` (e.g. `"（mini）"`).
    #[serde(default, alias = "machine_suffix", alias = "suffix", skip_serializing_if = "Option::is_none")]
    pub title_suffix: Option<String>,
    /// Text shown on stderr by every `worker open` (e.g. where the list of abilities is).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_hint: Option<String>,
}

impl WorkerSettingsConfig {
    pub const FULLWIDTH_TITLE_SEP: char = '\u{ff5c}';
    pub const MAX_TITLE_CHARS: usize = 80;

    pub fn is_empty(&self) -> bool {
        self.models.is_empty() && self.title_suffix.is_none() && self.open_hint.is_none()
    }

    pub fn validate(&self) -> Result<()> {
        if self.title_suffix.as_deref().is_some_and(breaks_title) {
            bail!("[worker].title_suffix must not contain control characters or '｜'");
        }
        for (k, v) in &self.models {
            if k.trim().is_empty() || v.trim().is_empty() {
                bail!("[worker.models] keys and short names must not be empty");
            }
            if breaks_title(v) {
                bail!("[worker.models] short name for '{k}' must not contain control characters or '｜'");
            }
        }
        Ok(())
    }

    pub fn display_model<'a>(&'a self, model_id: &'a str) -> &'a str {
        let id = model_id.trim();
        let same = |(k, _): &(&String, &String)| k.trim().eq_ignore_ascii_case(id);
        let named = self.models.get(id);
        named.or_else(|| self.models.iter().find(same).map(|(_, short)| short)).map_or(id, |short| short.trim())
    }

    pub fn format_conversation_title(
        &self,
        project_label: &str,
        job: &str,
        model_id: &str,
    ) -> std::result::Result<String, String> {
        validate_worker_title_job(job)?;
        let label = project_label.trim();
        if label.is_empty() || breaks_title(label) {
            return Err(
                "project label must be non-empty and must not contain control characters or '｜'".to_string()
            );
        }
        let model_trimmed = model_id.trim();
        if model_trimmed.is_empty() {
            return Err("reported model identifier is empty".to_string());
        }
        let short_model = self.display_model(model_trimmed);
        if short_model.is_empty() || breaks_title(short_model) {
            return Err(
                "model display name must be non-empty and must not contain control characters or '｜'".to_string()
            );
        }
        let suffix = self.title_suffix.as_deref().unwrap_or("");
        if breaks_title(suffix) {
            return Err("worker title suffix must not contain control characters or '｜'".to_string());
        }
        let title = format!(
            "{label}{sep}{job}{sep}{short_model}{suffix}",
            sep = Self::FULLWIDTH_TITLE_SEP,
            job = job.trim()
        );
        let length = title.chars().count();
        if length > Self::MAX_TITLE_CHARS {
            return Err(format!(
                "conversation title exceeds {}-character limit ({length} chars)",
                Self::MAX_TITLE_CHARS
            ));
        }
        Ok(title)
    }
}

fn breaks_title(text: &str) -> bool {
    text.chars().any(|c| c.is_control() || c == WorkerSettingsConfig::FULLWIDTH_TITLE_SEP)
}

pub fn validate_worker_title_job(job: &str) -> std::result::Result<(), String> {
    if job.contains(['\n', '\r']) {
        return Err("--job must not contain a line break".to_string());
    }
    if job.contains(WorkerSettingsConfig::FULLWIDTH_TITLE_SEP) {
        return Err("--job must not contain the full-width separator '｜'".to_string());
    }
    if job.chars().any(char::is_control) {
        return Err("--job must not contain control characters".to_string());
    }
    if job.trim().is_empty() {
        return Err("--job must not be empty".to_string());
    }
    Ok(())
}

#[derive(Deserialize)]
struct WorkerSectionEnvelope {
    #[serde(default)]
    worker: WorkerSettingsConfig,
}

pub(super) fn read_config_file(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("failed to read config file {}", path.display()))
}

pub fn load_worker_settings_from_str(raw: &str) -> Result<WorkerSettingsConfig> {
    let env: WorkerSectionEnvelope =
        toml::from_str(raw).context("failed to parse [worker] section in TOML config")?;
    env.worker.validate()?;
    Ok(env.worker)
}

/// Load `[worker]` settings from `path` if the file exists, else return defaults.
pub fn load_worker_settings_from_path(path: &Path) -> Result<WorkerSettingsConfig> {
    if !path.exists() {
        return Ok(WorkerSettingsConfig::default());
    }
    load_worker_settings_from_str(&read_config_file(path)?)
}
